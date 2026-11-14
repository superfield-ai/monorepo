    // --- `workctl-claim-execution-map`: a claim is durably mapped to its
    // execution and its runtime identity (pid + start time + host + nonce),
    // reconciled against live processes before any new work is selected,
    // renewed explicitly per round, and stopped when ownership is lost. ---

    /// A record whose runtime names `child` — a real process this test owns,
    /// so `ps`/`kill -0` give real answers.
    fn record_for_process(feature_id: &str, exec_id: &str, pid: u32, now: u64) -> ExecutionRecord {
        record_for_incarnation(feature_id, exec_id, pid, process_start_time(pid), now)
    }

    fn record_for_incarnation(
        feature_id: &str,
        exec_id: &str,
        pid: u32,
        started: Option<String>,
        now: u64,
    ) -> ExecutionRecord {
        ExecutionRecord {
            feature_id: feature_id.to_string(),
            exec_id: exec_id.to_string(),
            owner: TEST_CALLER.to_string(),
            worktree: None,
            started_at: now,
            last_checkpoint_at: now,
            cooldown_until: None,
            stalled: false,
            runtime: Some(RuntimeIdentity {
                pid,
                started,
                host: execution_store::local_host(),
                nonce: "fake-worker-nonce".to_string(),
                spawned_at: now,
            }),
            worker_dead_at: None,
            stop: None,
        }
    }

    /// A long-lived child standing in for a worker another supervisor spawned.
    fn live_fake_worker() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("60")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("sleep is available")
    }

    /// A pid and start time that named a real process which is now gone —
    /// the OS may hand the number out again, which is exactly why the start
    /// time is part of identity.
    fn dead_fake_worker() -> (u32, Option<String>) {
        let mut child = live_fake_worker();
        let pid = child.id();
        let started = process_start_time(pid);
        assert!(started.is_some(), "ps must see the live child");
        child.kill().unwrap();
        child.wait().unwrap();
        (pid, started)
    }

    // (a) The mapping — claim -> exec id -> runtime identity — is on disk
    // before the first agent call, and a PID alone is not what it records.

    #[test]
    fn try_claim_writes_this_process_runtime_identity_before_anything_is_spawned() {
        let store = TempStore::new("cem-try-claim-runtime");
        let db_path = store.path();
        let execs = ExecutionStore::at(&db_path);
        assert!(execs.try_claim("auth", TEST_CALLER, 100, 300).unwrap());
        let rec = execs.get("auth").unwrap().unwrap();
        let rt = rec.runtime.expect("the grant itself records the runtime");
        assert_eq!(rt.pid, std::process::id());
        assert_eq!(rt.started, process_start_time(std::process::id()), "start time pins the pid");
        assert!(!rt.nonce.is_empty());
        assert!(rt.is_this_process());
        assert_eq!(rt.liveness(), Liveness::Live);
    }

    #[test]
    fn run_batch_persists_exec_id_and_runtime_identity_for_the_claim_before_the_worker_runs() {
        let store = TempStore::new("cem-batch-runtime");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        let now = now_secs();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();

        let args = LoopArgs {
            worktree: false,
            ..loop_args("v", "test-flow")
        };
        let execs = ExecutionStore::at(&db_path);
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);
        assert!(report.outcome.succeeded());

        let rec = execs.get("auth").unwrap().expect("mapping persisted");
        assert!(db.flow_executions.contains_key(&rec.exec_id), "claim -> execution");
        let rt = rec.runtime.expect("execution -> runtime identity");
        assert_eq!(rt.pid, std::process::id());
        assert_eq!(rt.started, process_start_time(std::process::id()));
        assert_eq!(rt.host, execution_store::local_host());
        assert!(rec.stop.is_none(), "the claim stayed ours the whole round");
        let after = Database::load(&db_path).unwrap();
        assert_eq!(after.features["auth"].claimed_by.as_deref(), Some(TEST_CALLER));
    }

    #[test]
    fn two_spawns_by_the_same_process_get_distinct_nonces() {
        let a = RuntimeIdentity::this_process(1);
        let b = RuntimeIdentity::this_process(1);
        assert_eq!(a.pid, b.pid);
        assert_ne!(a.nonce, b.nonce);
    }

    // (b) Restart with a live worker: adopted, never duplicated.

    #[test]
    fn restart_adopts_a_live_worker_and_never_starts_a_second_writer_for_it() {
        let store = TempStore::new("cem-adopt-live");
        let db_path = store.path();
        let mut worker = live_fake_worker();
        let now = now_secs();

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        let exec_id = db.flow_start("test-flow").unwrap();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        // Stale checkpoint on purpose: the old rule alone would call this
        // Resumable and hand it out. The live process must win.
        let mut rec = record_for_process("auth", &exec_id, worker.id(), now);
        rec.last_checkpoint_at = now.saturating_sub(10_000);
        execs.record_started(rec).unwrap();

        let mut events: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            events.push(e.clone())
        });
        assert_eq!(
            events,
            vec![ContinuousEvent::Reconciled {
                id: "auth".to_string(),
                state: RecoveryState::Adopted,
            }]
        );
        let kept = execs.get("auth").unwrap().expect("adopted record is left in place");
        assert_eq!(kept.worker_dead_at, None);
        assert_eq!(kept.exec_id, exec_id);
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(),
            Some(TEST_CALLER),
            "an adopted worker keeps its claim"
        );

        // Selection, the gate, and a full dispatch all refuse to start a
        // second writer — even under the *same* caller identity.
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, now, &HashMap::new(), &HashMap::new(), &execs, &ParkingStore::at(&db_path)),
            None,
            "a feature with a live worker elsewhere is not offered"
        );
        assert!(
            !execs.try_claim("auth", TEST_CALLER, now, 300).unwrap(),
            "the gate refuses while the worker lives, whatever the owner string says"
        );
        let outcome = dispatch_one_unit(
            db_path.clone(),
            "auth".to_string(),
            DispatchConfig {
                vendor: "v".to_string(),
                flow: "test-flow".to_string(),
                forge: "true".to_string(),
                merge: false,
                override_checklist: Vec::new(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                stall_timeout_secs: 300,
                stack_depth: 0,
                login_env: forge_agent::credentials::process_env,
            },
            TEST_CALLER.to_string(),
        );
        assert_eq!(outcome, DispatchOutcome::TakenByAnother);
        assert_eq!(
            Database::load(&db_path).unwrap().flow_executions.len(),
            1,
            "no second execution was started beside the live one"
        );
        assert_eq!(execs.get("auth").unwrap().unwrap().runtime.unwrap().pid, worker.id());

        let _ = worker.kill();
        let _ = worker.wait();
    }

    // (c) Restart with a dead worker: marked for recovery, claim released,
    // execution kept so the next dispatch resumes it.

    #[test]
    fn restart_marks_a_dead_worker_for_recovery_and_frees_its_claim() {
        let store = TempStore::new("cem-dead-worker");
        let db_path = store.path();
        let (dead_pid, dead_started) = dead_fake_worker();
        let now = now_secs();

        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        // Fresh checkpoint on purpose: the old rule would call this Live.
        // A verifiably dead process must win over checkpoint age too.
        execs
            .record_started(record_for_incarnation("auth", &exec_id, dead_pid, dead_started, now))
            .unwrap();

        let mut events: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            events.push(e.clone())
        });
        assert_eq!(
            events,
            vec![ContinuousEvent::Reconciled {
                id: "auth".to_string(),
                state: RecoveryState::Dead,
            }]
        );
        let rec = execs.get("auth").unwrap().expect("kept for resumption");
        assert_eq!(rec.worker_dead_at, Some(now));
        assert!(rec.stalled);
        assert_eq!(rec.exec_id, exec_id, "the execution to resume survives");
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by,
            None,
            "the dead worker's claim is released for recovery"
        );
        // `workctl-clean-stop-and-cleanup`: a second restart has nothing new
        // to say about the dead worker, and leaves the execution waiting.
        let mut again: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            again.push(e.clone())
        });
        assert!(again.is_empty(), "the dead worker was reported twice: {again:?}");
        assert!(execs.get("auth").unwrap().is_some());
        // A different caller may now take over at once, fresh checkpoint or
        // not, and finds the same execution waiting.
        assert!(execs.try_claim("auth", "other-caller", now, 300).unwrap());
        assert_eq!(execs.get("auth").unwrap().unwrap().exec_id, exec_id);
        assert_eq!(resumable_exec_id(&db, &execs, "auth", "test-flow"), Some(exec_id));
    }

    // (c1) `workctl-clean-stop-and-cleanup`: a dead worker whose execution is
    // finished has nothing to resume. Its record is deleted with its claim, so
    // no restart reports it again.
    #[test]
    fn restart_deletes_the_record_of_a_dead_worker_with_nothing_to_resume() {
        let store = TempStore::new("cem-dead-finished");
        let db_path = store.path();
        let (dead_pid, dead_started) = dead_fake_worker();
        let now = now_secs();

        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        db.flow_executions.get_mut(&exec_id).unwrap().state.done = true;
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();
        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(record_for_incarnation("auth", &exec_id, dead_pid, dead_started, now))
            .unwrap();

        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |_| {});
        assert!(execs.get("auth").unwrap().is_none(), "the dead record is deleted");
        assert_eq!(Database::load(&db_path).unwrap().features["auth"].claimed_by, None);
        let mut again: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            again.push(e.clone())
        });
        assert!(again.is_empty(), "reported again after deletion: {again:?}");
    }

    // (c2) `workctl-run-adopts-foreign-claims`: another agent's live claim
    // wins over anything the execution store says about its worker.

    #[test]
    fn restart_leaves_a_dead_worker_alone_when_another_agent_holds_the_claim() {
        let store = TempStore::new("cem-foreign-claim");
        let db_path = store.path();
        let (dead_pid, dead_started) = dead_fake_worker();
        let now = now_secs();

        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        db.add_feature(Feature {
            claimed_by: Some("other-agent".to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        let mut rec = record_for_incarnation("auth", &exec_id, dead_pid, dead_started, now);
        rec.owner = "other-agent".to_string();
        execs.record_started(rec.clone()).unwrap();

        let mut events: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            events.push(e.clone())
        });
        assert_eq!(
            events,
            vec![ContinuousEvent::ForeignClaimSkipped {
                id: "auth".to_string(),
                claimant: "other-agent".to_string(),
                detail: claim_holder_detail(None),
            }],
            "skipped once, naming the claimant, and not reconciled at all"
        );
        assert_eq!(execs.get("auth").unwrap(), Some(rec), "the record is untouched");
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(),
            Some("other-agent"),
            "another agent's live claim is never released"
        );
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, now, &HashMap::new(), &HashMap::new(), &execs, &ParkingStore::at(&db_path)),
            None
        );
    }

    #[test]
    fn abandoning_an_attempt_never_releases_a_claim_another_agent_now_holds() {
        let store = TempStore::new("cem-foreign-abandon");
        let db_path = store.path();
        let now = now_secs();
        let mut db = Database::new();
        db.add_feature(Feature {
            claimed_by: Some("other-agent".to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();
        let execs = ExecutionStore::at(&db_path);
        abandon_execution(&db_path, &execs, "auth", TEST_CALLER, now, 60);
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(),
            Some("other-agent")
        );
        abandon_execution(&db_path, &execs, "auth", "other-agent", now, 60);
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by,
            None,
            "the claimant itself still gives its own claim back"
        );
    }

    #[test]
    fn a_runtime_from_another_host_is_unverifiable_and_falls_back_to_checkpoint_age() {
        let rec = ExecutionRecord {
            runtime: Some(RuntimeIdentity {
                pid: 1,
                started: None,
                host: "some-other-host".to_string(),
                nonce: "n".to_string(),
                spawned_at: 0,
            }),
            ..record_for_process("auth", "exec-1", std::process::id(), 1_000)
        };
        assert_eq!(rec.runtime.as_ref().unwrap().liveness(), Liveness::Unverifiable);
        let held = forge_core::ClaimState::Held {
            by: TEST_CALLER.to_string(),
            secs_held: 10,
        };
        assert_eq!(
            classify_with_liveness(&rec, &held, 1_010, 300, Some(Liveness::Unverifiable)),
            RecoveryState::Live
        );
        assert_eq!(
            classify_with_liveness(&rec, &held, 5_000, 300, Some(Liveness::Unverifiable)),
            RecoveryState::Resumable
        );
    }

    // (d) Lost claim ownership: the per-round renewal (`run_batch` calls it
    // before every round) tells the attempt to stop, issues no further
    // round, and the mapping records why. Driven directly because the only
    // way to lose a claim mid-flight is for another process to write the
    // plan between two rounds — which is exactly the gap this reads across.

    /// `on_disk` is the claim as the plan store now has it; in memory, this
    /// process still believes it dispatched the attempt under its own claim.
    fn renewal_against(name: &str, on_disk: Feature) -> (usize, BatchItem, ExecutionRecord, Database, std::path::PathBuf, TempStore) {
        let store = TempStore::new(name);
        let db_path = store.path();
        let mut db = Database::new();
        register_five_step_flow(&mut db);
        let exec_id = db.flow_start("five-step").unwrap();
        db.add_feature(on_disk);
        db.save(&db_path).unwrap();
        let now = now_secs();
        claim_feature(&mut db, "auth", TEST_CALLER, now);

        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(record_for_process("auth", &exec_id, std::process::id(), now))
            .unwrap();
        let mut items = vec![BatchItem {
            feature: db.features["auth"].clone(),
            exec_id,
            cwd: None,
            sandbox: None,
            steps: 1,
            finished: false,
            failed: false,
            stopped: false,
            head_before: None,
        }];
        let stopped = renew_claims_or_stop(&mut db, &db_path, &mut items, TEST_CALLER, &execs);
        let rec = execs.get("auth").unwrap().expect("mapping persisted");
        (stopped, items.remove(0), rec, db, db_path, store)
    }

    #[test]
    fn a_claim_taken_by_someone_else_stops_the_worker_and_the_mapping_records_the_holder() {
        let now = now_secs();
        let (stopped, item, rec, _db, db_path, _store) = renewal_against(
            "cem-stop-taken",
            Feature {
                claimed_by: Some("someone-else".to_string()),
                claim_override: None,
                claimed_at: Some(now),
                ..ready_to_work_feature()
            },
        );
        assert_eq!(stopped, 1);
        assert!(item.finished && item.stopped, "told to stop: no further round is issued");
        match rec.stop {
            Some(StopReason::ClaimTakenBy { ref holder, .. }) => assert_eq!(holder, "someone-else"),
            other => panic!("expected ClaimTakenBy, got {:?}", other),
        }
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(),
            Some("someone-else"),
            "the other holder's claim is not overwritten by a renewal"
        );
    }

    #[test]
    fn a_feature_the_forge_now_calls_done_stops_the_worker_and_the_mapping_records_the_loss() {
        let now = now_secs();
        let (stopped, item, rec, _db, _db_path, _store) = renewal_against(
            "cem-stop-lost",
            Feature {
                status: FeatureStatus::Merged,
                claimed_by: Some(TEST_CALLER.to_string()),
                claim_override: None,
                claimed_at: Some(now),
                ..ready_to_work_feature()
            },
        );
        assert_eq!(stopped, 1);
        assert!(item.stopped);
        assert!(matches!(rec.stop, Some(StopReason::ClaimLost { .. })), "got {:?}", rec.stop);
    }

    #[test]
    fn a_claim_nobody_else_holds_is_renewed_not_stopped() {
        let (stopped, item, rec, _db, db_path, _store) = renewal_against(
            "cem-renew-unclaimed",
            Feature {
                claimed_by: None,
                claim_override: None,
                claimed_at: None,
                claim_holder: None,
                ..ready_to_work_feature()
            },
        );
        assert_eq!(stopped, 0);
        assert!(!item.stopped && !item.finished);
        assert!(rec.stop.is_none());
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(),
            Some(TEST_CALLER),
            "the live worker re-asserts the claim nobody else took"
        );
    }

    #[test]
    fn run_batch_issues_no_round_for_an_attempt_whose_claim_someone_else_holds() {
        // End to end through `run_batch`: the claim is taken by another
        // caller *after* this round's own save — simulated by the vendor
        // itself, since a vendor call is the only thing that runs between
        // the save and the next renewal. The vendor rewrites the claim
        // through a second `Database` handle, then answers; the renewal
        // before round two must then stop the attempt before it runs.
        let store = TempStore::new("cem-stop-midflight");
        let db_path = store.path();
        let mut db = Database::new();
        register_five_step_flow(&mut db);
        // The takeover is staged from this test on a second thread: the
        // vendor announces round one with a marker file and waits (bounded)
        // for the takeover's own marker before answering. Marker files
        // rather than a fifo so nothing here can block without a deadline.
        let running = store.dir().join("round-running");
        let taken = store.dir().join("taken");
        let script = format!(
            "touch {r}; i=0; while [ ! -f {t} ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done; echo step reply",
            r = running.display(),
            t = taken.display()
        );
        db.vendor_register("v", "sh", vec!["-c".to_string(), script], PromptDelivery::Stdin, VendorOutput::Text, None)
            .unwrap();
        let now = now_secs();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();

        let takeover_path = db_path.clone();
        let takeover = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !running.exists() {
                if std::time::Instant::now() > deadline {
                    return Err("round one never started".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut other = Database::load(&takeover_path).map_err(|e| e.to_string())?;
            claim_feature(&mut other, "auth", "someone-else", now_secs() + 1);
            other.save(&takeover_path).map_err(|e| e.to_string())?;
            std::fs::write(&taken, b"go\n").map_err(|e| e.to_string())
        });

        let args = LoopArgs {
            worktree: false,
            max_steps: 10,
            timeout: 30,
            ..loop_args("v", "five-step")
        };
        let execs = ExecutionStore::at(&db_path);
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);
        takeover.join().unwrap().expect("the takeover landed mid-flight");
        assert!(!report.outcome.succeeded(), "a stopped attempt is not a clean round");

        let rec = execs.get("auth").unwrap().unwrap();
        assert!(matches!(rec.stop, Some(StopReason::ClaimTakenBy { ref holder, .. }) if holder == "someone-else"), "got {:?}", rec.stop);
        let exec = &db.flow_executions[&rec.exec_id];
        assert_eq!(exec.state.executed.len(), 1, "round one ran; round two was never issued");
        assert!(!exec.state.done);
    }

    #[test]
    fn a_claim_still_ours_is_renewed_within_its_lease_each_round() {
        let store = TempStore::new("cem-renew");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        let now = now_secs();
        let old = now.saturating_sub(3_000); // well inside the 4h lease
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(old),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();

        let args = LoopArgs {
            worktree: false,
            ..loop_args("v", "test-flow")
        };
        let execs = ExecutionStore::at(&db_path);
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);
        assert!(report.outcome.succeeded());
        let after = Database::load(&db_path).unwrap();
        assert_eq!(after.features["auth"].claimed_by.as_deref(), Some(TEST_CALLER));
        assert!(
            after.features["auth"].claimed_at.unwrap() >= now,
            "claimed_at was refreshed from {} to {:?}",
            old,
            after.features["auth"].claimed_at
        );
        assert!(execs.get("auth").unwrap().unwrap().stop.is_none());
    }

    /// A claim is ownership of the right to keep working — not a credential.
    /// Holding one, and having a live mapping, changes nothing about merge
    /// readiness: that is still the forge's own verdict.
    #[test]
    fn a_held_claim_with_a_live_mapping_is_not_proof_a_gate_passed() {
        let store = TempStore::new("cem-not-credential");
        let db_path = store.path();
        let mut db = Database::new();
        let now = now_secs();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        let execs = ExecutionStore::at(&db_path);
        assert!(execs.try_claim("auth", TEST_CALLER, now, 300).unwrap());
        let before = db.check_merge_ready("auth");
        assert!(!before.is_empty(), "nothing about the claim or mapping made it ready");
    }

    // --- `workctl-restart-reclaims-dead-instance-claims` ---

    fn holder(pid: u32, started: Option<&str>, host: &str) -> forge_core::ClaimHolder {
        forge_core::ClaimHolder {
            pid,
            started: started.map(str::to_string),
            host: host.to_string(),
        }
    }

    #[test]
    fn holder_decision_covers_every_case() {
        let gone = |_: u32, _: Option<&str>| false;
        let alive = |_: u32, _: Option<&str>| true;
        // Same host, pid gone.
        assert_eq!(judge_claim_holder(Some(&holder(7, Some("t0"), "n1")), "n1", gone), HolderVerdict::Dead);
        // Same host, pid reused: the start time differs, so the check says no.
        let reused = |pid: u32, started: Option<&str>| pid == 7 && started == Some("t1");
        assert_eq!(judge_claim_holder(Some(&holder(7, Some("t0"), "n1")), "n1", reused), HolderVerdict::Dead);
        // Same host, live pid.
        assert_eq!(
            judge_claim_holder(Some(&holder(7, Some("t0"), "n1")), "n1", alive),
            HolderVerdict::Live { pid: 7, host: "n1".to_string() }
        );
        // Another host is never judged, even when the pid is gone here.
        assert_eq!(
            judge_claim_holder(Some(&holder(7, Some("t0"), "n2")), "n1", gone),
            HolderVerdict::Live { pid: 7, host: "n2".to_string() }
        );
        // No identity recorded.
        assert_eq!(judge_claim_holder(None, "n1", gone), HolderVerdict::Unverifiable);
        // An unnamed local host cannot verify anything.
        assert_eq!(
            judge_claim_holder(Some(&holder(7, None, "n1")), "", gone),
            HolderVerdict::Live { pid: 7, host: "n1".to_string() }
        );
    }

    #[test]
    fn skip_detail_names_pid_and_host_or_says_unverifiable() {
        assert_eq!(claim_holder_detail(Some(&holder(42, None, "node-a"))), "held by pid 42 on host node-a");
        assert!(claim_holder_detail(None).contains("cannot be verified"));
        assert!(claim_holder_detail(None).contains("release-claim"));
    }

    #[test]
    fn timeout_warning_fires_only_when_per_call_is_below_the_unit_budget() {
        assert!(timeout_below_work_timeout_warning(300, 3600).unwrap().contains("--work-timeout 3600s"));
        assert_eq!(timeout_below_work_timeout_warning(300, 300), None);
        assert_eq!(timeout_below_work_timeout_warning(600, 300), None);
    }

    #[test]
    fn claiming_stamps_this_process_as_the_holder() {
        let mut db = Database::new();
        db.add_feature(ready_to_work_feature());
        claim_feature(&mut db, "auth", TEST_CALLER, now_secs());
        let holder = db.features["auth"].claim_holder.clone().expect("holder recorded");
        assert_eq!(holder.pid, std::process::id());
        assert_eq!(holder.host, execution_store::local_host());
    }

    fn claimed_by_other(holder: Option<forge_core::ClaimHolder>, now: u64) -> Database {
        let mut db = Database::new();
        db.add_feature(Feature {
            claimed_by: Some("other-agent".to_string()),
            claim_override: None,
            claimed_at: Some(now),
            claim_holder: holder,
            ..ready_to_work_feature()
        });
        db
    }

    #[test]
    fn restart_reclaims_a_foreign_claim_whose_holder_process_is_gone() {
        let store = TempStore::new("cem-dead-holder");
        let db_path = store.path();
        let (dead_pid, dead_started) = dead_fake_worker();
        let now = now_secs();
        let mut db = claimed_by_other(
            Some(holder(dead_pid, dead_started.as_deref(), &execution_store::local_host())),
            now,
        );
        db.save(&db_path).unwrap();
        let execs = ExecutionStore::at(&db_path);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            events.push(e.clone())
        });
        assert_eq!(
            events,
            vec![ContinuousEvent::DeadClaimReclaimed {
                id: "auth".to_string(),
                claimant: "other-agent".to_string(),
                pid: dead_pid,
                host: execution_store::local_host(),
            }]
        );
        let saved = Database::load(&db_path).unwrap();
        assert_eq!(saved.features["auth"].claimed_by, None, "the dead claim is released and saved");
        assert_eq!(saved.features["auth"].claim_holder, None);
    }

    #[test]
    fn restart_never_forces_a_live_other_host_or_unidentified_holder() {
        let now = now_secs();
        let mut live = live_fake_worker();
        let live_started = process_start_time(live.id());
        let local = execution_store::local_host();
        let cases = [
            ("live", Some(holder(live.id(), live_started.as_deref(), &local))),
            ("other-host", Some(holder(1, Some("whenever"), "some-other-host"))),
            ("none", None),
        ];
        for (name, h) in cases {
            let store = TempStore::new(&format!("cem-nonforce-{name}"));
            let db_path = store.path();
            let mut db = claimed_by_other(h.clone(), now);
            db.save(&db_path).unwrap();
            let execs = ExecutionStore::at(&db_path);
            let mut events: Vec<ContinuousEvent> = Vec::new();
            reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
                events.push(e.clone())
            });
            assert_eq!(
                events,
                vec![ContinuousEvent::ForeignClaimSkipped {
                    id: "auth".to_string(),
                    claimant: "other-agent".to_string(),
                    detail: claim_holder_detail(h.as_ref()),
                }],
                "{name}: skipped once with the holder named"
            );
            assert_eq!(
                Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(),
                Some("other-agent"),
                "{name}: the claim is not forced"
            );
        }
        live.kill().unwrap();
        live.wait().unwrap();
    }
