    // --- `resumable_exec_id`: continuing a prior attempt instead of
    // starting a fresh flow (the mechanism that makes `RecoveryState::Resumable`
    // more than a label) ---

    #[test]
    fn resumable_exec_id_finds_an_unfinished_execution_of_the_same_flow() {
        let store = TempStore::new("resumable-exec-basic");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id: exec_id.clone(),
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: 1,
                last_checkpoint_at: 1,
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        assert_eq!(
            resumable_exec_id(&db, &execs, "auth", "test-flow"),
            Some(exec_id)
        );
    }

    #[test]
    fn resumable_exec_id_is_none_once_the_execution_is_done() {
        let store = TempStore::new("resumable-exec-done");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        db.flow_advance(&exec_id, "done").unwrap();
        assert!(db.flow_executions[&exec_id].state.done);

        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id: exec_id.clone(),
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: 1,
                last_checkpoint_at: 1,
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        assert_eq!(
            resumable_exec_id(&db, &execs, "auth", "test-flow"),
            None,
            "a finished execution must not be handed back for reuse"
        );
    }

    #[test]
    fn resumable_exec_id_is_none_for_a_different_flow() {
        let store = TempStore::new("resumable-exec-wrong-flow");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        register_five_step_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();

        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id,
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: 1,
                last_checkpoint_at: 1,
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        assert_eq!(resumable_exec_id(&db, &execs, "auth", "five-step"), None);
    }

    #[test]
    fn resumable_exec_id_is_none_with_no_record_on_file() {
        let store = TempStore::new("resumable-exec-none");
        let db_path = store.path();
        let db = Database::new();
        let execs = ExecutionStore::at(&db_path);
        assert_eq!(resumable_exec_id(&db, &execs, "auth", "test-flow"), None);
    }

    // --- `run_batch` durably records the attempt before dispatching, and
    // renews the checkpoint at each round (criteria 2/3/5) ---

    #[test]
    fn run_batch_records_the_execution_with_exec_id_worktree_and_owner_before_any_agent_call() {
        let store = TempStore::new("batch-records-execution");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        let args = LoopArgs {
            worktree: false,
            ..loop_args("v", "test-flow")
        };
        let execs = ExecutionStore::at(&db_path);
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);
        assert!(report.outcome.succeeded());

        let record = execs
            .get("auth")
            .unwrap()
            .expect("the attempt must be durably recorded");
        assert_eq!(record.owner, TEST_CALLER);
        assert!(
            db.flow_executions.contains_key(&record.exec_id),
            "the recorded exec id must name a real, durable execution"
        );
        // `--no-worktree` in this test, so there is none to name — but the
        // field must still be present (as `None`) rather than the record
        // never having been written at all.
        assert_eq!(record.worktree, None);
    }

    #[test]
    fn run_batch_renews_the_checkpoint_once_per_round_and_only_after_that_rounds_save_lands() {
        let store = TempStore::new("batch-checkpoint-renewal");
        let db_path = store.path();
        let mut db = Database::new();
        register_five_step_flow(&mut db);
        echo_vendor(&mut db, "v", "step reply");
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        let args = LoopArgs {
            worktree: false,
            max_steps: 2,
            ..loop_args("v", "five-step")
        };
        let execs = ExecutionStore::at(&db_path);
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);
        assert!(report.outcome.succeeded());

        let record = execs.get("auth").unwrap().unwrap();
        assert!(
            record.last_checkpoint_at >= record.started_at,
            "the checkpoint must have been renewed at least once by the time \
             the round(s) finished: {:?}",
            record
        );
        assert!(!record.stalled);
        assert_eq!(record.cooldown_until, None);
    }

    /// The heart of criterion 7's `Resumable` state: a feature dispatched
    /// twice — the second time standing in for a restarted supervisor
    /// picking the same claim back up — must drive *one* execution to
    /// completion across both calls, never start a second one over the
    /// first's progress.
    #[test]
    fn a_second_dispatch_resumes_the_same_execution_instead_of_starting_a_new_one() {
        let store = TempStore::new("resume-across-dispatches");
        let db_path = store.path();
        let mut db = Database::new();
        register_five_step_flow(&mut db);
        echo_vendor(&mut db, "v", "step reply");
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        // Round 1 (standing in for the process that started the attempt):
        // capped at 2 of the flow's 5 steps, so it must not finish.
        let args = LoopArgs {
            worktree: false,
            max_steps: 2,
            ..loop_args("v", "five-step")
        };
        let execs = ExecutionStore::at(&db_path);
        run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);
        assert_eq!(db.flow_executions.len(), 1, "exactly one execution must exist so far");
        let first_exec_id = execs.get("auth").unwrap().unwrap().exec_id;
        assert!(!db.flow_executions[&first_exec_id].state.done);
        assert_eq!(db.flow_executions[&first_exec_id].state.executed.len(), 2);

        // Round 2, from a *fresh* `Database::load` — a restarted process's
        // own claim on this feature is never blocking (`is_claim_blocking`
        // excludes only a different caller), so this is legitimately
        // reachable through ordinary selection, not a contrived call.
        let mut db = Database::load(&db_path).unwrap();
        let args = LoopArgs {
            worktree: false,
            max_steps: 10,
            ..loop_args("v", "five-step")
        };
        run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);

        assert_eq!(
            db.flow_executions.len(),
            1,
            "the second dispatch must continue the first execution, not start a second"
        );
        let record = execs.get("auth").unwrap().unwrap();
        assert_eq!(record.exec_id, first_exec_id);
        assert!(
            db.flow_executions[&first_exec_id].state.done,
            "continuing from step 3 with a 10-step budget must finish the 5-step flow"
        );
    }

    // --- `dispatch_one_unit`: the real path a live `workctl run` takes,
    // exercising `ExecutionStore::try_claim` for real rather than calling
    // `run_batch` directly the way the tests above do. This is what caught
    // (and now guards against) a real bug: an earlier `try_claim` blanked
    // `exec_id` on every grant, including a same-owner renewal, which
    // destroyed the very information `resumable_exec_id` needed a few lines
    // later in the same call — every dispatch silently started a fresh
    // execution on top of the old one's unfinished progress. Invisible to
    // every test that calls `run_batch` directly (it never touches
    // `try_claim`); only visible here, and in the real-process SIGKILL
    // tests in `workctl/tests/resumable_workers_run.rs`. ---

    fn dispatch_cfg(vendor: &str, flow: &str, max_steps: u32) -> DispatchConfig {
        DispatchConfig {
            vendor: vendor.to_string(),
            flow: flow.to_string(),
            forge: "true".to_string(),
            merge: false,
            override_checklist: Vec::new(),
            worktree: false,
            allow_unsandboxed: true,
            max_steps,
            timeout: 10,
            verbose: false,
            stall_timeout_secs: 300,
            stack_depth: 0,
            login_env: forge_agent::credentials::process_env,
        }
    }

    #[test]
    fn dispatch_one_unit_resumes_the_same_execution_across_two_real_dispatches() {
        let store = TempStore::new("dispatch-resumes-real-gate");
        let db_path = store.path();
        let mut db = Database::new();
        register_five_step_flow(&mut db);
        echo_vendor(&mut db, "v", "step reply");
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        // Dispatch 1: capped at 2 of the flow's 5 steps, so it cannot finish
        // — through the real gate (`try_claim`), not `run_batch` directly.
        // The outcome is `NoProgress` either way here — nothing in this
        // synthetic setup touches the git/CI-observable facts `progress_of`
        // reads (criterion 9: a flow step alone is not "project state") —
        // so what this test actually checks is the durable execution state
        // underneath, not `dispatch_one_unit`'s verdict.
        let outcome = dispatch_one_unit(
            db_path.clone(),
            "auth".to_string(),
            dispatch_cfg("v", "five-step", 2),
            TEST_CALLER.to_string(),
        );
        assert!(
            matches!(outcome, DispatchOutcome::NoProgress(_)),
            "unexpected: {:?}",
            outcome
        );

        let db_after_first = Database::load(&db_path).unwrap();
        assert_eq!(db_after_first.flow_executions.len(), 1, "exactly one execution so far");
        let first_exec_id = db_after_first.flow_executions.keys().next().unwrap().clone();
        assert_eq!(db_after_first.flow_executions[&first_exec_id].state.executed.len(), 2);
        assert!(!db_after_first.flow_executions[&first_exec_id].state.done);

        // Dispatch 2: the same caller, standing in for a restarted
        // supervisor (or the next cycle of a long-running one) reaching this
        // feature again. Budget large enough to finish the remaining steps.
        let outcome = dispatch_one_unit(
            db_path.clone(),
            "auth".to_string(),
            dispatch_cfg("v", "five-step", 10),
            TEST_CALLER.to_string(),
        );
        assert!(
            matches!(outcome, DispatchOutcome::NoProgress(_)),
            "unexpected: {:?}",
            outcome
        );

        let db_after_second = Database::load(&db_path).unwrap();
        assert_eq!(
            db_after_second.flow_executions.len(),
            1,
            "the second real dispatch must continue the first execution, not start a second — \
             a count of 2 here is exactly the bug this test guards against"
        );
        assert!(db_after_second.flow_executions[&first_exec_id].state.done);
    }

    // --- `abandon_execution`: released with no progress, cooled down with
    // progress (criterion 5) ---

    fn claimed_feature(id: &str, claimed_at: u64) -> Feature {
        Feature {
            id: id.to_string(),
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(claimed_at),
            dependencies: Vec::new(),
            ..work_feature()
        }
    }

    #[test]
    fn abandon_execution_releases_the_claim_and_the_record_when_no_progress_was_made() {
        let store = TempStore::new("abandon-no-progress");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        db.add_feature(claimed_feature("auth", now_secs()));
        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id,
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: now_secs(),
                last_checkpoint_at: now_secs(),
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        abandon_execution(&db_path, &execs, "auth", TEST_CALLER, now_secs(), 60);

        let after = Database::load(&db_path).unwrap();
        assert_eq!(
            after.features["auth"].claimed_by, None,
            "the claim must be released"
        );
        assert_eq!(
            execs.get("auth").unwrap(),
            None,
            "an attempt with zero executed steps has nothing worth cooling down"
        );
    }

    #[test]
    fn abandon_execution_cools_down_and_keeps_the_record_when_real_progress_was_made() {
        let store = TempStore::new("abandon-with-progress");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        // One real step, so this attempt has something worth remembering.
        db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 1);
        db.add_feature(claimed_feature("auth", now_secs()));
        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id: exec_id.clone(),
                owner: TEST_CALLER.to_string(),
                worktree: Some("/tmp/auth-wt".to_string()),
                started_at: now_secs(),
                last_checkpoint_at: now_secs(),
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        let now = now_secs();
        abandon_execution(&db_path, &execs, "auth", TEST_CALLER, now, 60);

        let after = Database::load(&db_path).unwrap();
        assert_eq!(
            after.features["auth"].claimed_by, None,
            "the forge-side claim is still released — only workctl's own \
             selection is gated by the cooldown"
        );
        let record = execs
            .get("auth")
            .unwrap()
            .expect("real progress must be kept, not discarded");
        assert_eq!(record.exec_id, exec_id, "the exec id a future resume needs must survive");
        assert_eq!(record.worktree.as_deref(), Some("/tmp/auth-wt"));
        assert_eq!(record.cooldown_until, Some(now + 60));
        assert!(record.stalled);
    }

    // --- `pick_candidate`: the durable cooldown exclusion (criterion 5) ---

    #[test]
    fn pick_candidate_excludes_a_feature_still_in_cooldown_and_admits_it_once_elapsed() {
        let store = TempStore::new("pick-candidate-cooldown");
        let db_path = store.path();
        let mut db = Database::new();
        db.add_feature(ready_to_work_feature());

        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id: "exec-1".to_string(),
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: 0,
                last_checkpoint_at: 0,
                cooldown_until: Some(1_000),
                stalled: true,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        let needs_operator = HashMap::new();
        let retry_state = HashMap::new();
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, 500, &needs_operator, &retry_state, &execs, &ParkingStore::at(&db_path)),
            None,
            "still cooling down at t=500 (until 1000)"
        );
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, 1_000, &needs_operator, &retry_state, &execs, &ParkingStore::at(&db_path)),
            Some("auth".to_string()),
            "eligible again the instant the cooldown elapses"
        );
    }

    // --- Startup reconciliation classification (criterion 7) ---

    #[test]
    fn reconciliation_reports_live_for_a_fresh_checkpoint_and_expired_for_a_lapsed_claim() {
        let store = TempStore::new("reconcile-live-and-expired");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        let now = now_secs();

        let live_exec = db.flow_start("test-flow").unwrap();
        db.add_feature(claimed_feature("live-one", now));

        // Claimed long enough ago that the 4h lease has lapsed — a genuine
        // crash with no cooldown ever recorded, the real crash-recovery
        // shape (see also `workctl/tests/resumable_workers_run.rs`'s real
        // SIGKILL test).
        let expired_exec = db.flow_start("test-flow").unwrap();
        db.add_feature(claimed_feature("expired-one", now.saturating_sub(5 * 3600)));

        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        for (id, exec_id) in [("live-one", &live_exec), ("expired-one", &expired_exec)] {
            execs
                .record_started(ExecutionRecord {
                    feature_id: id.to_string(),
                    exec_id: exec_id.clone(),
                    owner: TEST_CALLER.to_string(),
                    worktree: None,
                    started_at: now,
                    last_checkpoint_at: now,
                    cooldown_until: None,
                    stalled: false,
                    runtime: None,
                    worker_dead_at: None,
                    stop: None,
                })
                .unwrap();
        }

        let mut events: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            events.push(e.clone())
        });

        assert!(events.contains(&ContinuousEvent::Reconciled {
            id: "live-one".to_string(),
            state: RecoveryState::Live,
        }));
        assert!(events.contains(&ContinuousEvent::Reconciled {
            id: "expired-one".to_string(),
            state: RecoveryState::Expired,
        }));
        // Neither execution is finished, so both records must survive
        // reconciliation — an `Expired` claim does not mean "discard the
        // resumable progress", only "the claim itself is free again".
        assert!(execs.get("live-one").unwrap().is_some());
        assert!(execs.get("expired-one").unwrap().is_some());
    }

    #[test]
    fn reconciliation_reports_resumable_for_a_held_claim_with_a_stale_checkpoint() {
        let store = TempStore::new("reconcile-resumable");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        let now = now_secs();
        let exec_id = db.flow_start("test-flow").unwrap();
        // Claim is only 100s old — nowhere near its 4h lease — so it is
        // still `Held`, but the checkpoint is far older than the 300s stall
        // timeout below: the shape a supervisor that died mid-attempt,
        // without ever running the graceful-abandon path, leaves behind.
        db.add_feature(claimed_feature("auth", now.saturating_sub(100)));
        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id,
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: now.saturating_sub(1_000),
                last_checkpoint_at: now.saturating_sub(1_000),
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        let mut events: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |e| {
            events.push(e.clone())
        });
        assert_eq!(
            events,
            vec![ContinuousEvent::Reconciled {
                id: "auth".to_string(),
                state: RecoveryState::Resumable,
            }]
        );
    }

    #[test]
    fn reconciliation_drops_the_record_for_a_feature_no_longer_in_the_plan() {
        let store = TempStore::new("reconcile-gone-feature");
        let db_path = store.path();
        let mut db = Database::new();
        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "ghost".to_string(),
                exec_id: "exec-x".to_string(),
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: 0,
                last_checkpoint_at: 0,
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();

        let mut events: Vec<ContinuousEvent> = Vec::new();
        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, 100, 300, &mut |e| {
            events.push(e.clone())
        });
        assert!(events.is_empty(), "nothing to reconcile a vanished feature against");
        assert_eq!(execs.get("ghost").unwrap(), None);
    }

    // --- End to end through `run_continuous`: cooldown re-eligibility timed
    // in real (short) wall-clock seconds — test-plan bullet 3 ---

    /// The flow's vendor reply can never satisfy `test-flow`'s `classify`
    /// step (`expect: json`), so `flow_advance` never appends a
    /// `FlowExecutedStep` — no real progress is ever recorded, and
    /// `abandon_execution` must release rather than cool down.
    #[test]
    fn a_giving_up_feature_with_no_real_progress_is_released_not_cooled_down() {
        let store = TempStore::new("continuous-release-no-progress");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "not valid json, so the flow never advances");
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.max_stalls = 1;
        cfg.idle_timeout = Duration::from_millis(50);
        cfg.max_idle = Some(3);
        cfg.cooldown = Duration::from_secs(1);

        let mut db2 = Database::load(&db_path).unwrap();
        let _ = run_continuous(&mut db2, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone())
        });
        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { id, .. } if id == "auth")),
            "the feature must have been given up on: {:?}",
            events
        );

        let execs = ExecutionStore::at(&db_path);
        assert_eq!(
            execs.get("auth").unwrap(),
            None,
            "no executed step ever landed, so there is nothing worth cooling down"
        );
        let fresh = Database::load(&db_path).unwrap();
        assert_eq!(
            fresh.features["auth"].claimed_by, None,
            "a released claim must be free for the very next selection"
        );
    }

    /// Test-plan bullet 3: the other half of criterion 5, end to end and
    /// timed in real (short) wall-clock seconds. `echo`'s fixed reply
    /// satisfies `test-flow`'s only `json`-expecting step, so the flow
    /// completes with a real executed step on file — but nothing here ever
    /// touches the git/CI-observable fields `progress_of` reads, so
    /// `dispatch_one_unit` still classifies the round `NoProgress` and the
    /// loop gives up on it after one attempt. That combination — real
    /// step progress, no forge-observable progress — is exactly what
    /// `abandon_execution` is supposed to tell apart from the fully-empty
    /// case above, by cooling down rather than releasing.
    #[test]
    fn a_giving_up_feature_with_real_progress_is_cooled_down_then_becomes_reselectable() {
        let store = TempStore::new("continuous-cooldown-reeligible");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.max_stalls = 1;
        cfg.idle_timeout = Duration::from_millis(50);
        cfg.max_idle = Some(3);
        // Generous relative to `run_continuous`'s own work above (one agent
        // round plus up to three 50ms idle cycles, normally well under a
        // second) so the "still cooling down" check right after it returns
        // stays reliably true even when this process is heavily
        // CPU-contended by the rest of a parallel `cargo test --workspace`
        // run — a 1s cooldown measured from *inside* that loop, checked
        // only after it returns, had already elapsed under that kind of
        // load, which is a test-timing defect, not anything about
        // `abandon_execution` itself.
        cfg.cooldown = Duration::from_secs(5);

        let mut db2 = Database::load(&db_path).unwrap();
        let _ = run_continuous(&mut db2, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone())
        });
        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { id, .. } if id == "auth")),
            "the feature must have been given up on: {:?}",
            events
        );

        let execs = ExecutionStore::at(&db_path);
        let record = execs
            .get("auth")
            .unwrap()
            .expect("real progress was made, so the record must survive as a cooldown");
        assert!(record.cooldown_until.is_some());
        let fresh = Database::load(&db_path).unwrap();
        assert_eq!(
            fresh.features["auth"].claimed_by, None,
            "the forge-side claim must already be released"
        );
        assert_eq!(
            fresh.select_next(Some(TEST_CALLER), now_secs()).as_deref(),
            Some("auth"),
            "forge_core's own selector has no notion of a cooldown — only workctl's own"
        );
        let needs_operator = HashMap::new();
        let retry_state = HashMap::new();
        assert_eq!(
            pick_candidate(&fresh, TEST_CALLER, now_secs(), &needs_operator, &retry_state, &execs, &ParkingStore::at(&db_path)),
            None,
            "workctl's own selection must still exclude it while cooling down"
        );

        // `workctl-parking`: giving up on "auth" also parked it as a `Spin`
        // under the slow probe. An operator releasing that record is one of
        // `Spin`'s two resumption triggers, and the one this test models —
        // what remains under test here is the cooldown alone.
        ParkingStore::at(&db_path).release("auth").unwrap();

        // Polled rather than a single fixed sleep: robust to exactly how
        // long the cooldown actually needs under whatever load this process
        // is under, instead of guessing a margin on top of it.
        wait_until(Duration::from_secs(15), || {
            pick_candidate(&fresh, TEST_CALLER, now_secs(), &needs_operator, &retry_state, &execs, &ParkingStore::at(&db_path))
                == Some("auth".to_string())
        });
    }

    #[test]
    fn cooldown_blocks_reselection_until_it_elapses_then_admits_it_real_wall_clock() {
        let store = TempStore::new("cooldown-real-time");
        let db_path = store.path();
        let mut db = Database::new();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        let execs = ExecutionStore::at(&db_path);
        let now = now_secs();
        // Stand in directly for what `abandon_execution` leaves behind after
        // an attempt with real progress: claim released, record cooled down
        // for one real second.
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id: "exec-1".to_string(),
                owner: TEST_CALLER.to_string(),
                worktree: None,
                started_at: now,
                last_checkpoint_at: now,
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();
        execs.cooldown("auth", now, 1).unwrap();

        let needs_operator = HashMap::new();
        let retry_state = HashMap::new();
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, now_secs(), &needs_operator, &retry_state, &execs, &ParkingStore::at(&db_path)),
            None,
            "just cooled down — must not be reselected immediately"
        );

        // Polled rather than a single fixed sleep — robust to scheduling
        // jitter under a heavily parallel test run rather than assuming
        // 1.1s of real sleep always lands past a 1s cooldown.
        wait_until(Duration::from_secs(10), || {
            pick_candidate(&db, TEST_CALLER, now_secs(), &needs_operator, &retry_state, &execs, &ParkingStore::at(&db_path))
                == Some("auth".to_string())
        });
    }
