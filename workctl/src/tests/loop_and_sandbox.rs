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

    // --- Sandbox enforcement ---

    fn docker_sandbox(image: &str) -> forge_core::SandboxConfig {
        forge_core::SandboxConfig {
            image: image.into(),
            ..forge_core::SandboxConfig::default()
        }
    }

    /// The core guarantee: with no image configured, an agent does not run.
    #[test]
    fn agents_refuse_to_run_unconfined_by_default() {
        let db = Database::new();
        assert!(!db.sandbox.is_configured());
        let err = sandbox_for(&db, Some(&PathBuf::from("/tmp")), false).unwrap_err();
        assert!(err.contains("no sandbox configured"), "got: {}", err);
        assert!(
            err.contains("--no-sandbox"),
            "the escape hatch must be discoverable: {}",
            err
        );
    }

    #[test]
    fn unconfined_runs_require_an_explicit_opt_out() {
        let db = Database::new();
        assert_eq!(
            sandbox_for(&db, Some(&PathBuf::from("/tmp")), true).unwrap(),
            None
        );
    }

    /// `sandboxed-cli-login`, wired: the claude vendor's sandbox gets the
    /// login mounted read-only into a private HOME, a missing login fails
    /// before work, and a harness with no profile is untouched.
    #[test]
    fn the_claude_vendor_runs_under_its_cli_login_profile() {
        let home = std::env::temp_dir().join(format!("workctl-login-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let config = docker_sandbox("agent:1");

        let err = login_sandbox_config_in(&config, "claude", &home).unwrap_err();
        assert!(err.contains("login not found"), "got: {}", err);
        assert!(err.contains("/login"), "must say what to do: {}", err);

        std::fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"expiresAt":99999999999999}}"#,
        )
        .unwrap();
        let scoped = login_sandbox_config_in(&config, "claude", &home).unwrap();
        let joined = scoped.docker_args.join(" ");
        assert!(joined.contains(".credentials.json:ro"), "got: {}", joined);
        assert!(joined.contains("HOME="), "got: {}", joined);

        // Codex has its own profile: with no auth.json it is refused by name.
        let err = login_sandbox_config_in(&config, "codex", &home).unwrap_err();
        assert!(err.contains("auth.json"), "got: {}", err);

        let untouched = login_sandbox_config_in(&config, "opencode", &home).unwrap();
        assert_eq!(untouched.docker_args, config.docker_args);
    }


    /// A sandbox confines a directory, so there must be one to confine.
    #[test]
    fn a_configured_sandbox_needs_a_working_directory() {
        let mut db = Database::new();
        db.sandbox = docker_sandbox("agent:1");
        let err = sandbox_for(&db, None, false).unwrap_err();
        assert!(
            err.contains("--no-worktree cannot be sandboxed"),
            "got: {}",
            err
        );
    }

    /// Build a git repo with a worktree, and return (repo, worktree).
    fn repo_with_worktree(name: &str) -> (PathBuf, PathBuf) {
        let root = { sweep_dead_scratch_dirs_50b80272(); std::env::temp_dir() }.join(format!("{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}: {}",
                script,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t",
        );
        run(&repo, "echo x > f.txt && git add -A && git commit -qm init");
        run(&repo, "git worktree add -q ../wt -b feature/x main");
        (repo.clone(), root.join("wt"))
    }

    /// Volume specs as (source, destination, options).
    fn mounts_of(argv: &[String]) -> Vec<(String, String, String)> {
        argv.windows(2)
            .filter(|w| w[0] == "-v")
            .map(|w| {
                let parts: Vec<&str> = w[1].split(':').collect();
                (
                    parts[0].to_string(),
                    parts.get(1).copied().unwrap_or_default().to_string(),
                    parts.get(2).copied().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    /// Criterion 1, at the level `cargo test` can check: nothing in the argv
    /// gives the container write access to the repository's shared git
    /// directory. Everything writable is inside the per-run scratch tree.
    #[test]
    fn the_shared_git_directory_is_never_mounted_writable() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-wrapper-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let common = repo
            .canonicalize()
            .unwrap()
            .join(".git")
            .display()
            .to_string();
        let scratch = format!("{}/{}/", common, SCRATCH_DIR);

        for (src, dst, opts) in mounts_of(&argv) {
            let writable = opts != "ro";
            let real_git = src == common
                || (src.starts_with(&format!("{}/", common)) && !src.starts_with(&scratch));
            assert!(
                !(writable && real_git),
                "{} is mounted writable at {} ({:?})",
                src,
                dst,
                opts
            );
        }
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 3: the container still gets a usable git directory at the
    /// shared directory's own path, but it is the scratch shadow, and the real
    /// object database only ever appears read-only and under another name.
    #[test]
    fn the_container_gets_a_shadow_git_dir_and_read_only_objects() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-shadow-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let common = repo
            .canonicalize()
            .unwrap()
            .join(".git")
            .display()
            .to_string();
        let mounts = mounts_of(&argv);

        let wt_real = wt.canonicalize().unwrap().display().to_string();
        assert!(
            mounts
                .iter()
                .any(|(s, d, o)| *s == wt_real && *d == wt_real && o.is_empty()),
            "the worktree must still be writable: {:?}",
            mounts
        );
        let shadow = mounts
            .iter()
            .find(|(_, d, _)| *d == common)
            .unwrap_or_else(|| panic!("nothing mounted at {}: {:?}", common, mounts));
        assert_eq!(shadow.2, "ro", "the shadow git dir must be read-only");
        assert!(
            shadow.0.contains(SCRATCH_DIR),
            "the shadow must come from the scratch tree, got {}",
            shadow.0
        );
        // Objects, refs, logs and this worktree's own metadata are the four
        // places git writes when it commits; each is scratch, nested over the
        // read-only shadow.
        for sub in ["objects", "refs", "logs", "worktrees/wt"] {
            let dst = format!("{}/{}", common, sub);
            let m = mounts
                .iter()
                .find(|(_, d, _)| *d == dst)
                .unwrap_or_else(|| panic!("nothing mounted at {}: {:?}", dst, mounts));
            assert!(m.2.is_empty(), "{} must be writable, got {:?}", dst, m.2);
            assert!(
                m.0.contains(SCRATCH_DIR),
                "{} must come from the scratch tree, got {}",
                dst,
                m.0
            );
        }
        // Nothing is mounted at the config or hooks paths, so they can only be
        // the read-only files the shadow was built with.
        for sub in ["config", "hooks", "packed-refs", "worktrees"] {
            let dst = format!("{}/{}", common, sub);
            assert!(
                !mounts.iter().any(|(_, d, _)| *d == dst),
                "{} must stay part of the read-only shadow: {:?}",
                dst,
                mounts
            );
        }
        // History still reads, through a read-only view at a path of its own.
        assert!(
            mounts
                .iter()
                .any(|(s, d, o)| *s == format!("{}/objects", common)
                    && d == BASE_OBJECTS_MOUNT
                    && o == "ro"),
            "the real object database must be readable: {:?}",
            mounts
        );
        assert_eq!(argv[0], "docker");
        assert_eq!(argv.last().unwrap(), forge_agent::CMD_PLACEHOLDER);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The main checkout keeps HEAD, the index and lock files in the shared git
    /// directory itself, so there is no way to hand it a read-only shadow and
    /// still let it commit. Refusing beats quietly mounting the real thing.
    #[test]
    fn the_main_checkout_cannot_be_isolated_and_says_so() {
        let (repo, _wt) = repo_with_worktree("workctl-sandbox-mainrepo-test");
        let err = docker_wrapper(&docker_sandbox("agent:1"), &repo).unwrap_err();
        assert!(
            err.contains("not a linked worktree") && err.contains("workctl work"),
            "got: {}",
            err
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 4: no opt-in, no network. Docker's own default is a bridge
    /// with full egress, and the agent holds whatever credentials were
    /// forwarded to it.
    #[test]
    fn the_network_defaults_to_none() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-network-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        assert!(
            argv.contains(&"--network=none".to_string()),
            "no network default: {:?}",
            argv
        );

        let opted_in = forge_core::SandboxConfig {
            image: "agent:1".into(),
            network: "bridge".into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&opted_in, &wt).unwrap();
        assert!(argv.contains(&"--network=bridge".to_string()), "{:?}", argv);
        assert!(!argv.contains(&"--network=none".to_string()), "{:?}", argv);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// An operator who names the flag themselves gets exactly that and no
    /// argument about it — but they have to name it.
    #[test]
    fn an_explicit_network_flag_is_not_overridden() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-netflag-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--network=host".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert_eq!(
            argv.iter().filter(|a| a.starts_with("--network")).count(),
            1,
            "the caller's --network must stand alone: {:?}",
            argv
        );
        assert!(argv.contains(&"--network=host".to_string()));
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 5: a container with no limits can take the host down without
    /// ever escaping it.
    #[test]
    fn cpu_memory_and_pid_limits_are_applied_by_default() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-limits-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        for expected in [
            format!("--cpus={}", DEFAULT_SANDBOX_CPUS),
            format!("--memory={}", DEFAULT_SANDBOX_MEMORY),
            // Without this the memory limit is a suggestion the container
            // swaps past.
            format!("--memory-swap={}", DEFAULT_SANDBOX_MEMORY),
            format!("--pids-limit={}", DEFAULT_SANDBOX_PIDS),
            "--cap-drop=ALL".to_string(),
            "--security-opt=no-new-privileges".to_string(),
        ] {
            assert!(argv.contains(&expected), "missing {}: {:?}", expected, argv);
        }
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let cpus_at = argv.iter().position(|a| a.starts_with("--cpus=")).unwrap();
        assert!(
            cpus_at < image_at,
            "flags must precede the image: {:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `agent-container-reaps-zombies`: pid 1 in the agent container is the
    /// vendor CLI, which does not reap the orphans the kernel reparents onto
    /// it — measured 2026-10-20, two `cargo test` subsets left about 460
    /// zombie `git` processes behind and the next `cargo test --workspace`
    /// could not spawn a thread. The agent container therefore runs under an
    /// init, and under a pid ceiling sized for a workspace test run rather
    /// than docker's own 512.
    #[test]
    fn the_agent_container_runs_under_an_init_and_a_workspace_sized_pid_ceiling() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-init-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let init_at = argv
            .iter()
            .position(|a| a == "--init")
            .unwrap_or_else(|| panic!("the agent container has no reaper: {:?}", argv));
        assert!(init_at < image_at, "flags must precede the image: {:?}", argv);
        assert_eq!(DEFAULT_SANDBOX_PIDS, "4096");
        assert!(
            argv.contains(&format!("--pids-limit={}", DEFAULT_SANDBOX_PIDS)),
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The operator can still say what the ceiling is, and `--arg=--init=false`
    /// is the one way to give the reaper up — which is what the sandbox
    /// crate's defeat test uses to reproduce the zombies.
    #[test]
    fn a_configured_pid_ceiling_wins_and_the_reaper_can_be_given_up_explicitly() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-initcfg-test");
        let mut config = docker_sandbox("agent:1");
        config.pids = "1024".into();
        config.docker_args = vec!["--init=false".into()];
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(argv.contains(&"--pids-limit=1024".to_string()), "{:?}", argv);
        assert!(
            !argv.contains(&format!("--pids-limit={}", DEFAULT_SANDBOX_PIDS)),
            "the operator's ceiling was overridden: {:?}",
            argv
        );
        assert!(!argv.contains(&"--init".to_string()), "{:?}", argv);
        assert!(argv.contains(&"--init=false".to_string()), "{:?}", argv);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn configured_limits_replace_the_defaults() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-limitcfg-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            cpus: "1".into(),
            memory: "512m".into(),
            pids: "64".into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        for expected in [
            "--cpus=1",
            "--memory=512m",
            "--memory-swap=512m",
            "--pids-limit=64",
        ] {
            assert!(
                argv.contains(&expected.to_string()),
                "missing {}: {:?}",
                expected,
                argv
            );
        }
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `unlimited` is the discoverable way to say "no limit", which is what
    /// lets an empty value mean "use the default" — so an install that predates
    /// this gets limits rather than keeping its unlimited container.
    #[test]
    fn unlimited_is_the_explicit_way_to_drop_a_limit() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-unlimited-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            memory: SANDBOX_UNLIMITED.into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            !argv.iter().any(|a| a.starts_with("--memory")),
            "an unlimited memory setting must emit no flag: {:?}",
            argv
        );
        // The other two are untouched by it.
        assert!(argv.iter().any(|a| a.starts_with("--cpus=")), "{:?}", argv);
        assert!(
            argv.iter().any(|a| a.starts_with("--pids-limit=")),
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn an_explicit_limit_flag_is_not_overridden() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-limitflag-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--memory".into(), "1g".into(), "--pids-limit=8".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            !argv.iter().any(|a| a.starts_with("--memory=")),
            "the caller's --memory must stand alone: {:?}",
            argv
        );
        assert_eq!(
            argv.iter()
                .filter(|a| a.starts_with("--pids-limit"))
                .count(),
            1,
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The shadow config is written from a template with a whitelist, so a
    /// remote, a credential helper or a hooks path in the real config does not
    /// reach the container — and neither does a key nobody thought of.
    #[test]
    fn the_shadow_config_carries_no_remote_and_no_hooks_path() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-config-test");
        let common = repo.canonicalize().unwrap().join(".git");
        std::fs::write(
            common.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\
             \thooksPath = /evil/hooks\n\tsshCommand = /evil/ssh\n\
             [remote \"origin\"]\n\turl = https://example.invalid/x.git\n\
             [credential]\n\thelper = store\n\
             [extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();

        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let shadow = std::fs::read_to_string(iso.shadow().join("config")).unwrap();

        for banned in [
            "/evil/hooks",
            "/evil/ssh",
            "remote",
            "example.invalid",
            "credential",
            "worktreeConfig",
        ] {
            assert!(
                !shadow.contains(banned),
                "{:?} reached the container:\n{}",
                banned,
                shadow
            );
        }
        assert!(shadow.contains("repositoryformatversion = 0"), "{}", shadow);
        assert!(shadow.contains("filemode = true"), "{}", shadow);
        assert!(
            shadow.contains(&format!("hooksPath = {}", NO_HOOKS_PATH)),
            "{}",
            shadow
        );
        // Hooks exists and is empty, so even a git that ignores hooksPath finds
        // nothing to run.
        let hooks = iso.shadow().join("hooks");
        assert!(hooks.is_dir());
        assert_eq!(std::fs::read_dir(&hooks).unwrap().count(), 0);
        // The per-worktree copy never carries the file that would make
        // `extensions.worktreeConfig` dangerous.
        assert!(!iso
            .shadow()
            .join("worktrees")
            .join(&iso.name)
            .join("config.worktree")
            .exists());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Trunk is visible to the container as a value it can read, in a file it
    /// cannot write, and the objects it names are reachable read-only.
    #[test]
    fn the_shadow_shows_trunk_without_offering_it() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-refs-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();

        let packed = std::fs::read_to_string(iso.shadow().join("packed-refs")).unwrap();
        assert!(
            packed.contains("refs/heads/main") && packed.contains("refs/heads/feature/x"),
            "the snapshot should carry every ref:\n{}",
            packed
        );
        // Loose refs start empty: whatever the agent writes there is its own.
        assert_eq!(
            std::fs::read_dir(iso.shadow().join("refs"))
                .unwrap()
                .count(),
            0
        );
        // And the objects are borrowed, not copied.
        let alternates =
            std::fs::read_to_string(iso.shadow().join("objects").join("info").join("alternates"))
                .unwrap();
        assert_eq!(alternates.trim(), BASE_OBJECTS_MOUNT);
        assert_eq!(
            std::fs::read_dir(iso.shadow().join("objects"))
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name() != "info")
                .count(),
            0,
            "the scratch object store starts empty"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 2, without docker: a commit made in the scratch store is
    /// fetched back, verified, and moves exactly the branch the worktree was
    /// on. This is the only path by which anything an agent does reaches the
    /// real repository.
    #[test]
    fn a_commit_made_in_the_scratch_store_is_imported() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-import-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();
        let main_before = git_rev(&iso.worktree, "refs/heads/main").unwrap();

        commit_in_shadow(&iso, "sandboxed.txt", "hello");
        let in_shadow =
            git_rev_in_gitdir(&iso.shadow().display().to_string(), "refs/heads/feature/x").unwrap();
        assert_ne!(in_shadow, before, "the scratch commit must exist");
        // It is not in the real repository yet: the scratch store is the only
        // place those objects live. `cat-file -e`, not `rev-parse`, because
        // rev-parse hands a full hex sha straight back without ever asking the
        // object database whether it holds it.
        assert!(git_ok(&iso.worktree, &["cat-file", "-e", &in_shadow]).is_err());

        import_sandbox_work(Path::new(&iso.worktree)).expect("the import must report success");

        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            in_shadow,
            "the branch should have been moved to the imported commit"
        );
        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/main").unwrap(),
            main_before,
            "no other ref may move"
        );
        assert_eq!(
            git_ok(&iso.worktree, &["show", "HEAD:sandboxed.txt"]).unwrap(),
            "hello"
        );
        // The staging ref is not left behind on success.
        assert!(git_rev(&iso.worktree, &import_ref(&iso.name)).is_err());
        git_ok(
            &repo.display().to_string(),
            &["fsck", "--strict", "--no-progress"],
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A flow runs the agent once per step against the *same* prepared
    /// sandbox, and imports after each one. The second import has to succeed
    /// too — the first one moved the branch, so a compare-and-swap still
    /// holding the pre-run value would refuse everything after step one.
    #[test]
    fn every_step_of_a_flow_imports_not_just_the_first() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-steps-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let shadow = iso.shadow().display().to_string();

        commit_in_shadow(&iso, "step-one.txt", "one");
        import_sandbox_work(Path::new(&iso.worktree)).expect("step one must import");
        let after_one = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();

        commit_in_shadow(&iso, "step-two.txt", "two");
        let second = git_rev_in_gitdir(&shadow, "refs/heads/feature/x").unwrap();
        assert_ne!(second, after_one, "the second step must have committed");
        import_sandbox_work(Path::new(&iso.worktree)).expect("step two must import");

        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            second,
            "the second step's commit never reached the repository"
        );
        assert_eq!(
            git_ok(&iso.worktree, &["show", "HEAD:step-one.txt"]).unwrap(),
            "one",
            "the first step's work should still be there"
        );
        // And nothing was left staged behind either import.
        assert!(git_rev(&iso.worktree, &import_ref(&iso.name)).is_err());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Anything that is not a fast-forward of the branch as the host last saw
    /// it is a thing to look at, not a thing to apply.
    #[test]
    fn a_rewritten_history_is_refused_and_kept_for_inspection() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-rewrite-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();

        // An orphan commit: valid objects, no ancestry with the branch.
        let shadow = iso.shadow().display().to_string();
        act_as_the_container(&iso);
        let blob = shadow_git(&iso, &["hash-object", "-w", "--stdin"], Some("x\n"));
        let tree = shadow_git(
            &iso,
            &["mktree"],
            Some(&format!("100644 blob {}\tf.txt\n", blob)),
        );
        let orphan = shadow_git(&iso, &["commit-tree", &tree, "-m", "rewritten"], None);
        shadow_git(&iso, &["update-ref", "refs/heads/feature/x", &orphan], None);
        assert_ne!(
            git_rev_in_gitdir(&shadow, "refs/heads/feature/x").unwrap(),
            before
        );

        let imported = import_sandbox_work(Path::new(&iso.worktree));

        // And the refusal is the run's answer, not a note in the log: the
        // worktree does not contain the agent's work, so a caller that carries
        // on syncs a branch that never moved and calls the step a success.
        let why = imported.expect_err("a refused import must be reported as one");
        assert!(why.contains("does not descend from"), "got: {}", why);
        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            before,
            "a non-fast-forward must not move the branch"
        );
        assert_eq!(
            git_rev(&iso.worktree, &import_ref(&iso.name)).unwrap(),
            orphan,
            "the refused work must stay inspectable"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `<worktree>/.git` says which git directory this worktree belongs to,
    /// and every host-side git command trusts it. It sits inside the writable
    /// worktree mount, so it is pinned read-only rather than checked after the
    /// fact — a retarget the host only notices afterwards has already decided
    /// where the host's next `git -C <worktree>` went.
    #[test]
    fn the_worktrees_gitfile_is_pinned_read_only() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-gitfile-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let gitfile = format!("{}/.git", wt.canonicalize().unwrap().display());
        assert!(
            mounts_of(&argv)
                .iter()
                .any(|(s, d, o)| *s == gitfile && *d == gitfile && o == "ro"),
            "the gitfile must be read-only: {:?}",
            mounts_of(&argv)
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// And if it changed anyway — from outside the container, or because the
    /// mount was overridden — the import puts it back before it runs a single
    /// git command through it.
    #[test]
    fn a_changed_gitfile_is_restored_before_the_import_trusts_it() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-gitfile2-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let gitfile = Path::new(&iso.worktree).join(".git");
        let original = std::fs::read_to_string(&gitfile).unwrap();

        // Pointed at the main checkout's git directory, which is what would
        // make a host-side `git -C <worktree>` move the wrong ref.
        std::fs::write(&gitfile, format!("gitdir: {}\n", iso.common)).unwrap();
        import_sandbox_work(Path::new(&iso.worktree)).expect("the import must report success");

        assert_eq!(std::fs::read_to_string(&gitfile).unwrap(), original);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A step that changed nothing must not move anything either — the import
    /// runs after every invocation, so its no-op has to be a real no-op.
    #[test]
    fn an_import_with_nothing_new_leaves_the_repository_alone() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-noop-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_ok(
            &iso.worktree,
            &["for-each-ref", "--format=%(objectname) %(refname)"],
        )
        .unwrap();

        import_sandbox_work(Path::new(&iso.worktree)).expect("a no-op import still succeeds");

        assert_eq!(
            git_ok(
                &iso.worktree,
                &["for-each-ref", "--format=%(objectname) %(refname)"]
            )
            .unwrap(),
            before
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Run a shell script somewhere, failing the test with what it said.
    fn sh_in(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The scratch object store is the one directory a confined agent can
    /// write that the *host* then writes into as well. `fs::write` follows a
    /// symlink, so replacing one file in it with a link to anything the
    /// invoking user can write turned the import's own sanitising step into an
    /// arbitrary overwrite of that file.
    #[test]
    fn a_symlink_in_the_scratch_store_cannot_redirect_a_host_write() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-symlink-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();

        // Exactly what an agent can do from inside the container: the file is
        // on the read-write objects mount.
        let alternates = iso.shadow().join("objects").join("info").join("alternates");
        let target = Path::new(&iso.common).join("config");
        let before = std::fs::read_to_string(&target).unwrap();
        std::fs::remove_file(&alternates).unwrap();
        std::os::unix::fs::symlink(&target, &alternates).unwrap();

        iso.sanitize_for_import().unwrap();

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            before,
            "the host wrote through the agent's symlink into the repository's own config"
        );
        assert!(
            !alternates
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link is still there, so the next write would follow it"
        );
        assert_eq!(
            std::fs::read_to_string(&alternates).unwrap().trim(),
            format!("{}/objects", iso.common)
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The same, one level up: a *directory* on the way to the file is enough,
    /// and there is no honest reason for one to be a link, so the import
    /// refuses rather than repairing it.
    #[test]
    fn a_symlinked_directory_in_the_scratch_store_refuses_the_import() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-symlinkdir-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();

        let info = iso.shadow().join("objects").join("info");
        let elsewhere = iso.scratch.join("attacker-owned");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::remove_dir_all(&info).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &info).unwrap();

        let err = iso.sanitize_for_import().unwrap_err();
        assert!(err.contains("is not a directory"), "got: {}", err);
        assert!(
            !elsewhere.join("alternates").exists(),
            "the write followed the link anyway"
        );
        // And the import as a whole stops there rather than carrying on.
        let report = import_and_report(&iso).0.join("\n");
        assert!(report.contains("is not a directory"), "got: {}", report);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// docker takes `--network none` as two arguments as readily as
    /// `--network=none`, and reading only the second spelling made the harness
    /// unable to name the mode it was about to run with — which skipped the
    /// credential refusal and printed a placeholder in the banner.
    #[test]
    fn a_network_given_as_two_arguments_is_still_read() {
        let two = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--network".into(), "none".into()],
            ..forge_core::SandboxConfig::default()
        };
        assert_eq!(effective_network(&two), "none");
        assert!(
            sandbox_summary(&two).starts_with("network none,"),
            "got: {}",
            sandbox_summary(&two)
        );

        let one = forge_core::SandboxConfig {
            docker_args: vec!["--net=host".into()],
            ..two.clone()
        };
        assert_eq!(effective_network(&one), "host");
        assert_eq!(
            effective_network(&forge_core::SandboxConfig::default()),
            "none"
        );
    }

    /// …and the refusal that makes an operator choose between a credential and
    /// a network has to see that value too.
    #[test]
    fn a_credential_with_a_two_argument_no_network_is_refused_as_well() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            SandboxCommands::Set {
                image: "agent:1".into(),
                docker_args: vec!["--network".into(), "none".into()],
                env: vec!["ANTHROPIC_API_KEY".into()],
                network: None,
                cpus: None,
                memory: None,
                pids: None,
                nested_containers: false,
                egress_hosts: Vec::new(),
                cargo_registry: false,
            },
        )
        .is_dirty();
        assert!(
            !dirty,
            "the pair must be refused however the flag is spelled"
        );
        assert!(!db.sandbox.is_configured());

        // And the note never claims a network the container will not have.
        let stranded = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--network".into(), "none".into()],
            env: vec!["ANTHROPIC_API_KEY".into()],
            ..forge_core::SandboxConfig::default()
        };
        let note = credential_exposure_note(&stranded).join("\n");
        assert!(note.contains("no network"), "got: {}", note);
        assert!(!note.contains("(set with --arg)"), "got: {}", note);
    }

    /// `workctl sandbox set --nested-containers` (`sandbox-docker-in-docker`)
    /// is the agent-sandbox path's own opt-in — the operator's own local
    /// config, not something a committed file could request, since there is
    /// no untrusted-author trust boundary for the agent sandbox the way
    /// there is for a `ci.capabilities` step. Confirm it reaches
    /// `db.sandbox` and is visible in the printed summary.
    #[test]
    fn sandbox_set_nested_containers_flows_to_the_stored_config_and_summary() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            SandboxCommands::Set {
                image: "agent:1".into(),
                docker_args: Vec::new(),
                env: Vec::new(),
                network: None,
                cpus: None,
                memory: None,
                pids: None,
                nested_containers: true,
                egress_hosts: Vec::new(),
                cargo_registry: false,
            },
        )
        .is_dirty();
        assert!(dirty);
        assert!(db.sandbox.nested_containers);
        let summary = sandbox_summary(&db.sandbox);
        assert!(summary.contains("nested containers"), "{}", summary);
        assert!(summary.contains("GRANTED"), "{}", summary);
    }

    /// `--cap-drop=ALL --cap-add=SYS_PTRACE` is docker's own idiom for "one
    /// capability". Reading the `--cap-add` as a request for docker's default
    /// set of fourteen answers a narrower question with a wider answer.
    #[test]
    fn adding_one_capability_does_not_restore_dockers_default_set() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-capadd-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--cap-add=SYS_PTRACE".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            argv.contains(&"--cap-drop=ALL".to_string()),
            "one added capability dropped the whole default: {:?}",
            argv
        );
        assert!(
            argv.contains(&"--cap-add=SYS_PTRACE".to_string()),
            "{:?}",
            argv
        );

        // An operator who names --cap-drop themselves still gets theirs alone.
        let theirs = forge_core::SandboxConfig {
            docker_args: vec!["--cap-drop=NET_RAW".into()],
            ..config
        };
        let argv = docker_wrapper(&theirs, &wt).unwrap();
        assert!(!argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A seccomp profile is itself a hardening choice and composes with
    /// `no-new-privileges`; only naming that option suppresses it.
    #[test]
    fn another_security_option_does_not_drop_no_new_privileges() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-secopt-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--security-opt".into(), "seccomp=/etc/profile.json".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert!(
            argv.contains(&"--security-opt=no-new-privileges".to_string()),
            "a seccomp profile silently dropped it: {:?}",
            argv
        );

        let theirs = forge_core::SandboxConfig {
            docker_args: vec!["--security-opt=no-new-privileges:false".into()],
            ..config
        };
        let argv = docker_wrapper(&theirs, &wt).unwrap();
        assert_eq!(
            argv.iter()
                .filter(|a| a.contains("no-new-privileges"))
                .count(),
            1,
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A memory ceiling with no swap ceiling is a suggestion the container
    /// swaps past — whichever of the two set the ceiling.
    #[test]
    fn an_operators_memory_limit_still_gets_a_swap_ceiling() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-swap-test");
        for args in [
            vec!["--memory=64m".to_string()],
            vec!["--memory".to_string(), "64m".to_string()],
            vec!["-m".to_string(), "64m".to_string()],
        ] {
            let config = forge_core::SandboxConfig {
                image: "agent:1".into(),
                docker_args: args.clone(),
                ..forge_core::SandboxConfig::default()
            };
            let argv = docker_wrapper(&config, &wt).unwrap();
            assert!(
                argv.contains(&"--memory-swap=64m".to_string()),
                "{:?} left the limit swappable: {:?}",
                args,
                argv
            );
            assert!(
                !argv.contains(&format!("--memory={}", DEFAULT_SANDBOX_MEMORY)),
                "the operator's limit was overridden: {:?}",
                argv
            );
        }
        // And an operator who names the swap ceiling keeps theirs.
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--memory=64m".into(), "--memory-swap=128m".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert_eq!(
            argv.iter()
                .filter(|a| a.starts_with("--memory-swap"))
                .count(),
            1,
            "{:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Only one branch is ever imported, so an agent that wandered off onto a
    /// branch of its own has done work that the next run's rebuild will
    /// delete. Saying where it is, is the difference between "we import one
    /// branch" and "we throw the rest away without mentioning it".
    #[test]
    fn work_left_on_another_branch_is_reported_rather_than_dropped() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-stray-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/feature/x").unwrap();

        // A legitimate commit, and then one somewhere else entirely.
        commit_in_shadow(&iso, "on-branch.txt", "kept");
        shadow_git(&iso, &["checkout", "-q", "-b", "invented"], None);
        commit_in_shadow(&iso, "off-branch.txt", "wandered");
        let stray =
            git_rev_in_gitdir(&iso.shadow().display().to_string(), "refs/heads/invented").unwrap();

        let report = import_and_report(&iso).0.join("\n");

        assert!(
            report.contains("sandbox import: feature/x -> "),
            "the legitimate commit should still have landed:\n{}",
            report
        );
        assert!(
            report.contains(&stray[..7]) && report.contains("refs/heads/invented"),
            "the work on the invented branch was dropped silently:\n{}",
            report
        );
        assert!(
            report.contains("git -C"),
            "the report has to say how to get it back:\n{}",
            report
        );
        assert_ne!(
            git_rev(&iso.worktree, "refs/heads/feature/x").unwrap(),
            before
        );
        assert!(
            git_rev(&iso.worktree, "refs/heads/invented").is_err(),
            "only the worktree's own branch may be created"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The same, for a worktree whose HEAD was already detached when the
    /// sandbox was prepared: there is no branch to import onto, which used to
    /// mean the whole run returned quietly.
    #[test]
    fn work_from_a_detached_worktree_is_reported_rather_than_dropped() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-detached-test");
        sh_in(&wt, "git checkout -q --detach");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        assert_eq!(read_trimmed(&iso.scratch.join("branch")).unwrap(), "");

        commit_in_shadow(&iso, "detached.txt", "work");
        let stray = git_rev_in_gitdir(
            &iso.shadow()
                .join("worktrees")
                .join(&iso.name)
                .display()
                .to_string(),
            "HEAD",
        )
        .unwrap();

        let report = import_and_report(&iso).0.join("\n");
        assert!(report.contains("detached HEAD"), "got:\n{}", report);
        assert!(
            report.contains(&stray[..7]),
            "the commit the agent actually made must be named, got:\n{}",
            report
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Criterion 3 says trunk is specifically protected. Until this refusal it
    /// rested on `ensure-worktree` only ever naming branches `feature/<id>` —
    /// but a worktree can hold trunk whenever the main checkout is detached.
    #[test]
    fn an_import_refuses_to_move_trunk_even_from_its_own_worktree() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-trunk-test");
        // Free trunk from the main checkout, then let the worktree take it.
        sh_in(&repo, "git checkout -q --detach");
        sh_in(&wt, "git checkout -q main");

        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let before = git_rev(&iso.worktree, "refs/heads/main").unwrap();
        commit_in_shadow(&iso, "trunk-grab.txt", "no");

        let report = import_and_report(&iso).0.join("\n");
        assert!(
            report.contains("which an import will not move"),
            "got:\n{}",
            report
        );
        assert_eq!(
            git_rev(&iso.worktree, "refs/heads/main").unwrap(),
            before,
            "trunk moved under an agent"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The fetch writes every incoming object into the real database before
    /// anything decides whether the branch may move, so its cost has to be
    /// bounded by something other than the disk.
    #[test]
    fn an_oversized_import_is_refused_before_anything_is_fetched() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-budget-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        commit_in_shadow(&iso, "big.txt", "not really, but the ceiling is one byte");

        let objects = iso.shadow().join("objects");
        assert!(import_within_budget(&objects, MAX_IMPORT_BYTES).is_ok());
        let err = import_within_budget(&objects, 1).unwrap_err();
        assert!(err.contains("Nothing was fetched"), "got: {}", err);
        assert!(
            err.contains(&objects.display().to_string()),
            "the refusal has to say where the work still is: {}",
            err
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A refused import tells the operator to go and look at the scratch tree.
    /// The next run deletes that tree, so it has to say so on the way past.
    #[test]
    fn a_refused_import_is_announced_before_its_scratch_tree_is_rebuilt() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-failmark-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        assert!(failed_import_note(&iso.scratch).is_none());

        // Any refusal will do; a symlinked `info/` is the cheapest to provoke.
        let info = iso.shadow().join("objects").join("info");
        std::fs::remove_dir_all(&info).unwrap();
        std::os::unix::fs::symlink(iso.scratch.join("elsewhere"), &info).unwrap();
        let report = import_and_report(&iso).0.join("\n");
        assert!(
            report.contains("until the next sandboxed run"),
            "got:\n{}",
            report
        );
        let note = failed_import_note(&iso.scratch).expect("the failure must be recorded");
        assert!(note.contains("is not a directory"), "got: {}", note);

        iso.materialise().unwrap();
        assert!(
            failed_import_note(&iso.scratch).is_none(),
            "a rebuilt scratch tree carries no stale failure"
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `git worktree remove` knows nothing about the scratch trees, so without
    /// this every worktree the forge ever made leaves one behind for good.
    #[test]
    fn scratch_trees_of_removed_worktrees_are_pruned() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-prune-test");
        let iso = GitIsolation::plan(&wt).unwrap();
        let orphan = iso.scratch.parent().unwrap().join("wt-long-gone");
        std::fs::create_dir_all(orphan.join("common")).unwrap();

        iso.materialise().unwrap();

        assert!(!orphan.exists(), "an orphaned scratch tree was kept");
        assert!(iso.shadow().is_dir(), "this run's own tree must survive");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// The container runs as the worktree's owner and the scratch tree is
    /// readable only by the user that made it. When those differ, every mount
    /// is unreadable from inside and the only symptom is `git commit` failing
    /// for a reason nothing states.
    #[test]
    fn a_worktree_owned_by_another_user_is_refused_with_both_uids() {
        assert!(owners_must_agree((1000, 1000), (1000, 2000)).is_ok());
        let err = owners_must_agree((1000, 1000), (1001, 1001)).unwrap_err();
        assert!(
            err.contains("uid 1001") && err.contains("uid 1000"),
            "got: {}",
            err
        );
        assert!(
            err.contains("--arg=--user="),
            "the override must be named: {}",
            err
        );
    }

    /// Without `shallow` the container's git believes the history is complete,
    /// walks past the graft boundary into objects the read-only alternate does
    /// not hold, and answers `git log` with "could not read <sha>" — while
    /// `git commit` keeps working, so nothing says the history is truncated.
    #[test]
    fn the_shadow_carries_a_shallow_clones_boundary() {
        let root = { sweep_dead_scratch_dirs_50b80272(); std::env::temp_dir() }.join(format!(
            "workctl-sandbox-shallow-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        sh_in(
            &origin,
            "git init -qb main && git config user.email t@t.t && git config user.name t && \
             for i in 1 2 3 4; do echo $i > f.txt; git add -A; git commit -qm c$i; done",
        );
        let clone = root.join("clone");
        sh_in(
            &root,
            &format!(
                "git clone -q --depth 2 file://{} clone && cd clone && \
                 git config user.email t@t.t && git config user.name t && \
                 git worktree add -q ../wt -b feature/x",
                origin.display()
            ),
        );
        let common = clone.join(".git");
        assert!(
            common.join("shallow").is_file(),
            "the fixture is not shallow"
        );

        let iso = GitIsolation::plan(&root.join("wt")).unwrap();
        iso.materialise().unwrap();

        assert_eq!(
            std::fs::read(iso.shadow().join("shallow")).unwrap(),
            std::fs::read(common.join("shallow")).unwrap(),
            "the graft boundary did not reach the container"
        );
        // And the history the container can walk stops where the real one
        // does, instead of erroring on an object nothing holds. (The alternate
        // has to be pointed at the host's own path first; inside the container
        // it is a bind mount that does not exist out here.)
        act_as_the_container(&iso);
        let log = git_ok(
            &iso.worktree,
            &[
                "--git-dir",
                &iso.shadow()
                    .join("worktrees")
                    .join(&iso.name)
                    .display()
                    .to_string(),
                "log",
                "--format=%s",
            ],
        )
        .expect("the shadow must be able to walk its own history");
        assert_eq!(log.lines().count(), 2, "got:\n{}", log);

        // And the import still works over a shallow boundary, which is the
        // half a copied `shallow` file could plausibly have broken instead.
        commit_in_shadow(&iso, "shallow-work.txt", "yes");
        let report = import_and_report(&iso).0.join("\n");
        assert!(
            report.contains("sandbox import: feature/x -> "),
            "got:\n{}",
            report
        );
        assert_eq!(
            git_ok(&iso.worktree, &["show", "feature/x:shallow-work.txt"]).unwrap(),
            "yes"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Authorship is part of the record a forge keeps, and the shadow is the
    /// only config the container has: without these the commit is attributed
    /// to whatever the image baked in, and `git config --local` cannot fix it
    /// from inside because the shadow is read-only.
    #[test]
    fn the_shadow_config_carries_the_repositorys_own_identity() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-identity-test");
        let common = repo.canonicalize().unwrap().join(".git");
        sh_in(
            &repo,
            "git config user.name 'Repo Owner' && git config user.email owner@example.com",
        );

        let iso = GitIsolation::plan(&wt).unwrap();
        iso.materialise().unwrap();
        let shadow = std::fs::read_to_string(iso.shadow().join("config")).unwrap();
        assert!(shadow.contains("name = Repo Owner"), "{}", shadow);
        assert!(shadow.contains("email = owner@example.com"), "{}", shadow);

        // A commit made through the shadow is attributed to that identity
        // rather than to whatever the image happens to have set.
        std::fs::write(Path::new(&iso.worktree).join("who.txt"), "x").unwrap();
        let gitdir = iso.shadow().join("worktrees").join(&iso.name);
        let gitdir = gitdir.display().to_string();
        act_as_the_container(&iso);
        git_ok(&iso.worktree, &["--git-dir", &gitdir, "add", "-A"]).unwrap();
        git_ok(
            &iso.worktree,
            &["--git-dir", &gitdir, "commit", "-q", "-m", "identity"],
        )
        .unwrap();
        let author = git_ok(
            &iso.worktree,
            &["--git-dir", &gitdir, "log", "-1", "--format=%an <%ae>"],
        )
        .unwrap();
        assert_eq!(author, "Repo Owner <owner@example.com>");
        assert!(common.join("config").is_file());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A sha256 repository described to the container as sha1 gives it a git
    /// that cannot read the alternate at all.
    #[test]
    fn a_sha256_repository_is_described_to_the_container_as_one() {
        let root = { sweep_dead_scratch_dirs_50b80272(); std::env::temp_dir() }.join(format!(
            "workctl-sandbox-sha256-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh_in(
            &repo,
            "git init -qb main --object-format=sha256 && git config user.email t@t.t && \
             git config user.name t && echo x > f.txt && git add -A && git commit -qm init && \
             git worktree add -q ../wt -b feature/x main",
        );

        let iso = GitIsolation::plan(&root.join("wt")).unwrap();
        iso.materialise().unwrap();
        let shadow = std::fs::read_to_string(iso.shadow().join("config")).unwrap();
        assert!(shadow.contains("objectformat = sha256"), "{}", shadow);
        // Proof the container's git agrees: a sha1 description here would make
        // this fail rather than print a 64-character object name.
        let head = git_rev_in_gitdir(&iso.shadow().display().to_string(), "refs/heads/main")
            .expect("the shadow must resolve its own refs");
        assert_eq!(head.len(), 64, "got: {}", head);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A config the harness cannot read is an error, never an absent key.
    ///
    /// The version this replaces asked `git config --get` once per key and
    /// swallowed every failure as `None`, so a `git` that could not run — a
    /// fork losing a race for resources under load, a working directory
    /// another thread had just deleted — produced a shadow describing a sha256
    /// repository as a sha1 one, whose git then cannot read the alternate at
    /// all. It showed up as an intermittent test failure; it would have been
    /// an intermittent broken sandbox.
    #[test]
    fn an_unreadable_config_stops_the_run_instead_of_reading_as_unset() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-badconfig-test");
        let common = repo.canonicalize().unwrap().join(".git");

        let good = read_git_config(&common.display().to_string()).unwrap();
        assert_eq!(
            config_value(&good, "core.repositoryformatversion").as_deref(),
            Some("0")
        );
        assert!(config_value(&good, "core.no-such-key").is_none());

        std::fs::write(common.join("config"), "this is not a config file\n").unwrap();
        let err = read_git_config(&common.display().to_string()).unwrap_err();
        assert!(err.contains("could not read"), "got: {}", err);

        // And the failure reaches the caller rather than producing a shadow
        // that quietly describes the repository wrongly.
        let iso = GitIsolation::plan(&wt);
        assert!(iso.is_err(), "an unreadable config must not be isolated");
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// reftable keeps refs in a format the shadow does not reproduce, and a
    /// shadow with no refs at all looks exactly like an agent that committed
    /// nothing. Refusing beats guessing.
    #[test]
    fn a_reftable_repository_is_refused_rather_than_silently_emptied() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-reftable-test");
        let common = repo.canonicalize().unwrap().join(".git");
        sh_in(
            &repo,
            &format!(
                "git config --file {}/config core.repositoryformatversion 1",
                common.display()
            ),
        );
        sh_in(
            &repo,
            &format!(
                "git config --file {}/config extensions.refstorage reftable",
                common.display()
            ),
        );
        let err = match GitIsolation::plan(&wt) {
            Err(e) => e,
            Ok(_) => panic!("a reftable repository must not be isolated silently"),
        };
        assert!(err.contains("reftable"), "got: {}", err);
        assert!(err.contains("`files` format"), "got: {}", err);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }



#[test]
fn agent_container_recovery_refuses_live_owner_and_removes_dead_owner() {
    // Any image with `sh` and `sleep`; alpine:3 is one CI supplies (ci/images.tsv).
    let image = "alpine:3";
    let available = std::process::Command::new("docker")
        .args(["image", "inspect", image])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !available {
        forge_test_skip::skipping!("Docker recovery integration: {image} is not installed");
        return;
    }
    let name = format!("workctl-recovery-{}", std::process::id());
    let _ = std::process::Command::new("docker").args(["container", "rm", "--force", &name]).output();
    let pid = std::process::id();
    let started = process_start_time(pid).unwrap();
    let started_container = std::process::Command::new("docker")
        .args(["run", "-d", "--name", &name, "--label", &format!("workctl.owner_pid={pid}"),
               "--label", &format!("workctl.owner_start={started}"), image, "sh", "-c", "sleep 30"])
        .output().unwrap();
    assert!(started_container.status.success(), "{}", String::from_utf8_lossy(&started_container.stderr));
    let refused = reconcile_agent_container(&name).unwrap_err();
    assert!(refused.contains("live process"), "{refused}");
    let _ = std::process::Command::new("docker").args(["container", "rm", "--force", &name]).output();

    let orphan = std::process::Command::new("docker")
        .args(["run", "-d", "--name", &name, "--label", "workctl.owner_pid=4294967295",
               "--label", "workctl.owner_start=dead", image, "sh", "-c", "sleep 30"])
        .output().unwrap();
    assert!(orphan.status.success(), "{}", String::from_utf8_lossy(&orphan.stderr));
    reconcile_agent_container(&name).unwrap();
    let inspect = std::process::Command::new("docker").args(["container", "inspect", &name]).output().unwrap();
    assert!(!inspect.status.success(), "orphan {name} survived reconciliation");
}

#[test]
fn failed_docker_removal_blocks_recovery() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("workctl-stop-failure-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let docker = dir.join("fake-docker");
    std::fs::write(&docker, "#!/bin/sh\ncase \"$*\" in\n  *inspect*) printf '4294967295|dead\\n'; exit 0;;\n  *rm*) echo 'injected stop failure' >&2; exit 1;;\nesac\n").unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = reconcile_agent_container_with("workctl-agent-fixture", docker.to_str().unwrap()).unwrap_err();
    assert!(error.contains("injected stop failure"), "{error}");
    let _ = std::fs::remove_dir_all(dir);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_50b80272() {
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
