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
            context: Some(ContextSettings {
                store_dir: ctx_dir.to_string_lossy().into_owned(),
                session_logs: Vec::new(),
            }),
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
        assert_eq!(events.len(), 3, "one receipt, one reply and one tool outcome were captured");
        use contextctl::schema::Identifier as _;
        let observed: Vec<String> = events
            .iter()
            .take(2)
            .map(|e| {
                assert_eq!(e.id.producer.as_str(), "fake", "captured under the vendor that answered");
                let payload: serde_json::Value =
                    serde_json::from_slice(e.payload.as_deref().expect("payload retained")).unwrap();
                assert_eq!(payload["step"], "only");
                payload["observation"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(observed[1], "the sky is blue", "the reply is captured verbatim");
        let outcome: serde_json::Value = serde_json::from_slice(events[2].payload.as_deref().unwrap()).unwrap();
        assert_eq!(outcome["kind"], "tool_outcome");
        assert_eq!(outcome["tool"], "vendor-call");
        assert!(outcome["outcome"].as_str().unwrap().starts_with("reply; recovered=false"));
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

    #[test]
    fn declared_session_logs_are_captured_after_the_reply_and_a_missing_one_is_recorded() {
        let store = TempStore::new("ctx-logs");
        let db_path = store.path();
        let work = store.dir().join("work");
        committed_repo(&work);
        let ctx_dir = store.dir().join("ctx");
        let log = store.dir().join("session.log");
        std::fs::write(&log, "tool: cargo test\nresult: ok\n").unwrap();
        let missing = store.dir().join("never-written.log");

        let mut db = Database::new();
        single_step_flow(&mut db, "ask", "what colour is the sky", "answer", None);
        echo_vendor(&mut db, "fake", "the sky is blue");
        let exec_id = db.flow_start("ask").unwrap();
        let cfg = RunConfig {
            context: Some(ContextSettings {
                store_dir: ctx_dir.to_string_lossy().into_owned(),
                session_logs: vec![log.clone(), missing.clone()],
            }),
            ..context_config(&work, &ctx_dir)
        };
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &cfg)
            .expect("a missing declared log is recorded, not a reason to refuse the step");
        assert!(db.flow_executions[&exec_id].state.done, "the step completed");

        // Delivery, reply, the present log, the missing log, then the vendor call's outcome.
        let (ctx_store, ctx_cfg) = open_context(&work, &ctx_dir);
        let stream = contextctl::coding::session::open_stream(&ctx_store, &ctx_cfg).unwrap();
        let events = stream.read_events(1, stream.coverage().accepted);
        assert_eq!(events.len(), 5, "{events:?}");
        let body = |i: usize| -> serde_json::Value {
            serde_json::from_slice(events[i].payload.as_deref().unwrap()).unwrap()
        };
        let present = events[2].payload.as_deref().unwrap();
        let header_end = present.iter().position(|b| *b == b'\n').unwrap();
        let header: serde_json::Value = serde_json::from_slice(&present[..header_end]).unwrap();
        assert_eq!(header["kind"], "session_log");
        assert_eq!(header["status"], "captured");
        assert_eq!(&present[header_end + 1..], b"tool: cargo test\nresult: ok\n");
        let gone: serde_json::Value = {
            let p = events[3].payload.as_deref().unwrap();
            let end = p.iter().position(|b| *b == b'\n').unwrap();
            serde_json::from_slice(&p[..end]).unwrap()
        };
        assert_eq!(gone["status"], "unreadable");
        assert_eq!(body(4)["kind"], "tool_outcome");
        use contextctl::schema::Identifier as _;
        assert!(events.iter().all(|e| e.id.producer.as_str() == "fake"));
    }

    /// A two-step flow with a fake echo vendor. The steps are separate
    /// executions of the prompt path, so each one hands the next its continuation.
    fn two_step_flow(db: &mut Database) {
        let yaml = "name: two\nsteps:\n  - id: first\n    prompt: \"one\"\n    expect: text\n    output: a\n    default: second\n  - id: second\n    prompt: \"two\"\n    expect: text\n    output: b\n";
        let flow = forge_flow::parse_flow_yaml(yaml).unwrap();
        db.register_flow("two", &flow.name, flow.vendor, yaml, flow.steps);
    }

    #[test]
    fn a_continuation_is_handed_once_and_the_next_one_carries_only_the_newer_tail() {
        let store = TempStore::new("ctx-continue");
        let work = store.dir().join("work");
        committed_repo(&work);
        let settings = ContextSettings {
            store_dir: store.dir().join("ctx").to_string_lossy().into_owned(),
            session_logs: Vec::new(),
        };
        // Nothing captured yet: there is nothing to hand on.
        assert!(continue_before_step(&settings, &work).unwrap().is_none());

        let pinned = pin_before_step(&settings, &work, "one").unwrap();
        capture_after_step(&settings, &work, &StepCapture { vendor: "fake", step_id: "one", pinned: &pinned, handed: None, reply: "alpha-marker", outcome: "reply" }).unwrap();
        let first = continue_before_step(&settings, &work).unwrap().unwrap();
        assert_eq!(first.prefix, 0, "no checkpoint existed, so the whole capture is handed");
        assert!(first.handoff.is_none());
        assert!(first.text.contains("alpha-marker"), "{}", first.text);

        // A step that never captured was never delivered, so the same events
        // are handed again rather than lost.
        let retry = continue_before_step(&settings, &work).unwrap().unwrap();
        assert_eq!(retry.text, first.text, "an undelivered hand-off is handed again");

        // The step that was handed `first` captures, which advances the checkpoint
        // through it. Only the next step's capture is the tail of the next hand-off.
        let pinned = pin_before_step(&settings, &work, "two").unwrap();
        capture_after_step(&settings, &work, &StepCapture { vendor: "other", step_id: "two", pinned: &pinned, handed: Some(&first), reply: "beta-marker", outcome: "reply" }).unwrap();
        let second = continue_before_step(&settings, &work).unwrap().unwrap();
        assert_eq!(second.prefix, first.boundary);
        let handoff = second.handoff.as_ref().expect("the checkpoint composed the handoff");
        assert!(handoff.tail_positions.iter().all(|p| *p > first.boundary), "{handoff:?}");
        assert!(second.text.contains("beta-marker"), "{}", second.text);
        assert!(second.text.contains("[other #"), "the vendor that answered is named");
        assert!(!second.text.contains("alpha-marker"), "{}", second.text);

        // The second step's own capture is the tail of the third hand-off, and
        // nothing it was handed is repeated.
        let pinned = pin_before_step(&settings, &work, "three").unwrap();
        capture_after_step(&settings, &work, &StepCapture { vendor: "fake", step_id: "three", pinned: &pinned, handed: Some(&second), reply: "gamma-marker", outcome: "reply" }).unwrap();
        let third = continue_before_step(&settings, &work).unwrap().unwrap();
        assert_eq!(third.prefix, second.boundary);
        assert!(third.text.contains("gamma-marker"), "{}", third.text);
        assert!(!third.text.contains("beta-marker"), "{}", third.text);
    }

    #[test]
    fn a_two_step_flow_advances_the_checkpoint_through_the_prior_step_before_the_next_runs() {
        let store = TempStore::new("ctx-two-step");
        let db_path = store.path();
        let work = store.dir().join("work");
        committed_repo(&work);
        let ctx_dir = store.dir().join("ctx");

        let mut db = Database::new();
        two_step_flow(&mut db);
        // A vendor that appends each prompt it is sent to a file, then replies.
        let prompts = store.dir().join("prompts.txt");
        db.vendor_register(
            "fake",
            "sh",
            vec![
                "-c".to_string(),
                format!("cat >> '{}'; printf '\\n@@END@@\\n' >> '{}'; printf 'the sky is blue'", prompts.display(), prompts.display()),
            ],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        let exec_id = db.flow_start("two").unwrap();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &context_config(&work, &ctx_dir))
            .expect("both steps run with a continuation handed to the second");
        assert!(db.flow_executions[&exec_id].state.done, "the flow completed");

        // Step one captured 3 events. Step two's capture checkpoints through what it
        // was handed, which covers them,
        // so the checkpoint sits at 3 and step two's own 3 events are the tail
        // for whatever runs next.
        let (ctx_store, cfg) = open_context(&work, &ctx_dir);
        let stream = contextctl::coding::session::open_stream(&ctx_store, &cfg).unwrap();
        assert_eq!(stream.coverage().accepted, 6);
        let checkpoint = contextctl::compaction::load_checkpoint(&ctx_store, &cfg.stream)
            .unwrap()
            .expect("a checkpoint was taken before the second step");
        assert_eq!(checkpoint.prefix, 3);

        // The first step was handed only its own prompt. The second was handed
        // the first step's captured reply in front of its own prompt.
        let sent = std::fs::read_to_string(&prompts).unwrap();
        let sections: Vec<&str> = sent.split("@@END@@").collect();
        assert!(sections[0].contains("one") && !sections[0].contains("sky is blue"), "{sent}");
        assert!(sections[1].contains(r#""observation":"the sky is blue""#), "{sent}");
        assert!(sections[1].trim_end().ends_with("two"), "{sent}");
    }

    /// The flow is interrupted when its second step's vendor fails after the
    /// step was handed its continuation. The flow resumes on another vendor.
    /// The retry must receive exactly the same continuation, the first vendor's
    /// failed attempt must capture nothing, and the stream must hold each
    /// captured event once.
    #[test]
    fn an_interrupted_flow_resumes_on_another_vendor_and_the_same_continuation_is_handed_once() {
        let store = TempStore::new("ctx-interrupt");
        let db_path = store.path();
        let work = store.dir().join("work");
        committed_repo(&work);
        let ctx_dir = store.dir().join("ctx");
        let fake_prompts = store.dir().join("fake-prompts.txt");
        let other_prompts = store.dir().join("other-prompts.txt");
        let calls = store.dir().join("fake-calls.txt");

        let mut db = Database::new();
        two_step_flow(&mut db);
        // `fake` answers its first call and fails every call after it. Each
        // prompt it is sent is recorded, so attempts can be compared.
        db.vendor_register(
            "fake",
            "sh",
            vec![
                "-c".to_string(),
                format!(
                    "tee -a '{p}' > /dev/null; printf '\\n@@END@@\\n' >> '{p}'; n=$(cat '{c}' 2>/dev/null || echo 0); echo $((n+1)) > '{c}'; if [ \"$n\" -ge 1 ]; then echo 'vendor down' >&2; exit 3; fi; printf 'the sky is blue'",
                    p = fake_prompts.display(),
                    c = calls.display(),
                ),
            ],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        db.vendor_register(
            "other",
            "sh",
            vec![
                "-c".to_string(),
                format!("tee -a '{p}' > /dev/null; printf '\\n@@END@@\\n' >> '{p}'; printf 'the grass is green'", p = other_prompts.display()),
            ],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();

        let exec_id = db.flow_start("two").unwrap();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &context_config(&work, &ctx_dir))
            .expect_err("the second step's vendor is down, so the flow is interrupted");
        assert!(!db.flow_executions[&exec_id].state.done);
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 1, "only the first step completed");

        // Resume on another vendor.
        let mut resume = context_config(&work, &ctx_dir);
        resume.vendor_id = "other".to_string();
        flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &resume)
            .expect("the interrupted step resumes on the other vendor");
        assert!(db.flow_executions[&exec_id].state.done, "the flow completed on resume");

        // `fake` got step one, then step two twice: the failover retried the
        // failing vendor. Every attempt of step two, and the retry on `other`,
        // was handed the same text before the same prompt.
        let fake_sent = std::fs::read_to_string(&fake_prompts).unwrap();
        let fake_sections: Vec<&str> = fake_sent.split("@@END@@").collect();
        let other_sent = std::fs::read_to_string(&other_prompts).unwrap();
        let other_sections: Vec<&str> = other_sent.split("@@END@@").collect();
        assert_eq!(fake_sections.len() - 1, 3, "fake saw step one and two failed attempts: {fake_sent}");
        assert_eq!(other_sections.len() - 1, 1, "other saw the retry once: {other_sent}");
        assert!(fake_sections[1].contains(r#""observation":"the sky is blue""#), "{fake_sent}");
        assert_eq!(fake_sections[1].trim(), fake_sections[2].trim(), "a failed attempt is handed the same text again");
        assert_eq!(
            fake_sections[1].trim(),
            other_sections[0].trim(),
            "the retry is handed exactly the continuation the failed attempt was handed"
        );

        // Capture accounting: step one's three events under `fake`, then step
        // two's three under `other`. The failed attempt captured nothing.
        let (ctx_store, cfg) = open_context(&work, &ctx_dir);
        let stream = contextctl::coding::session::open_stream(&ctx_store, &cfg).unwrap();
        assert_eq!(stream.coverage().accepted, 6, "each captured event is in the stream once");
        let events = stream.read_events(1, 6);
        use contextctl::schema::Identifier as _;
        let producers: Vec<&str> = events.iter().map(|e| e.id.producer.as_str()).collect();
        assert_eq!(producers, ["fake", "fake", "fake", "other", "other", "other"]);
        let checkpoint = contextctl::compaction::load_checkpoint(&ctx_store, &cfg.stream)
            .unwrap()
            .expect("the retry's capture advanced the checkpoint through what it was handed");
        assert_eq!(checkpoint.prefix, 3);
    }

    /// A step whose context cannot be pinned never runs, and its vendor is never
    /// asked. The vendor records each call, so a call here would show.
    #[test]
    fn a_required_pin_that_is_unavailable_refuses_the_step_and_the_vendor_is_never_called() {
        let store = TempStore::new("ctx-required-pin");
        let db_path = store.path();
        // Not a git repository: the workspace state a pin requires does not exist.
        let work = store.dir().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctx_dir = store.dir().join("ctx");
        let called = store.dir().join("called.txt");

        let mut db = Database::new();
        two_step_flow(&mut db);
        db.vendor_register(
            "fake",
            "sh",
            vec!["-c".to_string(), format!("cat > /dev/null; echo called >> '{}'; printf 'the sky is blue'", called.display())],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        let exec_id = db.flow_start("two").unwrap();
        let err = flow_engine::run_flow_to_completion(&mut db, &db_path, &exec_id, &exec_id, &context_config(&work, &ctx_dir))
            .expect_err("a step with no pinnable context must not run");
        assert!(err.to_string().contains("was not run"), "{err}");
        assert!(!called.exists(), "the vendor was never asked");
        assert!(db.flow_executions[&exec_id].state.executed.is_empty());
    }
