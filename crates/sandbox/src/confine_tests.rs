//! [`super::docker_argv`] and [`super::confine`]: the flags one
//! [`forge_core::SandboxConfig`] becomes, and what a real container does with
//! them. The orphan-reaping half of those defaults lives next door in
//! [`super::reaping_tests`].

use super::*;

pub(super) fn config(image: &str) -> SandboxConfig {
    SandboxConfig {
        image: image.to_string(),
        ..SandboxConfig::default()
    }
}

#[test]
fn sandbox_splices_the_command_at_its_token() {
    let wrapper: Vec<String> = ["bwrap", "--bind", "/w", "/w", "--", "{cmd}"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let args: Vec<String> = ["-p", "hello"].iter().map(|s| s.to_string()).collect();
    let (program, argv) = apply_sandbox(&wrapper, "claude", &args).unwrap();
    assert_eq!(program, "bwrap");
    assert_eq!(
        argv,
        vec!["--bind", "/w", "/w", "--", "claude", "-p", "hello"]
    );
}

#[test]
fn sandbox_without_a_command_token_is_rejected() {
    let wrapper: Vec<String> = ["bwrap", "--bind", "/w"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let err = apply_sandbox(&wrapper, "claude", &[]).unwrap_err();
    assert!(err.contains("{cmd}"), "got: {}", err);
}

/// A config with no image is refused rather than producing an argv that
/// would run `docker run ... "" {cmd}` and fail confusingly at spawn time.
#[test]
fn docker_argv_needs_an_image() {
    let err = docker_argv(&SandboxConfig::default(), Path::new("/tmp"), &[]).unwrap_err();
    assert!(err.contains("no sandbox image"), "got: {}", err);
}

/// No knobs set at all: every deny-by-default flag is still present.
#[test]
fn docker_argv_applies_every_default_with_nothing_configured() {
    let argv = docker_argv(&config("agent:1"), Path::new("/tmp"), &[]).unwrap();
    assert!(argv.contains(&"--network=none".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--cpus=2".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--memory=4g".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--memory-swap=4g".to_string()), "{:?}", argv);
    assert!(
        argv.contains(&"--pids-limit=4096".to_string()),
        "{:?}",
        argv
    );
    // `agent-container-reaps-zombies`: pid 1 reaps orphans, always.
    assert!(argv.contains(&"--init".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
    assert!(
        argv.contains(&"--security-opt=no-new-privileges".to_string()),
        "{:?}",
        argv
    );
    assert_eq!(argv.last().unwrap(), CMD_PLACEHOLDER);
    assert_eq!(argv[argv.len() - 2], "agent:1");
}

/// Defeat run for `nested_containers` (`sandbox-docker-in-docker`): with
/// the field left at its default `false`, nothing about the argv changes
/// — no `--privileged`, no relaxed hardening, no grant signal forwarded.
/// The existing no-DinD guarantee is provably unchanged for anything
/// that does not opt in.
#[test]
fn nested_containers_defaults_to_false_and_changes_nothing() {
    let argv = docker_argv(&config("agent:1"), Path::new("/tmp"), &[]).unwrap();
    assert!(!argv.contains(&"--privileged".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
    assert!(
        argv.contains(&"--security-opt=no-new-privileges".to_string()),
        "{:?}",
        argv
    );
    assert!(argv.contains(&"--user".to_string()), "{:?}", argv);
    assert!(
        !argv.contains(&"FORGE_NESTED_CONTAINERS=1".to_string()),
        "{:?}",
        argv
    );
    assert!(
        !argv.iter().any(|a| a.contains("docker.sock")),
        "{:?}",
        argv
    );
}

/// Opting in relaxes exactly the three hardening defaults the acceptance
/// criteria name (`--cap-drop=ALL`, `no-new-privileges`, non-root
/// `--user`), grants `--privileged` instead, and forwards the one signal
/// an image can act on — never a host socket mount, opted in or not.
#[test]
fn nested_containers_grants_privilege_and_relaxes_only_those_three_defaults() {
    let cfg = SandboxConfig {
        image: "ci:1".to_string(),
        nested_containers: true,
        ..SandboxConfig::default()
    };
    let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
    assert!(argv.contains(&"--privileged".to_string()), "{:?}", argv);
    assert!(!argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
    assert!(
        !argv.contains(&"--security-opt=no-new-privileges".to_string()),
        "{:?}",
        argv
    );
    assert!(!argv.contains(&"--user".to_string()), "{:?}", argv);
    assert!(
        argv.contains(&"FORGE_NESTED_CONTAINERS=1".to_string()),
        "{:?}",
        argv
    );
    // `ci-container-drops-root`: no `--user`, but the entrypoint is told
    // who the caller is so the command need not stay root.
    let uid = argv
        .iter()
        .find_map(|a| a.strip_prefix("FORGE_CI_UID="))
        .unwrap_or_else(|| panic!("FORGE_CI_UID missing: {argv:?}"));
    let gid = argv
        .iter()
        .find_map(|a| a.strip_prefix("FORGE_CI_GID="))
        .unwrap_or_else(|| panic!("FORGE_CI_GID missing: {argv:?}"));
    assert!(
        uid.parse::<u32>().is_ok() && gid.parse::<u32>().is_ok(),
        "{argv:?}"
    );
    // Every other default this opt-in does not name is untouched.
    assert!(argv.contains(&"--network=none".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--cpus=2".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--memory=4g".to_string()), "{:?}", argv);
    assert!(
        argv.contains(&"--pids-limit=4096".to_string()),
        "{:?}",
        argv
    );
    // A nested engine bootstraps a daemon of its own and orphans more,
    // not less, so the reaper is one of the defaults it keeps.
    assert!(argv.contains(&"--init".to_string()), "{:?}", argv);
    // The one guarantee that never moves, opted in or not.
    assert!(
        !argv.iter().any(|a| a.contains("docker.sock")),
        "{:?}",
        argv
    );
}

/// An operator's own `--privileged` in `docker_args` already suppressed
/// `--cap-drop=ALL` before this field existed (the manual escape hatch
/// this field formalizes) — confirm that path still works with
/// `nested_containers` left at its default.
#[test]
fn manual_privileged_docker_arg_still_suppresses_cap_drop_without_the_field() {
    let cfg = SandboxConfig {
        image: "ci:1".to_string(),
        docker_args: vec!["--privileged".to_string()],
        ..SandboxConfig::default()
    };
    let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
    assert!(!argv.contains(&"--cap-drop=ALL".to_string()), "{:?}", argv);
    // But nested_containers itself was never set, so the grant signal
    // and the other two relaxations do not follow automatically from an
    // operator's own docker_args alone.
    assert!(
        !argv.contains(&"FORGE_NESTED_CONTAINERS=1".to_string()),
        "{:?}",
        argv
    );
    assert!(
        argv.contains(&"--security-opt=no-new-privileges".to_string()),
        "{:?}",
        argv
    );
    assert!(argv.contains(&"--user".to_string()), "{:?}", argv);
}

/// `sandbox_summary` must always name the grant when present — the
/// acceptance criterion that this be "visibly different in
/// show-feature/describe-style output."
#[test]
fn sandbox_summary_names_nested_containers_when_granted() {
    let plain = config("agent:1");
    assert!(
        !sandbox_summary(&plain).contains("nested"),
        "{}",
        sandbox_summary(&plain)
    );
    let nested = SandboxConfig {
        image: "agent:1".to_string(),
        nested_containers: true,
        ..SandboxConfig::default()
    };
    let summary = sandbox_summary(&nested);
    assert!(summary.contains("nested containers"), "{}", summary);
    assert!(summary.contains("GRANTED"), "{}", summary);
}

/// The one bind mount a CI job needs: its own throwaway worktree, nothing
/// else — no shadow git directory, no plan store, no sibling worktree.
#[test]
fn docker_argv_mounts_exactly_the_given_volumes() {
    let argv = docker_argv(
        &config("ci:1"),
        Path::new("/work/wt-1"),
        &["/work/wt-1:/work/wt-1".to_string()],
    )
    .unwrap();
    let v_at = argv.iter().position(|a| a == "-v").unwrap();
    assert_eq!(argv[v_at + 1], "/work/wt-1:/work/wt-1");
    // And no second `-v`: exactly one mount, not the agent's multi-mount
    // shadow layout.
    assert_eq!(argv.iter().filter(|a| a.as_str() == "-v").count(), 1);
    let w_at = argv.iter().position(|a| a == "-w").unwrap();
    assert_eq!(argv[w_at + 1], "/work/wt-1");
}

#[test]
fn retained_argv_labels_the_container_and_neutralizes_only_operator_rm() {
    let mut retained = config("ci:1");
    retained.docker_args = vec![
        "--rm".to_string(),
        "--cidfile".to_string(),
        "/tmp/operator.cid".to_string(),
    ];
    let argv = docker_argv_retained(
        &retained,
        Path::new("/work/wt-1"),
        &[],
        "forgectl.cost.run=test",
    )
    .unwrap();
    assert!(!argv.iter().any(|arg| arg == "--rm"), "{:?}", argv);
    let at = argv.iter().position(|arg| arg == "--label").unwrap();
    assert_eq!(argv[at + 1], "forgectl.cost.run=test");
    let cid = argv.iter().position(|arg| arg == "--cidfile").unwrap();
    assert_eq!(argv[cid + 1], "/tmp/operator.cid");

    let ordinary = docker_argv(&config("ci:1"), Path::new("/work/wt-1"), &[]).unwrap();
    assert!(ordinary.iter().any(|arg| arg == "--rm"));
    assert!(!ordinary.iter().any(|arg| arg == "--label"));
}

/// An operator's `--arg` replaces the harness's answer to the same
/// question rather than being appended alongside it.
#[test]
fn an_explicit_network_flag_suppresses_the_default() {
    let cfg = SandboxConfig {
        docker_args: vec!["--network=host".into()],
        ..config("agent:1")
    };
    let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
    assert!(!argv.contains(&"--network=none".to_string()), "{:?}", argv);
    assert!(argv.contains(&"--network=host".to_string()), "{:?}", argv);
}

#[test]
fn env_names_are_forwarded_without_values() {
    let cfg = SandboxConfig {
        env: vec!["ANTHROPIC_API_KEY".to_string()],
        ..config("agent:1")
    };
    let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
    let e_at = argv.iter().position(|a| a == "ANTHROPIC_API_KEY").unwrap();
    assert_eq!(argv[e_at - 1], "-e");
}

#[test]
fn confine_wraps_the_program_and_args_together() {
    let (program, argv) = confine(
        &config("ci:1"),
        Path::new("/w"),
        &["/w:/w".to_string()],
        "sh",
        &["-c".to_string(), "true".to_string()],
    )
    .unwrap();
    assert_eq!(program, "docker");
    assert_eq!(argv.last().unwrap(), "true");
    assert_eq!(argv[argv.len() - 2], "-c");
    assert_eq!(argv[argv.len() - 3], "sh");
}

/// Criterion 2's third option: "the image is the operator's choice — a
/// local image, a remote reference, or a Dockerfile the harness builds."
/// Real evidence, not a stub: a Dockerfile that layers a marker file onto
/// `alpine:3`, built and run for real, and a command that can only see
/// the marker if the build actually happened.
#[test]
fn a_dockerfile_spec_is_built_and_the_built_image_is_what_runs() {
    if !docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let dir = {
        sweep_dead_scratch_dirs_7dbc1fbf();
        std::env::temp_dir()
    }
    .join(format!(
        "forge-sandbox-dockerfile-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dockerfile = dir.join("Dockerfile");
    std::fs::write(
        &dockerfile,
        "FROM alpine:3\nRUN echo built > /built-by-forge-sandbox.txt\n",
    )
    .unwrap();

    let cfg = config(&format!("dockerfile:{}", dockerfile.display()));
    let argv = docker_argv(&cfg, &dir, &[]).unwrap();
    // The argv names the *built* tag, never the literal spec — a caller
    // reading it back (the run log, `sandbox show`) must see an image
    // `docker run` can actually use.
    assert!(
        argv.iter().any(|a| a.starts_with("forge-sandbox/")),
        "{:?}",
        argv
    );
    assert!(
        !argv.iter().any(|a| a.starts_with("dockerfile:")),
        "the raw spec leaked into the argv: {:?}",
        argv
    );

    let (program, args) = confine(
        &cfg,
        &dir,
        &[],
        "sh",
        &[
            "-c".to_string(),
            "cat /built-by-forge-sandbox.txt".to_string(),
        ],
    )
    .unwrap();
    let out = Command::new(&program)
        .args(&args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {} {:?}: {}", program, args, e));
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("built"),
        "the container did not run the image the Dockerfile built: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A `dockerfile:` spec naming a file that is not there is a build
/// failure named plainly, not a `docker run` failure blaming an image
/// that was never resolved.
#[test]
fn a_missing_dockerfile_is_refused_by_name() {
    let cfg = config("dockerfile:/definitely/not/a/real/Dockerfile-forge-sandbox-test");
    let err = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap_err();
    assert!(err.contains("cannot read Dockerfile"), "{}", err);
}

/// `docker-api-job-keeps-granted-egress`: the default bridge and a
/// user-defined egress network can both take the run network as a second
/// network. Every combination docker cannot make is refused by name.
#[test]
fn a_second_network_is_connectable_only_where_docker_can_connect_it() {
    let run = vec!["forge-ci-r1".to_string()];
    assert_eq!(check_connectable("bridge", &run), Ok(()));
    assert_eq!(check_connectable("default", &run), Ok(()));
    assert_eq!(check_connectable("forgectl-egress", &run), Ok(()));
    assert_eq!(check_connectable("none", &[]), Ok(()));
    for primary in ["none", "", "host", "container:abc"] {
        let err = check_connectable(primary, &run).unwrap_err();
        assert!(err.contains("forge-ci-r1"), "{err}");
        assert!(err.contains("cannot be joined"), "{err}");
    }
    for extra in ["host", "none", "bridge", "container:x"] {
        let err = check_connectable("forgectl-egress", &[extra.to_string()]).unwrap_err();
        assert!(err.contains(extra), "{err}");
    }
    let err = check_connectable("forge-ci-r1", &run).unwrap_err();
    assert!(err.contains("both"), "{err}");
}

#[test]
fn a_run_argv_becomes_the_same_create_argv() {
    let run: Vec<String> = [
        "run",
        "-i",
        "--network=bridge",
        "alpine:3",
        "sh",
        "-c",
        "true",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let create = run_argv_as_create(&run).unwrap();
    assert_eq!(create[0], "create");
    assert_eq!(create[1..], run[1..]);
    assert!(run_argv_as_create(&["exec".to_string()]).is_err());
    assert!(run_argv_as_create(&["run".into(), "-d".into(), "alpine:3".into()]).is_err());
}

#[test]
fn effective_network_reads_either_spelling_of_the_flag() {
    let two = SandboxConfig {
        docker_args: vec!["--network".into(), "none".into()],
        ..config("agent:1")
    };
    assert_eq!(effective_network(&two), "none");

    let one = SandboxConfig {
        docker_args: vec!["--net=host".into()],
        ..config("agent:1")
    };
    assert_eq!(effective_network(&one), "host");

    assert_eq!(effective_network(&SandboxConfig::default()), "none");
}

#[test]
fn sandbox_summary_names_every_knob() {
    let cfg = SandboxConfig {
        memory: "1g".into(),
        pids: "8".into(),
        ..config("agent:1")
    };
    let summary = sandbox_summary(&cfg);
    assert!(summary.contains("network none"), "{}", summary);
    assert!(summary.contains("memory 1g"), "{}", summary);
    assert!(summary.contains("pids 8"), "{}", summary);
}

// --- Docker presence: real, against the docker on this host ---

/// This host has Docker (the feature's test plan requires real integration
/// tests, not stubs), so this is the two-phase proof that
/// `docker_available`/`refuse_without_docker` actually probe something
/// rather than being hardcoded `true`: the real binary answers, and a
/// `PATH` with no `docker` on it does not.
#[test]
fn docker_availability_reflects_whether_docker_is_actually_on_path() {
    if !docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    assert!(refuse_without_docker().is_ok());
}

/// Defeat run for the refusal, without mutating this process's `PATH`
/// (shared by every test thread `cargo test` runs concurrently): probing a
/// binary that does not exist must answer "not available" and the
/// refusal built from that answer must name Docker rather than silently
/// reporting success.
#[test]
fn a_missing_binary_is_reported_as_unavailable_not_as_present() {
    assert!(!program_answers_version(
        "definitely-not-a-real-docker-binary-forge-sandbox-test"
    ));
    // And a required real binary still answers true right beside it, so
    // this is a property of the probe and not of every program name.
    assert!(program_answers_version("git"));
}

// --- `ci-target-cache-path-dependent-binaries` ---

#[test]
fn every_working_directory_is_mounted_at_the_stable_path() {
    let a = stable_workdir_mount(Path::new("/drive2/home/u/superfield/ctl"));
    let b = stable_workdir_mount(Path::new("/drive2/home/u/tmp/wt/wt-feature"));
    assert_eq!(a.volume, "/drive2/home/u/superfield/ctl:/workspace");
    assert_eq!(b.volume, "/drive2/home/u/tmp/wt/wt-feature:/workspace");
    assert_eq!(a.container_dir, b.container_dir);
    assert_eq!(a.container_dir, PathBuf::from(STABLE_WORKDIR));
    let argv = docker_argv(
        &SandboxConfig {
            image: "alpine:3".into(),
            ..SandboxConfig::default()
        },
        &b.container_dir,
        std::slice::from_ref(&b.volume),
    )
    .unwrap();
    let w = argv.iter().position(|x| x == "-w").unwrap();
    assert_eq!(argv[w + 1], "/workspace");
    assert!(argv.iter().any(|x| x == &b.volume));
}

/// The container's `--user` still comes from the *host* directory's
/// owner — `/workspace` has no owner on the host — while `-w` is the
/// stable path. This is the shape both flowd's step spawn and the
/// confined CI runner build through `confine_retained_in`.
#[test]
fn the_stable_mount_keeps_the_host_owner_for_user_and_the_stable_path_for_w() {
    let host =
        std::env::temp_dir().join(format!("forge-sandbox-stable-owner-{}", std::process::id()));
    std::fs::create_dir_all(&host).unwrap();
    let mount = stable_workdir_mount(&host);
    let (program, argv) = confine_retained_in(
        &SandboxConfig {
            image: "alpine:3".into(),
            ..SandboxConfig::default()
        },
        &host,
        &mount,
        &[],
        "forgectl.test=stable",
        "sh",
        &["-c".to_string(), "true".to_string()],
    )
    .unwrap();
    assert_eq!(program, "docker");
    let w = argv.iter().position(|x| x == "-w").unwrap();
    assert_eq!(argv[w + 1], STABLE_WORKDIR);
    let (uid, gid) = owner_of_path(&host).unwrap();
    let u = argv
        .iter()
        .position(|x| x == "--user")
        .expect("--user from the host owner");
    assert_eq!(argv[u + 1], format!("{uid}:{gid}"));
    assert!(argv.iter().any(|x| x == &mount.volume), "{argv:?}");
    let _ = std::fs::remove_dir_all(&host);
}

#[test]
fn host_paths_under_the_working_directory_are_translated_and_nothing_else_is() {
    let host = Path::new("/drive2/home/u/tmp/wt/wt-feature");
    let container = Path::new(STABLE_WORKDIR);
    let t = |v: &str| translate_host_path(v, host, container);
    assert_eq!(
        t("/drive2/home/u/tmp/wt/wt-feature/.forgectl-ci-report-1"),
        "/workspace/.forgectl-ci-report-1"
    );
    assert_eq!(t("/drive2/home/u/tmp/wt/wt-feature"), "/workspace");
    // A sibling that merely shares the prefix is not inside the directory.
    assert_eq!(
        t("/drive2/home/u/tmp/wt/wt-feature-two/x"),
        "/drive2/home/u/tmp/wt/wt-feature-two/x"
    );
    assert_eq!(t("/workspace/target"), "/workspace/target");
    assert_eq!(t("not a path"), "not a path");
    assert_eq!(t("/etc/hosts"), "/etc/hosts");
    let env = translate_env(
        &[
            (
                "FORGECTL_CI_REPORT".into(),
                "/drive2/home/u/tmp/wt/wt-feature/r".into(),
            ),
            ("CARGO_TARGET_DIR".into(), "/workspace/target".into()),
        ],
        host,
        container,
    );
    assert_eq!(env[0].1, "/workspace/r");
    assert_eq!(env[1].1, "/workspace/target");
    assert_eq!(
        translate_host_path("/x/y", Path::new(""), container),
        "/x/y"
    );
}

/// `ci-worktree-git-unusable-in-container`: a linked worktree gets its
/// repository's common git directory mounted read-only at the host path
/// its gitfile names; a main checkout gets nothing extra.
#[test]
fn a_linked_worktree_mounts_its_common_git_dir_read_only_and_a_main_checkout_mounts_nothing() {
    let root = std::env::temp_dir().join(format!("forge-sandbox-gitmount-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let sh = |dir: &Path, script: &str| {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{script}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    sh(&repo, "git init -qb main && git config user.email t@t.t && git config user.name t && echo x > f && git add -A && git commit -qm init && git worktree add -q ../wt -b feature/x main");
    let wt = root.join("wt");
    let mounts = git_common_dir_mounts(&wt);
    let common = repo.join(".git").canonicalize().unwrap();
    assert_eq!(
        mounts,
        vec![format!("{}:{}:ro", common.display(), common.display())]
    );
    assert!(
        git_common_dir_mounts(&repo).is_empty(),
        "a main checkout needs no extra mount"
    );
    assert!(
        git_common_dir_mounts(&root).is_empty(),
        "a plain directory needs none either"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rust_build_defaults_apply_unless_off_or_already_set() {
    let on = rust_build_defaults(false, &[], &[]);
    assert_eq!(
        on,
        vec![
            ("CARGO_INCREMENTAL", "0"),
            ("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "1 day")
        ]
    );
    assert!(
        rust_build_defaults(true, &[], &[]).is_empty(),
        "FORGE_RUST_DEFAULTS=0 turns them off"
    );
    // An operator's own value wins, in either spelling, and a forwarded name too.
    let args = vec!["-e".to_string(), "CARGO_INCREMENTAL=1".to_string()];
    let set = rust_build_defaults(
        false,
        &args,
        &["CARGO_CACHE_AUTO_CLEAN_FREQUENCY".to_string()],
    );
    assert!(set.is_empty(), "{set:?}");
}

#[test]
fn a_sandboxed_build_gets_the_rust_defaults_in_its_argv() {
    if std::env::var("FORGE_RUST_DEFAULTS")
        .map(|v| v == "0")
        .unwrap_or(false)
    {
        return; // the process itself runs with the defaults off
    }
    let argv = docker_argv(&config("agent:1"), Path::new("/tmp"), &[]).unwrap();
    assert!(
        argv.contains(&"CARGO_INCREMENTAL=0".to_string()),
        "{:?}",
        argv
    );
    assert!(
        argv.contains(&"CARGO_CACHE_AUTO_CLEAN_FREQUENCY=1 day".to_string()),
        "{:?}",
        argv
    );
    // An operator's own setting replaces the default, not adds to it.
    let mut cfg = config("agent:1");
    cfg.docker_args = vec!["-e".to_string(), "CARGO_INCREMENTAL=1".to_string()];
    let argv = docker_argv(&cfg, Path::new("/tmp"), &[]).unwrap();
    assert!(
        !argv.contains(&"CARGO_INCREMENTAL=0".to_string()),
        "{:?}",
        argv
    );
}
