    // The `workctl loop`/`run` round: selection, claiming, concurrency,
    // progress and the iteration budget. The agent execution sandbox each
    // round prepares is in `agent_sandbox.rs`.

    fn loop_args(vendor: &str, flow: &str) -> LoopArgs {
        LoopArgs {
            vendor: vendor.into(),
            flow: flow.into(),
            // A forge that does nothing, so --sync inside the loop is inert and
            // these tests never shell out to a real binary.
            forge: "true".into(),
            merge: false,
            max_iterations: 3,
            worktree: false,
            max_steps: 5,
            timeout: 30,
            verbose: false,
            max_stalls: 2,
            parallel: 1,
            // These tests cover scheduling and agent behaviour, not confinement.
            allow_unsandboxed: true,
            // None of these tests reach an actual merge attempt (merge:
            // false above), so this never matters to them — false rather
            // than true so a test that started reaching `merge_feature`
            // would fail loudly instead of silently passing on a grant
            // nothing here actually configured.
        }
    }

    #[test]
    fn loop_rejects_an_unknown_vendor_or_flow() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        let p = Path::new("unused.plan");

        let _ = run_loop(
            &mut db,
            p,
            LoopArgs {
                vendor: "nope".into(),
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        let _ = run_loop(
            &mut db,
            p,
            LoopArgs {
                flow: "nope".into(),
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert!(
            db.flow_executions.is_empty(),
            "nothing should run on a bad reference"
        );
    }

    #[test]
    fn loop_exits_immediately_when_the_forge_is_idle() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        // No features at all, so there is nothing to select.
        let _ = run_loop(
            &mut db,
            Path::new("unused.plan"),
            loop_args("v", "test-flow"),
            TEST_CALLER,
        );
        assert!(db.flow_executions.is_empty());
    }

    /// The important safety property: a feature the agent cannot move must not
    /// be retried forever. `--forge true` means no sync ever changes anything,
    /// so every iteration is a stall by construction.
    #[test]
    fn loop_gives_up_on_a_feature_that_never_progresses() {
        let store = TempStore::new("loop-stall-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        // Budget of 10 iterations, but it should stop after 2 stalls.
        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 10,
                max_stalls: 2,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );

        // Two attempts, then the feature is skipped and the loop goes idle.
        assert_eq!(
            db.flow_executions.len(),
            2,
            "should have stopped after max_stalls attempts, not run all 10"
        );
    }

    /// Regression: an earlier version selected only via `select_batch`, whose
    /// primary pass walks groups — so a feature with no group was never picked
    /// and the loop went idle with work outstanding.
    #[test]
    fn loop_selects_features_that_belong_to_no_phase() {
        let store = TempStore::new("loop-unphased-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        assert!(
            db.groups.is_empty(),
            "precondition: the feature is in no group"
        );
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert_eq!(
            db.flow_executions.len(),
            1,
            "the unphased feature should have been worked"
        );
    }

    /// `select_next`/`select_batch` inside the loop respect claims, but that
    /// only stops a second concurrent `workctl loop` if something actually
    /// stamps one here. Without it, two `workctl loop --parallel` processes
    /// could still both dispatch agent work at the same feature.
    #[test]
    fn loop_claims_every_feature_it_dispatches_work_to() {
        let store = TempStore::new("loop-claim-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut a = work_feature();
        a.id = "a".into();
        a.branch_name = "feature/a".into();
        a.dependencies.clear();
        a.parallel_safe = true;
        // Distinct files. `work_feature` gives every clone the same
        // `src/auth.rs`, and `select_batch` refuses a *speculative* slot to a
        // candidate declaring a path a pick already in the wave declared —
        // which would leave `b` never dispatched, so this test would pass on a
        // loop that claims nothing.
        a.expected_touchpoints = vec!["src/a.rs".into()];
        let mut b = work_feature();
        b.id = "b".into();
        b.branch_name = "feature/b".into();
        b.dependencies.clear();
        b.parallel_safe = true;
        b.expected_touchpoints = vec!["src/b.rs".into()];
        db.add_feature(a);
        db.add_feature(b);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                parallel: 2,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );

        for id in ["a", "b"] {
            assert_eq!(
                db.features[id].claimed_by.as_deref(),
                Some(TEST_CALLER),
                "{} was dispatched agent work but never claimed",
                id
            );
        }
        let on_disk = Database::load(&db_path).unwrap();
        for id in ["a", "b"] {
            assert_eq!(
                on_disk.features[id].claimed_by.as_deref(),
                Some(TEST_CALLER),
                "{}'s claim must be on disk for a concurrent workctl to see it",
                id
            );
        }
    }

    /// Several features are driven in one round, and the agent calls really do
    /// overlap: none of the three vendors can finish until all three have
    /// started, so a round that ran them one after another cannot finish at
    /// all.
    ///
    /// This used to time the round instead — three vendors sleeping 0.4s each,
    /// and an assertion that the whole thing took under a second, on the
    /// reasoning that 1.2s of sequential sleeping could not fit. It is the same
    /// mistake the plan store's race tests made: what the assertion measures is
    /// how much of the next second this process gets, so under a saturated
    /// `cargo test --workspace` it went red because the machine was busy rather
    /// than because the agents stopped overlapping. The barrier below says the
    /// same thing without a clock — the three vendors have to be alive at the
    /// same moment or none of them gets past it.
    #[test]
    fn batch_runs_agents_concurrently() {
        let store = TempStore::new("batch-parallel-test");
        let db_path = store.path();
        let arrivals = store.dir().join("arrivals");
        std::fs::create_dir_all(&arrivals).unwrap();

        let mut db = Database::new();
        for id in ["a", "b", "c"] {
            let mut f = work_feature();
            f.id = id.to_string();
            f.branch_name = format!("feature/{}", id);
            f.dependencies.clear();
            db.add_feature(f);
        }
        // A single-step flow, so one round covers every feature.
        let yaml = "name: one\nsteps:\n  - id: only\n    prompt: \"go\"\n    expect: text\n    output: r\n";
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps;
        db.register_flow("one", &flow.name, None, yaml, steps);
        // Announce this agent, then refuse to finish until the other two have
        // announced themselves. The wait is bounded only so that a broken run
        // fails rather than hanging: at the bound the vendor exits non-zero,
        // its step does not complete, and the assertion below says so. Two
        // minutes of it, matching the plan store's `RENDEZVOUS_TIMEOUT`,
        // because a bound that gates the assertion is a clock by another name
        // unless it is far past anything a working run can need — ten seconds
        // is not, on a runner busy enough to leave three freshly spawned
        // shells unscheduled, and this test exists because the last clock in
        // it went red for load rather than for a defect.
        let barrier = format!(
            "set -e; : > {dir}/$$; \
             for _ in $(seq 1 12000); do \
                 [ \"$(ls {dir} | wc -l)\" -ge 3 ] && exec echo done; \
                 sleep 0.01; \
             done; \
             exit 1",
            dir = arrivals.display()
        );
        db.vendor_register(
            "slow",
            "sh",
            vec!["-c".into(), barrier],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let args = LoopArgs {
            parallel: 3,
            worktree: false,
            ..loop_args("slow", "one")
        };
        let ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];

        let execs = ExecutionStore::at(&db_path);
        let worked = run_batch(&mut db, &db_path, &args, &ids, TEST_CALLER, &execs);

        assert_eq!(worked.worked.len(), 3, "all three should have run");
        assert_eq!(worked.syncable.len(), 3, "all three completed cleanly");
        assert!(
            worked.outcome.succeeded(),
            "and a round in which everything worked reports success"
        );
        assert_eq!(db.flow_executions.len(), 3);
        assert!(
            db.flow_executions.values().all(|e| e.state.done),
            "each flow should finish, and none of them can unless all three \
             agents were running at the same moment"
        );
    }

    #[test]
    fn batch_reports_a_vendor_that_is_not_registered() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        let args = LoopArgs {
            worktree: false,
            ..loop_args("missing", "test-flow")
        };
        let execs = ExecutionStore::at(Path::new("unused.plan"));
        let worked = run_batch(
            &mut db,
            Path::new("unused.plan"),
            &args,
            &["auth".to_string()],
            TEST_CALLER,
            &execs,
        );
        assert!(worked.worked.is_empty());
        assert!(db.flow_executions.is_empty());
        // A round that dispatched nobody because the vendor does not exist is
        // not a round in which every agent worked.
        assert_eq!(worked.outcome.exit_code(), REFUSED);
    }

    #[test]
    fn failed_vendor_round_is_not_syncable() {
        let store = TempStore::new("batch-failed-vendor-no-sync");
        let db_path = store.path();
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        db.vendor_register(
            "broken",
            "sh",
            vec!["-c".into(), "exit 1".into()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        let args = LoopArgs { worktree: false, ..loop_args("broken", "test-flow") };
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &ExecutionStore::at(&db_path));
        assert_eq!(report.worked, vec!["auth"]);
        assert!(report.syncable.is_empty(), "failed vendor must not trigger forge sync");
        assert!(!report.outcome.succeeded());
    }

    /// A feature that cannot be prepared must not stop the rest of the batch.
    #[test]
    fn batch_skips_a_bad_feature_and_carries_on() {
        let store = TempStore::new("batch-skip-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let args = LoopArgs {
            parallel: 2,
            worktree: false,
            ..loop_args("v", "test-flow")
        };
        // "ghost" does not exist; "auth" does.
        let execs = ExecutionStore::at(&db_path);
        let worked = run_batch(
            &mut db,
            &db_path,
            &args,
            &["ghost".to_string(), "auth".to_string()],
            TEST_CALLER,
            &execs,
        );
        assert_eq!(worked.worked, vec!["auth".to_string()]);
        // The rest of the batch still ran, and the skip is still a failure the
        // caller hears about.
        assert!(!worked.outcome.succeeded());
    }

    /// Selection scores by phase and risk, not by merge readiness, so a
    /// finished feature stays selectable. Without the guard the loop pays an
    /// agent to redo work that is already done — 66s of wasted model time in
    /// the run that surfaced this.
    #[test]
    fn loop_does_not_rework_a_feature_that_is_already_ready() {
        let store = TempStore::new("loop-norework-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        // Everything the merge gate wants, so check_merge_ready is empty.
        f.draft = false;
        f.branch_behind = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.branch_sha = Some("abc123".to_string());
        f.ci_head_sha = Some("abc123".to_string());
        f.review_verdict = forge_core::GateVerdict::Pass;
        f.review_head_sha = Some("abc123".to_string());
        db.add_feature(f);
        assert!(
            db.check_merge_ready("auth").is_empty(),
            "precondition: {:?}",
            db.check_merge_ready("auth")
        );

        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        // --merge is off, so it cannot be taken off the queue by merging.
        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 5,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert!(
            db.flow_executions.is_empty(),
            "no agent should have been run against an already-ready feature"
        );
    }

    /// An unfinished feature must still be worked — the guard skips only what
    /// the forge already considers done.
    #[test]
    fn loop_still_works_a_feature_with_blockers() {
        let store = TempStore::new("loop-blocked-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        assert!(
            !db.check_merge_ready("auth").is_empty(),
            "precondition: it has blockers"
        );

        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert_eq!(
            db.flow_executions.len(),
            1,
            "an unfinished feature should be worked"
        );
    }

    #[test]
    fn loop_respects_the_iteration_budget() {
        let store = TempStore::new("loop-budget-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        // A stall budget above the iteration budget, so iterations bind first.
        let _ = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                max_stalls: 99,
                ..loop_args("v", "test-flow")
            },
            TEST_CALLER,
        );
        assert_eq!(db.flow_executions.len(), 1);
    }

    /// Progress is judged from what the forge records, never from the agent.
    #[test]
    fn progress_tracks_forge_observable_state_only() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        let before = progress_of(&db, "auth").unwrap();

        // A CI result the forge observed is progress.
        db.features.get_mut("auth").unwrap().ci_checks_green = true;
        assert!(before != progress_of(&db, "auth").unwrap());

        // A field the forge does not gate on is not.
        let mid = progress_of(&db, "auth").unwrap();
        db.features.get_mut("auth").unwrap().problem = "reworded by a human".to_string();
        assert!(mid == progress_of(&db, "auth").unwrap());

        assert!(progress_of(&db, "no-such-feature").is_none());
    }

    #[test]
    fn ensure_worktree_reports_a_forge_that_cannot_run() {
        let err =
            ensure_worktree("forge-no-such-binary-xyz", Path::new("x.plan"), "feat").unwrap_err();
        assert!(err.contains("could not run"), "got: {}", err);
    }

    #[test]
    fn ensure_worktree_reports_when_no_worktree_appears() {
        // `true` exits 0 but prints nothing, so no path can be parsed.
        let err = ensure_worktree("true", Path::new("x.plan"), "feat").unwrap_err();
        assert!(err.contains("no worktree"), "got: {}", err);
    }
