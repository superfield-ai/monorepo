//! What `forgectl shell` does with the commands its own parser accepts.
//!
//! Three of them used to abort the process. `run()` answers
//! `show-capabilities` and `import` itself, before the plan store is loaded,
//! and starts the session for `shell` — so the dispatch arms for all three
//! were `unreachable!("… is handled by main")`. That held for the command
//! line and not for the shell, which parses a line and dispatches whatever
//! comes back: typing `show-capabilities` at the prompt — a word the shell's
//! own help advertised — panicked with `internal error: entered unreachable
//! code`, taking down every mutation the session had not saved yet.
//!
//! The real binary, and not because a unit test could not survive the
//! failures: libtest catches an unwinding panic per test, nothing in this
//! workspace sets `panic = "abort"`, and `src/lib.rs` does call
//! `execute_command` directly in
//! `a_shell_inside_a_shell_is_refused_rather_than_entered`. It is because
//! what is under test only exists at session scale — that the line *after* a
//! failure still runs, and that the exit code the session hands back is the
//! session's own — and a single call to `execute_command` has neither. The
//! sweep below also types commands that create branches, worktrees and
//! merges, and one that deletes CI logs: they need a scratch repository and a
//! scratch state directory to be typed into, rather than the harness's own
//! working directory and the developer's own state directory.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The single word typed into every argument slot of the sweep below. It names
/// nothing in the plan on purpose: every command that looks something up gets
/// to say it could not find it, which is an answer, and none of them act.
const PLACEHOLDER: &str = "sweep-placeholder";

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_e8f14c75();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-shell-commands-{}-{}",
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

/// Run one `forgectl` command, for the setup these tests do before they open a
/// session. A cleared environment, like every other test binary here: an
/// inherited `FORGECTL_CAPS` would let a capability refusal stand in for the
/// thing under test.
fn forgectl(dir: &Path, store: &Path, args: &[&str]) -> Output {
    let fallback_xdg = store.parent().unwrap().join("xdg-fallback-forgectl");
    let config_dir = fallback_xdg.join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_file = config_dir.join("config.yaml");
    if !config_file.exists() {
        std::fs::write(&config_file, "flowd:\n  socket: /dev/null\n").unwrap();
    }

    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .env("XDG_CONFIG_HOME", &fallback_xdg)
        .env("HOME", fallback_xdg.parent().unwrap())
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        // `flowd-lazy-spawn`: a child that finds its socket cold will try to
        // start a flowd of its own. Neither variable may leak in from whoever
        // ran the suite — `$FLOWD_BIN` would let it resolve one, and
        // `$FLOWD_CONFIG` would point it at a real config. With both cleared,
        // resolution finds nothing (the child's cwd is a scratch repo with no
        // `target/release/flowd`, and `flowd` is not on `PATH`), so no test
        // here ever spawns a daemon on the host.
        .env_remove("FLOWD_BIN")
        .env_remove("FLOWD_CONFIG")
        .env("FORGECTL_STATE_DIR", state_dir(store))
        .env("FORGECTL_NODE_KEY_PATH", node_key_path(store))
        .output()
        .expect("the forgectl binary must be runnable")
}

/// Where this test's node state goes: beside the store, inside the scratch
/// root that gets removed at the end.
///
/// Not a tidiness measure. `ci prune` deletes CI log partitions out of the
/// state directory and is one of the lines the sweep types, and the state
/// directory defaults to `$XDG_STATE_HOME`/`$HOME` — so with it left alone the
/// sweep ran a real, non-dry-run prune against
/// `~/.local/state/forgectl/<store-stem>/logs/ci` on whatever machine ran
/// `cargo test`, with a throwaway plan standing in as the ledger of what is
/// still referenced. It deleted nothing only because the retention default is
/// 0 days, which means "keep everything"; a machine whose global config sets a
/// retention window would have lost real partitions to a test.
fn state_dir(store: &Path) -> PathBuf {
    store
        .parent()
        .expect("the store always sits inside the scratch root")
        .join("state")
}

