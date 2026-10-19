    // `unattended-run-refuses-no-sandbox`: what an unattended run's agent
    // container may see. Shares `docker_sandbox` and `repo_with_worktree`
    // with `loop_and_sandbox.rs` through the one `mod tests`.

    /// A same-user install laid out under one scratch HOME: flowd's tree,
    /// this node's key and the plan store beside the repository.
    fn same_user_protected_paths(home: &Path, plan_store: &Path) -> Vec<PathBuf> {
        let home_os = home.as_os_str();
        let layout = forge_core::config::FlowdLayout::user(&forge_core::config::XdgEnv {
            home: Some(home_os),
            ..Default::default()
        })
        .unwrap();
        vec![
            PathBuf::from("/var/run/docker.sock"),
            layout.config.parent().unwrap().to_path_buf(),
            layout.socket.parent().unwrap().to_path_buf(),
            layout.log_root.parent().unwrap().to_path_buf(),
            layout.cache_root.clone(),
            home.join(".config/forgectl/node.key"),
            plan_store.to_path_buf(),
        ]
    }

    #[test]
    fn mount_sources_are_read_from_every_volume_spelling() {
        let args: Vec<String> = [
            "-v", "/a:/a", "-v/b:/b:ro", "--volume", "/c:/c", "--volume=/d:/d",
            "--mount", "type=bind,source=/e,target=/e", "--mount=type=bind,src=/f,dst=/f",
            "-e", "X=/g", "named:/h",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(docker_mount_sources(&args), ["/a", "/b", "/c", "/d", "/e", "/f"]);
    }

    /// The operator's `docker_args` are the one place a mount the harness
    /// did not build can reach the agent; each protected path is refused
    /// whether it is mounted itself, from above, or from inside.
    #[test]
    fn an_unattended_sandbox_refuses_mounts_that_reach_flowd_or_the_ledger() {
        let home = PathBuf::from("/home/op");
        let plan = PathBuf::from("/home/op/src/ctl.plan");
        let protected = same_user_protected_paths(&home, &plan);
        let with_args = |args: &[&str]| forge_core::SandboxConfig {
            docker_args: args.iter().map(|s| s.to_string()).collect(),
            ..docker_sandbox("agent:1")
        };

        for (args, names) in [
            (vec!["-v", "/var/run/docker.sock:/var/run/docker.sock"], "docker socket"),
            (vec!["-v", "/home/op:/home/op:ro"], "/home/op/.config/flowd"),
            (vec!["--volume=/home/op/.config/flowd/config.yaml:/c"], "/home/op/.config/flowd"),
            (vec!["--mount", "type=bind,source=/home/op/.local/state/flowd,target=/s"], "flowd"),
            (vec!["-v", "/home/op/.config/forgectl:/k"], "node.key"),
            (vec!["-v", "/home/op/src:/src"], "ctl.plan"),
            (vec!["-v", "/home/op/.cache/flowd/x:/x"], "/home/op/.cache/flowd"),
        ] {
            let err = unattended_exposure(&with_args(&args), &protected).unwrap_err();
            assert!(err.contains(names), "{:?} -> {}", args, err);
        }

        let forwarded = forge_core::SandboxConfig {
            env: vec!["DOCKER_HOST".into()],
            ..docker_sandbox("agent:1")
        };
        assert!(unattended_exposure(&forwarded, &protected).unwrap_err().contains("DOCKER_HOST"));

        let fine = with_args(&["-v", "/home/op/tools:/tools:ro", "-v", "cargo:/cache"]);
        assert_eq!(unattended_exposure(&fine, &protected), Ok(()));
    }

    /// The argv a sandboxed claude agent actually gets on this node's layout
    /// (worktree, shadow git tree, the vendor login) mounts nothing of
    /// flowd's, no key, no plan store and no docker socket.
    #[test]
    fn the_real_agent_argv_mounts_nothing_flowd_owns() {
        let (repo, wt) = repo_with_worktree("workctl-unattended-argv-test");
        let base = repo.parent().unwrap().canonicalize().unwrap();
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".claude-sd")).unwrap();
        std::fs::write(
            home.join(".claude-sd/.credentials.json"),
            r#"{"claudeAiOauth":{"expiresAt":99999999999999}}"#,
        )
        .unwrap();
        let xdg = base.join("xdg");
        std::fs::create_dir_all(xdg.join("workctl")).unwrap();
        std::fs::write(
            xdg.join("workctl/config.yaml"),
            "credentials:\n  claude-sd:\n    kind: file\n    path: ~/.claude-sd/.credentials.json\n",
        )
        .unwrap();
        let (home_s, xdg_s) = (home.display().to_string(), xdg.display().to_string());
        let env = move |name: &str| match name {
            "HOME" => Some(home_s.clone()),
            "XDG_CONFIG_HOME" => Some(xdg_s.clone()),
            _ => None,
        };
        let config =
            login_sandbox_config_with(&docker_sandbox("agent:1"), "claude", Some("claude-sd"), &env)
                .unwrap();
        let protected = same_user_protected_paths(&home, &base.join("repo.plan"));
        assert_eq!(unattended_exposure(&config, &protected), Ok(()));

        let iso = GitIsolation::plan(&wt).unwrap();
        let argv =
            forge_sandbox::docker_argv(&config, Path::new(&iso.worktree), &iso.volume_specs())
                .unwrap();
        let sources = docker_mount_sources(&argv);
        assert!(
            sources.iter().any(|s| s.contains(".claude-sd")),
            "the login must be mounted, or this argv is not the claude runner's: {:?}",
            argv
        );
        for source in &sources {
            let source = Path::new(source);
            for p in &protected {
                assert!(
                    !source.starts_with(p) && !p.starts_with(source),
                    "agent mount {} exposes {}: {:?}",
                    source.display(),
                    p.display(),
                    argv
                );
            }
        }
        assert!(!argv.iter().any(|a| a.contains("docker.sock")), "{:?}", argv);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_unattended_run_refuses_no_sandbox_by_name() {
        let db = Database::new();
        let err = refuse_unattended_unconfined(&db, Path::new("/nonexistent.plan"), true)
            .unwrap_err();
        assert!(err.contains("--no-sandbox"), "{}", err);
        assert!(err.contains("workctl sandbox set --image"), "{}", err);
    }
