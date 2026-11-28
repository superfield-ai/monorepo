    // `native-agent-vendor-cli-conformance`: what the native agent sandbox does with each vendor CLI, by name.
    // Shares `docker_sandbox`, `native_config`, `env_of`, `vendor_wrapper` and `repo_with_worktree` with
    // `agent_sandbox.rs` through the one `mod tests`. Nothing here reads a real login: the home is a synthetic one
    // made under the test's scratch directory. The real vendor binaries run in the monorepo's
    // `crates/fastenv/tests/wire_vendor_cli.rs`, against the real in-process fastenv server (ctl links no fastenv).
    //
    // The expected outcomes below are the vendor table's "native credential mode" column in ctl/docs/architecture.md.

    /// Removes its directories when dropped, on every exit path including a panicking test.
    struct VendorScratch(Vec<PathBuf>);

    impl Drop for VendorScratch {
        fn drop(&mut self) {
            for d in &self.0 {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    /// A repo with a worktree and a synthetic home, both removed when the guard drops.
    fn vendor_scratch(tag: &str) -> (VendorScratch, PathBuf, PathBuf) {
        let (repo, wt) = repo_with_worktree(&format!("workctl-vendor-{tag}"));
        let home = vendor_home(tag);
        let root = repo.parent().expect("the repo has a root").to_path_buf();
        (VendorScratch(vec![root, home.clone()]), wt, home)
    }

    /// A HOME with a synthetic, unexpired login for every harness that declares a login profile. Never real.
    fn vendor_home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("workctl-vendor-home-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"expiresAt":99999999999999}}"#,
        )
        .unwrap();
        std::fs::write(home.join(".codex/auth.json"), r#"{"synthetic":"not-a-login"}"#).unwrap();
        home
    }

    /// The vendor CLIs this feature measures, with the refusal each gets from the native sandbox today (`None` is
    /// a vendor the native sandbox serves: claude with its login, opencode and codex keyless under
    /// `workctl-native-vendor-login-profiles`). gemini is listed so that the table has its row. A vendor with
    /// no login profile is checked against the node's real provider readiness before its profile: on a node with
    /// no fastenv server that is `native-agent-not-ready`, and on a ready node it is `vendor-has-no-login-profile`.
    /// Both are accepted, and the second is also asserted directly below.
    const VENDOR_NATIVE_OUTCOMES: &[(&str, Option<&[&str]>)] = &[
        ("claude", None),
        ("codex", None),
        ("opencode", None),
        ("agy", Some(&["native-agent-not-ready", "vendor-has-no-login-profile"])),
        ("gemini", Some(&["native-agent-not-ready", "vendor-has-no-login-profile"])),
    ];

    /// The outcome of selecting the native sandbox for `vendor`: `Ok` is the native wrapper, `Err` is the refusal.
    fn native_outcome_of(vendor: &str, wt: &PathBuf, home: &Path, extra: &[(&str, &str)]) -> Result<Vec<String>, String> {
        let mut db = Database::new();
        db.sandbox = native_config();
        let env = env_of(home, extra);
        sandbox_for_vendor_ready(&db, vendor, Some(wt), false, false, &env, &|| Ok(()))
            .map(|(argv, _)| argv.expect("a native wrapper"))
    }

    /// Every vendor gets its true outcome by name, and none is ever served by Docker or the host.
    #[test]
    fn each_vendor_gets_its_true_native_outcome_by_name_and_none_falls_back() {
        let (_scratch, wt, home) = vendor_scratch("matrix");
        for (vendor, expected) in VENDOR_NATIVE_OUTCOMES {
            let got = native_outcome_of(vendor, &wt, &home, &[]);
            match (expected, got) {
                (None, Ok(argv)) => {
                    assert_ne!(argv[0], "docker", "{vendor}: {argv:?}");
                    assert!(argv.iter().any(|a| a == "native-agent-turn"), "{vendor}: {argv:?}");
                    // Keyless vendors name no login file. claude names its own.
                    let keyless = *vendor != "claude";
                    assert_eq!(argv.iter().any(|a| a == "--no-login"), keyless, "{vendor}: {argv:?}");
                    assert_eq!(argv.iter().any(|a| a == "--login-file"), !keyless, "{vendor}: {argv:?}");
                }
                (Some(names), Err(err)) => {
                    assert!(names.iter().any(|n| err.contains(n)), "{vendor}: want one of {names:?}, got {err}");
                    assert!(err.contains("no fallback to Docker or to the host"), "{vendor}: {err}");
                }
                (want, got) => panic!("{vendor}: want {want:?}, got {got:?}"),
            }
        }
    }

    /// The refusal a ready provider gives a vendor with no login profile has this stable name.
    #[test]
    fn a_vendor_with_no_login_profile_is_refused_by_name_when_the_provider_is_ready() {
        let text = native_without_vendor_profile();
        assert!(text.contains("vendor-has-no-login-profile"), "{text}");
        assert!(text.contains("no fallback to Docker or to the host"), "{text}");
        for vendor in ["opencode", "agy", "gemini"] {
            assert!(forge_agent::presets::auth_profile(vendor).is_none(), "{vendor} has a login profile");
        }
        // The native sandbox has a keyless profile for exactly opencode and codex.
        for vendor in ["agy", "gemini", "claude"] {
            assert!(forge_agent::presets::native_keyless_profile(vendor).is_none(), "{vendor} has a keyless profile");
        }
    }

    /// A raw-key client is refused by name: the key variable each harness declares, for every vendor that
    /// reaches the check, and the host-forwarded variable for the rest. The key never reaches a job.
    #[test]
    fn a_vendor_run_with_a_raw_key_is_refused_by_name_never_run() {
        let (_scratch, wt, home) = vendor_scratch("rawkey");
        let err = native_outcome_of("claude", &wt, &home, &[("ANTHROPIC_API_KEY", "sk-test")]).unwrap_err();
        assert!(err.contains("never an API key"), "the login layer refuses the key first: {err}");
        let err = native_outcome_of("claude", &wt, &home, &[("ANTHROPIC_AUTH_TOKEN", "t-test")]).unwrap_err();
        assert!(err.contains("never an API key"), "{err}");
        // opencode and codex are keyless on the native sandbox, so a key reaches the request check.
        for (vendor, key) in [
            ("codex", "OPENAI_API_KEY"),
            ("opencode", "OPENAI_API_KEY"),
            ("opencode", "OPENCODE_API_KEY"),
            ("opencode", "ANTHROPIC_API_KEY"),
        ] {
            let err = native_outcome_of(vendor, &wt, &home, &[(key, "sk-test")]).unwrap_err();
            assert!(err.contains("raw-key-client"), "{vendor} {key}: {err}");
            assert!(err.contains("no fallback to Docker or to the host"), "{vendor} {key}: {err}");
        }
        // A harness the native sandbox serves nothing for is refused for that, and never reaches a key check.
        for vendor in ["agy", "gemini"] {
            let err = native_outcome_of(vendor, &wt, &home, &[("OPENAI_API_KEY", "sk-test")]).unwrap_err();
            assert!(
                err.contains("native-agent-not-ready") || err.contains("vendor-has-no-login-profile"),
                "{vendor}: {err}"
            );
        }
        // Any `--env` the operator configures is a raw-key client, for every vendor that has a profile.
        let mut db = Database::new();
        db.sandbox = native_config();
        db.sandbox.env = vec!["OPENCODE_API_KEY".into()];
        let env = env_of(&home, &[]);
        for vendor in ["claude", "opencode", "codex"] {
            let err = sandbox_for_vendor_ready(&db, vendor, Some(&wt), false, false, &env, &|| Ok(())).unwrap_err();
            assert!(err.contains("raw-key-client"), "{vendor}: {err}");
        }
    }

    /// Defeat run: let a vendor the native sandbox refuses fall back to Docker. The check that every refusal is
    /// final sees a Docker wrapper for a config that selected fastenv, so the suite fails.
    #[test]
    fn defeat_run_a_vendor_that_falls_back_to_docker_fails_the_no_silent_fallback_check() {
        // A native failure the operator's config causes: the image is a tag, not a pin.
        fn no_silent_fallback(vendor: &str, wt: &PathBuf, home: &Path) -> Result<(), String> {
            let mut db = Database::new();
            db.sandbox = native_config();
            db.sandbox.image = "agent:1".into();
            let env = env_of(home, &[]);
            match sandbox_for_vendor_ready(&db, vendor, Some(wt), false, false, &env, &|| Ok(())) {
                Err(e) if e.contains("image-not-pinned") && e.contains("no fallback to Docker or to the host") => Ok(()),
                Err(e) => Err(format!("{vendor}: an unexpected refusal: {e}")),
                Ok((Some(argv), _)) if argv[0] == "docker" => Err(format!("{vendor}: served by Docker: {argv:?}")),
                Ok(other) => Err(format!("{vendor}: served: {other:?}")),
            }
        }
        let (_scratch, wt, home) = vendor_scratch("defeat");
        starts_no_container(&wt);
        for vendor in ["claude", "opencode", "codex"] {
            assert_eq!(no_silent_fallback(vendor, &wt, &home), Ok(()), "{vendor}");
            NATIVE_FALLS_BACK_TO_DOCKER.with(|d| d.set(true));
            let defeated = no_silent_fallback(vendor, &wt, &home);
            NATIVE_FALLS_BACK_TO_DOCKER.with(|d| d.set(false));
            let err = defeated.unwrap_err();
            assert!(err.contains("served by Docker"), "{vendor}: {err}");
        }
    }

    /// `workctl-native-vendor-login-profiles`: with the switch set, opencode and codex run on the native
    /// sandbox with no account and no login file, and with the switch unset they run on Docker as before.
    #[test]
    fn opencode_and_codex_run_natively_with_the_switch_and_on_docker_without_it() {
        let (_scratch, wt, home) = vendor_scratch("route");
        starts_no_container(&wt);
        // An EMPTY home: no login file of any vendor exists, and none is needed.
        let empty = std::env::temp_dir().join(format!("workctl-vendor-empty-{}", std::process::id()));
        let _guard = VendorScratch(vec![empty.clone()]);
        std::fs::create_dir_all(&empty).unwrap();
        for vendor in ["opencode", "codex"] {
            let mut db = Database::new();
            db.sandbox = native_config();
            let env = env_of(&empty, &[]);
            let (argv, lease) =
                sandbox_for_vendor_ready(&db, vendor, Some(&wt), false, false, &env, &|| Ok(())).unwrap();
            let argv = argv.expect("a native wrapper");
            assert!(lease.is_none(), "{vendor}: nothing is fetched");
            assert_eq!(argv[1], NATIVE_TURN_SUBCOMMAND, "{vendor}: {argv:?}");
            assert!(argv.iter().all(|a| a != "docker" && a != "run"), "{vendor}: {argv:?}");
            let (_, full) = forge_sandbox::apply_sandbox(&argv, vendor, &["x".to_string()]).unwrap();
            let parsed = parse_native_turn_args(&full[1..]).unwrap();
            assert!(parsed.login_file.is_none(), "{vendor}");
            assert!(parsed.profile.credential_paths.is_empty() && parsed.profile.egress_hosts.is_empty());
            assert_eq!(parsed.profile.vendor, vendor);
            assert!(parsed.profile.container_env.iter().any(|(k, _)| k == "HOME" || k.contains("HOME")), "{vendor}");
            assert_eq!(parsed.vendor_argv, [vendor, "x"]);
            // The switch unset is Docker, and the native provider is never asked.
            db.sandbox.agent_backend.clear();
            let (argv, _) =
                sandbox_for_vendor_ready(&db, vendor, Some(&wt), false, false, &env_of(&home, &[]), &|| {
                    panic!("Docker never asks native")
                })
                .unwrap();
            let argv = argv.expect("a docker wrapper");
            assert_eq!(argv[0], "docker", "{vendor}: {argv:?}");
            assert!(!argv.iter().any(|a| a == NATIVE_TURN_SUBCOMMAND), "{vendor}: {argv:?}");
        }
    }

    /// claude without its login and agy are refused by name, never served keyless. A native failure of a keyless
    /// vendor is the result, not a Docker run.
    #[test]
    fn claude_and_agy_stay_refused_and_a_keyless_failure_is_never_served_by_docker() {
        let (_scratch, wt, _home) = vendor_scratch("refuse");
        let empty = std::env::temp_dir().join(format!("workctl-vendor-empty2-{}", std::process::id()));
        let _guard = VendorScratch(vec![empty.clone()]);
        std::fs::create_dir_all(&empty).unwrap();
        let mut db = Database::new();
        db.sandbox = native_config();
        let env = env_of(&empty, &[]);
        let err = sandbox_for_vendor_ready(&db, "claude", Some(&wt), false, false, &env, &|| Ok(())).unwrap_err();
        assert!(err.contains("login not found"), "claude needs a real login: {err}");
        let err = sandbox_for_vendor_ready(&db, "agy", Some(&wt), false, false, &env, &|| Ok(())).unwrap_err();
        assert!(
            err.contains("vendor-has-no-login-profile") || err.contains("native-agent-not-ready"),
            "{err}"
        );
        assert!(err.contains("no fallback to Docker or to the host"), "{err}");
        // Not ready, read-only, a tag image and a broader network: each refusal is final for the keyless vendors.
        for vendor in ["opencode", "codex"] {
            let err = sandbox_for_vendor_ready(&db, vendor, Some(&wt), false, false, &env, &|| Err("missing piece".into()))
                .unwrap_err();
            assert!(err.contains("native-agent-not-ready") && err.contains("no fallback"), "{vendor}: {err}");
            let err = sandbox_for_vendor_ready(&db, vendor, Some(&wt), false, true, &env, &|| Ok(())).unwrap_err();
            assert!(err.contains("read-only-not-served"), "{vendor}: {err}");
            let mut net = db.sandbox.clone();
            net.network = "bridge".into();
            let mut d2 = Database::new();
            d2.sandbox = net;
            let err = sandbox_for_vendor_ready(&d2, vendor, Some(&wt), false, false, &env, &|| Ok(())).unwrap_err();
            assert!(err.contains("broader-network") && err.contains("no fallback"), "{vendor}: {err}");
            // An unconfigured sandbox with the opt-out is unchanged: opencode has no login to check, and codex
            // keeps its host login check for an unconfined run.
            let d3 = Database::new();
            let unconfined = sandbox_for_vendor_ready(&d3, vendor, Some(&wt), true, false, &env, &|| Ok(()));
            match vendor {
                "opencode" => assert_eq!(unconfined.unwrap().0, None),
                _ => assert!(unconfined.unwrap_err().contains("login not found")),
            }
        }
    }

    /// The run is idempotent: a second pass over every vendor gives the same outcomes, and the synthetic home is
    /// the only thing the test leaves, removed here.
    #[test]
    fn the_vendor_outcomes_are_the_same_on_a_second_run() {
        let (_scratch, wt, home) = vendor_scratch("twice");
        let pass = || -> Vec<String> {
            VENDOR_NATIVE_OUTCOMES
                .iter()
                .map(|(v, _)| match native_outcome_of(v, &wt, &home, &[]) {
                    Ok(argv) => format!("{v}: native {}", argv[1]),
                    Err(e) => format!("{v}: {}", e.split_whitespace().next().unwrap_or("")),
                })
                .collect()
        };
        let (a, b) = (pass(), pass());
        assert_eq!(a, b);
        assert_eq!(a.len(), VENDOR_NATIVE_OUTCOMES.len());
        let _ = std::fs::remove_dir_all(&home);
    }