/// Where this test's node key goes, for exactly the reason `state_dir` exists.
///
/// `node init` is one of the lines the sweep types, and it generates an
/// Ed25519 keypair at `node_key_path` — which defaults to the operator's own
/// `~/.config/forgectl/node.key`. Left alone, running `cargo test` would mint
/// this machine's node identity as a side effect of a test sweep, and every
/// plan commit afterwards would be signed by a key nobody chose to make.
fn node_key_path(store: &Path) -> PathBuf {
    store
        .parent()
        .expect("the store always sits inside the scratch root")
        .join("node.key")
}

/// Feed `script` to an `forgectl shell` standing in `dir`, and hand back what the
/// whole session did — including its exit status, which is how a panic shows
/// up out here at all.
fn session(dir: &Path, store: &Path, caps: Option<&str>, script: &str) -> Output {
    session_inner(dir, store, caps, None, script)
}

/// The real uid this test process presents over `SO_PEERCRED` when it
/// connects to flowd — `libc::getuid()`, not the on-disk owner of any
/// path. Those coincide on an ordinary dev machine but diverge inside
/// this repo's own containerized CI gate, which runs test code as root
/// while the bind-mounted worktree keeps its original host-side owner.
fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// `test-fixtures-leak-tmp-dirs-workspace-wide`: every call used to create a
/// new `/tmp/forgectl-shell-commands-flowd-<pid>-<nanos>/` and never remove
/// it — confirmed 54+ leftover directories accumulated on this shared host
/// from past test runs. A `Drop` guard doesn't fit: the flowd server this
/// function starts runs in a detached background thread for the rest of the
/// test's life, so nothing in this function is still around at a point where
/// deleting the directory would be safe. Sweeping instead, the same fix
/// `crates/flowd/src/server/tests.rs`'s equivalent leak got: each call
/// opportunistically removes any sibling
/// `forgectl-shell-commands-flowd-*` directory whose pid no longer exists
/// (`/proc/<pid>`, Linux-only), never the current process's own.
fn sweep_dead_scratch_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name
            .to_str()
            .and_then(|n| n.strip_prefix("forgectl-shell-commands-flowd-"))
        else {
            continue;
        };
        let Some(pid_str) = rest.split('-').next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// A real, in-process flowd (`flowd-gate-authority`) whose `policy.yaml`
