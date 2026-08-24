//! What `fctl shell` does with the commands its own parser accepts.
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
//! The real binary, for the reason `operation_exit_codes.rs` gives about the
//! sibling defect it pins: a panic ends the process, and nothing inside the
//! process can observe that it did. A unit test on `execute_command` would
//! take the harness with it instead.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The single word typed into every argument slot of the sweep below. It names
/// nothing in the plan on purpose: every command that looks something up gets
/// to say it could not find it, which is an answer, and none of them act.
const PLACEHOLDER: &str = "sweep-placeholder";

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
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

/// Run one `fctl` command, for the setup these tests do before they open a
/// session. A cleared environment, like every other test binary here: an
/// inherited `FORGECTL_CAPS` would let a capability refusal stand in for the
/// thing under test.
fn fctl(dir: &Path, store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fctl"))
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .output()
        .expect("the fctl binary must be runnable")
}

/// Feed `script` to an `fctl shell` standing in `dir`, and hand back what the
/// whole session did — including its exit status, which is how a panic shows
/// up out here at all.
fn session(dir: &Path, store: &Path, caps: Option<&str>, script: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fctl"));
    cmd.current_dir(dir)
        .arg("--db")
        .arg(store)
        .arg("shell")
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(caps) = caps {
        cmd.env("FORGECTL_CAPS", caps);
    }
    let mut child = cmd.spawn().expect("the fctl binary must be runnable");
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
/// The tree matters: `set-ci-command` and `set-default-branch` write
/// `.forgectl.yaml` at the code repo root and exit 1 when there is no repo to
/// put it in, which would end the sweep's session for a reason that has
/// nothing to do with what it is testing. Outside the tree, so that the store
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
    let out = fctl(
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

    let out = fctl(
        &repo,
        &other_store,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let exported = fctl(&repo, &other_store, &["export"]);
    assert_eq!(
        exported.status.code(),
        Some(0),
        "stderr:\n{}",
        stderr(&exported)
    );
    std::fs::write(&backup, exported.stdout).unwrap();

    let out = fctl(
        &repo,
        &store,
        &["add-feature", "stale", "a stale problem", "feature/stale"],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));

    let script = format!(
        "import {} --force\nadd-feature later \"a later problem\" feature/later\nexit\n",
        backup.display()
    );
    let out = session(&repo, &store, None, &script);
    let said = stdout(&out);
    assert!(
        said.contains("Imported 1 feature(s)"),
        "the import has to run, not merely decline to crash:\n{}",
        said
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));

    let after = stdout(&fctl(&repo, &store, &["list-features"]));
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

/// `import` with no file reads the export from stdin, and in a session stdin
/// is where the next command comes from. Running it there would swallow the
/// rest of the script and then reject it as malformed JSON, so it refuses —
/// and says which shape does work.
#[test]
fn an_import_with_no_file_refuses_rather_than_eating_the_session() {
    let (root, repo, store) = repo_and_store("import-no-file");
    let out = session(
        &repo,
        &store,
        None,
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

/// The general case, and the one that keeps the next main-handled command from
/// reintroducing this: every command the shell lists in its own help, typed
/// back into the shell, returns to the prompt.
///
/// The two halves of the defect are tied together here on purpose. The help is
/// derived from the clap parser now, so a new subcommand appears in this
/// sweep's input the moment it is declared — nobody has to remember to add it,
/// which is exactly what nobody did for the eleven commands the hand-written
/// list had lost.
#[test]
fn every_command_the_shell_lists_returns_to_the_prompt() {
    let (root, repo, store) = repo_and_store("sweep");
    let out = fctl(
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
                PLACEHOLDER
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
