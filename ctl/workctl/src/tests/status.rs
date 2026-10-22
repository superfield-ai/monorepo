    // --- `workctl-status`: a read-only, per-worker view that labels every
    // stale or unreachable source and keeps `Unknown` apart from `Dead`. ---

    use crate::status::{build_report, probe_flowd, render_table, StatusInputs, WorkerLiveness};

    fn status_scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("workctl-status-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("plan")
    }

    fn status_record(feature_id: &str, exec_id: &str, now: u64, runtime: Option<RuntimeIdentity>) -> ExecutionRecord {
        ExecutionRecord {
            feature_id: feature_id.to_string(),
            exec_id: exec_id.to_string(),
            owner: "worker-a".to_string(),
            worktree: None,
            started_at: now - 125,
            last_checkpoint_at: now - 5,
            cooldown_until: None,
            stalled: false,
            runtime,
            worker_dead_at: None,
            stop: None,
        }
    }

    fn other_host_runtime(now: u64) -> RuntimeIdentity {
        RuntimeIdentity {
            pid: 4242,
            started: None,
            host: "some-other-host".to_string(),
            nonce: "n".to_string(),
            spawned_at: now,
        }
    }

    /// A plan with one claimed feature and one execution carrying a budget.
    fn status_plan(now: u64) -> Database {
        let mut db = Database::new();
        let mut f = work_feature();
        f.id = "auth".to_string();
        f.claimed_by = Some("worker-a".to_string());
        f.claimed_at = Some(now - 100);
        db.add_feature(f);
        db.flow_executions.insert(
            "exec-1".to_string(),
            forge_core::FlowExecution {
                flow_id: "test-flow".to_string(),
                state: forge_core::FlowState {
                    current_step: "implement".to_string(),
                    variables: HashMap::new(),
                    executed: Vec::new(),
                    done: false,
                },
                feedback: None,
                budget: Some(Budget {
                    max_tokens: Some(1_000),
                    max_usd: Some(2.0),
                }),
                spend: forge_core::Spend { tokens: 250, usd: 0.5 },
                spin_check: None,
                halted: None,
                apply_to: None,
                apply_var: None,
                apply_draft: false,
            },
        );
        db
    }

    #[test]
    fn status_joins_plan_execution_and_parking_into_one_row() {
        let now = 1_700_000_000;
        let db_path = status_scratch("join");
        let db = status_plan(now);
        ExecutionStore::at(&db_path)
            .record_started(status_record("auth", "exec-1", now, None))
            .unwrap();
        ParkingStore::at(&db_path)
            .park(
                "auth",
                Some("exec-1".to_string()),
                ParkReason::PolicyDenied,
                "fp".to_string(),
                now - 10,
                ParkReason::PolicyDenied.default_policy(30, 900),
                None,
            )
            .unwrap();
        let inputs = StatusInputs {
            plan: Ok(&db),
            executions: ExecutionStore::at(&db_path).all(),
            parked: ParkingStore::at(&db_path).all(),
            flowd: probe_flowd(&db_path.join("no-such-flowd.sock")),
            now,
            live_check: &|_| Liveness::Unverifiable,
        };
        let report = build_report(&inputs);
        assert_eq!(report.rows.len(), 1);
        let row = &report.rows[0];
        assert_eq!(row.feature_id, "auth");
        assert_eq!(row.worker, "worker-a");
        assert_eq!(row.step, "implement");
        assert_eq!(row.elapsed_secs, Some(125));
        assert_eq!(row.elapsed, "2m05s");
        assert_eq!(row.budget, "750 tok, $1.50");
        assert_eq!(row.remaining_budget.as_ref().unwrap().tokens, Some(750));
        assert!(row.claim.starts_with("held by worker-a"), "{}", row.claim);
        assert_eq!(row.parked_reason.as_deref(), Some("policy-denied"));
        assert!(
            row.recovery_condition.as_deref().unwrap().starts_with("policy revision"),
            "{:?}",
            row.recovery_condition
        );
        let table = render_table(&report);
        assert!(table.contains("WORKER") && table.contains("implement") && table.contains("policy-denied"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["rows"][0]["feature_id"], "auth");
        assert_eq!(json["rows"][0]["liveness"], "unknown");
    }

    #[test]
    fn status_labels_each_unavailable_source_and_still_reports() {
        let now = 1_700_000_000;
        let db_path = status_scratch("unavailable");
        ExecutionStore::at(&db_path)
            .record_started(status_record("auth", "exec-1", now, None))
            .unwrap();
        let socket = db_path.join("missing").join("flowd.sock");
        let inputs = StatusInputs {
            plan: Err("permission denied".to_string()),
            executions: ExecutionStore::at(&db_path).all(),
            parked: Err("corrupt json".to_string()),
            flowd: probe_flowd(&socket),
            now,
            live_check: &|_| Liveness::Unverifiable,
        };
        let report = build_report(&inputs);
        let state = |name: &str| {
            report
                .sources
                .iter()
                .find(|s| s.source == name)
                .map(|s| (s.state.clone(), s.detail.clone()))
                .unwrap()
        };
        assert_eq!(state("plan").0, "unavailable");
        assert!(state("plan").1.contains("plan store unreadable"));
        assert_eq!(state("parking-store").0, "unavailable");
        assert_eq!(state("flowd").0, "unavailable");
        assert!(state("flowd").1.contains("socket missing"), "{}", state("flowd").1);
        assert_eq!(state("execution-store").0, "ok");
        // The row is still there, every plan cell says why it is unknown.
        let row = &report.rows[0];
        assert_eq!(row.step, "unknown (plan store unreadable)");
        assert_eq!(row.claim, "unknown (plan store unreadable)");
        assert_eq!(row.budget, "unknown (plan store unreadable)");
        assert_eq!(row.parked_reason.as_deref(), Some("unknown (parking store unreadable)"));
        let table = render_table(&report);
        assert!(table.contains("socket missing"));
        assert!(table.contains("plan store unreadable"));
    }

    #[test]
    fn status_shows_unknown_not_dead_when_the_live_check_cannot_run() {
        let now = 1_700_000_000;
        let db_path = status_scratch("unknown-vs-dead");
        let store = ExecutionStore::at(&db_path);
        // No identity at all: nothing to check.
        store.record_started(status_record("a-no-identity", "e1", now, None)).unwrap();
        // Recorded on another host: the real oracle says Unverifiable.
        store
            .record_started(status_record("b-other-host", "e2", now, Some(other_host_runtime(now))))
            .unwrap();
        // Two more with identities, for the scripted oracles below.
        store
            .record_started(status_record("c-scripted", "e3", now, Some(other_host_runtime(now))))
            .unwrap();
        store
            .record_started(status_record("d-scripted", "e4", now, Some(other_host_runtime(now))))
            .unwrap();
        let db = status_plan(now);
        let oracle = |rt: &RuntimeIdentity| -> Liveness { rt.liveness() };
        let inputs = StatusInputs {
            plan: Ok(&db),
            executions: store.all(),
            parked: Ok(Vec::new()),
            flowd: probe_flowd(&db_path.join("flowd.sock")),
            now,
            live_check: &oracle,
        };
        let report = build_report(&inputs);
        let by_id = |id: &str| report.rows.iter().find(|r| r.feature_id == id).unwrap();
        assert_eq!(by_id("a-no-identity").liveness, WorkerLiveness::Unknown);
        assert!(by_id("a-no-identity").liveness_detail.contains("no runtime identity"));
        assert_eq!(by_id("b-other-host").liveness, WorkerLiveness::Unknown);
        assert!(by_id("b-other-host").liveness_detail.contains("some-other-host"));
        // No row that could not be checked is ever shown as Dead.
        assert!(report
            .rows
            .iter()
            .all(|r| r.liveness != WorkerLiveness::Dead));

        // With a scripted oracle the two verifiable answers render as their
        // own states, and the table prints the three words distinctly.
        let scripted = |rt: &RuntimeIdentity| -> Liveness {
            match rt.spawned_at {
                _ if rt.pid == 4242 => Liveness::Live,
                _ => Liveness::Unverifiable,
            }
        };
        let mut live_inputs = StatusInputs {
            plan: Ok(&db),
            executions: store.all(),
            parked: Ok(Vec::new()),
            flowd: probe_flowd(&db_path.join("flowd.sock")),
            now,
            live_check: &scripted,
        };
        let report = build_report(&live_inputs);
        assert_eq!(report.rows.iter().filter(|r| r.liveness == WorkerLiveness::Live).count(), 3);
        let dead_oracle = |_: &RuntimeIdentity| -> Liveness { Liveness::Dead };
        live_inputs.live_check = &dead_oracle;
        let report = build_report(&live_inputs);
        assert_eq!(report.rows.iter().filter(|r| r.liveness == WorkerLiveness::Dead).count(), 3);
        assert_eq!(by_id("a-no-identity").liveness, WorkerLiveness::Unknown);
        let table = render_table(&report);
        assert!(table.contains("Unknown") && table.contains("Dead"));
        assert!(!table.contains("Failed"));
    }

    #[test]
    fn status_lists_a_parked_feature_with_no_execution_record() {
        let now = 1_700_000_000;
        let db_path = status_scratch("parked-only");
        ParkingStore::at(&db_path)
            .park(
                "auth",
                None,
                ParkReason::Busy,
                "fp".to_string(),
                now,
                ParkReason::Busy.default_policy(30, 900),
                None,
            )
            .unwrap();
        let db = status_plan(now);
        let inputs = StatusInputs {
            plan: Ok(&db),
            executions: Ok(Vec::new()),
            parked: ParkingStore::at(&db_path).all(),
            flowd: probe_flowd(&db_path.join("flowd.sock")),
            now,
            live_check: &|_| Liveness::Unverifiable,
        };
        let report = build_report(&inputs);
        assert_eq!(report.rows.len(), 1);
        let row = &report.rows[0];
        assert_eq!(row.worker, "n/a");
        assert_eq!(row.step, "n/a (no execution)");
        assert_eq!(row.budget, "n/a");
        assert_eq!(row.parked_reason.as_deref(), Some("busy"));
        assert!(row.recovery_condition.as_deref().unwrap().starts_with("backoff retry in"));
        assert_eq!(row.liveness, WorkerLiveness::Unknown);
    }

    #[test]
    fn status_command_runs_against_an_unreadable_plan_without_failing() {
        let now = 1_700_000_000;
        let db_path = status_scratch("command");
        ExecutionStore::at(&db_path)
            .record_started(status_record("auth", "exec-1", now, None))
            .unwrap();
        let outcome = crate::status::run(
            &db_path,
            &db_path.join("flowd.sock"),
            Err("plan store unreadable".to_string()),
            true,
        );
        assert!(outcome.succeeded());
        assert!(!outcome.is_dirty());
    }
