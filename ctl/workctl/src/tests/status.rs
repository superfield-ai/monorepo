    // --- `workctl-status`: a read-only, per-worker view that labels every
    // stale or unreachable source and keeps `Unknown` apart from `Dead`. ---

    use crate::status::{
        build_report, probe_flowd, render_table, runner_build_view, BuildView, StatusInputs,
        WorkerLiveness,
    };

    /// The build cells for a plan with no runner on it — what every row
    /// test below is about to ignore. `runner_build_view` has its own tests
    /// at the bottom of this file.
    fn no_runner_builds() -> BuildView {
        BuildView {
            runner: None,
            runner_pid: None,
            installed: crate::running_build(),
            mismatch: false,
            detail: "no workctl run is live on this plan".to_string(),
        }
    }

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
                    outcome: None,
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

    /// `workctl-round-outcomes-honest`: the full reply of the last attempt is
    /// on disk, and status names its path, on the row and in its own section
    /// that outlives the execution record.
    #[test]
    fn status_names_the_path_of_each_features_last_full_reply() {
        let now = 1_700_000_000;
        let db_path = status_scratch("replies");
        let db = status_plan(now);
        ExecutionStore::at(&db_path)
            .record_started(status_record("auth", "exec-1", now, None))
            .unwrap();
        let reply = format!("BLOCKED: {}", "the whole reason, ".repeat(20));
        let written = crate::reply_store::write(
            &db_path,
            crate::reply_store::ReplyOwner::Feature("auth"),
            "exec-1",
            1,
            "implement",
            &reply,
        )
        .unwrap();
        crate::reply_store::write(&db_path, crate::reply_store::ReplyOwner::Feature("billing"), "exec-0", 1, "build", "DONE")
            .unwrap();
        let inputs = StatusInputs {
            plan: Ok(&db),
            executions: ExecutionStore::at(&db_path).all(),
            parked: ParkingStore::at(&db_path).all(),
            flowd: probe_flowd(&db_path.join("no-such-flowd.sock")),
            builds: no_runner_builds(),
            replies: crate::reply_store::latest(&db_path),
            now,
            live_check: &|_| Liveness::Unverifiable,
        };
        let report = build_report(&inputs);
        let path = written.display().to_string();
        assert_eq!(report.rows[0].last_reply.as_deref(), Some(path.as_str()));
        assert_eq!(std::fs::read_to_string(&written).unwrap(), reply);
        let table = render_table(&report);
        assert!(table.contains(&format!("last reply: {path}")), "{table}");
        assert!(table.contains("Last replies:") && table.contains("feature billing"), "{table}");
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["rows"][0]["last_reply"], path);
        assert_eq!(json["replies"].as_array().unwrap().len(), 2);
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
            builds: no_runner_builds(),
            replies: Ok(Vec::new()),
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
            builds: no_runner_builds(),
            replies: Ok(Vec::new()),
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
            builds: no_runner_builds(),
            replies: Ok(Vec::new()),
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
            builds: no_runner_builds(),
            replies: Ok(Vec::new()),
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
            builds: no_runner_builds(),
            replies: Ok(Vec::new()),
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

    fn ci_inputs<'a>(plan: Result<&'a Database, String>, sock: &Path, now: u64) -> StatusInputs<'a> {
        StatusInputs {
            plan,
            executions: Ok(Vec::new()),
            parked: Ok(Vec::new()),
            flowd: probe_flowd(sock),
            builds: no_runner_builds(),
            replies: Ok(Vec::new()),
            now,
            live_check: &|_| Liveness::Unverifiable,
        }
    }

    #[test]
    fn status_lists_each_ci_run_in_flight_with_its_feature_and_age() {
        let now = 1_700_000_000;
        let db_path = status_scratch("ci-in-flight");
        let mut db = status_plan(now);
        let mut running = work_feature();
        running.id = "in-ci".to_string();
        running.ci_run_id = Some("run-9".to_string());
        running.ci_run_started_at = Some(now - 125);
        running.ci_run_pid = Some(std::process::id());
        db.add_feature(running);
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let mut died = work_feature();
        died.id = "ci-died".to_string();
        died.ci_run_started_at = Some(now - 500);
        died.ci_run_pid = Some(dead_pid);
        db.add_feature(died);
        let sock = db_path.join("flowd.sock");
        let inputs = |plan| ci_inputs(plan, &sock, now);
        let report = build_report(&inputs(Ok(&db)));
        assert_eq!(report.ci_runs.len(), 1, "{:?}", report.ci_runs);
        assert_eq!(report.ci_runs[0].feature_id, "in-ci");
        assert_eq!(report.ci_runs[0].age_secs, 125);
        let table = render_table(&report);
        assert!(table.contains("In CI:") && table.contains("in-ci") && table.contains("2m05s"), "{table}");
        assert!(!table.contains("ci-died"), "{table}");

        // A readable plan with nothing in CI says so.
        let quiet = status_plan(now);
        let idle = build_report(&inputs(Ok(&quiet)));
        assert!(render_table(&idle).contains("In CI: nothing"));

        // An unreadable plan says it cannot say, never "nothing".
        let unknown = build_report(&inputs(Err("boom".to_string())));
        assert!(unknown.ci_runs.is_empty());
        let table = render_table(&unknown);
        assert!(table.contains("In CI: cannot say"), "{table}");
        assert!(!table.contains("In CI: nothing"), "{table}");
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

    // --- `ctl-run-restarts-on-new-build`: the two builds, side by side ---

    /// Write the supervisor sidecar `status` reads, naming `pid` as the
    /// runner. `started` empty means "no start time recorded", which
    /// `process_matches` treats as alive-only — the pre-identity-check
    /// format, and the only one a test can write for a process it did not
    /// start itself.
    fn write_runner_sidecar(db_path: &Path, pid: u32, build: Option<&str>) {
        let mut contents = format!("{pid}:\n");
        if let Some(build) = build {
            contents.push_str(&format!("build={build}\n"));
        }
        std::fs::write(crate::pid_file_path(db_path), contents).unwrap();
    }

    #[test]
    fn status_says_no_runner_when_the_plan_has_none() {
        let db_path = status_scratch("builds-no-runner");
        let view = runner_build_view(&db_path);
        assert_eq!(view.runner, None);
        assert_eq!(view.runner_pid, None);
        assert_eq!(view.installed, crate::running_build());
        assert!(!view.mismatch);
        assert!(view.detail.contains("no workctl run is live"), "{}", view.detail);
    }

    /// The incident as an operator would have seen it: a live runner on a
    /// build that is not the installed one, flagged as a mismatch and
    /// naming both.
    #[test]
    fn status_flags_a_live_runner_on_a_stale_build() {
        let db_path = status_scratch("builds-mismatch");
        write_runner_sidecar(&db_path, std::process::id(), Some("0.9.0 (deadbee)"));

        let view = runner_build_view(&db_path);
        assert_eq!(view.runner.as_deref(), Some("0.9.0 (deadbee)"));
        assert_eq!(view.runner_pid, Some(std::process::id()));
        assert_eq!(view.installed, crate::running_build());
        assert!(view.mismatch, "{}", view.detail);
        assert!(view.detail.contains("MISMATCH"), "{}", view.detail);
        assert!(view.detail.contains("0.9.0 (deadbee)"), "{}", view.detail);
        assert!(view.detail.contains(&crate::running_build()), "{}", view.detail);

        // Both builds and the flag reach the rendered report, in both forms.
        let mut inputs = StatusInputs {
            plan: Err("not needed here".to_string()),
            executions: Ok(Vec::new()),
            parked: Ok(Vec::new()),
            flowd: probe_flowd(&db_path.join("flowd.sock")),
            builds: view,
            replies: Ok(Vec::new()),
            now: 1_700_000_000,
            live_check: &|_| Liveness::Unverifiable,
        };
        let report = build_report(&inputs);
        let table = render_table(&report);
        assert!(table.contains("Builds:"), "{table}");
        assert!(table.contains("0.9.0 (deadbee)"), "{table}");
        assert!(table.contains(&crate::running_build()), "{table}");
        assert!(table.contains("MISMATCH"), "{table}");
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["builds"]["runner"], "0.9.0 (deadbee)");
        assert_eq!(json["builds"]["installed"], crate::running_build());
        assert_eq!(json["builds"]["mismatch"], true);

        // The same runner on the installed build is not flagged.
        write_runner_sidecar(&db_path, std::process::id(), Some(&crate::running_build()));
        let agreed = runner_build_view(&db_path);
        assert!(!agreed.mismatch, "{}", agreed.detail);
        assert_eq!(agreed.runner.as_deref(), Some(crate::running_build().as_str()));
        inputs.builds = agreed;
        let table = render_table(&build_report(&inputs));
        assert!(!table.contains("MISMATCH"), "{table}");
    }

    /// A sidecar left behind by a runner that is gone names no runner at
    /// all — the same judgement `supervisor status` makes about that record.
    #[test]
    fn status_ignores_the_build_of_a_runner_that_has_exited() {
        let db_path = status_scratch("builds-stale-record");
        let mut child = std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        write_runner_sidecar(&db_path, dead_pid, Some("0.9.0 (deadbee)"));

        let view = runner_build_view(&db_path);
        assert_eq!(view.runner, None, "a dead pid is not a live runner");
        assert!(!view.mismatch);
        assert!(view.detail.contains("no workctl run is live"), "{}", view.detail);
    }

    /// A live runner from before this check recorded no build. That is not
    /// a clean bill of health and must not read as one: `mismatch` stays
    /// false, and the verdict says the build is unknown.
    #[test]
    fn status_says_unknown_for_a_live_runner_that_recorded_no_build() {
        let db_path = status_scratch("builds-unrecorded");
        write_runner_sidecar(&db_path, std::process::id(), None);

        let view = runner_build_view(&db_path);
        assert_eq!(view.runner, None);
        assert_eq!(view.runner_pid, Some(std::process::id()));
        assert!(!view.mismatch);
        assert!(view.detail.starts_with("unknown:"), "{}", view.detail);
        assert!(view.detail.contains("recorded no build"), "{}", view.detail);
    }