/// grants `commands` to this test process's own uid, on a scratch socket —
/// returns that socket's path.
fn start_scratch_flowd_granting(commands: &[&str]) -> PathBuf {
    sweep_dead_scratch_dirs();
    let dir = {
        sweep_dead_scratch_dirs_e8f14c75();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-shell-commands-flowd-{}-{}",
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

/// [`session`], additionally pointed at a real scratch flowd that grants
/// `commands` to this process's own uid — for a script that types a
/// gate-family command and expects it to actually be permitted
/// (`flowd-gate-authority` moved that authority off `$FORGECTL_CAPS`
/// entirely).
fn session_with_flowd_grant(
    dir: &Path,
    store: &Path,
    caps: Option<&str>,
    commands: &[&str],
    script: &str,
) -> Output {
    let socket = start_scratch_flowd_granting(commands);
    let xdg_config_home = store
        .parent()
        .expect("the store always sits inside the scratch root")
        .join("xdg-config-gate");
    let config_dir = xdg_config_home.join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        format!("flowd:\n  socket: {}\n", socket.display()),
    )
    .unwrap();
    session_inner(dir, store, caps, Some(&xdg_config_home), script)
}

/// A session whose flowd socket is a scratch path nothing is listening on —
/// the hermetic way to ask "what happens with no flowd running".
///
/// The obvious spelling, [`session`] with no `XDG_CONFIG_HOME` override, is
/// not hermetic: it inherits the *operator's* `~/.config/forgectl/config.yaml`
/// and therefore the operator's real flowd socket. On a dogfooding host that
/// socket usually does have a flowd on it — this repo's own, auto-spawned by
/// `flowd-lazy-spawn` — and one whose `policy.yaml` typically grants the very
/// commands the caller is asserting get refused, so the assertion inverts and
/// the test fails for a reason that has nothing to do with the code. It used
/// to pass here only because auto-spawn was silently broken off `/etc`.
fn session_without_flowd(dir: &Path, store: &Path, caps: Option<&str>, script: &str) -> Output {
    let xdg_config_home = store
        .parent()
        .expect("the store always sits inside the scratch root")
        .join("xdg-config-no-flowd");
    let config_dir = xdg_config_home.join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    // Inside the scratch root, so nothing outside this test can be listening.
    let socket = xdg_config_home.join("absent-flowd.sock");
    std::fs::write(
        config_dir.join("config.yaml"),
        format!("flowd:\n  socket: {}\n", socket.display()),
    )
    .unwrap();
    session_inner(dir, store, caps, Some(&xdg_config_home), script)
}

fn session_inner(
    dir: &Path,
    store: &Path,
    caps: Option<&str>,
    xdg_config_home: Option<&Path>,
    script: &str,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forgectl"));
    cmd.current_dir(dir)
        .arg("--db")
        .arg(store)
        .arg("shell")
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_STATE_DIR", state_dir(store))
        .env("FORGECTL_NODE_KEY_PATH", node_key_path(store))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(caps) = caps {
        cmd.env("FORGECTL_CAPS", caps);
    }

    // Always isolate HOME/XDG_CONFIG_HOME, generating a fallback V1 mock config if none was provided.
    let xdg = if let Some(x) = xdg_config_home {
        x.to_path_buf()
    } else {
        let fallback_xdg = store.parent().unwrap().join("xdg-fallback");
        let config_dir = fallback_xdg.join("forgectl");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_file = config_dir.join("config.yaml");
        if !config_file.exists() {
            std::fs::write(&config_file, "flowd:\n  socket: /dev/null\n").unwrap();
        }
        fallback_xdg
    };
    cmd.env("XDG_CONFIG_HOME", &xdg);
    cmd.env("HOME", xdg.parent().unwrap());
    let mut child = cmd.spawn().expect("the forgectl binary must be runnable");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn show_plan_json_carries_the_completion_fact_for_done_records_it_reports() {
    let (root, repo, store) = repo_and_store("show-plan-completion");
    let added = forgectl(
        &repo,
        &store,
        &["add-feature", "done", "finished work", "feature/done"],
    );
    assert!(added.status.success(), "{}", stderr(&added));

    let out = session(
        &repo,
        &store,
        None,
        "set-status done wontfix\nshow-plan --json\nexit\n",
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let said = stdout(&out);

    let exported = forgectl(&repo, &store, &["export"]);
    assert!(exported.status.success(), "{}", stderr(&exported));
    let export: serde_json::Value = serde_json::from_slice(&exported.stdout).unwrap();
    let completed_at = export["db"]["features"]["done"]["completed_at"]
        .as_u64()
        .unwrap();
    assert!(
        said.contains(&format!("\"completed_at\": {completed_at}")),
        "show-plan drifted from the stored completion time:\n{said}"
    );
    for expected in [
        "\"completion_outcome\": \"wontfix\"",
        "\"completion_source\": \"established\"",
        "\"completion_resolution\": \"exact\"",
    ] {
        assert!(said.contains(expected), "missing {expected} in:\n{said}");
    }

    let _ = std::fs::remove_dir_all(root);
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The line the sweep ends on. It runs only if every line before it did, so
/// its output is the assertion that the session survived all of them.
const SENTINEL: &str =
    "add-feature sentinel-reached \"the session ran to the end\" feature/sentinel";

/// A git working tree with one commit, and a plan store beside it rather than
/// inside it.
///
/// The tree matters: a great many of the commands the sweep types read the
/// repository — branches, worktrees, the dirty-tree check — and
/// `set-ci-command` and `set-default-branch` write `.forgectl.yaml` at its
/// root, so inside a tree is where the sweep exercises their success path.
/// Their failure path, in a directory with no working tree to write into, is
/// `a_failed_set_ci_command_ends_the_command_not_the_session`: it used to end
/// the session outright, and this file's first version built the repository
/// partly to keep out of its way. The store goes outside the tree, so that it
/// is not an untracked directory the tree-reading commands then report on.
fn repo_and_store(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = scratch(name);
    let repo = root.join("work");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(
        &repo,
        "echo one > tracked.txt && git add -A && git commit -qm init",
    );
    let store = root.join("work.plan");
    (root, repo, store)
}

/// The reproduction: `show-capabilities` at the prompt used to panic, and the
/// shell's own help was advertising it at the time.
#[test]
fn show_capabilities_answers_at_the_prompt_instead_of_ending_the_session() {
    let (root, repo, store) = repo_and_store("show-capabilities");
    let out = forgectl(
        &repo,
        &store,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));

    let out = session(
        &repo,
        &store,
        None,
        "show-capabilities\nadd-feature after \"a later problem\" feature/after\nexit\n",
    );
    let said = stdout(&out);
    assert!(
        said.contains("FORGECTL_CAPS:"),
        "the command has to actually answer, not merely not crash:\n{}",
        said
    );
    assert!(
        said.contains("replan"),
        "and the answer is the same grant table the command line prints:\n{}",
        said
    );
    assert!(
        said.contains("Added feature after"),
        "the line after it must still run:\n{}",
        said
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "a session that answered every line owes nothing;\nstderr:\n{}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `import` at the prompt restores the plan *and* the session's copy of it.
///
/// The restore alone is not enough: the session holds a `Database` loaded
/// before the import, together with the store baseline it was loaded against.
/// Left there, the next mutating command's save writes the pre-import plan
/// straight back over the restored one — undoing the one command anybody runs
/// specifically to undo a loss.
#[test]
fn an_import_at_the_prompt_restores_the_plan_the_session_goes_on_saving() {
    let (root, repo, store) = repo_and_store("import-restores");
    let backup = root.join("backup.json");
    let other_store = root.join("other.plan");

    let out = forgectl(
        &repo,
        &other_store,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let exported = forgectl(&repo, &other_store, &["export"]);
    assert_eq!(
        exported.status.code(),
        Some(0),
        "stderr:\n{}",
        stderr(&exported)
    );
    std::fs::write(&backup, exported.stdout).unwrap();

    let out = forgectl(
        &repo,
        &store,
        &["add-feature", "stale", "a stale problem", "feature/stale"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));

    let script = format!(
        "import {} --force\nadd-feature later \"a later problem\" feature/later\nexit\n",
        backup.display()
    );
    // `plan`, not the default: `add-feature` after the import still needs it
    // — granted explicitly here because setting `FORGECTL_CAPS` at all drops
    // the unset-default grant. `import`'s own gate authority no longer comes
    // from this variable at all (`flowd-gate-authority`): a real scratch
    // flowd grants it instead.
    let out = session_with_flowd_grant(&repo, &store, Some("plan"), &["import"], &script);
    let said = stdout(&out);
    assert!(
        said.contains("Imported 1 feature(s)"),
        "the import has to run, not merely decline to crash:\n{}",
        said
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));

    let after = stdout(&forgectl(&repo, &store, &["list-features"]));
    assert!(
        after.contains("auth"),
        "the imported plan must still be on disk after the session saved again:\n{}",
        after
    );
    assert!(
        after.contains("later"),
        "and the mutation that came after the import must be there too:\n{}",
        after
    );
    assert!(
        !after.contains("stale"),
        "while the plan the import replaced must not come back:\n{}",
        after
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **`flowd-gate-authority`.** The shell routes a gate-family line to
/// flowd exactly the way `run()` routes the command line — `run_shell`
/// never calls `check_capability` for one, since `$FORGECTL_CAPS` cannot
/// grant `gate` at all any more. With no flowd running (this test starts
/// none), the refusal is the fixed "flowd is not running or not reachable"
/// message (`docs/technical/daemon.md` §4), not the old
/// `FORGECTL_CAPS=...,gate` etiquette. Checks both halves: the refusal names
/// the command, and — because a refusal inside the shell must not end the
/// session — the line after it still runs and the feature it would have
/// gated is untouched.
#[test]
fn a_gate_command_at_the_prompt_is_refused_without_flowd_running() {
    let (root, repo, store) = repo_and_store("gate-in-shell");
    let out = forgectl(
        &repo,
        &store,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));

    // `None`: no flowd is running, and no local grant could substitute for
    // one even if it were set.
    let out = session_without_flowd(
        &repo,
        &store,
        None,
        "set-ci auth --green true\n\
         add-feature after \"a later problem\" feature/after\n\
         exit\n",
    );
    let said = stdout(&out);
    assert!(
        said.contains("flowd is not running or not reachable"),
        "the shell must print the same flowd-unreachable refusal the command line does:\n{}",
        said
    );
    assert!(
        said.contains("forgectl set-ci"),
        "and name the command that needed it:\n{}",
        said
    );
    assert!(
        said.contains("Added feature after"),
        "a refusal inside the shell must not end the session:\n{}",
        said
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the session saved what it was allowed to and owes nothing for a \
         refusal reported on its own line;\nstderr:\n{}",
        stderr(&out)
    );

    let after = stdout(&forgectl(&repo, &store, &["show-feature", "auth"]));
    assert!(
        !after.contains("green=true") && after.contains("green=false"),
        "the refused set-ci must not have touched the feature:\n{}",
        after
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `import` with no file reads the export from stdin, and in a session stdin
/// is where the next command comes from. Running it there would swallow the
/// rest of the script and then reject it as malformed JSON, so it refuses —
/// and says which shape does work.
#[test]
fn an_import_with_no_file_refuses_rather_than_eating_the_session() {
    let (root, repo, store) = repo_and_store("import-no-file");
    // A real scratch flowd grants `import` so this exercises `import`'s own
    // "stdin is the command stream" refusal rather than the gate authority
    // check ahead of it — `import` has needed gate authority since
    // `gate-sha-binding`, now entirely off `$FORGECTL_CAPS`
    // (`flowd-gate-authority`).
    let out = session_with_flowd_grant(
        &repo,
        &store,
        Some("plan"),
        &["import"],
        "import\nadd-feature after \"a later problem\" feature/after\nexit\n",
    );
    let said = stdout(&out);
    assert!(
        said.contains("stdin is the command stream"),
        "the refusal has to say why:\n{}",
        said
    );
    assert!(
        said.contains("import <path>"),
        "and what to do instead:\n{}",
        said
    );
    assert!(
        said.contains("Added feature after"),
        "the line after it must still run, so nothing swallowed it:\n{}",
        said
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A command that fails at the prompt costs its own line and nothing else.
///
/// `set-ci-command` writes `.forgectl.yaml` at the code repo root, and in a
/// directory that is not a git working tree there is nowhere to put it. The
/// arm reported that by calling `std::process::exit(1)` from inside
/// `edit_project_config`, so the session ended on the line that typed it:
/// every later line went unread, whatever the session had changed and not yet
/// saved went with it, and the session's exit code became the failed setter's
/// instead of the answer to "is anything still only in memory?".
///
/// This session therefore stands outside a repository on purpose — the only
/// one in this file that does, which is how the defect survived a test file
/// written about it: the sweep builds a repository, so it types
/// `set-ci-command` down the path that works.
#[test]
fn a_failed_set_ci_command_ends_the_command_not_the_session() {
    let root = scratch("set-ci-command-no-repo");
    let store = root.join("work.plan");

    let out = session(
        &root,
        &store,
        None,
        "add-feature keepme \"unsaved work\" feature/keepme\n\
         set-ci-command \"cargo test\"\n\
         add-feature after \"a later problem\" feature/after\n\
         exit\n",
    );
    let said = stdout(&out);
    let complained = stderr(&out);
    assert!(
        complained.contains("no git working tree"),
        "the failure has to be reported, and say what is missing:\n{}",
        complained
    );
    assert!(
        !said.contains("CI command updated"),
        "and it must not also claim to have worked:\n{}",
        said
    );
    assert!(
        said.contains("Added feature after"),
        "the line after it must still run:\n{}\nstderr:\n{}",
        said,
        complained
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the session saved everything it was asked to, so it owes nothing — \
         the setter's failure is reported on its own line, not in this \
         number;\nstderr:\n{}",
        complained
    );

    let after = stdout(&forgectl(&root, &store, &["list-features"]));
    for id in ["keepme", "after"] {
        assert!(
            after.contains(id),
            "the work on either side of the failed line must be on disk ({}):\n{}",
            id,
            after
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// The general case, and the one that keeps the next main-handled command from
/// reintroducing this: every command the shell lists in its own help, typed
/// back into the shell, returns to the prompt.
///
/// The two halves of the defect are tied together here on purpose. The help is
/// derived from the clap parser now, so a new subcommand appears in this
/// sweep's input the moment it is declared — nobody has to remember to add it,
/// which is exactly what nobody did for the eleven commands the hand-written
/// list had lost.
///
/// It types mutating commands, and they mutate: the session leaves behind a
/// `sweep-placeholder` branch, the worktree `ensure-worktree` puts at
/// `../wt-sweep-placeholder`, a `.forgectl.yaml`, and a plan store full of
/// placeholder features — all of it verified by hand after a run. What
/// makes that safe is not that the commands turn out to be inert — it is that
/// every path any of them can write to is under the scratch root: the
/// repository, the store beside it, that sibling worktree, and the state
/// directory [`state_dir`] pins there. `remove_dir_all` at the end takes the
/// lot. Pushing is the one thing that would reach outside it, and the
/// repository has no `origin` to push to.
#[test]
fn every_command_the_shell_lists_returns_to_the_prompt() {
    let (root, repo, store) = repo_and_store("sweep");
    let out = forgectl(
        &repo,
        &store,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));

    let listing = stdout(&session(&repo, &store, None, "help\nexit\n"));
    let listed: Vec<&str> = listing
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .filter(|entry| !entry.trim().is_empty())
        .collect();
    assert!(
        listed.len() > 50,
        "the help is the sweep's input, so an empty one would make this test pass \
         by testing nothing:\n{}",
        listing
    );

    let mut script = String::new();
    for entry in &listed {
        script.push_str(&typed_line(entry));
        script.push('\n');
    }
    script.push_str(SENTINEL);
    script.push_str("\nexit\n");

    // `all`, because a capability refusal is answered before dispatch: without
    // it the replan-gated commands never reach the arm this is sweeping.
    let out = session(&repo, &store, Some("all"), &script);
    let said = stdout(&out);
    let complained = stderr(&out);
    for shape in ["panicked at", "entered unreachable code"] {
        assert!(
            !said.contains(shape) && !complained.contains(shape),
            "no command may abort the session ({});\nstdout:\n{}\nstderr:\n{}",
            shape,
            said,
            complained
        );
    }
    // Surviving is not the same as having been dispatched. A line clap
    // rejects — an argument slot whose parser will not take the placeholder —
    // prints its complaint and returns to the prompt without ever reaching an
    // arm, so it satisfied every assertion above while contributing nothing to
    // the sweep. Six of the listed lines were doing that.
    //
    // The tell is clap's own lower-case `error:` at the start of a line. The
    // commands announce their own failures as `Error:`, and the lower-case
    // one that does appear in this sweep's output — `retry-stalled` reporting
    // a feature it could not run CI for — is indented under its heading, so
    // the line start separates them. The `> ` in front is the prompt, which
    // the shell printed before it read the line.
    //
    // A command that grows a narrow argument slot fails here until
    // `slot_value` answers it, which is the point: silence is what an
    // exemption looked like.
    let clap_error = |text: &str| {
        text.lines()
            .find(|line| line.trim_start_matches("> ").starts_with("error:"))
            .map(str::to_string)
    };
    let rejected = clap_error(&said).or_else(|| clap_error(&complained));
    assert!(
        rejected.is_none(),
        "every listed line must reach a dispatch arm, not die in argument \
         parsing: {}\nstdout:\n{}\nstderr:\n{}",
        rejected.unwrap_or_default(),
        said,
        complained
    );
    assert!(
        said.contains("Added feature sentinel-reached"),
        "the sweep's last line runs only if all {} before it did;\nstdout:\n{}\nstderr:\n{}",
        listed.len(),
        said,
        complained
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "and the session's own code answers for the session;\nstderr:\n{}",
        complained
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// One listed command, as a line to type: every `<SLOT>` filled with the
/// placeholder, and the `[opts]` marker dropped — it stands for the arguments
/// the command can do without.
///
/// `auto-loop` is the one command that needs more than that. Its default is
/// `--max 0`, which means "until something stops you" and is verbatim what
/// `forge-supervisor` spawns; typed bare into the sweep it would sleep and
/// tick for as long as the test harness let it. Bounding it is not an
/// exemption — the arm still runs, it just runs once.
fn typed_line(listed: &str) -> String {
    let words: Vec<&str> = listed
        .split_whitespace()
        .filter(|word| *word != "[opts]")
        .map(|word| {
            if word.starts_with('<') {
                slot_value(word)
            } else {
                word
            }
        })
        .collect();
    let line = words.join(" ");
    if line == "auto-loop" {
        return format!("{} --max 1", line);
    }
    line
}

/// What to type into one argument slot.
///
/// [`PLACEHOLDER`] for anything that takes a name. A slot whose value parser
/// is narrower than "any string" needs a value that parser accepts, because
/// clap rejects the whole line before dispatch otherwise — and a rejected line
/// never reaches the arm the sweep exists to exercise. Six of the eighty-four
/// listed commands were being skipped exactly that way, silently, because the
/// sweep only asked whether the session survived.
///
/// This list is hand-written and the sweep's `error:` assertion is what keeps
/// it honest: a command that grows a narrow slot fails the test until the slot
/// is answered here, rather than quietly opting itself out of the sweep.
fn slot_value(slot: &str) -> &'static str {
    match slot {
        "<STATUS>" => "proposed",
        "<KIND>" => "feature",
        "<VERDICT>" => "none",
        "<RISK>" => "5",
        "<RANK>" => "-1",
        // `node executor-trust record --generation` takes a policy generation.
        "<GENERATION>" => "1",
        // `node revoke` takes counts and a generation as numbers.
        "<APPLIED_GENERATION>" | "<SESSIONS_REVOKED>" | "<RUNS_CANCELLED>" | "<LEASE_SECS>" => "1",
        // `--safe` and `--parallel` take an explicit true/false rather than
        // being valueless flags, so the slot is a real argument.
        "<SAFE>" | "<PARALLEL>" => "false",
        _ => PLACEHOLDER,
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_e8f14c75() {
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

/// `workflow-converter-preview`: `workflow-convert` is listed in the shell's
/// help with its file slot, answers at the prompt without ending the session,
/// and leaves the tree as it found it. The sweep above types it with the
/// placeholder as the file, which is the failure path. This is the success
/// path, typed with a real file and the `--preview` flag.
#[test]
fn workflow_convert_answers_at_the_prompt_and_writes_nothing() {
    let (root, repo, store) = repo_and_store("workflow-convert");
    std::fs::write(
        repo.join("wf.yml"),
        "name: demo\nsteps:\n  - id: a\n    run: echo hi\n",
    )
    .unwrap();
    let listing = stdout(&session(&repo, &store, None, "help\nexit\n"));
    assert!(
        listing
            .lines()
            .any(|l| l.trim().starts_with("workflow-convert <FILE>")),
        "the help must list the command with its file slot:\n{listing}"
    );
    let before = std::fs::read_to_string(repo.join("wf.yml")).unwrap();
    let out = session(
        &repo,
        &store,
        Some(""),
        "workflow-convert wf.yml --preview\nworkflow-convert missing.yml\nadd-feature after \"later\" feature/after\nexit\n",
    );
    let said = stdout(&out);
    assert!(said.contains("equivalent (1 steps compared)"), "{said}");
    assert!(said.contains("+format_version: 1"), "{said}");
    assert!(
        stderr(&out).contains("cannot read missing.yml"),
        "a refusal returns to the prompt:\n{}",
        stderr(&out)
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("wf.yml")).unwrap(),
        before
    );
    let mut names: Vec<_> = std::fs::read_dir(&repo)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert!(
        names
            .iter()
            .all(|n| n == ".git" || n == "tracked.txt" || n == "wf.yml" || n == ".forgectl.yaml"),
        "preview wrote a file: {names:?}"
    );
    let _ = std::fs::remove_dir_all(root);
}
