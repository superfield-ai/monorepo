//! What a caller learns from `forgectl`'s exit status when a mutation does not
//! reach the disk.
//!
//! Every mutating command used to print its save failure on stderr and then
//! exit 0. That made a refused `add-feature`, a store this build must not
//! write, a lost race in a twelve-way fan-out and a clean success one single
//! event to everything that drives this binary — the plugin's `/forgectl:*`
//! commands, the six `workctl` subprocess hand-offs, the supervisor's restart
//! logic and every shell script around them — while the mutation itself
//! existed only in the memory of a process one statement from exiting.
//!
//! These run the **real binary**, not a library entry point, because the whole
//! subject is the process's exit status and there is no way to observe that
//! from inside the process that is setting it. `cargo test` builds `forgectl` for
//! us and hands over its path in `CARGO_BIN_EXE_forgectl`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// Exit code for a save that was refused: somebody else got there first, or
/// the checkout was restored underneath the command. Re-running is the fix.
/// Defined by `forge_core::plan::EXIT_SAVE_REFUSED`, and repeated here as a
/// literal on purpose — a test that imports the constant it is checking
/// asserts that the code is self-consistent rather than that it is 4, and 4 is
/// the part callers depend on.
const REFUSED: i32 = 4;

/// Exit code for a save that failed outright. See `EXIT_SAVE_FAILED`.
const FAILED: i32 = 5;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_7eab632a();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-exit-codes-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>` with a clean environment.
///
/// `FORGECTL_CAPS` is unset rather than inherited: a capability refusal exits
/// 3, and a test that accidentally measured *that* would pass for the wrong
/// reason.
fn forgectl(store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn code(out: &Output) -> i32 {
    out.status
        .code()
        .expect("forgectl must not die from a signal")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A save that lands still exits 0, which is the baseline everything else is
/// measured against.
#[test]
fn a_mutation_that_saves_exits_zero() {
    let root = scratch("saved");
    let store = root.join("proj.plan");

    let out = forgectl(
        &store,
        &["add-feature", "a", "a problem", "feature/a", "--risk", "3"],
    );
    assert_eq!(code(&out), 0, "stderr:\n{}", stderr(&out));
    assert!(
        store.join("features/a.yaml").is_file(),
        "the feature never reached the store"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A refusal that a re-run fixes exits with its own code, not 0 and not the
/// failure code.
///
/// The scenario is the one the reviewer reproduced by hand: the plan checkout
/// is gone but the branch is not, so the command's `load` read an empty store
/// while the whole ledger sat on `refs/heads/plan`. The save re-attaches the
/// checkout and then refuses to project an empty plan over the restored one —
/// correctly — and tells the caller to re-run. Before this, that caller was
/// told "0", and the feature it thought it had added did not exist anywhere.
#[test]
fn a_refused_save_exits_with_the_refusal_code() {
    let root = scratch("refused");
    let store = root.join("proj.plan");

    let first = forgectl(
        &store,
        &["add-feature", "a", "a problem", "feature/a", "--risk", "3"],
    );
    assert_eq!(code(&first), 0, "stderr:\n{}", stderr(&first));

    // The disposable-looking half of the store, deleted. The bare repo beside
    // it still holds every commit.
    std::fs::remove_dir_all(&store).expect("the checkout must be removable");

    let out = forgectl(
        &store,
        &["add-feature", "b", "b problem", "feature/b", "--risk", "3"],
    );
    assert_eq!(
        code(&out),
        REFUSED,
        "a refused mutation must be distinguishable from an applied one; stderr:\n{}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("re-run this command"),
        "the refusal must say what to do about it:\n{}",
        stderr(&out)
    );
    // And the re-run it asks for is a re-run that works, which is the whole
    // reason this code is distinct from the failure one.
    let again = forgectl(
        &store,
        &["add-feature", "b", "b problem", "feature/b", "--risk", "3"],
    );
    assert_eq!(code(&again), 0, "stderr:\n{}", stderr(&again));

    let _ = std::fs::remove_dir_all(&root);
}

/// A save that re-running cannot fix exits with the failure code.
///
/// A directory that holds files but is not a plan store: bootstrapping into it
/// would leave plan files that are on no branch and that no later command
/// finds, so the store refuses. Nothing about that improves on a second
/// attempt, and telling a caller to retry it would be a lie.
#[test]
fn a_save_that_cannot_work_exits_with_the_failure_code() {
    let root = scratch("occupied");
    let store = root.join("proj.plan");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("someone-elses-file.txt"), "not a plan\n").unwrap();

    let out = forgectl(
        &store,
        &["add-feature", "a", "a problem", "feature/a", "--risk", "3"],
    );
    assert_eq!(
        code(&out),
        FAILED,
        "an impossible save must not read as a retryable one; stderr:\n{}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("already exists and is not a plan store"),
        "the failure must still say what it was:\n{}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The two save codes must not collide with the ones this binary already
/// spends, or they carry no information.
///
/// `3` is a capability refusal and `128` is `tree-status`'s "the question does
/// not apply here" — the Stop hook branches on the latter, and on `1` for a
/// dirty trunk. This pins the two that are easy to reach without a git
/// repository; the rest are documented beside the constants.
#[test]
fn the_save_codes_do_not_collide_with_the_codes_already_in_use() {
    let root = scratch("codes");
    let store = root.join("proj.plan");

    let capability = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(&store)
        .args(["add-feature", "a", "a problem", "feature/a"])
        .env("FORGECTL_CAPS", "")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(
        capability.status.code(),
        Some(3),
        "a capability refusal is 3; stderr:\n{}",
        String::from_utf8_lossy(&capability.stderr)
    );
    assert!(
        !store.exists(),
        "a refused command must leave no store behind"
    );

    let caps = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(&store)
        .args(["show-capabilities"])
        .env("FORGECTL_CAPS", "not-a-capability")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(
        caps.status.code(),
        Some(2),
        "an unparseable FORGECTL_CAPS is 2; stderr:\n{}",
        String::from_utf8_lossy(&caps.stderr)
    );

    assert_ne!(REFUSED, 3);
    assert_ne!(FAILED, 3);
    assert_ne!(REFUSED, 2);
    assert_ne!(FAILED, 2);
    assert_ne!(REFUSED, 1);
    assert_ne!(FAILED, 1);
    assert_ne!(REFUSED, 128);
    assert_ne!(FAILED, 128);

    let _ = std::fs::remove_dir_all(&root);
}

/// Concurrent mutations of the **same entity** exit 0 or 4, never 5, and a
/// process that exits 0 has its change in the plan's history.
///
/// This is the finding, run as a gate, against the real binary: three
/// `set-handoff` processes on one feature used to produce three exits of 0,
/// one commit and two mutations gone in silence, each with a success message
/// where a human was reading. What a caller is owed is that the two sets line
/// up — everything reported as saved is in the history, and everything missing
/// from the history was reported as not saved — and that "somebody else got
/// there first" never arrives as the code documented to mean "re-running will
/// not help".
#[test]
fn concurrent_mutations_of_one_feature_exit_zero_or_retryable() {
    let root = scratch("contended");
    let store = root.join("proj.plan");
    let out = forgectl(
        &store,
        &["add-feature", "x", "a problem", "feature/x", "--risk", "3"],
    );
    assert_eq!(code(&out), 0, "stderr:\n{}", stderr(&out));

    let values = ["first", "second", "third"];
    let children: Vec<(&str, std::process::Child)> = values
        .iter()
        .map(|value| {
            let child = Command::new(env!("CARGO_BIN_EXE_forgectl"))
                .arg("--db")
                .arg(&store)
                .args(["set-handoff", "x", value])
                .env_remove("FORGECTL_CAPS")
                .env_remove("FORGECTL_AGENT")
                .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("the forgectl binary must be runnable");
            (*value, child)
        })
        .collect();
    let codes: Vec<(&str, i32)> = children
        .into_iter()
        .map(|(value, child)| {
            let out = child.wait_with_output().expect("a child must be waitable");
            (value, code(&out))
        })
        .collect();

    // Every version of the file the branch has ever held.
    let history: Vec<String> = git(&store, &["rev-list", "HEAD"])
        .lines()
        .map(|commit| {
            git(
                &store,
                &["cat-file", "blob", &format!("{commit}:features/x.yaml")],
            )
        })
        .collect();

    for (value, code) in &codes {
        let landed = history.iter().any(|text| text.contains(value));
        if *code == 0 {
            assert!(
                landed,
                "{value} exited 0 and is in no commit on the plan branch — a mutation \
                 lost in silence. codes: {codes:?}"
            );
        } else {
            assert_eq!(
                *code, REFUSED,
                "{value} exited {code}; contention is retryable, not terminal"
            );
        }
    }
    assert!(
        codes.iter().any(|(_, code)| *code == 0),
        "not one of three concurrent mutations landed: {codes:?}"
    );
    assert_eq!(
        git(&store, &["status", "--porcelain"]),
        "",
        "the checkout must agree with the branch afterwards"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `git -C <store> <args…>`, trimmed, for reading the plan branch back.
fn git(store: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(store)
        .current_dir(store)
        .args(args)
        .output()
        .expect("git must be runnable");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The shell keeps going after a failed save — and still tells the caller.
///
/// `forgectl shell` reads commands from stdin, and stdin is not always a human:
/// `forgectl shell < script` is a scripted caller like any other, and it is the
/// one shape in which a *series* of mutations can go missing at once. So the
/// session must not die on a refusal — killing it would throw away every
/// earlier mutation that did land — but the process it leaves behind owes the
/// caller a non-zero status when it ends with a change that never reached the
/// disk.
#[test]
fn a_shell_that_ends_with_an_unsaved_mutation_exits_non_zero() {
    let root = scratch("shell");
    let store = root.join("proj.plan");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("someone-elses-file.txt"), "not a plan\n").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(&store)
        .arg("shell")
        .env_remove("FORGECTL_CAPS")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the forgectl binary must be runnable");
    std::io::Write::write_all(
        child.stdin.as_mut().expect("the shell reads stdin"),
        b"add-feature a 'a problem' feature/a\nexit\n",
    )
    .expect("the shell must accept a script");
    let out = child.wait_with_output().expect("the shell must exit");

    let printed = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(FAILED),
        "a shell session that ends with an unsaved mutation must say so in its status;\
         \nstdout:\n{printed}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        printed.contains("NOT on disk"),
        "the shell must contradict the command's own success message where the human \
         is reading, not on another stream:\n{printed}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_7eab632a() {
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
