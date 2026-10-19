    // `ctx-workctl-adapter`: a prompt step opted in with `--context-store` is
    // pinned before the agent runs and captured after it. These tests run the
    // real flow engine against an echo vendor and read the store back through
    // contextctl's public contract.

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn committed_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git_in(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("lib.rs"), "pub fn answer() -> u64 {\n    42\n}\n").unwrap();
        git_in(dir, &["add", "-A"]);
        git_in(dir, &["commit", "-q", "-m", "init"]);
    }

    fn context_config(work: &Path, ctx_dir: &Path) -> RunConfig {
        RunConfig {
            vendor_id: "fake".to_string(),
            timeout: 30,
            max_steps: 10,
            cwd: Some(work.to_path_buf()),
            context: Some(ContextSettings { store_dir: ctx_dir.to_string_lossy().into_owned() }),
            ..RunConfig::default()
        }
    }

    /// The namespace store the step wrote to, read back the way contextctl's
    /// own tools read it: the same config the adapter derives from the flags.
    fn open_context(work: &Path, ctx_dir: &Path) -> (contextctl::store::NamespaceStore, contextctl::coding::CodingConfig) {
        let cfg = contextctl::coding::CodingConfig::new(
            work.to_str().unwrap(),
            ctx_dir.to_str().unwrap(),
        );
        let store = contextctl::coding::session::open_store(&cfg).unwrap();
        (store, cfg)
    }

    #[test]
    fn a_step_is_pinned_before_the_agent_runs_and_its_capture_names_the_exact_receipt() {
        let store = TempStore::new("ctx-pin-capture");
        let db_path = store.path();
        let work = store.dir().join("work");
        committed_repo(&work);
        let ctx_dir = store.dir().join("ctx");

        let mut db = Database::new();
        single_step_flow(&mut db, "ask", "what colour is the sky", "answer", None);
        echo_vendor(&mut db, "fake", "the sky is blue");
        let exec_id = db.flow_start("ask").unwrap();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &context_config(&work, &ctx_dir))
            .expect("an opted-in step runs once its context is pinned");
        assert!(db.flow_executions[&exec_id].state.done, "the step completed");

        // The capture holds two observations under the vendor that answered: the
        // delivered receipt first, then the reply the flow advanced on.
        let (ctx_store, cfg) = open_context(&work, &ctx_dir);
        let stream = contextctl::coding::session::open_stream(&ctx_store, &cfg).unwrap();
        let events = stream.read_events(1, stream.coverage().accepted);
        assert_eq!(events.len(), 2, "one receipt and one reply were captured");
        use contextctl::schema::Identifier as _;
        let observed: Vec<String> = events
            .iter()
            .map(|e| {
                assert_eq!(e.id.producer.as_str(), "fake", "captured under the vendor that answered");
                let payload: serde_json::Value =
                    serde_json::from_slice(e.payload.as_deref().expect("payload retained")).unwrap();
                assert_eq!(payload["step"], "only");
                payload["observation"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(observed[1], "the sky is blue", "the reply is captured verbatim");
        let receipt = observed[0]
            .strip_prefix("delivered receipt ")
            .expect("the first observation names the delivered receipt")
            .to_string();

        // The receipt resolves to the exact pin the step was given: the workspace
        // commit it was pinned to, and the step it was pinned for.
        let bytes = ctx_store
            .read_artifact(&contextctl::schema::Digest::new(receipt.clone()).unwrap())
            .unwrap()
            .expect("the receipt is retained");
        let context: contextctl::workctl::PinnedContext = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(context.step_id, "only");
        assert_eq!(context.commit, git_in(&work, &["rev-parse", "HEAD"]));
        contextctl::workctl::verify_receipt(
            &ctx_store,
            &contextctl::workctl::Pinned { context, receipt },
        )
        .expect("the captured receipt verifies against its retained bytes");
    }

    #[test]
    fn context_is_off_by_default_and_the_store_is_never_touched() {
        let store = TempStore::new("ctx-off");
        let db_path = store.path();
        let work = store.dir().join("work");
        committed_repo(&work);
        let ctx_dir = store.dir().join("ctx");

        let mut db = Database::new();
        single_step_flow(&mut db, "ask", "what colour is the sky", "answer", None);
        echo_vendor(&mut db, "fake", "the sky is blue");
        let exec_id = db.flow_start("ask").unwrap();
        let cfg = RunConfig { context: None, ..context_config(&work, &ctx_dir) };
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &cfg).unwrap();

        assert!(db.flow_executions[&exec_id].state.done);
        assert!(!ctx_dir.exists(), "no context store is created without the opt-in");
    }

    #[test]
    fn a_step_whose_context_cannot_be_pinned_is_refused_before_it_completes() {
        let store = TempStore::new("ctx-unpinned");
        let db_path = store.path();
        // Not a git repository: there is no workspace state to pin.
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctx_dir = store.dir().join("ctx");

        let mut db = Database::new();
        single_step_flow(&mut db, "ask", "what colour is the sky", "answer", None);
        echo_vendor(&mut db, "fake", "the sky is blue");
        let exec_id = db.flow_start("ask").unwrap();
        let err = flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &context_config(&work, &ctx_dir))
            .expect_err("a step with no pinnable context must not run");

        assert!(
            err.to_string().contains("was not run"),
            "the refusal says the step was not run: {err}"
        );
        let exec = &db.flow_executions[&exec_id];
        assert!(exec.state.executed.is_empty(), "no step was recorded as run");
        assert!(!exec.state.done);
    }
