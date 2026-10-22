    // `unattended-run-refuses-no-sandbox`: what an unattended run's agent
    // container may see. Shares `docker_sandbox` and `repo_with_worktree`
    // with `agent_sandbox.rs` through the one `mod tests`.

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
        assert!(err.contains("--debug-no-sandbox"), "{}", err);
        assert!(err.contains("workctl sandbox set --image"), "{}", err);
    }

    // --- `ctl-run-restarts-on-new-build`: the build-identity half ---

    /// A scratch directory and an executable stand-in "binary" in it that
    /// answers `--version` with `line`. Written to a fresh path and renamed
    /// into place, which is both what an install does and the only way to
    /// replace a file something may be executing (`ETXTBSY` otherwise).
    fn install_stub_binary(dir: &Path, name: &str, line: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let target = dir.join(name);
        let staged = dir.join(format!("{name}.staged"));
        std::fs::write(
            &staged,
            format!("#!/bin/sh\n[ \"$1\" = --version ] && echo '{line}'\nexit 0\n"),
        )
        .unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&staged, &target).unwrap();
        target
    }

    fn build_scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("workctl-build-id-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A `RunnerBuild` claiming to be running whatever is installed at
    /// `path` right now — the state every real run starts in.
    fn runner_at(path: &Path, running: &str) -> RunnerBuild {
        RunnerBuild {
            running: running.to_string(),
            path: path.to_path_buf(),
            identity_at_start: file_identity(path),
        }
    }

    #[test]
    fn a_banner_reads_back_as_the_build_it_names() {
        assert_eq!(
            strip_version_line("workctl 0.10.1 (abc1234) \u{b7} by superfield.co"),
            "0.10.1 (abc1234)"
        );
        // A build with a dirty tree, and one from outside a checkout, are
        // both builds and must round-trip as what they are.
        assert_eq!(
            strip_version_line("workctl 0.9.0 (deadbee-dirty) \u{b7} by superfield.co"),
            "0.9.0 (deadbee-dirty)"
        );
        assert_eq!(strip_version_line("workctl 0.9.0 (unknown)"), "0.9.0 (unknown)");
        // Something that is not one of this project's banners is reported
        // as it came, not as "unknown": it is still not this build.
        assert_eq!(strip_version_line("  busybox v1.36  "), "busybox v1.36");
        // This process's own build is a banner like any other.
        assert_eq!(
            strip_version_line(&forge_core::version_line("workctl", env!("CARGO_PKG_VERSION"))),
            running_build()
        );
    }

    #[test]
    fn an_untouched_binary_is_not_replaced() {
        let dir = build_scratch("untouched");
        let path = install_stub_binary(&dir, "workctl", "workctl 0.9.0 (oldsha) \u{b7} by superfield.co");
        let runner = runner_at(&path, "0.9.0 (oldsha)");
        assert_eq!(runner.replaced(), None);
        // Asked twice, so a check that mutated its own baseline would show.
        assert_eq!(runner.replaced(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The incident, in its detectable form: the file at the same path is a
    /// different build now, and the message names both.
    #[test]
    fn a_different_build_at_the_same_path_is_replaced_and_names_both() {
        let dir = build_scratch("replaced");
        let path = install_stub_binary(&dir, "workctl", "workctl 0.9.0 (oldsha) \u{b7} by superfield.co");
        let runner = runner_at(&path, "0.9.0 (oldsha)");
        install_stub_binary(&dir, "workctl", "workctl 0.10.1 (newsha) \u{b7} by superfield.co");

        let replaced = runner.replaced().expect("a new build at the same path is a replacement");
        assert_eq!(replaced.running, "0.9.0 (oldsha)");
        assert_eq!(replaced.installed.as_deref(), Some("0.10.1 (newsha)"));
        assert_eq!(replaced.installed_label(), "workctl 0.10.1 (newsha)");
        assert!(replaced.how.contains(&path.display().to_string()), "{}", replaced.how);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reinstalling the *same* build is not a replacement, however much the
    /// file changed: the code on disk and the code in memory agree, so a
    /// restart would fix nothing and there is nothing to warn about.
    #[test]
    fn reinstalling_the_same_build_is_not_a_replacement() {
        let dir = build_scratch("same-build");
        let path = install_stub_binary(&dir, "workctl", "workctl 0.9.0 (oldsha) \u{b7} by superfield.co");
        let runner = runner_at(&path, "0.9.0 (oldsha)");
        // A different inode, a different size, a new mtime — the same build.
        install_stub_binary(
            &dir,
            "workctl",
            "workctl 0.9.0 (oldsha) \u{b7} by superfield.co   ",
        );
        assert_ne!(file_identity(&path), runner.identity_at_start);
        assert_eq!(runner.replaced(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The binary simply gone — the 22 October state before anything was
    /// put back. Nothing can be asked what the installed build is, so the
    /// report says exactly that rather than inventing a version.
    #[test]
    fn a_vanished_binary_is_replaced_by_an_unnameable_build() {
        let dir = build_scratch("vanished");
        let path = install_stub_binary(&dir, "workctl", "workctl 0.9.0 (oldsha) \u{b7} by superfield.co");
        let runner = runner_at(&path, "0.9.0 (oldsha)");
        std::fs::remove_file(&path).unwrap();

        let replaced = runner.replaced().expect("a path with nothing at it is not this build");
        assert_eq!(replaced.running, "0.9.0 (oldsha)");
        assert_eq!(replaced.installed, None);
        let label = replaced.installed_label();
        assert!(label.starts_with("unnameable —"), "{label}");
        assert!(label.contains(&path.display().to_string()), "{label}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that will not say which build it is cannot be compared, so it
    /// is only a replacement because the file behind the path changed at
    /// all — never because one `--version` call happened to fail.
    #[test]
    fn a_binary_that_refuses_to_answer_is_still_not_this_build() {
        use std::os::unix::fs::PermissionsExt;
        let dir = build_scratch("silent");
        let path = install_stub_binary(&dir, "workctl", "workctl 0.9.0 (oldsha) \u{b7} by superfield.co");
        let runner = runner_at(&path, "0.9.0 (oldsha)");
        let staged = dir.join("refuses");
        std::fs::write(&staged, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&staged, &path).unwrap();

        let replaced = runner.replaced().expect("a path that changed and will not identify itself");
        assert_eq!(replaced.installed, None);
        assert!(replaced.installed_label().starts_with("unnameable —"), "{:?}", replaced);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real check against the real process: this test binary has not
    /// been replaced, so a run started here must not stop itself. The
    /// positive cases above are what prove the check is not simply inert.
    #[test]
    fn this_process_is_running_the_build_installed_at_its_own_path() {
        let runner = RunnerBuild::of_this_process();
        assert!(!runner.path.as_os_str().is_empty(), "the running path must be knowable");
        assert!(
            !runner.path.to_string_lossy().ends_with(DELETED_EXE_SUFFIX),
            "the deletion marker must be stripped from the path an install writes to: {}",
            runner.path.display()
        );
        assert_eq!(runner.running, running_build());
        assert_eq!(runner.replaced(), None);
        assert!(!exe_is_deleted(), "this test binary is still on disk");
    }
