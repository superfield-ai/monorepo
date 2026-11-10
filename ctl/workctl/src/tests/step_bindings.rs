    // `workctl-step-output-binding-max-visits-ci-event-wait`: step output
    // binding, `max_visits:` and the `wait: ci` step, through the real loops
    // (`flow auto`, `workctl work`) with a fake agent that records every
    // prompt it is sent.

    /// A vendor that appends the prompt it was sent to `witness`, followed by a
    /// line holding `--END--`, and answers `ok`.
    fn recording_vendor(db: &mut Database, id: &str, witness: &Path) {
        let script = format!("cat >> {w}; echo '--END--' >> {w}; echo ok", w = witness.display());
        db.vendor_register(id, "sh", vec!["-c".to_string(), script], PromptDelivery::Stdin, VendorOutput::Text, None).unwrap();
    }

    fn prompts_sent(witness: &Path) -> Vec<String> {
        std::fs::read_to_string(witness)
            .unwrap_or_default()
            .split("--END--\n")
            .filter(|p| !p.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    fn step_ids(db: &Database, exec_id: &str) -> Vec<String> {
        db.flow_executions[exec_id].state.executed.iter().map(|e| e.step_id.clone()).collect()
    }

    const BIND_FLOW_YAML: &str = r#"
name: bind
steps:
  - id: produce
    run: "printf 'LOG {{feature.id}} @skill:bind-other tail'"
    default: use
  - id: use
    prompt: "Read <<{{steps.produce.output}}>> for {{feature.id}}"
    expect: text
"#;

    const BIND_OTHER_YAML: &str = "name: bind-other\nsteps:\n  - id: only\n    prompt: NESTED-FLOW-RAN\n";

    #[test]
    fn a_prompt_reads_an_earlier_run_steps_stdout_and_never_rereads_it() {
        let store = TempStore::new("bind-output");
        let db_path = store.path();
        let witness = store.dir().join("prompts.txt");
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_yaml(&mut db, "bind", BIND_FLOW_YAML);
        register_yaml(&mut db, "bind-other", BIND_OTHER_YAML);
        recording_vendor(&mut db, "fake", &witness);

        let outcome = run_flow_auto(
            &mut db,
            &db_path,
            "bind",
            &AutoOptions {
                max_steps: 10,
                timeout: 30,
                feature: Some(&work_feature()),
                cwd: Some(work),
                allow_unconfined: true,
                ..AutoOptions::new("fake")
            },
        );
        assert!(outcome.succeeded());
        let sent = prompts_sent(&witness);
        // The run step's stdout reached the prompt whole. Its `{{feature.id}}`
        // and `@skill:` stayed text: the feature placeholder was not filled in
        // inside it and the registered flow it names was not run.
        assert_eq!(sent, vec!["Read <<LOG {{feature.id}} @skill:bind-other tail>> for auth".to_string()]);
        assert!(!sent.iter().any(|p| p.contains("NESTED-FLOW-RAN")));
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        assert_eq!(step_ids(&db, &exec_id), vec!["produce", "use"]);
    }

    #[test]
    fn flow_auto_binds_step_output_too() {
        let store = TempStore::new("bind-output-flow-auto");
        let db_path = store.path();
        let witness = store.dir().join("prompts.txt");
        let yaml = BIND_FLOW_YAML.replace(" for {{feature.id}}", "");
        let mut db = Database::new();
        register_yaml(&mut db, "bind", &yaml);
        recording_vendor(&mut db, "fake", &witness);
        let cfg = RunConfig { vendor_id: "fake".into(), max_steps: 10, timeout: 30, cwd: Some(store.dir().to_path_buf()), allow_unconfined: true, ..RunConfig::default() };
        let exec_id = db.flow_start("bind").unwrap();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &cfg).unwrap();
        assert_eq!(prompts_sent(&witness), vec!["Read <<LOG {{feature.id}} @skill:bind-other tail>>".to_string()]);
    }

    #[test]
    fn a_step_that_has_not_run_yields_no_output_and_stops_the_step_by_name() {
        let store = TempStore::new("bind-not-run");
        let db_path = store.path();
        let witness = store.dir().join("prompts.txt");
        let yaml = "name: n\nsteps:\n  - id: first\n    prompt: one\n    default: second\n  - id: second\n    prompt: \"two {{steps.third.output}}\"\n    default: third\n  - id: third\n    prompt: three\n";
        let mut db = Database::new();
        register_yaml(&mut db, "n", yaml);
        recording_vendor(&mut db, "fake", &witness);
        let cfg = RunConfig { vendor_id: "fake".into(), max_steps: 10, timeout: 30, ..RunConfig::default() };
        let exec_id = db.flow_start("n").unwrap();
        let err = flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &cfg).unwrap_err();
        assert!(err.to_string().contains("step 'third' has not run"), "{err}");
        assert_eq!(prompts_sent(&witness).len(), 1, "the second step's prompt never reached the agent");
    }

    const LOOP_FLOW_YAML: &str = r#"
