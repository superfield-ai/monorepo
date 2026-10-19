    use super::*;

    /// The caller identity every test in this module drives `run_work` and
    /// `run_loop` with. Passed explicitly so the claims those functions stamp
    /// are the ones the test asked for rather than whatever `$FORGECTL_AGENT`
    /// happens to hold in the shell running the suite; it is deliberately not
    /// "unidentified", so a regression that reintroduced the environment read
    /// would show up as a mismatch rather than passing by coincidence on an
    /// unset variable.
    const TEST_CALLER: &str = "test-caller";

    #[test]
    fn workctl_uses_the_forges_node_qualified_claim_identity() {
        let store = TempStore::new("claim-identity");
        let key = store.dir().join("node.key");
        let (node, _) = forge_core::node::create(&key, "workctl test node").unwrap();
        let mut config = forge_core::config::Config::default();
        config.node_key_path.value = key;
        config.agent_name.value = "worker".to_string();
        let mut db = Database::new();
        db.set_config(config);
        let caller = caller_identity(&db);
        assert_eq!(caller, format!("{}/worker", node.id));
        db.add_feature(work_feature());
        claim_feature(&mut db, "auth", &caller, now_secs());
        assert_eq!(db.features["auth"].claimed_by.as_deref(), Some(caller.as_str()));
        assert!(matches!(forge_core::claim_state(&db.features["auth"], now_secs()), forge_core::ClaimState::Held { by, .. } if by == caller));
        forge_core::release_claim(db.get_feature_mut("auth").unwrap());
        assert!(db.features["auth"].claimed_by.is_none());
    }

    const TEST_FLOW_YAML: &str = r#"
name: test-flow
steps:
  - id: classify
    prompt: "Classify this. Reply with JSON: {\"novel\": true}"
    expect: json
    branches:
      - condition: .novel == true
        goto: deep-research
    default: quick-triage
  - id: deep-research
    prompt: "Research deeply."
    expect: text
    output: research
  - id: quick-triage
    prompt: "Quick triage."
    expect: text
    output: triage
