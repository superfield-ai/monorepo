    // `workctl-loops-on-the-flow-driver` (design step 8): `flow auto`, `work`,
    // `loop` and the parallel batch advance an execution on the one
    // forge-flow driver, so the budget, the spend record and the spin check
    // apply to all of them.
    //
    // The defeat run is `ctl/scripts/defeat-one-driver.sh`. It restores the
    // pre-change `run_flow_auto_with_feature`, a loop that calls `flow_advance`
    // directly, and the budget test, the spin-check test, the spend test and the
    // one-advance-site test below must fail. A second defeat there makes the
    // driver start a recorded execution over, and the in-flight test must fail.
    mod one_driver {
        use super::*;

    /// A vendor that counts its calls in `witness`, answers `ok` and reports
    /// `tokens` tokens spent per call.
    fn metered_vendor(db: &mut Database, id: &str, witness: &Path, tokens: u64) {
        let script = format!("cat >/dev/null; echo x >> {w}; echo '{{\"tokens\": {tokens}}}'", w = witness.display());
        db.vendor_register(id, "sh", vec!["-c".to_string(), script], PromptDelivery::Stdin, VendorOutput::Text, None).unwrap();
        db.vendor_set_usage_fields(id, Some("tokens".to_string()), None).unwrap();
    }

    fn calls_of(witness: &Path) -> usize {
        std::fs::read_to_string(witness).map(|t| t.lines().count()).unwrap_or(0)
    }

    const TWO_LOOP_YAML: &str = "name: two-loop\nsteps:\n  - id: a\n    prompt: step a\n    expect: text\n    default: b\n  - id: b\n    prompt: step b\n    expect: text\n    default: a\n";

    const TWO_STEP_YAML: &str = "name: two-step\nsteps:\n  - id: a\n    prompt: step a\n    expect: text\n    default: b\n  - id: b\n    prompt: step b\n    expect: text\n";

    fn budget_of(tokens: u64) -> StartOptions {
        StartOptions { budget: Some(Budget { max_tokens: Some(tokens), max_usd: None }), ..Default::default() }
    }

    fn work_options<'a>(vendor: &'a str, feature: &'a Feature, start: StartOptions) -> AutoOptions<'a> {
        AutoOptions { max_steps: 20, timeout: 30, feature: Some(feature), start: Some(start), allow_unconfined: true, ..AutoOptions::new(vendor) }
    }

    fn only_exec(db: &Database) -> String {
        assert_eq!(db.flow_executions.len(), 1);
        db.flow_executions.keys().next().unwrap().clone()
    }

    #[test]
    fn work_halts_an_execution_that_has_spent_its_token_budget() {
        let store = TempStore::new("one-driver-work-budget");
        let db_path = store.path();
        let witness = store.dir().join("calls");
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_yaml(&mut db, "two-loop", TWO_LOOP_YAML);
        metered_vendor(&mut db, "fake", &witness, 5);

        let feature = work_feature();
        let outcome = run_flow_auto(&mut db, &db_path, "two-loop", &work_options("fake", &feature, budget_of(12)));

        let exec = &db.flow_executions[&only_exec(&db)];
        assert_eq!(exec.halted, Some(forge_core::HaltReason::BudgetExhausted));
        assert!(calls_of(&witness) < 20, "the vendor must stop before the step limit of 20");
        assert_eq!(calls_of(&witness), 3, "5, 10, then 15 tokens: the fourth step is never paid for");
        assert!(!outcome.succeeded(), "a halted feature is a failed round");
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.flow_executions[&only_exec(&db)].halted, Some(forge_core::HaltReason::BudgetExhausted), "the halt reached the store");
    }

    #[test]
    fn work_records_the_spend_of_every_prompt_step_and_none_for_a_run_step() {
        let store = TempStore::new("one-driver-work-spend");
        let db_path = store.path();
        let witness = store.dir().join("calls");
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let yaml = "name: mixed\nsteps:\n  - id: p1\n    prompt: one\n    expect: text\n    default: r\n  - id: r\n    run: \"true\"\n    default: p2\n  - id: p2\n    prompt: two\n    expect: text\n";
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_yaml(&mut db, "mixed", yaml);
        metered_vendor(&mut db, "fake", &witness, 100);

        let feature = work_feature();
        let options = AutoOptions { cwd: Some(work), ..work_options("fake", &feature, StartOptions::default()) };
        let outcome = run_flow_auto(&mut db, &db_path, "mixed", &options);

        assert!(outcome.succeeded());
        let exec = &db.flow_executions[&only_exec(&db)];
        assert_eq!(exec.state.executed.len(), 3);
        assert_eq!(calls_of(&witness), 2);
        assert_eq!(exec.spend.tokens, 100 * 2, "100 tokens for each of the two prompt steps");
    }

    #[test]
    fn work_runs_the_spin_check_and_halts_a_stalled_execution() {
        let store = TempStore::new("one-driver-work-spin");
        let db_path = store.path();
        let witness = store.dir().join("calls");
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_yaml(&mut db, "two-loop", TWO_LOOP_YAML);
        metered_vendor(&mut db, "fake", &witness, 1);
        echo_vendor(&mut db, "judge", r#"{"progressing": false, "reason": "going round in circles"}"#);

        let start = StartOptions { spin_check: Some(SpinCheckConfig { vendor_id: "judge".into(), every_n_steps: 2 }), ..Default::default() };
        let feature = work_feature();
        let outcome = run_flow_auto(&mut db, &db_path, "two-loop", &work_options("fake", &feature, start));

        let exec = &db.flow_executions[&only_exec(&db)];
        assert_eq!(exec.halted, Some(forge_core::HaltReason::JudgedStalled { reason: "going round in circles".into() }));
        assert_eq!(exec.state.executed.len(), 2, "judged after the second step, and no third was paid for");
        assert_eq!(calls_of(&witness), 2);
        assert!(!outcome.succeeded());
    }

    /// Two features of one batch, one with a budget. The budgeted one halts
    /// before its second paid step and is not synced. The other one finishes.
    #[test]
    fn a_batch_halts_a_budgeted_item_and_finishes_the_other() {
        let store = TempStore::new("one-driver-batch-budget");
        let db_path = store.path();
        let witness = store.dir().join("calls");
        let mut db = Database::new();
        for id in ["auth", "other"] {
            let mut f = work_feature();
            f.id = id.to_string();
            f.branch_name = format!("feature/{id}");
            f.dependencies.clear();
            db.add_feature(f);
        }
        register_yaml(&mut db, "two-step", TWO_STEP_YAML);
        metered_vendor(&mut db, "fake", &witness, 100);
        // `auth` has an execution on file that was started with a budget.
        let budgeted = db.flow_start_with_options("two-step", budget_of(100)).unwrap();
        let execs = ExecutionStore::at(&db_path);
        execs
            .record_started(ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id: budgeted.clone(),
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
        db.save(&db_path).unwrap();

        let args = LoopArgs { parallel: 2, worktree: false, ..loop_args("fake", "two-step") };
        let ids = vec!["auth".to_string(), "other".to_string()];
        let report = run_batch(&mut db, &db_path, &args, &ids, TEST_CALLER, &execs);

        let halted = &db.flow_executions[&budgeted];
        assert_eq!(halted.halted, Some(forge_core::HaltReason::BudgetExhausted));
        assert_eq!(halted.state.executed.len(), 1, "the second step was never paid for");
        assert!(!report.syncable.contains(&"auth".to_string()), "a halted item is not synced");
        let other = execs.get("other").unwrap().expect("the other feature was recorded");
        let other = &db.flow_executions[&other.exec_id];
        assert!(other.state.done, "the unbudgeted feature ran to the end");
        assert_eq!(other.halted, None);
        assert_eq!(report.syncable, vec!["other".to_string()]);
        assert!(!report.outcome.succeeded(), "a halted item makes the round a failed one");
    }

    /// The two model calls of one round are alive together: each vendor waits
    /// for the other to arrive, so a serial batch cannot pass. Their start and
    /// end times are recorded and compared as well.
    #[test]
    fn a_batch_keeps_its_model_calls_concurrent() {
        let store = TempStore::new("one-driver-batch-concurrent");
        let db_path = store.path();
        let arrivals = store.dir().join("arrivals");
        let times = store.dir().join("times");
        std::fs::create_dir_all(&arrivals).unwrap();
        let mut db = Database::new();
        for id in ["a", "b"] {
            let mut f = work_feature();
            f.id = id.to_string();
            f.branch_name = format!("feature/{id}");
            f.dependencies.clear();
            db.add_feature(f);
        }
        register_yaml(&mut db, "one", "name: one\nsteps:\n  - id: only\n    prompt: go\n    expect: text\n");
        let script = format!(
            "set -e; s=$(date +%s%N); : > {dir}/$$; \
             for _ in $(seq 1 12000); do \
                 if [ \"$(ls {dir} | wc -l)\" -ge 2 ]; then e=$(date +%s%N); echo \"$s $e\" >> {times}; exec echo done; fi; \
                 sleep 0.01; \
             done; exit 1",
            dir = arrivals.display(),
            times = times.display()
        );
        db.vendor_register("slow", "sh", vec!["-c".into(), script], PromptDelivery::Stdin, VendorOutput::Text, None).unwrap();

        let args = LoopArgs { parallel: 2, worktree: false, ..loop_args("slow", "one") };
        let execs = ExecutionStore::at(&db_path);
        let report = run_batch(&mut db, &db_path, &args, &["a".to_string(), "b".to_string()], TEST_CALLER, &execs);

        assert!(report.outcome.succeeded(), "both calls finished, so both were alive at once");
        let spans: Vec<(u128, u128)> = std::fs::read_to_string(&times)
            .unwrap()
            .lines()
            .map(|l| {
                let mut parts = l.split_whitespace().map(|n| n.parse::<u128>().unwrap());
                (parts.next().unwrap(), parts.next().unwrap())
            })
            .collect();
        assert_eq!(spans.len(), 2);
        assert!(spans[0].0 < spans[1].1 && spans[1].0 < spans[0].1, "the two calls overlap: {spans:?}");
    }

    /// Every step recorded on an execution was recorded through the driver. The
    /// driver counts the steps it records per execution, and a loop that
    /// advanced an execution on its own would leave a step uncounted.
    #[test]
    fn flow_auto_work_and_the_batch_advance_only_through_the_driver() {
        let store = TempStore::new("one-driver-one-site");
        let db_path = store.path();
        let witness = store.dir().join("calls");
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut db = Database::new();
        db.add_feature(work_feature());
        for id in ["batched"] {
            let mut f = work_feature();
            f.id = id.to_string();
            f.branch_name = format!("feature/{id}");
            f.dependencies.clear();
            db.add_feature(f);
        }
        let mixed = "name: mixed\nsteps:\n  - id: p1\n    prompt: one\n    expect: text\n    default: r\n  - id: r\n    run: \"true\"\n    default: p2\n  - id: p2\n    prompt: two\n    expect: text\n";
        register_yaml(&mut db, "mixed", mixed);
        register_yaml(&mut db, "two-step", TWO_STEP_YAML);
        metered_vendor(&mut db, "fake", &witness, 1);

        // `flow auto`.
        let plain = AutoOptions { max_steps: 20, timeout: 30, cwd: Some(work.clone()), allow_unconfined: true, ..AutoOptions::new("fake") };
        assert!(run_flow_auto(&mut db, &db_path, "mixed", &plain).succeeded());
        // `workctl work`.
        let feature = work_feature();
        let options = AutoOptions { cwd: Some(work), ..work_options("fake", &feature, StartOptions::default()) };
        assert!(run_flow_auto(&mut db, &db_path, "mixed", &options).succeeded());
        // The batch.
        let args = LoopArgs { worktree: false, ..loop_args("fake", "two-step") };
        let execs = ExecutionStore::at(&db_path);
        assert!(run_batch(&mut db, &db_path, &args, &["batched".to_string()], TEST_CALLER, &execs).outcome.succeeded());

        assert_eq!(db.flow_executions.len(), 3);
        for (exec_id, exec) in &db.flow_executions {
            assert!(exec.state.done);
            assert_eq!(
                drive::counted(&db_path, exec_id),
                exec.state.executed.len(),
                "every step of {exec_id} must have been recorded through the driver"
            );
        }
    }

    /// An execution that an older build left half way. Its record is a
    /// `flow_executions` row, written by the retired loop after each step. The
    /// driver takes the row as it stands and finishes the execution exactly
    /// once: the step in flight is neither stranded nor advanced twice.
    #[test]
    fn an_execution_recorded_before_the_driver_finishes_exactly_once_on_it() {
        let store = TempStore::new("one-driver-old-record");
        let db_path = store.path();
        let witness = store.dir().join("calls");
        let yaml = "name: three\nsteps:\n  - id: s1\n    prompt: one\n    expect: text\n    default: s2\n  - id: s2\n    prompt: two\n    expect: text\n    default: s3\n  - id: s3\n    prompt: three\n    expect: text\n";
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_yaml(&mut db, "three", yaml);
        metered_vendor(&mut db, "fake", &witness, 7);
        // The old loop: start, then record a reply per step with `flow_advance`
        // and a save. Two steps ran before the process was stopped.
        let exec_id = db.flow_start("three").unwrap();
        db.flow_advance(&exec_id, "reply one").unwrap();
        db.flow_record_spend(&exec_id, forge_core::Spend { tokens: 7, usd: 0.0 });
        db.flow_advance(&exec_id, "reply two").unwrap();
        db.flow_record_spend(&exec_id, forge_core::Spend { tokens: 7, usd: 0.0 });
        db.save(&db_path).unwrap();
        // A new process: the store is read back, and the new driver resumes.
        let mut db = Database::load(&db_path).unwrap();
        assert_eq!(db.flow_executions[&exec_id].state.current_step, "s3");

        let feature = work_feature();
        let options = work_options("fake", &feature, StartOptions::default());
        let outcome = run_flow_auto(&mut db, &db_path, &exec_id, &options);

        assert!(outcome.succeeded());
        let exec = &db.flow_executions[&exec_id];
        assert!(exec.state.done, "the step in flight was not stranded");
        let steps: Vec<_> = exec.state.executed.iter().map(|e| e.step_id.as_str()).collect();
        assert_eq!(steps, ["s1", "s2", "s3"], "no step was advanced twice");
        assert_eq!(calls_of(&witness), 1, "only the step in flight was sent to the vendor");
        assert_eq!(exec.spend.tokens, 7 * 3, "the spend the old record carried is kept and added to");

        // Resuming it once more finds it finished, and pays for nothing.
        let again = run_flow_auto(&mut db, &db_path, &exec_id, &options);
        assert!(again.succeeded());
        assert_eq!(calls_of(&witness), 1);
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 3);
    }

    /// The same resume, through `flow auto` with no feature: the plain path
    /// reads the old record the same way.
    #[test]
    fn flow_auto_resumes_an_old_record_at_the_step_it_stands_on() {
        let store = TempStore::new("one-driver-old-record-plain");
        let db_path = store.path();
        let witness = store.dir().join("calls");
        let mut db = Database::new();
        register_yaml(&mut db, "two-step", TWO_STEP_YAML);
        metered_vendor(&mut db, "fake", &witness, 1);
        let exec_id = db.flow_start("two-step").unwrap();
        db.flow_advance(&exec_id, "reply a").unwrap();
        db.save(&db_path).unwrap();

        let options = AutoOptions { max_steps: 5, timeout: 30, ..AutoOptions::new("fake") };
        assert!(run_flow_auto(&mut db, &db_path, &exec_id, &options).succeeded());
        assert_eq!(calls_of(&witness), 1);
        let steps: Vec<_> = db.flow_executions[&exec_id].state.executed.iter().map(|e| e.step_id.clone()).collect();
        assert_eq!(steps, ["a", "b"]);
    }
    }
