//! What a second host sees when it reads the same repository.
//!
//! Configuration used to be a database write: `set-ci-command` and
//! `set-default-branch` edited the plan store, so the answer lived beside one
//! node's ledger and a fresh clone on another machine had no way to find it.
//! It is now a committed `.forgectl.yaml` at the code repo root, and that
//! claim is only testable from outside the process — one `forgectl` writes the
//! file, `git clone` carries it, and a *different* `forgectl` in a *different*
//! working tree has to answer the same thing.
//!
//! So these run the **real binary**, and they run it with `HOME` and
//! `XDG_CONFIG_HOME` pointed at an empty scratch directory: the operator layer
//! is per-machine, and a test that read the developer's own
//! `~/.config/forgectl/config.yaml` would pass or fail for reasons that have
//! nothing to do with the repository under test.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_6d4092b0();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-config-layering-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn sh(dir: &Path, script: &str) {
    let out = Command::new("sh")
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
}

/// A git repository with one commit, standing in for a project.
fn repo(root: &Path, name: &str) -> PathBuf {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t \
         && echo hi > README.md && git add -A && git commit -qm init",
    );
    repo
}

/// Run `forgectl` inside `dir`, with an empty operator configuration.
///
/// The store is named explicitly on every call so that no test ever derives a
/// sibling store next to a scratch repository and leaves it behind — and, in
/// the tests that assert nothing was created, so that the *only* place a store
/// could appear is one this function named.
fn forgectl(dir: &Path, home: &Path, store: &Path, args: &[&str]) -> Output {
    let config_dir = home.join("config").join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_file = config_dir.join("config.yaml");
    if !config_file.exists() {
        std::fs::write(&config_file, "flowd:\n  socket: /dev/null\n").unwrap();
    }
    crate::support::forgectl()
        .arg("--db")
        .arg(store)
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_CI_COMMAND")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

/// The real uid this test process presents over `SO_PEERCRED` when it
/// connects to flowd — `libc::getuid()`, not the on-disk owner of any
/// path. Those coincide on an ordinary dev machine but diverge inside
/// this repo's own containerized CI gate, which runs test code as root
/// while the bind-mounted worktree keeps its original host-side owner.
fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// A real, in-process flowd (`flowd-gate-authority`) whose `policy.yaml`
/// grants `commands` to this test process's own uid, on a scratch socket —
/// returns that socket's path. `$FORGECTL_CAPS` can no longer grant `gate`
/// at all, so a gate-family command under test needs a real flowd answering
/// "yes" instead of an env var.
fn start_scratch_flowd_granting(commands: &[&str]) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_6d4092b0();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-config-layering-flowd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = dir.join("flowd.sock");
    let listener = forge_flowd::server::bind(&socket_path).unwrap();
    let roots = forge_flowd::server::ServerRoots {
        run_root: dir.join("run"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let gate_ctx = forge_flowd::gate::GateContext {
        policy: vec![forge_flowd::policy::PolicyEntry {
            uid: own_uid(),
            project: "*".to_string(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        push: None,
        repos_root: dir.join("repos"),
        ..forge_flowd::gate::GateContext::default()
    };
    let socket_path_for_serve = socket_path.clone();
    std::thread::spawn(move || {
        // `Duration::ZERO` disables `flowd-lazy-spawn`'s idle self-exit —
        // this test double must keep serving for the whole test binary's
        // lifetime.
        forge_flowd::server::serve(
            listener,
            &socket_path_for_serve,
            std::time::Duration::ZERO,
            &roots,
            forge_flowd::server::NodeGrants::default,
            move || gate_ctx.clone(),
        );
    });
    socket_path
}

/// [`forgectl`], pointed at a real scratch flowd (`start_scratch_flowd_granting`)
/// that grants `set-default-branch` to this process's own uid — the gate
/// authority `set-default-branch` needs since `gate-sha-binding`, now that
/// `flowd-gate-authority` moved it entirely off `$FORGECTL_CAPS`. A separate
/// function rather than a parameter on `forgectl` so every other call in
/// this file keeps running under the default grant, matching the
/// `forgectl_replan` pattern in `tests/plan_archive.rs`.
fn forgectl_gate(dir: &Path, home: &Path, store: &Path, args: &[&str]) -> Output {
    let socket = start_scratch_flowd_granting(&["set-default-branch"]);
    let config_dir = home.join("config").join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        format!("flowd:\n  socket: {}\n", socket.display()),
    )
    .unwrap();
    crate::support::forgectl()
        .arg("--db")
        .arg(store)
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_CI_COMMAND")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// **Criterion 5.** The setting is written into the working tree, committed,
/// cloned, and read back by a binary that has never seen the first repository
/// or its plan store.
#[test]
fn a_second_clone_reads_the_same_trunk_from_the_committed_file() {
    let root = scratch("second-clone");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let origin = repo(&root, "origin");

    let out = forgectl_gate(
        &origin,
        &home,
        &root.join("origin.plan"),
        &["set-default-branch", "trunkish"],
    );
    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    assert!(
        origin.join(".forgectl.yaml").is_file(),
        "the setting must land in a file at the code repo root"
    );
    sh(&origin, "git add -A && git commit -qm 'configure forgectl'");

    sh(&root, "git clone -q origin clone");
    let clone = root.join("clone");
    // A store that does not exist, in a directory the clone has never heard
    // of: nothing but the committed file can be answering here.
    let out = forgectl(
        &clone,
        &home,
        &root.join("clone.plan"),
        &["show-default-branch"],
    );
    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "trunkish\n",
        "the clone must read the committed trunk, and print nothing else on stdout"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The CI command travels the same way, and its stdout is the bare command —
/// the plugin's hooks and the skill both parse it.
#[test]
fn a_second_clone_reads_the_same_ci_command_from_the_committed_file() {
    let root = scratch("clone-ci");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let origin = repo(&root, "origin");

    let out = forgectl(
        &origin,
        &home,
        &root.join("origin.plan"),
        &["set-ci-command", "make check"],
    );
    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    sh(&origin, "git add -A && git commit -qm 'configure forgectl'");
    sh(&root, "git clone -q origin clone");

    let out = forgectl(
        &root.join("clone"),
        &home,
        &root.join("clone.plan"),
        &["show-ci-command"],
    );
    assert_eq!(stdout(&out), "make check\n");

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 6.** Single-player needs no setup: no project file, no operator
/// file, and the answer is still `main` — and no file is created behind the
/// caller's back to make it so.
#[test]
fn a_repo_with_no_config_files_still_answers_main() {
    let root = scratch("no-config");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = repo(&root, "solo");

    let out = forgectl(
        &repo,
        &home,
        &root.join("solo.plan"),
        &["show-default-branch"],
    );
    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    assert_eq!(stdout(&out), "main\n");
    assert!(
        !repo.join(".forgectl.yaml").exists(),
        "a read must not write a configuration file"
    );
    assert!(
        stderr(&out).contains("is the built-in default"),
        "the layer report must say nothing configured it: {}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 4**, end to end: a key in the wrong layer is refused by name,
/// before anything is read or written — so the refusal leaves no plan store
/// behind, exactly as a refused capability does.
#[test]
fn a_misplaced_key_refuses_the_command_and_names_the_layer() {
    let root = scratch("misplaced");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = repo(&root, "proj");
    std::fs::write(repo.join(".forgectl.yaml"), "node:\n  label: 'vm-b'\n").unwrap();

    let store = root.join("proj.plan");
    let out = forgectl(&repo, &home, &store, &["show-default-branch"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "a misplaced key is bad input, not a failed command"
    );
    let err = stderr(&out);
    assert!(err.contains(".forgectl.yaml"), "{}", err);
    assert!(err.contains("'node'"), "{}", err);
    assert!(err.contains("global-only"), "{}", err);
    assert!(err.contains("~/.config/forgectl/config.yaml"), "{}", err);
    assert!(
        !store.exists(),
        "the refusal must happen before the store is touched"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The plan checkout is a git working tree of its own, and standing in it is a
/// workflow the skill actively teaches (`git -C "$ROOT.plan" log`). The
/// project file is the *code* repo's, so a read from inside the store has to
/// answer the code repo's trunk and a write from inside the store has to land
/// in the code repo — not in the ledger's checkout, where no clone of the code
/// repo would ever see it.
#[test]
fn the_store_is_never_where_the_project_file_lives() {
    let root = scratch("inside-the-store");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = repo(&root, "proj");

    // A real plan checkout is a working tree on the `plan` branch, which is
    // the pair of facts that distinguishes it from a code repo that merely
    // happens to be called `something.plan`.
    let store = root.join("proj.plan");
    std::fs::create_dir_all(&store).unwrap();
    sh(
        &store,
        "git init -qb plan && git config user.email t@t.t && git config user.name t \
         && git commit -q --allow-empty -m init",
    );

    let out = forgectl_gate(&repo, &home, &store, &["set-default-branch", "trunkish"]);
    assert!(out.status.success(), "stderr:\n{}", stderr(&out));

    let out = forgectl(&store, &home, &store, &["show-default-branch"]);
    assert_eq!(
        stdout(&out),
        "trunkish\n",
        "standing in the store must still read the code repo's project file"
    );

    let out = forgectl_gate(&store, &home, &store, &["set-default-branch", "second"]);
    assert!(out.status.success(), "stderr:\n{}", stderr(&out));
    assert!(
        !store.join(".forgectl.yaml").exists(),
        "the ledger's checkout is not where a project setting belongs"
    );
    assert!(
        std::fs::read_to_string(repo.join(".forgectl.yaml"))
            .unwrap()
            .contains("second"),
        "the edit belongs to the code repo, one directory over"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The environment layer sits above the committed file, so one invocation can
/// be redirected without editing anything every other clone reads.
#[test]
fn an_env_var_beats_the_committed_file() {
    let root = scratch("env-beats-file");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = repo(&root, "proj");
    std::fs::write(repo.join(".forgectl.yaml"), "trunk: 'filed'\n").unwrap();

    let store = root.join("proj.plan");
    assert_eq!(
        stdout(&forgectl(&repo, &home, &store, &["show-default-branch"])),
        "filed\n"
    );

    let out = crate::support::forgectl()
        .arg("--db")
        .arg(&store)
        .arg("show-default-branch")
        .current_dir(&repo)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("FORGECTL_TRUNK", "envish")
        .env_remove("FORGECTL_CAPS")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(stdout(&out), "envish\n");
    assert!(
        stderr(&out).contains("$FORGECTL_TRUNK"),
        "the layer report must name the variable: {}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 2.** The operator file is read, and what it holds is
/// operator-scoped: the default agent identity for this human on this node.
/// Which layer wins between the two files is settled by the unit tests in
/// `forge_core::config`; what this one proves is that the file is found at
/// all, at the XDG path, by the real binary.
#[test]
fn the_operator_file_supplies_the_default_agent_identity() {
    let root = scratch("operator-layer");
    let home = root.join("home");
    let config_dir = home.join("config").join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        "agent_name: 'operator-agent'\nlogs:\n  retention_days: 7\n  grep_horizon_days: 3\n",
    )
    .unwrap();
    let repo = repo(&root, "proj");

    // `show-capabilities` names the caller, and the caller's identity is the
    // `agent_name` key — which is how a global-only key becomes observable
    // without inventing a command to print it.
    let out = forgectl(
        &repo,
        &home,
        &root.join("proj.plan"),
        &["show-capabilities"],
    );
    assert!(
        stdout(&out).contains("operator-agent"),
        "the operator file must supply the default agent identity: {}",
        stdout(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `flowd-ci-sandbox-without-docker`: while the privilege refusal is opt-in,
/// a project that asks for `nested_containers` or a privileged docker arg
/// without declaring `ci.sandbox` is warned on stderr at every load, naming
/// ARCH-P-006 and the rule as it stands, never a future trigger
/// (`ci-sandbox-warning-trigger-current`). The command still runs; a
/// declared project with the same request is refused.
#[test]
fn an_undeclared_privilege_request_warns_at_every_load() {
    let root = scratch("ci-privilege-warning");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = repo(&root, "proj");
    let store = root.join("proj.plan");
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  command: 'true'\n  capabilities: ['nested_containers']\n",
    )
    .unwrap();
    for _ in 0..2 {
        let out = forgectl(&repo, &home, &store, &["show-default-branch"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let err = stderr(&out);
        assert!(err.contains("ARCH-P-006"), "{err}");
        assert!(err.contains("nested_containers"), "{err}");
        assert!(
            err.contains("applies only to a project that declares"),
            "{err}"
        );
        assert!(!err.contains("ci-docker-test-lane"), "{err}");
    }
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  command: 'true'\n  docker_args: ['--privileged']\n",
    )
    .unwrap();
    let err = stderr(&forgectl(&repo, &home, &store, &["show-default-branch"]));
    assert!(
        err.contains("--privileged") && err.contains("ARCH-P-006"),
        "{err}"
    );
    std::fs::write(repo.join(".forgectl.yaml"), "ci:\n  command: 'true'\n").unwrap();
    let err = stderr(&forgectl(&repo, &home, &store, &["show-default-branch"]));
    assert!(
        !err.contains("ARCH-P-006"),
        "nothing privileged, nothing to warn: {err}"
    );
    std::fs::write(
        repo.join(".forgectl.yaml"),
        "ci:\n  command: 'true'\n  sandbox: [docker]\n  capabilities: ['nested_containers']\n",
    )
    .unwrap();
    let out = forgectl(&repo, &home, &store, &["show-default-branch"]);
    assert!(!out.status.success(), "a declared project is refused");
    assert!(
        stderr(&out).contains("CI sandbox refuses 'nested_containers'"),
        "{}",
        stderr(&out)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_6d4092b0() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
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