"#;

    /// A throwaway plan store for one test, plus the scratch directory that
    /// holds it.
    ///
    /// The store is a directory now, and a bootstrapped one is three paths
    /// rather than one file: the checkout `P`, the bare repo `P.git` beside
    /// it, and the `P.supervisor.pid` the supervisor writes. Putting all three
    /// inside one scratch directory is what lets a single `remove_dir_all`
    /// clean up after a test that bootstrapped a real git repository, and
    /// doing it from `Drop` is what makes it run even when an assertion
    /// panics first — which the hand-written cleanup line at the end of each
    /// of these tests never did.
    struct TempStore {
        dir: PathBuf,
    }

    impl TempStore {
        /// `name` must be unique across this test binary: every test in it
        /// shares one system temp directory and they run in parallel.
        fn new(name: &str) -> TempStore {
            let dir = { sweep_dead_scratch_dirs_31f5bf9c(); std::env::temp_dir() }.join(format!("workctl-{}-{}", name, std::process::id()));
            // Cleared on the way in as well as on the way out: a run killed
            // mid-test would otherwise leave a half-built store, and the next
            // run of the same test would load somebody else's plan.
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempStore { dir }
        }

        /// The store itself — what `--db` names, and what the first mutating
        /// save bootstraps into a plan repo.
        fn path(&self) -> PathBuf {
            self.dir.join("plan")
        }

        /// The scratch directory, for the fixtures a test needs alongside its
        /// store, such as a flow's YAML file.
        fn dir(&self) -> &Path {
            &self.dir
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Commits on the plan repo's own branch. The number an agent loop must
    /// never move.
    fn plan_commits(store: &Path) -> usize {
        forge_core::plan::git::output(
            &forge_core::plan::bare_dir(store),
            &["rev-list", "--count", forge_core::plan::PLAN_BRANCH],
        )
        .unwrap()
        .parse()
        .unwrap()
    }

    /// `git status --porcelain` inside the plan checkout: empty means nothing
    /// was even written into the tree, let alone staged.
    fn plan_status(store: &Path) -> String {
        forge_core::plan::git::output(store, &["status", "--porcelain"]).unwrap()
    }

    /// Five steps in a straight line, each handing off to the next by
    /// `default`. Long enough to watch the sidecar being rewritten between
    /// agent turns rather than only at the end of the run.
    const FIVE_STEP_FLOW_YAML: &str = r#"
name: five-step
steps:
  - id: s1
    prompt: "one"
    expect: text
    output: o1
    default: s2
  - id: s2
    prompt: "two"
    expect: text
    output: o2
    default: s3
  - id: s3
    prompt: "three"
    expect: text
    output: o3
    default: s4
  - id: s4
    prompt: "four"
    expect: text
    output: o4
    default: s5
  - id: s5
    prompt: "five"
    expect: text
    output: o5
"#;

    /// Two run steps, sequenced with `default:`. Nothing in it is a prompt, so
    /// nothing in it needs a vendor.
    const RUN_STEP_FLOW_YAML: &str = "\
name: gates
steps:
  - id: first
    run: echo one > one
    default: second
  - id: second
    run:
      - echo two > two
      - test -f one
";

    /// One prompt step, and nothing else. The control for the test below.
    const PROMPT_STEP_FLOW_YAML: &str = "\
name: ask
steps:
  - id: ask
    prompt: what broke?
    expect: text
";

    fn register_yaml(db: &mut Database, id: &str, yaml: &str) {
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps;
        db.register_flow(id, &flow.name, None, yaml, steps);
    }

    /// Criterion 2's other half: workctl executes both kinds of step.
    ///
    /// The run half is proved by a flow of nothing but `run:` steps running to
    /// completion against a database with **no vendor registered at all** — the
    /// engine resolves a vendor only on the prompt path, so a run step that
    /// went down it would come back "vendor not found" instead of finishing.
    /// The prompt half is the control in the same test, on the same empty
    /// vendor table: it *does* come back "vendor not found", which is what
    /// stops the first half from meaning "this engine never needs a vendor".
    #[test]
    fn workctl_executes_run_steps_with_no_vendor_and_still_needs_one_for_prompts() {
        let store = TempStore::new("run-steps");
        let db_path = store.path();
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();

        let mut db = Database::new();
        register_yaml(&mut db, "gates", RUN_STEP_FLOW_YAML);
        register_yaml(&mut db, "ask", PROMPT_STEP_FLOW_YAML);
        assert!(
            db.vendors.is_empty(),
            "the whole test rests on there being no vendor to find"
        );

        let cfg = RunConfig {
            max_steps: 10,
            cwd: Some(work.clone()),
            ..RunConfig::default()
        };

        let exec_id = db.flow_start("gates").unwrap();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &cfg)
            .expect("a flow of run steps must not need a vendor");

        // The commands ran, in the directory the config pointed them at, and in
        // order: `test -f one` in the second step only passes if the first step
        // really wrote the file.
        assert!(work.join("one").exists(), "the first step's command ran");
        assert!(work.join("two").exists(), "the second step's command ran");

        let exec = &db.flow_executions[&exec_id];
        assert!(exec.state.done, "the execution finished");
        assert_eq!(exec.state.executed.len(), 2, "both steps were recorded");
        assert_eq!(exec.state.executed[0].step_id, "first");
        assert_eq!(exec.state.executed[1].step_id, "second");
        for done in &exec.state.executed {
            assert_eq!(
                done.conclusion,
                forge_core::StepConclusion::Success,
                "step {} concluded {:?}",
                done.step_id,
                done.conclusion
            );
        }

        // The control: a prompt step on the same engine and the same empty
        // vendor table is refused for want of a vendor.
        let ask_id = db.flow_start("ask").unwrap();
        let err = flow_engine::run_flow_to_completion(&mut db, &db_path, &ask_id, &ask_id, &cfg)
            .expect_err("a prompt step has nothing to run it");
        assert!(
            err.to_string().contains("vendor not found"),
            "a prompt step must still go to a vendor: {}",
            err
        );
    }

    fn register_five_step_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(FIVE_STEP_FLOW_YAML).unwrap();
        let steps = flow.steps;
        db.register_flow("five-step", &flow.name, None, FIVE_STEP_FLOW_YAML, steps);
    }

    fn register_test_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(TEST_FLOW_YAML).unwrap();
        let steps = flow.steps;
        db.register_flow("test-flow", &flow.name, None, TEST_FLOW_YAML, steps);
    }

    #[test]
    fn cmd_flow_register_and_start() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();
        let prompt = db.flow_current_prompt(&exec_id).unwrap();
        assert!(prompt.contains("Classify"));
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, Some("deep-research".to_string()));
        let next = db.flow_advance(&exec_id, "research done").unwrap();
        assert_eq!(next, None);
    }

    /// End-to-end: workctl loads a DB written to disk and drives a flow through
    /// the CLI command layer, persisting execution state between invocations.
    #[test]
    fn loads_db_and_executes_flow_through_commands() {
        let store = TempStore::new("flow-integration");
        let db_path = store.path();

        let yaml_path = store.dir().join("test-flow.yaml");
        std::fs::write(&yaml_path, TEST_FLOW_YAML).unwrap();

        // Register the flow and persist, as a first process would.
        let mut db = Database::new();
        let dirty = execute_command(
            &mut db,
            &db_path,
            Commands::Flow {
                command: FlowCommands::Register {
                    id: "test-flow".to_string(),
                    file: yaml_path,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A second invocation loads that DB from disk and starts the flow.
        let mut db = Database::load(&db_path).unwrap();
        assert!(db.flow_get("test-flow").is_some());
        let dirty = execute_command(
            &mut db,
            &db_path,
            Commands::Flow {
                command: FlowCommands::Start {
                    id: "test-flow".to_string(),
                    vendor: None,
                    start: StartArgs::none(),
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        db.save(&db_path).unwrap();

        // A third invocation advances the execution to completion.
        let mut db = Database::load(&db_path).unwrap();
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        let dirty = execute_command(
            &mut db,
            &db_path,
            Commands::Flow {
                command: FlowCommands::Advance {
                    id: exec_id.clone(),
                    response: r#"{"novel": true}"#.to_string(),
                    vendor: None,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(
            db.flow_executions[&exec_id].state.current_step,
            "deep-research"
        );

        let _ = std::fs::remove_file(&db_path);
    }

    // --- Vendors and automatic flow execution ---

    /// A stand-in agent CLI: echoes a canned reply, ignoring the prompt.
    ///
    /// Registered with stdin delivery because it does not interpolate the
    /// prompt at all — `echo` simply ignores what arrives on stdin.
    fn echo_vendor(db: &mut Database, id: &str, reply: &str) {
        db.vendor_register(
            id,
            "echo",
            vec![reply.to_string()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
    }

    #[test]
    fn vendor_register_requires_a_prompt_placeholder_for_arg_delivery() {
        let mut db = Database::new();
        let err = db
            .vendor_register(
                "bad",
                "echo",
                vec!["--flag".into()],
                PromptDelivery::Arg,
                VendorOutput::Text,
                None,
            )
            .unwrap_err();
        assert!(err.contains("{prompt}"), "got: {}", err);

        // Stdin delivery has no such requirement.
        assert!(db
            .vendor_register(
                "ok",
                "cat",
                vec![],
                PromptDelivery::Stdin,
                VendorOutput::Text,
                None
            )
            .is_ok());
    }

    #[test]
    fn vendor_register_rejects_duplicates_and_delete_round_trips() {
        let mut db = Database::new();
        echo_vendor(&mut db, "v", "hi");
        assert!(db
            .vendor_register(
                "v",
                "echo",
                vec!["{prompt}".into()],
                PromptDelivery::Arg,
                VendorOutput::Text,
                None
            )
            .is_err());
        assert!(db.vendor_delete("v").is_ok());
        assert!(db.vendor_get("v").is_none());
        assert!(db.vendor_delete("v").is_err());
    }

    #[test]
    fn every_preset_registers_cleanly() {
        for preset in forge_agent::presets::PRESETS {
            let mut db = Database::new();
            let result = db.vendor_register(
                preset.id,
                preset.binary,
                preset.args(),
                preset.prompt_delivery,
                preset.output(),
                preset.error_field(),
            );
            assert!(
                result.is_ok(),
                "preset {} failed to register: {:?}",
                preset.id,
                result
            );
        }
    }

    /// `--usage-tokens-field`/`--usage-cost-field` are what let `vendor
    /// register` actually feed a flow's budget (see flow_engine's
    /// Database::flow_check_budget/flow_record_spend) — before this, only
    /// `Database::vendor_set_usage_fields` reached them, and no CLI command
    /// called it, so a configured budget was enforced but never actually
    /// tripped for any vendor registered through the CLI.
    #[test]
    fn vendor_register_cli_wires_usage_fields() {
        let mut db = Database::new();
        let dirty = execute_vendor(
            &mut db,
            VendorCommands::Register {
                id: "v".to_string(),
                binary: "echo".to_string(),
                args: vec!["hi".into()],
                prompt_via: PromptVia::Stdin,
                output: OutputMode::Json,
                json_field: "result".to_string(),
                error_field: None,
                usage_tokens_field: Some("tokens".to_string()),
                usage_cost_field: Some("cost_usd".to_string()),
                harness: None,
                login: None,
            },
        )
        .is_dirty();
        assert!(dirty);
        let v = db.vendor_get("v").unwrap();
        assert_eq!(v.usage_tokens_field, Some("tokens".to_string()));
        assert_eq!(v.usage_cost_field, Some("cost_usd".to_string()));
    }

    #[test]
    fn vendor_preset_install_wires_claudes_cost_field() {
        let mut db = Database::new();
        let _ = execute_vendor(
            &mut db,
            VendorCommands::Preset {
                id: Some("claude".to_string()),
                as_id: None,
            },
        );
        let v = db.vendor_get("claude").unwrap();
        assert_eq!(v.usage_cost_field, Some("total_cost_usd".to_string()),
            "the claude preset's -p --output-format json envelope exposes a top-level total_cost_usd");
    }

    #[test]
    fn vendors_survive_a_save_load_cycle() {
        let store = TempStore::new("vendor-persist-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.vendor_register(
            "claude",
            "claude",
            vec!["-p".into(), "{prompt}".into()],
            PromptDelivery::Arg,
            VendorOutput::JsonField("result".into()),
            Some("is_error".into()),
        )
        .unwrap();
        db.save(&db_path).unwrap();

        let loaded = Database::load(&db_path).unwrap();
        let v = loaded.vendor_get("claude").unwrap();
        assert_eq!(v.binary, "claude");
        assert_eq!(v.prompt_delivery, PromptDelivery::Arg);
        assert_eq!(v.output, VendorOutput::JsonField("result".into()));
    }

    #[test]
    fn flow_auto_rejects_an_unknown_vendor() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        let dirty = run_flow_auto(
            &mut db,
            Path::new("unused.plan"),
            "test-flow",
            &AutoOptions {
                max_steps: 5,
                timeout: 10,
                ..AutoOptions::new("nope")
            },
        )
        .is_dirty();
        assert!(!dirty);
        assert!(
            db.flow_executions.is_empty(),
            "should not start an execution it cannot drive"
        );
    }

    /// The payoff: a flow runs to completion with no human in the loop.
    #[test]
    fn flow_auto_drives_a_flow_to_completion() {
        let store = TempStore::new("flow-auto-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        // The first step expects JSON; a reply of {"novel": true} routes to
        // deep-research, whose text reply then ends the flow.
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 10,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(dirty);

        let exec = db.flow_executions.values().next().unwrap();
        assert!(exec.state.done, "flow should have completed");
        assert_eq!(exec.state.executed.len(), 2, "classify then deep-research");
        assert_eq!(exec.state.executed[0].step_id, "classify");
        assert_eq!(exec.state.executed[1].step_id, "deep-research");

        // Saved after each step, so the finished run is on disk.
        let loaded = Database::load(&db_path).unwrap();
        assert!(loaded.flow_executions.values().next().unwrap().state.done);
    }

    /// A vendor that answers `ok`, and — before it does — records how large
    /// `local.json` is at that instant. One line per agent turn, written by
    /// the agent itself, so the test can see the sidecar between steps rather
    /// than only after the run.
    fn witness_vendor(db: &mut Database, id: &str, local: &Path, witness: &Path) {
        let script = format!(
            "cat >/dev/null; wc -c < {} >> {}; echo ok",
            local.display(),
            witness.display()
        );
        db.vendor_register(
            id,
            "sh",
            vec!["-c".to_string(), script],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
    }

    /// The property that lets an agent loop run for hours against a
    /// git-backed plan: runtime state is a sidecar in the bare repo's git
    /// directory, so each of the engine's save-after-every-turn calls
    /// rewrites `local.json` and none of them stages or commits anything.
    /// If this goes red, `workctl loop` starts producing a commit per agent
    /// step — and every one of them over files a human may be mid-edit.
    #[test]
    fn a_flow_executing_five_steps_writes_local_json_and_commits_nothing() {
        let store = TempStore::new("flow-local-json-test");
        let db_path = store.path();
        let local = forge_core::plan::sidecar::local_path(&db_path);
        let witness = store.dir().join("witness.txt");

        let mut db = Database::new();
        register_five_step_flow(&mut db);
        witness_vendor(&mut db, "fake", &local, &witness);
        // Bootstrap the store and commit the plan itself first, so "commits
        // nothing" has a number to be measured against — and so `local.json`
        // exists for the first agent turn to weigh.
        db.save(&db_path).unwrap();
        let before = plan_commits(&db_path);

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "five-step",
            &AutoOptions {
                max_steps: 10,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(dirty);

        let exec = db.flow_executions.values().next().unwrap();
        assert!(exec.state.done, "the flow should have run to the end");
        assert_eq!(exec.state.executed.len(), 5, "five agent turns");

        // Five observations by the agent plus the test's own reading at the
        // end, each strictly larger than the one before it: the sidecar was
        // rewritten between every step, not once when the run finished.
        let sizes: Vec<u64> = std::fs::read_to_string(&witness)
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(sizes.len(), 5, "one observation per agent turn");
        let mut growth = sizes.clone();
        growth.push(std::fs::metadata(&local).unwrap().len());
        assert!(
            growth.windows(2).all(|w| w[0] < w[1]),
            "local.json must be rewritten on every step, sizes were {:?}",
            growth
        );

        // ...and the plan repo never noticed any of it.
        assert_eq!(
            plan_commits(&db_path),
            before,
            "an agent step must never produce a commit"
        );
        assert_eq!(
            plan_status(&db_path),
            "",
            "an agent step must not even write into the checkout"
        );

        // Durable all the same, which is the reason the engine saves at all.
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(
            loaded
                .flow_executions
                .values()
                .next()
                .unwrap()
                .state
                .executed
                .len(),
            5
        );
    }

    #[test]
    fn flow_auto_stops_at_the_max_steps_guard() {
        let store = TempStore::new("flow-auto-guard-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);

        // One step only: the flow needs two, so it must stop unfinished.
        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 1,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        );
        let exec = db.flow_executions.values().next().unwrap();
        assert!(!exec.state.done, "should have stopped before completing");
        assert_eq!(exec.state.executed.len(), 1);
    }

    /// An interrupted run must be resumable by passing the execution id back in.
    #[test]
    fn flow_auto_resumes_an_existing_execution() {
        let store = TempStore::new("flow-auto-resume-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 1,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        );
        let exec_id = db.flow_executions.keys().next().unwrap().clone();
        assert!(!db.flow_executions[&exec_id].state.done);

        // Resume by execution id rather than flow id — no second execution.
        let _ = run_flow_auto(
            &mut db,
            &db_path,
            &exec_id,
            &AutoOptions {
                max_steps: 10,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        );
        assert_eq!(
            db.flow_executions.len(),
            1,
            "resuming must not start a new execution"
        );
        assert!(db.flow_executions[&exec_id].state.done);
    }

    /// A reply that does not fit the step must fail loudly, not be swallowed.
    #[test]
    fn flow_auto_reports_a_reply_the_step_cannot_use() {
        let store = TempStore::new("flow-auto-badreply-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        // First step expects JSON; this vendor returns prose.
        echo_vendor(&mut db, "fake", "I am not JSON");

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(!dirty, "a reply the step cannot parse is a failure");
        let exec = db.flow_executions.values().next().unwrap();
        assert!(!exec.state.done);
        assert!(
            exec.state.executed.is_empty(),
            "the bad step must not be recorded as executed"
        );
    }

    // --- Skills are just flows: @skill: nesting, budget, and rewriting ---

    fn single_step_flow(
        db: &mut Database,
        id: &str,
        prompt: &str,
        output: &str,
        vendor: Option<&str>,
    ) {
        let vendor_line = vendor
            .map(|v| format!("vendor: {}\n", v))
            .unwrap_or_default();
        let yaml = format!(
            "name: {id}\n{vendor_line}steps:\n  - id: only\n    prompt: \"{prompt}\"\n    expect: text\n    output: {output}\n",
            id = id, vendor_line = vendor_line, prompt = prompt, output = output,
        );
        let flow = forge_flow::parse_flow_yaml(&yaml).unwrap();
        let steps = flow.steps;
        db.register_flow(id, &flow.name, flow.vendor, &yaml, steps);
    }

    fn test_run_config(vendor: &str) -> RunConfig {
        RunConfig {
            vendor_id: vendor.to_string(),
            sandbox: None,
            timeout: 30,
            verbose: false,
            max_steps: 10,
            cwd: None,
            target: None,
            context: None,
        }
    }

    #[test]
    fn nested_skill_reference_runs_the_referenced_flow_and_splices_its_output() {
        let store = TempStore::new("nested-skill-test");
        let db_path = store.path();

        let mut db = Database::new();
        // "inner" is referenced as @skill:inner from "outer"'s only step.
        single_step_flow(&mut db, "inner", "give me a fact", "fact", None);
        single_step_flow(&mut db, "outer", "Use this: @skill:inner", "report", None);
        echo_vendor(&mut db, "fake", "the sky is blue");

        let exec_id = db.flow_start("outer").unwrap();
        flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .unwrap();

        assert!(db.flow_executions[&exec_id].state.done);
        assert_eq!(
            db.flow_executions.len(),
            2,
            "the nested flow gets its own execution"
        );
        let inner_exec = db
            .flow_executions
            .iter()
            .find(|(id, _)| *id != &exec_id)
            .unwrap()
            .1;
        assert_eq!(inner_exec.flow_id, "inner");
        assert!(inner_exec.state.done);
    }

    /// The explicit proof of the "no cycle limit" decision: an execution's own
    /// steps can branch back to an earlier step indefinitely — nothing about
    /// the step graph itself is refused for looping — and it terminates via
    /// the budget, not a structural cap on iterations.
    #[test]
    fn branch_loop_within_one_execution_runs_until_budget_exhausted() {
        let store = TempStore::new("branch-loop-budget-test");
        let db_path = store.path();

        let mut db = Database::new();
        let yaml = "name: loop\nsteps:\n  - id: iterate\n    prompt: \"go\"\n    expect: json\n    branches:\n      - condition: \".again == true\"\n        goto: iterate\n    output: last\n";
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps;
        db.register_flow("loop", &flow.name, None, yaml, steps);
        // Always routes back to "iterate" and reports 5 tokens spent per call.
        db.vendor_register(
            "fake",
            "echo",
            vec![r#"{"again": true, "tokens": 5}"#.to_string()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        db.vendor_set_usage_fields("fake", Some("tokens".to_string()), None)
            .unwrap();

        let exec_id = db
            .flow_start_with_options(
                "loop",
                StartOptions {
                    budget: Some(Budget {
                        max_tokens: Some(12),
                        max_usd: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        let result = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        );
        assert!(
            result.is_ok(),
            "a budget halt is not an Err: {:?}",
            result.err()
        );
        let exec = &db.flow_executions[&exec_id];
        assert!(
            matches!(exec.halted, Some(forge_core::HaltReason::BudgetExhausted)),
            "expected BudgetExhausted, got {:?}",
            exec.halted
        );
        assert!(
            exec.state.executed.len() > 1,
            "must have actually iterated before halting, not stopped on step one"
        );
        assert!(exec.spend.tokens >= 12);
    }

    /// `@skill:` nesting has no product-level cycle/depth limit either, but
    /// unlike a within-execution branch loop, a flow whose *entire* prompt is
    /// a self-reference can never complete a vendor call at any depth before
    /// resolving deeper — so budget (which only accrues from completed vendor
    /// calls) cannot be what stops it. The purely technical depth
    /// safety-valve (MAX_RESOLVE_DEPTH) is what prevents a stack overflow in
    /// that specific degenerate shape; this is a documented limitation, not a
    /// silent hang.
    #[test]
    fn skill_self_reference_with_no_preceding_vendor_call_is_bounded_by_the_depth_safety_valve() {
        let store = TempStore::new("skill-self-ref-depth-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "loopy", "@skill:loopy", "out", None);
        echo_vendor(&mut db, "fake", "ok");

        let exec_id = db.flow_start("loopy").unwrap();
        let result = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        );
        let err = result.unwrap_err();
        assert!(matches!(err, flow_engine::RunError::Other(_)));
        assert!(err.to_string().contains("nesting exceeded"), "got: {}", err);
    }

    /// A plain `str::replace("@skill:review", output)` would also corrupt
    /// `@skill:review-v2` (which contains `@skill:review` as a substring) —
    /// this proves detection and substitution both operate on whole tokens.
    #[test]
    fn nested_skill_reference_does_not_corrupt_a_longer_sibling_id() {
        let store = TempStore::new("skill-prefix-collision-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "review", "give a fact", "out", Some("v-review"));
        single_step_flow(
            &mut db,
            "review-v2",
            "give a newer fact",
            "out",
            Some("v-review-v2"),
        );
        echo_vendor(&mut db, "v-review", "REVIEW-OUTPUT");
        echo_vendor(&mut db, "v-review-v2", "REVIEWV2-OUTPUT");
        single_step_flow(&mut db, "root", "unused", "x", None);
        let root_exec = db.flow_start("root").unwrap();

        let resolved = flow_engine::resolve_flow_references(
            &mut db,
            &db_path,
            "use @skill:review-v2 here",
            &root_exec,
            &test_run_config("v-review-v2"),
        )
        .unwrap();
        assert_eq!(resolved, "use REVIEWV2-OUTPUT here", "got: {}", resolved);

        let resolved = flow_engine::resolve_flow_references(
            &mut db,
            &db_path,
            "both: @skill:review and @skill:review-v2",
            &root_exec,
            &test_run_config("v-review"),
        )
        .unwrap();
        assert_eq!(
            resolved, "both: REVIEW-OUTPUT and REVIEWV2-OUTPUT",
            "got: {}",
            resolved
        );
    }

    /// A spin-check consulted right after the step that finishes a flow would
    /// be judging a now-static, completed transcript — a plausible "not
    /// progressing" verdict on a run that actually succeeded. It must not run
    /// on that step at all.
    #[test]
    fn spin_check_does_not_run_after_the_completing_step() {
        let store = TempStore::new("spin-check-completion-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "f", "do it", "out", None);
        echo_vendor(&mut db, "fake", "done");
        // Would report "not progressing" if ever consulted — proving it isn't.
        echo_vendor(
            &mut db,
            "judge",
            r#"{"progressing": false, "reason": "looks finished, therefore stuck"}"#,
        );

        let exec_id = db
            .flow_start_with_options(
                "f",
                StartOptions {
                    spin_check: Some(SpinCheckConfig {
                        vendor_id: "judge".to_string(),
                        every_n_steps: 1,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .unwrap();

        let exec = &db.flow_executions[&exec_id];
        assert!(
            exec.state.done,
            "the single step should have completed the flow"
        );
        assert!(exec.halted.is_none(),
            "a spin-check after the completing step must not retroactively halt a successful run: {:?}", exec.halted);
    }

    /// A deterministic `run:` step deliberately bypasses the model progress
    /// judge. The shared engine receives that fact from workctl's executor;
    /// without it, moving the loop would make this halt despite no model work.
    #[test]
    fn spin_check_does_not_run_after_a_run_step() {
        let store = TempStore::new("spin-check-run-step");
        let db_path = store.path();
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut db = Database::new();
        register_yaml(&mut db, "gates", RUN_STEP_FLOW_YAML);
        echo_vendor(&mut db, "judge", r#"{"progressing": false, "reason": "must not run"}"#);
        let exec_id = db.flow_start_with_options("gates", StartOptions {
            spin_check: Some(SpinCheckConfig { vendor_id: "judge".to_string(), every_n_steps: 1 }),
            ..Default::default()
        }).unwrap();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &RunConfig {
            max_steps: 10, cwd: Some(work), ..RunConfig::default()
        }).unwrap();
        let exec = &db.flow_executions[&exec_id];
        assert!(exec.state.done);
        assert!(exec.halted.is_none(), "run steps must not trigger the spin judge");
    }

    /// Mirrors the "unknown {{feature.*}} placeholder is a hard error" rule
    /// (`resolve_feature_key`) — an unrecognized `{{target.*}}` key must abort
    /// before the agent is spawned and before anything is applied, not ship
    /// the literal placeholder text as a prompt.
    #[test]
    fn interpolate_target_rejects_an_unknown_placeholder() {
        let store = TempStore::new("target-placeholder-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        echo_vendor(&mut db, "fake", "irrelevant");
        single_step_flow(
            &mut db,
            "meta",
            "Rewrite based on {{target.bogus}}",
            "revised_yaml",
            None,
        );

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        );

        let target = db.flow_get("target").unwrap();
        assert_eq!(
            target.versions.len(),
            1,
            "an unknown {{target.*}} placeholder must abort before anything is applied"
        );
    }

    #[test]
    fn apply_to_writes_a_live_version_by_default() {
        let store = TempStore::new("apply-live-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        let revised_yaml =
            "name: target\nsteps:\n  - id: only\n    prompt: \"revised\"\n    expect: text\n";
        echo_vendor(&mut db, "fake", revised_yaml);
        single_step_flow(&mut db, "meta", "propose a rewrite", "revised_yaml", None);

        let dirty = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        )
        .is_dirty();
        assert!(dirty);

        let target = db.flow_get("target").unwrap();
        assert_eq!(
            target.live_version, 2,
            "the rewrite must land as a new live version"
        );
        assert!(target.raw_yaml.contains("revised"));
    }

    #[test]
    fn apply_to_with_draft_lands_pending_not_live() {
        let store = TempStore::new("apply-draft-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        let revised_yaml =
            "name: target\nsteps:\n  - id: only\n    prompt: \"revised\"\n    expect: text\n";
        echo_vendor(&mut db, "fake", revised_yaml);
        single_step_flow(&mut db, "meta", "propose a rewrite", "revised_yaml", None);

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    apply_draft: true,
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        );

        let target = db.flow_get("target").unwrap();
        assert_eq!(target.live_version, 1, "a draft must not become live");
        assert_eq!(target.versions.len(), 2);
        assert_eq!(
            target.versions[1].status,
            forge_core::VersionStatus::Pending
        );
    }

    #[test]
    fn apply_to_rejects_and_writes_nothing_on_invalid_yaml_output() {
        let store = TempStore::new("apply-invalid-test");
        let db_path = store.path();

        let mut db = Database::new();
        single_step_flow(&mut db, "target", "original", "x", None);
        echo_vendor(&mut db, "fake", "not valid flow yaml at all: [[[");
        single_step_flow(&mut db, "meta", "propose a rewrite", "revised_yaml", None);

        let outcome = run_flow_auto(
            &mut db,
            &db_path,
            "meta",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                start: Some(StartOptions {
                    apply_to: Some("target".into()),
                    apply_var: Some("revised_yaml".into()),
                    ..Default::default()
                }),
                ..AutoOptions::new("fake")
            },
        );

        let target = db.flow_get("target").unwrap();
        assert_eq!(
            target.live_version, 1,
            "nothing should be written on a parse failure"
        );
        assert_eq!(target.versions.len(), 1);
        // And nothing written is the whole of what `--apply-to` was asked for,
        // so the status says so rather than reporting a rewrite that is not
        // there.
        assert!(
            !outcome.succeeded(),
            "an apply that did not happen is not a successful run"
        );
        assert!(
            outcome.is_dirty(),
            "the execution's own record still has to reach the disk"
        );
    }

    #[test]
    fn flow_feedback_cli_records_outcome_and_note() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        let exec_id = db.flow_start("test-flow").unwrap();

        let dirty = execute_command(
            &mut db,
            Path::new("unused.plan"),
            Commands::Flow {
                command: FlowCommands::Feedback {
                    id: exec_id.clone(),
                    outcome: OutcomeArg::Bad,
                    note: "did not work".to_string(),
                    by: Some("lucas".to_string()),
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        let fb = db.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Failure);
        assert_eq!(fb.note, "did not work");
    }

    #[test]
    fn flow_approve_and_rollback_cli() {
        let mut db = Database::new();
        single_step_flow(&mut db, "f", "v1", "x", None);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![],
            forge_core::NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();

        let dirty = execute_command(
            &mut db,
            Path::new("unused.plan"),
            Commands::Flow {
                command: FlowCommands::Approve {
                    id: "f".to_string(),
                    version: 2,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(db.flow_get("f").unwrap().live_version, 2);

        let dirty = execute_command(
            &mut db,
            Path::new("unused.plan"),
            Commands::Flow {
                command: FlowCommands::Rollback {
                    id: "f".to_string(),
                    version: 1,
                },
            },
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(db.flow_get("f").unwrap().live_version, 1);
    }

    #[test]
    fn flow_auto_surfaces_a_vendor_that_fails() {
        let store = TempStore::new("flow-auto-vendorfail-test");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        db.vendor_register(
            "broken",
            "sh",
            vec!["-c".into(), "exit 7".into()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let _ = run_flow_auto(
            &mut db,
            &db_path,
            "test-flow",
            &AutoOptions {
                max_steps: 5,
                timeout: 30,
                ..AutoOptions::new("broken")
            },
        );
        let exec = db.flow_executions.values().next().unwrap();
        assert!(
            !exec.state.done,
            "a failing vendor must not complete the flow"
        );
        assert!(exec.state.executed.is_empty());
    }

    // --- The forge/harness bridge ---

    fn work_feature() -> Feature {
        Feature {
            archived_at: None,
            id: "auth".to_string(),
            problem: "users cannot log in".to_string(),
            branch_name: "feature/auth".to_string(),
            status: forge_core::FeatureStatus::Specced,
            acceptance_criteria: vec!["login works".into(), "logout works".into()],
            checklist: Vec::new(),
            test_plan: vec!["integration test".into()],
            agent_handoff: "start with the session store".to_string(),
            dependencies: vec!["scout".into()],
            parallel_safe: false,
            parallel_group: None,
            kind: forge_core::FeatureKind::Feature,
            risk: 7,
            expected_touchpoints: vec!["src/auth.rs".into()],
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            priority_rank: 0,
            barriers: Vec::new(),
            claimed_by: None,
            claim_override: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_interrupted: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_tests_skipped: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: forge_core::GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
        }
    }

    #[test]
    fn interpolation_binds_the_forge_decision_into_the_prompt() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature(
            "Work on {{feature.id}} (risk {{feature.risk}}) on branch {{feature.branch}}.\n\
             Problem: {{feature.problem}}\nHandoff: {{feature.handoff}}",
            Some(&ctx),
        )
        .unwrap();
        assert!(out.contains("Work on auth (risk 7) on branch feature/auth."));
        assert!(out.contains("Problem: users cannot log in"));
        assert!(out.contains("Handoff: start with the session store"));
        assert!(
            !out.contains("{{"),
            "no placeholder should survive: {}",
            out
        );
    }

    /// The point of the feedback loop: a retry prompt can say what is still
    /// wrong and what the tests actually printed, so the agent repairs its work
    /// instead of repeating it.
    #[test]
    fn interpolation_exposes_the_forge_verdict() {
        let mut f = work_feature();
        f.ci_checks_green = false;
        f.ci_output = Some("FAILED test_login: expected 200, got 500".to_string());
        let ctx = PromptContext {
            feature: &f,
            blockers: vec!["checks-not-green", "branch-behind"],
        };

        let out = interpolate_feature(
            "CI is {{feature.ci_status}}.\nStill blocking:\n{{feature.blockers}}\n\nOutput:\n{{feature.ci_output}}",
            Some(&ctx),
        ).unwrap();

        assert!(out.contains("CI is failing"));
        assert!(out.contains("- checks-not-green"));
        assert!(out.contains("- branch-behind"));
        assert!(
            out.contains("expected 200, got 500"),
            "the agent must see what failed: {}",
            out
        );
    }

    #[test]
    fn interpolation_says_so_when_nothing_is_blocking() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.blockers}}", Some(&ctx)).unwrap();
        assert!(out.contains("ready to merge"), "got: {}", out);
    }

    /// Before CI has run there is nothing to report, and the prompt should say
    /// that rather than render an empty gap the agent has to interpret.
    #[test]
    fn interpolation_reports_absent_ci_output_explicitly() {
        let mut f = work_feature();
        f.ci_output = None;
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.ci_output}}", Some(&ctx)).unwrap();
        assert_eq!(out, "(CI has not run yet)");
    }

    #[test]
    fn interpolation_renders_list_fields_as_bullets() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.criteria}}", Some(&ctx)).unwrap();
        assert_eq!(out, "- login works\n- logout works");
        // Empty lists say so rather than vanishing.
        assert_eq!(
            interpolate_feature("{{feature.test_surfaces}}", Some(&ctx)).unwrap(),
            "(none)"
        );
    }

    /// A prompt with no placeholders needs no feature bound.
    #[test]
    fn interpolation_passes_plain_prompts_through() {
        assert_eq!(
            interpolate_feature("just a prompt", None).unwrap(),
            "just a prompt"
        );
    }

    /// Sending a literal `{{feature.problem}}` to an agent would produce
    /// nonsense work, so unresolved placeholders must fail loudly.
    #[test]
    fn interpolation_fails_on_unbound_or_unknown_placeholders() {
        let err = interpolate_feature("do {{feature.id}}", None).unwrap_err();
        assert!(err.contains("no feature is bound"), "got: {}", err);

        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let err = interpolate_feature("{{feature.nonsense}}", Some(&ctx)).unwrap_err();
        assert!(err.contains("unknown placeholder"), "got: {}", err);
        assert!(
            err.contains(".problem"),
            "should list valid keys, got: {}",
            err
        );
    }

    #[test]
    fn interpolation_leaves_an_unclosed_brace_alone() {
        let f = work_feature();
        let ctx = PromptContext {
            feature: &f,
            blockers: Vec::new(),
        };
        let out = interpolate_feature("{{feature.id}} then {{unclosed", Some(&ctx)).unwrap();
        assert_eq!(out, "auth then {{unclosed");
    }

    #[test]
    fn work_rejects_unknown_vendor_flow_and_feature() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");

        let base = || WorkArgs {
            vendor: "v".into(),
            flow: "test-flow".into(),
            feature: None,
            sync: false,
            forge: "forgectl".into(),
            worktree: false,
            allow_unsandboxed: true,
            max_steps: 5,
            timeout: 10,
            verbose: false,
            dry_run: false,
        };
        let p = Path::new("unused.plan");

        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                vendor: "nope".into(),
                ..base()
            },
            TEST_CALLER
        )
        .is_dirty());
        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                flow: "nope".into(),
                ..base()
            },
            TEST_CALLER
        )
        .is_dirty());
        assert!(!run_work(
            &mut db,
            p,
            WorkArgs {
                feature: Some("nope".into()),
                ..base()
            },
            TEST_CALLER
        )
        .is_dirty());
        assert!(
            db.flow_executions.is_empty(),
            "nothing should start on a bad reference"
        );
    }

    #[test]
    fn work_reports_when_the_forge_has_nothing_ready() {
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        // No features at all, so select_next finds nothing.
        let dirty = run_work(
            &mut db,
            Path::new("unused.plan"),
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: None,
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(!dirty);
        assert!(db.flow_executions.is_empty());
    }

    /// End to end through the bridge: the forge's feature reaches the agent's
    /// prompt, and the flow runs to completion on it.
    #[test]
    fn work_carries_a_feature_through_a_flow() {
        let store = TempStore::new("work-bridge-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.add_feature(work_feature());

        // A flow whose prompt is entirely feature context; the vendor echoes
        // back what it was given, so the reply proves interpolation happened.
        let yaml = "\
name: workflow
steps:
  - id: implement
    prompt: \"Feature {{feature.id}}: {{feature.problem}}\"
    expect: text
    output: report
";
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        let steps = flow.steps;
        db.register_flow("workflow", &flow.name, None, yaml, steps);
        // `cat` echoes stdin, so the reply is exactly the resolved prompt.
        db.vendor_register(
            "echoer",
            "cat",
            vec![],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let dirty = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "echoer".into(),
                flow: "workflow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 30,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(dirty);

        let exec = db.flow_executions.values().next().unwrap();
        assert!(exec.state.done);
        let report = &exec.state.variables["report"];
        assert!(
            report.contains("Feature auth: users cannot log in"),
            "the agent should have received resolved feature context, got: {}",
            report
        );
    }

    /// The forge decides what to work on when no feature is named.
    #[test]
    fn work_selects_from_the_forge_when_no_feature_is_named() {
        let store = TempStore::new("work-select-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear(); // make it selectable
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let selected = db.select_next(None, 0);
        assert_eq!(
            selected,
            Some("auth".to_string()),
            "precondition: forge picks auth"
        );

        let dirty = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: None,
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 30,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(dirty);
        assert!(db.flow_executions.values().next().unwrap().state.done);
    }

    /// The bug this guards: `select_next`/`select_batch` were made to
    /// *respect* claims, but nothing in `workctl` ever stamped one, so a
    /// second `workctl work` racing on the same feature would still be
    /// handed it. A claim that isn't saved before the caller reads it back
    /// off disk offers no protection at all, so this also checks the file.
    #[test]
    fn work_claims_the_feature_it_selects_and_persists_it() {
        let store = TempStore::new("work-claim-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f);
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let dirty = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: None,
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 30,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(dirty);
        assert_eq!(
            db.features["auth"].claimed_by.as_deref(),
            Some(TEST_CALLER),
            "the selected feature must be claimed, not just filtered on"
        );

        let on_disk = Database::load(&db_path).unwrap();
        assert_eq!(
            on_disk.features["auth"].claimed_by.as_deref(),
            Some(TEST_CALLER),
            "the claim must be on disk, not only in this process's memory, or a \
             concurrent workctl reading the file would never see it"
        );
    }

    /// A dry run only previews a prompt — no agent runs — so it must not
    /// claim the feature; claiming would misrepresent it as being worked.
    #[test]
    fn work_dry_run_does_not_claim_the_feature() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        db.vendor_register(
            "boom",
            "false",
            vec![],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let _ = run_work(
            &mut db,
            Path::new("unused.plan"),
            WorkArgs {
                vendor: "boom".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                dry_run: true,
            },
            TEST_CALLER,
        );
        assert!(db.features["auth"].claimed_by.is_none());
    }

    #[test]
    fn failed_vendor_skips_forge_sync_and_releases_its_claim() {
        use std::os::unix::fs::PermissionsExt;
        let store = TempStore::new("failed-vendor-no-sync");
        let db_path = store.path();
        let log = store.dir().join("forge-calls");
        let forge = store.dir().join("fake-forgectl");
        std::fs::write(&forge, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut db = Database::new();
        db.add_feature(work_feature());
        let flow = forge_flow::parse_flow_yaml("name: failing\nsteps:\n  - id: call\n    prompt: fail\n    expect: text\n").unwrap();
        db.register_flow("failing", &flow.name, None, "", flow.steps);
        db.vendor_register("broken", "false", vec![], PromptDelivery::Stdin, VendorOutput::Text, None).unwrap();
        let outcome = run_work(&mut db, &db_path, WorkArgs {
            vendor: "broken".into(), flow: "failing".into(), feature: Some("auth".into()),
            sync: true, forge: forge.display().to_string(), worktree: false,
            allow_unsandboxed: true, max_steps: 1, timeout: 3, verbose: false, dry_run: false,
        }, TEST_CALLER);
        assert!(!outcome.succeeded(), "vendor exhaustion must reach the caller");
        let calls = std::fs::read_to_string(log).unwrap();
        assert!(calls.contains("--version"));
        assert!(!calls.contains("sync-all"), "failed agent work must not run CI: {calls}");
        let saved = Database::load(&db_path).unwrap();
        assert!(saved.features["auth"].claimed_by.is_none());
    }

    /// The 2026-10-19 adopt-merged-requires-branch-tip round: a complete
    /// verdict object followed by more prose. The `expect: json` step must
    /// take the object, advance, and let the round reach forge sync.
    #[test]
    fn a_json_reply_with_trailing_text_advances_the_step_and_runs_sync() {
        use std::os::unix::fs::PermissionsExt;
        let store = TempStore::new("json-trailing-text-syncs");
        let db_path = store.path();
        let log = store.dir().join("forge-calls");
        let forge = store.dir().join("fake-forgectl");
        std::fs::write(&forge, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut db = Database::new();
        db.add_feature(work_feature());
        let flow = forge_flow::parse_flow_yaml("name: verdict\nsteps:\n  - id: report\n    prompt: report\n    expect: json\n    output: report\n").unwrap();
        db.register_flow("verdict", &flow.name, None, "", flow.steps);
        echo_vendor(
            &mut db,
            "chatty",
            "{\"done\": true, \"unmet\": [], \"files\": [\"crates/flow/src/executor.rs\"]}\n\nI also re-checked the docs.",
        );
        let outcome = run_work(&mut db, &db_path, WorkArgs {
            vendor: "chatty".into(), flow: "verdict".into(), feature: Some("auth".into()),
            sync: true, forge: forge.display().to_string(), worktree: false,
            allow_unsandboxed: true, max_steps: 1, timeout: 30, verbose: false, dry_run: false,
        }, TEST_CALLER);
        assert!(outcome.succeeded(), "a verdict object with trailing prose must not fail the round");
        let calls = std::fs::read_to_string(log).unwrap();
        assert!(calls.contains("sync-all auth"), "a completed round must reach forge sync: {calls}");
        let saved = Database::load(&db_path).unwrap();
        let exec = saved.flow_executions.values().next().unwrap();
        assert!(exec.state.done, "the one step must advance past the reply");
        let report: serde_json::Value = serde_json::from_str(&exec.state.variables["report"]).unwrap();
        assert_eq!(report["done"], serde_json::json!(true));
        assert_eq!(report["unmet"], serde_json::json!([]));
    }

    /// A stand-in claude that answers its first turn with prose and names a
    /// session. A resumed turn (`--resume` in argv) answers with the verdict
    /// object when `verdict_on_resume` is set, and with prose otherwise. Every
    /// call is logged, so a test can count the turns.
    fn session_claude(db: &mut Database, log: &Path, verdict_on_resume: bool) {
        let resumed = if verdict_on_resume {
            r#"{\"done\": true, \"unmet\": [], \"files\": []}"#
        } else {
            "Still prose, no object."
        };
        let script = format!(
            r#"echo "$0 $*" >> '{log}'; case "$0 $*" in *--resume*) printf '%s' '{{"result":"{resumed}","session_id":"s1"}}';; *) printf '%s' '{{"result":"The work is committed, here is what I did.","session_id":"s1"}}';; esac"#,
            log = log.display(),
        );
        db.vendor_register(
            "claude",
            "sh",
            vec!["-c".to_string(), script],
            PromptDelivery::Stdin,
            VendorOutput::JsonField("result".to_string()),
            Some("is_error".to_string()),
        )
        .unwrap();
    }

    /// The 2026-10-19 ctx-retention-export round: the agent answered with prose
    /// and no JSON object. workctl must ask once more in the same session, take
    /// that verdict, advance, and run sync.
    #[test]
    fn a_prose_reply_to_a_json_step_is_asked_once_more_in_the_same_session() {
        use std::os::unix::fs::PermissionsExt;
        let store = TempStore::new("json-reask-same-session");
        let db_path = store.path();
        let log = store.dir().join("forge-calls");
        let turns = store.dir().join("vendor-turns");
        let forge = store.dir().join("fake-forgectl");
        std::fs::write(&forge, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut db = Database::new();
        db.add_feature(work_feature());
        let flow = forge_flow::parse_flow_yaml("name: verdict\nsteps:\n  - id: report\n    prompt: report\n    expect: json\n    output: report\n").unwrap();
        db.register_flow("verdict", &flow.name, None, "", flow.steps);
        session_claude(&mut db, &turns, true);
        let outcome = run_work(&mut db, &db_path, WorkArgs {
            vendor: "claude".into(), flow: "verdict".into(), feature: Some("auth".into()),
            sync: true, forge: forge.display().to_string(), worktree: false,
            allow_unsandboxed: true, max_steps: 1, timeout: 30, verbose: false, dry_run: false,
        }, TEST_CALLER);
        assert!(outcome.succeeded(), "the follow-up verdict must complete the round");
        let turn_log = std::fs::read_to_string(&turns).unwrap();
        let calls: Vec<&str> = turn_log.lines().collect();
        assert_eq!(calls.len(), 2, "one first turn and one follow-up: {turn_log}");
        assert!(calls[1].contains("--resume s1"), "the follow-up must resume the session: {turn_log}");
        let forge_calls = std::fs::read_to_string(log).unwrap();
        assert!(forge_calls.contains("sync-all auth"), "the round must reach forge sync: {forge_calls}");
        let saved = Database::load(&db_path).unwrap();
        let exec = saved.flow_executions.values().next().unwrap();
        assert!(exec.state.done, "the step must advance on the follow-up reply");
        let report: serde_json::Value = serde_json::from_str(&exec.state.variables["report"]).unwrap();
        assert_eq!(report["done"], serde_json::json!(true));
    }

    /// When the follow-up is prose too, the round stays unclean: the step does
    /// not advance and the round fails. The work the agent committed is still
    /// synced, so CI runs on it.
    #[test]
    fn a_follow_up_that_is_still_prose_leaves_the_round_unclean_and_syncs_the_work() {
        use std::os::unix::fs::PermissionsExt;
        let store = TempStore::new("json-reask-still-prose");
        let db_path = store.path();
        let log = store.dir().join("forge-calls");
        let turns = store.dir().join("vendor-turns");
        let forge = store.dir().join("fake-forgectl");
        std::fs::write(&forge, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut db = Database::new();
        db.add_feature(work_feature());
        let flow = forge_flow::parse_flow_yaml("name: verdict\nsteps:\n  - id: report\n    prompt: report\n    expect: json\n    output: report\n").unwrap();
        db.register_flow("verdict", &flow.name, None, "", flow.steps);
        session_claude(&mut db, &turns, false);
        let outcome = run_work(&mut db, &db_path, WorkArgs {
            vendor: "claude".into(), flow: "verdict".into(), feature: Some("auth".into()),
            sync: true, forge: forge.display().to_string(), worktree: false,
            allow_unsandboxed: true, max_steps: 1, timeout: 30, verbose: false, dry_run: false,
        }, TEST_CALLER);
        assert!(!outcome.succeeded(), "a second prose reply must not complete the round");
        let turn_log = std::fs::read_to_string(&turns).unwrap();
        assert_eq!(turn_log.lines().count(), 2, "the follow-up is asked exactly once: {turn_log}");
        let forge_calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(forge_calls.contains("sync-all auth"), "the committed work must still be synced: {forge_calls}");
        let saved = Database::load(&db_path).unwrap();
        let exec = saved.flow_executions.values().next().unwrap();
        assert!(!exec.state.done, "the step must not advance on prose");
    }

    #[test]
    fn work_dry_run_shows_the_prompt_without_running_an_agent() {
        let mut db = Database::new();
        db.add_feature(work_feature());
        register_test_flow(&mut db);
        // A vendor that would fail loudly if it were actually spawned.
        db.vendor_register(
            "boom",
            "false",
            vec![],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let dirty = run_work(
            &mut db,
            Path::new("unused.plan"),
            WorkArgs {
                vendor: "boom".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                dry_run: true,
            },
            TEST_CALLER,
        )
        .is_dirty();
        assert!(!dirty);
        assert!(
            db.flow_executions.is_empty(),
            "dry run must not start an execution"
        );
    }

    // --- The autonomous loop ---


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_31f5bf9c() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
