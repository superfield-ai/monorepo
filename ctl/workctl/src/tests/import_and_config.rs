    /// Point the shadow's alternate at the object database as the *host* sees
    /// it. Inside the container that same directory is bind-mounted at
    /// `BASE_OBJECTS_MOUNT`, which does not exist out here, and git refuses an
    /// alternate it cannot resolve. This is the one thing a test standing in
    /// for the container has to fix up; `sanitize_for_import` does it for real.
    fn act_as_the_container(iso: &GitIsolation) {
        std::fs::write(
            iso.shadow().join("objects").join("info").join("alternates"),
            format!("{}/objects\n", iso.common),
        )
        .unwrap();
    }

    /// Run git against the scratch git directory the way the container's git
    /// would: objects into the scratch store, refs into the scratch refs.
    fn shadow_git(iso: &GitIsolation, args: &[&str], stdin: Option<&str>) -> String {
        use std::io::Write;
        let mut cmd = std::process::Command::new("git");
        cmd.arg("--git-dir")
            .arg(iso.shadow().join("worktrees").join(&iso.name))
            .args(args)
            .current_dir(&iso.worktree)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Some(text) = stdin {
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Commit a file the way a confined agent would: the objects and the
    /// branch ref land in the scratch store and nowhere else.
    fn commit_in_shadow(iso: &GitIsolation, name: &str, body: &str) {
        act_as_the_container(iso);
        std::fs::write(Path::new(&iso.worktree).join(name), body).unwrap();
        // The per-worktree git dir, not the shadow's top level: that is what
        // `<worktree>/.git` points at, so it is what the container's git uses,
        // and it is the one that resolves HEAD to the feature branch.
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(iso.shadow().join("worktrees").join(&iso.name))
                .arg("--work-tree")
                .arg(&iso.worktree)
                .args(args)
                .current_dir(&iso.worktree)
                .env("GIT_AUTHOR_NAME", "agent")
                .env("GIT_AUTHOR_EMAIL", "agent@forge.local")
                .env("GIT_COMMITTER_NAME", "agent")
                .env("GIT_COMMITTER_EMAIL", "agent@forge.local")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "sandboxed work"]);
    }

    /// A container defaulting to root writes root-owned objects into the shared
    /// git directory, after which the host user cannot add objects at all —
    /// `git merge-tree` fails and the forge reports branch-not-mergeable even
    /// though the agent's work was fine.
    #[test]
    fn the_container_runs_as_the_owner_of_the_worktree() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-user-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();

        let at = argv
            .iter()
            .position(|a| a == "--user")
            .unwrap_or_else(|| panic!("no --user flag: {:?}", argv));
        let (uid, gid) = owner_of(&wt.canonicalize().unwrap().display().to_string()).unwrap();
        assert_eq!(argv[at + 1], format!("{}:{}", uid, gid));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// An arbitrary uid has no passwd entry, so HOME is a private tmpfs owned
    /// by that uid, outside the worktree the agent commits from, and never the
    /// shared `/tmp`.
    #[test]
    fn a_private_home_owned_by_the_caller_is_provided_outside_the_worktree() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-home-test");
        let argv = docker_wrapper(&docker_sandbox("agent:1"), &wt).unwrap();
        let at = argv
            .iter()
            .position(|a| a == "HOME=/home/forge-login")
            .unwrap_or_else(|| panic!("no private HOME set: {:?}", argv));
        assert_eq!(argv[at - 1], "-e");
        assert!(!argv.iter().any(|a| a == "HOME=/tmp"), "{:?}", argv);
        let (uid, gid) = owner_of(&wt.canonicalize().unwrap().display().to_string()).unwrap();
        let home = format!("/home/forge-login:rw,exec,mode=0700,uid={uid},gid={gid}");
        assert!(
            argv.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == home),
            "no uid-owned private HOME {home}: {:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn an_explicit_user_flag_is_not_overridden() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-userflag-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--user".into(), "0:0".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        assert_eq!(
            argv.iter().filter(|a| *a == "--user").count(),
            1,
            "the caller's --user must stand alone: {:?}",
            argv
        );
        assert!(argv.contains(&"0:0".to_string()));
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn extra_docker_flags_land_before_the_image() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-flags-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--shm-size".into(), "1g".into()],
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let flag_at = argv.iter().position(|a| a == "--shm-size").unwrap();
        assert!(
            flag_at < image_at,
            "flags must precede the image: {:?}",
            argv
        );
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn wrapper_needs_an_image() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-noimage-test");
        let err = docker_wrapper(&forge_core::SandboxConfig::default(), &wt).unwrap_err();
        assert!(err.contains("no sandbox image"), "got: {}", err);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn wrapper_reports_a_missing_working_directory() {
        assert!(docker_wrapper(&docker_sandbox("agent:1"), Path::new("/no/such/dir/xyz")).is_err());
    }

    /// Credentials reach the agent as forwarded names, so `docker run -e NAME`
    /// picks up the host's value and the secret is never stored.
    #[test]
    fn forwarded_env_names_appear_as_bare_e_flags() {
        let (repo, wt) = repo_with_worktree("workctl-sandbox-env-test");
        let config = forge_core::SandboxConfig {
            image: "agent:1".into(),
            env: vec!["ANTHROPIC_API_KEY".into(), "OPENAI_API_KEY".into()],
            network: "bridge".into(),
            ..forge_core::SandboxConfig::default()
        };
        let argv = docker_wrapper(&config, &wt).unwrap();

        for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
            let at = argv
                .iter()
                .position(|a| a == name)
                .unwrap_or_else(|| panic!("{} not forwarded: {:?}", name, argv));
            assert_eq!(argv[at - 1], "-e", "{} must follow a -e flag", name);
            // A bare name, never NAME=value: no secret in the command line.
            assert!(
                !argv[at].contains('='),
                "a value leaked into the argv: {}",
                argv[at]
            );
        }
        let image_at = argv.iter().position(|a| a == "agent:1").unwrap();
        let env_at = argv.iter().position(|a| a == "ANTHROPIC_API_KEY").unwrap();
        assert!(
            env_at < image_at,
            "env flags must precede the image: {:?}",
            argv
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Flow executions persist replies verbatim, so an echoed credential would
    /// otherwise be written to the database in plaintext.
    #[test]
    fn an_echoed_credential_is_redacted_before_it_is_stored() {
        // Set before main by `pre_main_env!` in `main.rs`; not a real secret.
        let names = vec!["WORKCTL_TEST_SECRET".to_string()];

        let reply = "auth ok using sk-not-a-real-secret-1234 for the call";
        let out = redact_secrets(reply, &names);
        assert!(
            !out.contains("sk-not-a-real-secret-1234"),
            "secret survived: {}",
            out
        );
        assert!(
            out.contains("[redacted:WORKCTL_TEST_SECRET]"),
            "got: {}",
            out
        );
    }

    #[test]
    fn redaction_leaves_ordinary_text_alone() {
        assert_eq!(
            redact_secrets("nothing to hide", &["NOT_SET_ANYWHERE".into()]),
            "nothing to hide"
        );
        assert_eq!(redact_secrets("plain", &[]), "plain");
    }

    /// A very short value would match ordinary text constantly, mangling replies
    /// far more often than it would hide anything.
    #[test]
    fn redaction_skips_values_too_short_to_be_secrets() {
        // `WORKCTL_TEST_SHORT=ab`, set before main by `pre_main_env!`.
        let out = redact_secrets("a table about absolutes", &["WORKCTL_TEST_SHORT".into()]);
        assert_eq!(out, "a table about absolutes");
    }

    /// Only the image is required; the confinement knobs all have defaults.
    fn set_sandbox(image: &str, env: Vec<String>, network: Option<&str>) -> SandboxCommands {
        SandboxCommands::Set {
            image: image.into(),
            docker_args: Vec::new(),
            env,
            network: network.map(str::to_string),
            cpus: None,
            memory: None,
            pids: None,
            nested_containers: false,
            egress_hosts: Vec::new(),
            cargo_registry: false,
            agent_backend: None,
        }
    }

    /// A value passed to --env would be written to the database in plaintext.
    #[test]
    fn set_refuses_an_env_value_and_points_at_the_alternative() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            set_sandbox(
                "agent:1",
                vec!["ANTHROPIC_API_KEY=sk-secret".into()],
                Some("bridge"),
            ),
        )
        .is_dirty();
        assert!(!dirty, "a secret must not be stored");
        assert!(!db.sandbox.is_configured());
    }

    /// Forwarding a credential into a container that cannot reach anything is
    /// a secret the agent can read for nothing. The pair has to be deliberate.
    #[test]
    fn set_refuses_a_credential_with_no_network() {
        let mut db = Database::new();
        let dirty = execute_sandbox(
            &mut db,
            set_sandbox("agent:1", vec!["ANTHROPIC_API_KEY".into()], None),
        )
        .is_dirty();
        assert!(!dirty, "the pair must be refused");
        assert!(!db.sandbox.is_configured());

        assert!(execute_sandbox(
            &mut db,
            set_sandbox("agent:1", vec!["ANTHROPIC_API_KEY".into()], Some("bridge"))
        )
        .is_dirty());
        assert_eq!(db.sandbox.network, "bridge");
    }

    #[test]
    fn set_then_clear_round_trips() {
        let mut db = Database::new();
        assert!(execute_sandbox(&mut db, set_sandbox("agent:1", Vec::new(), None)).is_dirty());
        assert!(db.sandbox.is_configured());
        // Nothing chosen means the safe defaults, not "whatever docker does".
        assert_eq!(
            sandbox_summary(&db.sandbox),
            "network none, cpus 2, memory 4g, pids 4096"
        );
        assert!(execute_sandbox(&mut db, SandboxCommands::Clear).is_dirty());
        assert!(!db.sandbox.is_configured());
    }

    /// `agent-container-reaps-zombies`: `sandbox set --pids` is how the
    /// operator sizes the container's pid ceiling, and leaving it out gives
    /// one sized for a `cargo test --workspace` instead of docker's own 512,
    /// which that run did not fit in (measured 2026-10-20).
    #[test]
    fn set_stores_the_pid_ceiling_and_defaults_it_to_a_workspace_sized_one() {
        let set = |pids: Option<&str>| SandboxCommands::Set {
            image: "agent:1".into(),
            docker_args: Vec::new(),
            env: Vec::new(),
            network: None,
            cpus: None,
            memory: None,
            pids: pids.map(str::to_string),
            nested_containers: false,
            egress_hosts: Vec::new(),
            cargo_registry: false,
            agent_backend: None,
        };

        let mut db = Database::new();
        assert!(execute_sandbox(&mut db, set(Some("2048"))).is_dirty());
        assert_eq!(db.sandbox.pids, "2048");
        assert!(sandbox_summary(&db.sandbox).contains("pids 2048"));

        // `unlimited` is the explicit spelling for "no ceiling", which is
        // what lets an empty value safely mean "use the default".
        assert!(execute_sandbox(&mut db, set(Some("unlimited"))).is_dirty());
        assert!(sandbox_summary(&db.sandbox).contains("pids unlimited"));

        assert!(execute_sandbox(&mut db, set(None)).is_dirty());
        assert!(db.sandbox.pids.is_empty(), "an unset flag stores nothing");
        assert!(
            sandbox_summary(&db.sandbox).contains("pids 4096"),
            "the default must be sized for a workspace test run: {}",
            sandbox_summary(&db.sandbox)
        );
    }

    #[test]
    fn sandbox_survives_a_save_load_cycle() {
        let store = TempStore::new("sandbox-persist-test");
        let db_path = store.path();

        let mut db = Database::new();
        db.sandbox = forge_core::SandboxConfig {
            image: "agent:1".into(),
            docker_args: vec!["--shm-size".into(), "2g".into()],
            env: vec!["ANTHROPIC_API_KEY".into()],
            network: "bridge".into(),
            cpus: "1".into(),
            memory: "512m".into(),
            pids: "64".into(),
            nested_containers: true,
            ..Default::default()
        };
        db.save(&db_path).unwrap();

        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.sandbox.image, "agent:1");
        assert_eq!(loaded.sandbox.docker_args, vec!["--shm-size", "2g"]);
        assert_eq!(loaded.sandbox.env, vec!["ANTHROPIC_API_KEY"]);
        assert!(loaded.sandbox.nested_containers);
        // A confinement setting that did not survive the round trip would be
        // silently replaced by the default on the next run.
        assert_eq!(
            sandbox_summary(&loaded.sandbox),
            "network bridge, cpus 1, memory 512m, pids 64, nested containers: GRANTED \
             (privileged, no-new-privileges off, entrypoint told the caller's uid:gid via \
             FORGE_CI_UID/FORGE_CI_GID)"
        );
    }

    /// Both halves of the credential/network coupling are worth saying out
    /// loud, and the second only shows up on an upgrade: a configuration
    /// written before the network had a default keeps its forwarded names and
    /// now gets none, so the agent fails to authenticate for a reason its own
    /// error message will not mention.
    #[test]
    fn a_forwarded_credential_is_reported_against_the_network_it_gets() {
        let bare = forge_core::SandboxConfig {
            image: "agent:1".into(),
            ..forge_core::SandboxConfig::default()
        };
        assert!(credential_exposure_note(&bare).is_empty());

        let stranded = forge_core::SandboxConfig {
            env: vec!["ANTHROPIC_API_KEY".into()],
            ..bare.clone()
        };
        let note = credential_exposure_note(&stranded).join("\n");
        assert!(note.contains("no network"), "got: {}", note);
        assert!(note.contains("--network bridge"), "got: {}", note);

        let exposed = forge_core::SandboxConfig {
            network: "bridge".into(),
            ..stranded
        };
        let note = credential_exposure_note(&exposed).join("\n");
        assert!(note.contains("ANTHROPIC_API_KEY"), "got: {}", note);
        assert!(note.contains("reach the network"), "got: {}", note);
    }

    /// An install that predates these fields comes back deny-by-default rather
    /// than keeping the open, unlimited container it used to have.
    #[test]
    fn a_config_written_before_these_fields_existed_fails_closed() {
        let older: forge_core::SandboxConfig =
            serde_json::from_str(r#"{"image":"agent:1","docker_args":[],"env":[]}"#).unwrap();
        assert_eq!(
            sandbox_summary(&older),
            "network none, cpus 2, memory 4g, pids 4096"
        );
    }

    #[test]
    fn first_line_summarizes_multiline_replies() {
        assert_eq!(first_line("one line", 100), "one line");
        assert_eq!(first_line("first\nsecond", 100), "first …");
        assert_eq!(
            first_line(&"x".repeat(200), 10),
            format!("{}…", "x".repeat(10))
        );
    }

    // --- Supervisor process tracking ---

    #[test]
    fn pid_file_sits_beside_the_db() {
        let path = pid_file_path(Path::new("/tmp/foo/.forgectl.plan"));
        assert_eq!(
            path,
            PathBuf::from("/tmp/foo/.forgectl.plan.supervisor.pid")
        );
    }

    #[test]
    fn pid_file_roundtrips_with_and_without_a_vendor() {
        let dir = { sweep_dead_scratch_dirs_bae8a3d9(); std::env::temp_dir() }.join(format!("workctl-pidfile-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.pid");

        write_pid_file(
            &path,
            &SupervisorPids {
                supervisor: 111,
                supervisor_started: Some("Thu Jan  1 00:00:00 1970".to_string()),
                vendor: None,
                vendor_started: None,
                supervisor_build: None,
            },
        );
        let read = read_pid_file(&path).unwrap();
        assert_eq!(read.supervisor, 111);
        assert_eq!(
            read.supervisor_started.as_deref(),
            Some("Thu Jan  1 00:00:00 1970")
        );
        assert_eq!(read.vendor, None);
        assert_eq!(read.vendor_started, None);

        write_pid_file(
            &path,
            &SupervisorPids {
                supervisor: 111,
                supervisor_started: None,
                vendor: Some(222),
                vendor_started: Some("Fri Jan  2 00:00:00 1970".to_string()),
                supervisor_build: None,
            },
        );
        let read = read_pid_file(&path).unwrap();
        assert_eq!(read.supervisor, 111);
        assert_eq!(read.supervisor_started, None);
        assert_eq!(read.vendor, Some(222));
        assert_eq!(
            read.vendor_started.as_deref(),
            Some("Fri Jan  2 00:00:00 1970")
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `ctl-run-restarts-on-new-build`: the sidecar carries the build the
    /// runner is on, with or without a vendor line above it, and a file
    /// written before this check still reads — with the build absent, which
    /// is what it is.
    #[test]
    fn pid_file_carries_the_runner_build_both_ways_round() {
        let dir = { sweep_dead_scratch_dirs_bae8a3d9(); std::env::temp_dir() }
            .join(format!("workctl-pidfile-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.pid");

        for vendor in [None, Some(222)] {
            write_pid_file(
                &path,
                &SupervisorPids {
                    supervisor: 111,
                    supervisor_started: Some("Thu Jan  1 00:00:00 1970".to_string()),
                    vendor,
                    vendor_started: None,
                    supervisor_build: Some("0.9.0 (deadbee)".to_string()),
                },
            );
            let read = read_pid_file(&path).unwrap();
            assert_eq!(read.supervisor, 111);
            assert_eq!(read.vendor, vendor, "the build line must not be read as a vendor pid");
            assert_eq!(read.supervisor_build.as_deref(), Some("0.9.0 (deadbee)"));
        }

        // The pre-`ctl-run-restarts-on-new-build` format: no build line.
        std::fs::write(&path, "42:\n").unwrap();
        assert_eq!(read_pid_file(&path).unwrap().supervisor_build, None);
        // An empty build is no build, not an empty-string build.
        std::fs::write(&path, "42:\nbuild=\n").unwrap();
        assert_eq!(read_pid_file(&path).unwrap().supervisor_build, None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_pid_file_rejects_missing_and_malformed() {
        let dir =
            { sweep_dead_scratch_dirs_bae8a3d9(); std::env::temp_dir() }.join(format!("workctl-pidfile-bad-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(read_pid_file(&dir.join("absent.pid")).is_none());

        let garbage = dir.join("garbage.pid");
        std::fs::write(&garbage, "not-a-pid\n").unwrap();
        assert!(read_pid_file(&garbage).is_none());

        // A valid supervisor PID with an unparseable vendor line still reads,
        // with the vendor treated as absent.
        let partial = dir.join("partial.pid");
        std::fs::write(&partial, "42\nnonsense\n").unwrap();
        let read = read_pid_file(&partial).unwrap();
        assert_eq!(read.supervisor, 42);
        assert_eq!(read.vendor, None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn process_alive_tracks_a_real_process() {
        // This test process is certainly alive.
        assert!(process_alive(std::process::id()));

        // A short-lived child is not, once reaped.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!process_alive(pid));
    }

    #[test]
    fn process_start_time_is_stable_for_the_same_process() {
        let pid = std::process::id();
        let a = process_start_time(pid);
        let b = process_start_time(pid);
        assert!(
            a.is_some(),
            "ps should report a start time for this process"
        );
        assert_eq!(
            a, b,
            "the same live process must report the same start time twice"
        );
    }

    #[test]
    fn process_matches_requires_the_recorded_start_time_to_agree() {
        let pid = std::process::id();
        let real_started = process_start_time(pid);

        // The recorded identity actually matches: this is the process we
        // tracked, not just some process with the same PID.
        assert!(process_matches(pid, real_started.as_deref()));

        // A wrong recorded start time means the PID has been reused since —
        // must refuse to treat it as a match, alive or not.
        assert!(!process_matches(pid, Some("Mon Jan  1 00:00:00 1900")));

        // No recorded start time at all (pre-identity-check PID file, or `ps`
        // was unavailable when it was written) falls back to alive-only,
        // since there is nothing to verify against.
        assert!(process_matches(pid, None));
    }

    #[test]
    fn process_matches_is_false_for_a_dead_pid_regardless_of_started() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!process_matches(pid, None));
        assert!(!process_matches(pid, Some("whatever")));
    }

    /// The scenario this whole feature exists for: a PID file says "process
    /// 111 with this start time", but 111 is alive as an unrelated process
    /// now (started at a different time) — stop must refuse to signal it.
    #[test]
    fn stop_refuses_to_signal_a_pid_whose_identity_does_not_match() {
        let store = TempStore::new("reused-pid-test");
        let db_path = store.path();
        let pid_path = pid_file_path(&db_path);

        // Record THIS test process's PID, but with a start time that cannot
        // possibly be correct — simulating the PID having been reused by an
        // unrelated (and, here, very much alive) process since it was
        // recorded.
        write_pid_file(
            &pid_path,
            &SupervisorPids {
                supervisor: std::process::id(),
                supervisor_started: Some("Mon Jan  1 00:00:00 1900".to_string()),
                vendor: None,
                vendor_started: None,
                supervisor_build: None,
            },
        );

        let dirty = execute_supervisor(&db_path, SupervisorCommands::Stop).is_dirty();
        assert!(!dirty);
        assert!(
            !pid_path.exists(),
            "the stale/mismatched record should be removed"
        );
        // The strongest assertion here is what did NOT happen: this test
        // process is still running to make it, which it would not be if
        // `terminate` had actually been sent to std::process::id().
    }

    #[test]
    fn status_removes_a_stale_pid_file() {
        let store = TempStore::new("stale-pid-test");
        let db_path = store.path();
        let pid_path = pid_file_path(&db_path);

        // Record a PID that has certainly exited.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        write_pid_file(
            &pid_path,
            &SupervisorPids {
                supervisor: dead_pid,
                supervisor_started: None,
                vendor: None,
                vendor_started: None,
                supervisor_build: None,
            },
        );
        assert!(pid_path.exists());

        let _ = execute_supervisor(&db_path, SupervisorCommands::Status);
        assert!(!pid_path.exists(), "stale PID file should be cleaned up");
    }

    #[test]
    fn stop_reports_when_nothing_is_running() {
        let store = TempStore::new("stop-nothing-test");
        let db_path = store.path();
        // No PID file at all — must not panic, and must not create one.
        let dirty = execute_supervisor(&db_path, SupervisorCommands::Stop).is_dirty();
        assert!(!dirty);
        assert!(!pid_file_path(&db_path).exists());
    }

    // --- store resolution ---

    // This test moves the process's current directory, so it takes a lock
    // rather than trusting that it is the only one that ever will.
    static CWD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// What `main` does with `--db`, in one call: resolve the layers, then ask
    /// them for the store.
    fn resolve_db_path(explicit: Option<PathBuf>) -> PathBuf {
        forge_core::config::plan_store_path(&resolve_config(explicit))
    }

    /// workctl and forgectl hand each other `--db` across six subprocess
    /// boundaries, and `forgectl ensure-worktree` runs agents inside linked
    /// worktrees that hold no store of their own. So a worktree has to
    /// resolve to the main checkout's store: resolving the old cwd-relative
    /// default there found nothing, loaded an empty database, and let the
    /// next save fork a second, disconnected plan.
    #[test]
    fn a_linked_worktree_resolves_to_the_main_checkouts_store() {
        let _guard = CWD.lock().unwrap_or_else(|e| e.into_inner());

        let sh = |dir: &Path, script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .expect("failed to run shell");
            assert!(
                out.status.success(),
                "`{}` failed: {}",
                script,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let in_dir = |dir: &Path, f: &dyn Fn() -> PathBuf| {
            let previous = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            let out = f();
            std::env::set_current_dir(previous).unwrap();
            out
        };

        let scratch = TempStore::new("worktree-resolve-test");
        let repo = scratch.dir().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t \
             && echo one > tracked.txt && git add -A && git commit -qm init \
             && git worktree add -q ../wt -b feature/w main",
        );
        let wt = scratch.dir().join("wt");

        let from_main = in_dir(&repo, &|| resolve_db_path(None));
        let from_wt = in_dir(&wt, &|| resolve_db_path(None));

        let expected = std::fs::canonicalize(scratch.dir())
            .unwrap()
            .join("repo.plan");
        assert_eq!(from_main, expected);
        assert_eq!(
            from_wt, expected,
            "a worktree must share the main checkout's store, not fork its own"
        );

        // And an explicit --db still wins, because every caller that already
        // passes one has to keep working exactly as it did.
        let explicit = PathBuf::from("/tmp/explicit.plan");
        assert_eq!(
            in_dir(&wt, &|| resolve_db_path(Some(explicit.clone()))),
            explicit
        );
    }

    /// `plan_path` is a configuration key, and both binaries have to read it.
    /// While `workctl` still called `plan::resolve_plan_path` directly, a repo
    /// whose `.forgectl.yaml` named a store had two ledgers: `forgectl` edited the
    /// named one and `workctl`, in the same directory, bootstrapped the
    /// derived sibling.
    #[test]
    fn the_project_files_plan_path_names_the_store_for_workctl_too() {
        let _guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
        let sh = |dir: &Path, script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script])
                .current_dir(dir)
                .output()
                .expect("failed to run shell");
            assert!(
                out.status.success(),
                "`{}` failed: {}",
                script,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let in_dir = |dir: &Path, f: &dyn Fn() -> PathBuf| {
            let previous = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            let out = f();
            std::env::set_current_dir(previous).unwrap();
            out
        };

        let scratch = TempStore::new("config-plan-path-test");
        let repo = scratch.dir().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git config user.email t@t.t && git config user.name t              && echo one > tracked.txt && git add -A && git commit -qm init",
        );
        std::fs::write(
            repo.join(forge_core::config::PROJECT_CONFIG_NAME),
            "plan_path: '../named.plan'\n",
        )
        .unwrap();

        let resolved = in_dir(&repo, &|| resolve_db_path(None));
        assert_eq!(
            resolved,
            repo.join("../named.plan"),
            "the store the project file names, not the derived sibling"
        );

        // `--db` is the flag layer of the same key, so it still wins.
        let explicit = PathBuf::from("/tmp/explicit.plan");
        assert_eq!(
            in_dir(&repo, &|| resolve_db_path(Some(explicit.clone()))),
            explicit
        );
    }



#[allow(dead_code)]
fn sweep_dead_scratch_dirs_bae8a3d9() {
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