name: spin
steps:
  - id: a
    max_visits: 2
    max_visits_outcome: loop-spent
    prompt: step a
    default: b
  - id: b
    prompt: step b
    default: c
  - id: c
    prompt: step c
    default: a
"#;

    #[test]
    fn a_three_step_loop_ends_at_max_visits_with_a_named_outcome() {
        let store = TempStore::new("max-visits-feature");
        let db_path = store.path();
        let witness = store.dir().join("prompts.txt");
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_yaml(&mut db, "spin", LOOP_FLOW_YAML);
        recording_vendor(&mut db, "fake", &witness);

        // `workctl work`'s loop, with a step budget far above what the loop needs.
        let outcome = run_flow_auto(
            &mut db,
            &db_path,
            "spin",
            &AutoOptions { max_steps: 50, timeout: 30, feature: Some(&work_feature()), ..AutoOptions::new("fake") },
        );
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        let exec = &db.flow_executions[&exec_id];
        assert!(exec.state.done);
        assert_eq!(exec.state.outcome.as_deref(), Some("loop-spent"));
        assert_eq!(step_ids(&db, &exec_id), vec!["a", "b", "c", "a", "b", "c"], "the third visit of `a` did not run");
        assert_eq!(prompts_sent(&witness).len(), 6, "the agent was asked six times and no more");
        assert!(!outcome.succeeded(), "a flow that hit its visit limit is not a successful run");
        // The outcome survives a reload.
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.flow_executions[&exec_id].state.outcome.as_deref(), Some("loop-spent"));
    }

    #[test]
    fn flow_auto_ends_the_same_loop_at_max_visits_and_reports_failure() {
        let store = TempStore::new("max-visits-flow-auto");
        let db_path = store.path();
        let witness = store.dir().join("prompts.txt");
        let mut db = Database::new();
        register_yaml(&mut db, "spin", LOOP_FLOW_YAML);
        recording_vendor(&mut db, "fake", &witness);
        let outcome = run_flow_auto(&mut db, &db_path, "spin", &AutoOptions { max_steps: 50, timeout: 30, ..AutoOptions::new("fake") });
        assert!(!outcome.succeeded());
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        assert_eq!(step_ids(&db, &exec_id).len(), 6);
        assert_eq!(db.flow_executions[&exec_id].state.outcome.as_deref(), Some("loop-spent"));
        // Without the limit the same loop runs until the step budget stops it.
        let unbounded = LOOP_FLOW_YAML.replace("    max_visits: 2\n    max_visits_outcome: loop-spent\n", "");
        register_yaml(&mut db, "spin-free", &unbounded);
        let free = db.flow_start("spin-free").unwrap();
        let cfg = RunConfig { vendor_id: "fake".into(), max_steps: 9, timeout: 30, ..RunConfig::default() };
        flow_engine::run_flow_to_completion(&mut db, &db_path, &free, &free, &cfg).unwrap();
        assert_eq!(db.flow_executions[&free].state.executed.len(), 9);
        assert_eq!(db.flow_executions[&free].state.outcome, None);
    }

    /// A git repository on branch `branch` with one commit, and that commit's sha.
    fn repo_on_branch(dir: &Path, branch: &str) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", branch]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "c"]);
        git(&["rev-parse", "HEAD"])
    }

    fn wait_step(timeout_minutes: u64) -> FlowStep {
        FlowStep { id: "ci".into(), wait: Some("ci".into()), timeout_minutes: Some(timeout_minutes), ..FlowStep::default() }
    }

    fn record_ci(db_path: &Path, sha: &str, green: bool) {
        let mut db = Database::load(db_path).unwrap();
        let f = db.get_feature_mut("auth").unwrap();
        f.ci_head_sha = Some(sha.to_string());
        f.ci_checks_green = green;
        f.ci_output = Some("the digest".into());
        db.save(db_path).unwrap();
    }

    /// Everything a wait needs, in a scratch store: the plan with feature
    /// `auth` on `feature/auth`, and a worktree on that branch.
    struct WaitFixture {
        store: TempStore,
        sha: String,
        feature: Feature,
    }

    impl WaitFixture {
        fn new(name: &str) -> Self {
            let store = TempStore::new(name);
            let feature = work_feature();
            let sha = repo_on_branch(&store.dir().join("work"), &feature.branch_name);
            let mut db = Database::new();
            db.add_feature(feature.clone());
            db.save(&store.path()).unwrap();
            WaitFixture { store, sha, feature }
        }
        fn wait(&self, step: &FlowStep, visit: u32, stop: &dyn Fn() -> bool) -> Result<serde_json::Value, String> {
            let work = self.store.dir().join("work");
            let ctx = tool_step::ToolCtx {
                exec_id: "exec-1",
                visit,
                cwd: Some(&work),
                feature: Some(&self.feature),
                verbose: false,
                poll: Duration::from_millis(20),
                stop,
                allow_unconfined: false,
            };
            let db = Database::load(&self.store.path()).unwrap();
            tool_step::execute(&db, &self.store.path(), step, &ctx).map(|r| serde_json::from_str(&r).unwrap())
        }
    }

    #[test]
    fn a_wait_step_routes_on_the_ci_result_for_the_branch_head() {
        for (green, result) in [(true, "green"), (false, "red")] {
            let fx = WaitFixture::new(&format!("wait-result-{result}"));
            record_ci(&fx.store.path(), &fx.sha, green);
            let out = fx.wait(&wait_step(5), 1, &|| false).unwrap();
            assert_eq!(out["result"], result);
            assert_eq!(out["success"], green);
            assert_eq!(out["sha"], fx.sha.as_str());
            assert_eq!(out["ci_output"], "the digest");
        }
    }

    #[test]
    fn a_verdict_for_another_sha_is_not_the_result() {
        let fx = WaitFixture::new("wait-other-sha");
        record_ci(&fx.store.path(), "0000000000000000000000000000000000000000", true);
        // Only the stale verdict exists, so the wait runs to its deadline.
        let step = wait_step(1);
        let request = vendor_policy::run_step_request("exec-1", &step, 1);
        vendor_policy::begin_wait(&fx.store.path(), &request, now_secs() - 3600).unwrap();
        let out = fx.wait(&step, 1, &|| false).unwrap();
        assert_eq!(out["result"], "timeout");
        assert_eq!(out["success"], false);
    }

    #[test]
    fn a_wait_survives_a_restart_and_keeps_its_original_deadline() {
        let fx = WaitFixture::new("wait-restart");
        let step = wait_step(60);
        // The first process polls once, finds no verdict, and is stopped.
        let polls = std::cell::Cell::new(0);
        let err = fx.wait(&step, 1, &|| { polls.set(polls.get() + 1); polls.get() > 1 }).unwrap_err();
        assert!(err.contains("the wait is recorded"), "{err}");
        let request = vendor_policy::run_step_request("exec-1", &step, 1);
        let store = vendor_policy::InvocationStore::at(&fx.store.path());
        let begun = store.started_for_key(&request.key()).unwrap().expect("the wait's start was recorded");

        // The restarted process (nothing carried over but the files) has the
        // same deadline: the recorded start, moved two hours back, is past a
        // 60 minute timeout, so it ends at once and does not wait a fresh hour.
        let mut earlier = begun.clone();
        earlier.started_at -= 7200;
        store.put(&earlier).unwrap();
        let started = std::time::Instant::now();
        // The stop is a guard for the test, not for the code: a wait that
        // wrongly granted a fresh hour would otherwise block this test for it.
        let out = fx.wait(&step, 1, &|| started.elapsed() > Duration::from_secs(5)).expect("the recorded deadline had already passed");
        assert_eq!(out["result"], "timeout");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(out["waited_seconds"].as_u64().unwrap() >= 7200);
    }

    #[test]
    fn a_restarted_wait_picks_up_a_result_recorded_in_between() {
        let fx = WaitFixture::new("wait-resume-result");
        let step = wait_step(60);
        let err = fx.wait(&step, 1, &|| true).unwrap_err();
        assert!(err.contains("stopped while waiting"), "{err}");
        // forgectl run-ci, in another process, records the verdict.
        record_ci(&fx.store.path(), &fx.sha, true);
        let out = fx.wait(&step, 1, &|| false).unwrap();
        assert_eq!(out["result"], "green");
        // The result is recorded: asking again reuses it instead of waiting.
        record_ci(&fx.store.path(), &fx.sha, false);
        assert_eq!(fx.wait(&step, 1, &|| true).unwrap()["result"], "green");
    }

    /// `ctl-refuse-unconfined-run-step`: a run step with no container is
    /// refused and the refusal is recorded once under the step's key. The
    /// second visit returns the recorded refusal and does not run the step. Only
    /// the permit lets a later run past it.
    #[test]
    fn a_refused_run_step_is_recorded_once_and_never_run_a_second_time() {
        let store = TempStore::new("refused-run-step");
        let db_path = store.path();
        let db = Database::new();
        db.save(&db_path).unwrap();
        let marker = store.dir().join("MARKER");
        let step = FlowStep { id: "bare".into(), run: vec![format!("touch {}", marker.display())], ..FlowStep::default() };
        let ctx = |allow: bool| tool_step::ToolCtx {
            exec_id: "exec-1", visit: 1, cwd: Some(store.dir()), feature: None, verbose: false,
            poll: Duration::from_millis(5), stop: &|| false, allow_unconfined: allow,
        };
        let request = vendor_policy::run_step_request("exec-1", &step, 1);

        let first = tool_step::execute(&db, &db_path, &step, &ctx(false)).unwrap_err();
        assert!(first.contains("'bare'") && first.contains("container:"), "{first}");
        assert!(!marker.exists(), "the refused step ran on the host");
        let recorded = vendor_policy::recover_run_step(&db_path, &request).expect("the refusal was recorded");
        assert!(recorded.contains("has no container"), "{recorded}");

        // A second visit: the same refusal, from the record. Nothing runs.
        let second = tool_step::execute(&db, &db_path, &step, &ctx(false)).unwrap_err();
        assert!(second.contains("'bare'"), "{second}");
        assert!(!marker.exists(), "the refused step ran on the second visit");
        assert_eq!(vendor_policy::recover_run_step(&db_path, &request).as_deref(), Some(recorded.as_str()), "recorded once, unchanged");

        // The permit is the one way past a recorded refusal.
        let reply = tool_step::execute(&db, &db_path, &step, &ctx(true)).unwrap();
        assert!(marker.exists(), "the permitted step did not run");
        assert!(reply.contains("\"success\":true"), "{reply}");
    }

    #[test]
    fn a_wait_without_a_feature_is_refused_by_name() {
        let store = TempStore::new("wait-no-feature");
        let db = Database::new();
        let ctx = tool_step::ToolCtx {
            exec_id: "e", visit: 1, cwd: None, feature: None, verbose: false, poll: Duration::from_millis(5), stop: &|| false, allow_unconfined: false,
        };
        let err = tool_step::execute(&db, &store.path(), &wait_step(1), &ctx).unwrap_err();
        assert!(err.contains("wait: ci needs a feature"), "{err}");
    }

    #[test]
    fn a_flow_routes_on_the_wait_result_under_workctl_work() {
        let store = TempStore::new("wait-flow");
        let db_path = store.path();
        let witness = store.dir().join("prompts.txt");
        let work = store.dir().join("work");
        let feature = work_feature();
        let sha = repo_on_branch(&work, &feature.branch_name);
        let yaml = "name: gate\nsteps:\n  - id: ci\n    wait: ci\n    timeout-minutes: 1\n    branches:\n      - condition: .result == green\n        goto: merged\n    default: stuck\n  - id: merged\n    prompt: green path\n  - id: stuck\n    prompt: not green\n";
        let mut db = Database::new();
        db.add_feature(feature.clone());
        register_yaml(&mut db, "gate", yaml);
        recording_vendor(&mut db, "fake", &witness);
        db.save(&db_path).unwrap();
        record_ci(&db_path, &sha, true);
        let mut db = Database::load(&db_path).unwrap();

        let outcome = run_flow_auto(
            &mut db,
            &db_path,
            "gate",
            &AutoOptions { max_steps: 10, timeout: 30, feature: Some(&feature), cwd: Some(work), ..AutoOptions::new("fake") },
        );
        assert!(outcome.succeeded());
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        assert_eq!(step_ids(&db, &exec_id), vec!["ci", "merged"]);
        assert_eq!(prompts_sent(&witness), vec!["green path".to_string()]);
    }

    #[test]
    fn a_flow_stopped_at_a_wait_resumes_from_disk_and_routes_on_the_result() {
        let store = TempStore::new("wait-flow-restart");
        let db_path = store.path();
        let witness = store.dir().join("prompts.txt");
        let work = store.dir().join("work");
        let feature = work_feature();
        let sha = repo_on_branch(&work, &feature.branch_name);
        let yaml = "name: gate\nsteps:\n  - id: ci\n    wait: ci\n    timeout-minutes: 60\n    branches:\n      - condition: .result == green\n        goto: merged\n    default: stuck\n  - id: merged\n    prompt: green path\n  - id: stuck\n    prompt: not green\n";
        let mut db = Database::new();
        db.add_feature(feature.clone());
        register_yaml(&mut db, "gate", yaml);
        recording_vendor(&mut db, "fake", &witness);
        let options = |work: &Path| AutoOptions { max_steps: 10, timeout: 30, feature: Some(&feature), cwd: Some(work.to_path_buf()), ..AutoOptions::new("fake") };

        // The first process is stopped while it waits: no CI verdict exists yet.
        let cancel = std::sync::Arc::new(forge_agent::RuntimeCancel::default());
        cancel.request();
        let stopped = forge_agent::with_runtime_cancel(cancel, || run_flow_auto(&mut db, &db_path, "gate", &options(&work)));
        assert!(!stopped.succeeded());
        db.save(&db_path).unwrap();
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        assert_eq!(db.flow_executions[&exec_id].state.current_step, "ci");
        assert!(prompts_sent(&witness).is_empty());

        // forgectl records the verdict. A new process loads the plan from disk
        // and resumes the same execution, which routes on the result.
        record_ci(&db_path, &sha, true);
        let mut restarted = Database::load(&db_path).unwrap();
        let resumed = run_flow_auto(&mut restarted, &db_path, &exec_id, &options(&work));
        assert!(resumed.succeeded());
        assert_eq!(step_ids(&restarted, &exec_id), vec!["ci", "merged"]);
        assert_eq!(prompts_sent(&witness), vec!["green path".to_string()]);
    }
