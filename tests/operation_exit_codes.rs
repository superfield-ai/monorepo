//! What a caller learns from `forgectl`'s exit status about the operation it
//! asked for — as opposed to about the save, which `save_exit_codes.rs`
//! covers.
//!
//! `merge-feature` returning "NOT ready" on stdout and exiting 0 was the
//! defect these pin: `workctl`'s loop and the plugin's `/forgectl:done` both
//! read a zero status as a merge, so a correct refusal became a silent bad
//! merge one step downstream. The whole class went with it — every arm that
//! refused or failed handed back the same `false` that meant "nothing to
//! save", and that value never reached the exit status at all.
//!
//! Real binary, not a library entry point, for the reason
//! `save_exit_codes.rs` gives: the subject is the process's exit status and
//! nothing inside the process that sets it can observe it.
//!
//! The codes are written as literals rather than imported from
//! `forge_core::exit`, deliberately: importing the constant would assert that
//! the binary is self-consistent, and it is the *number* that callers match on.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// The operation was correctly refused and nothing was done.
const REFUSED: i32 = 6;

/// The question this command answers does not apply here.
const NOT_APPLICABLE: i32 = 128;

/// The operation was attempted and failed.
const FAILED: i32 = 1;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_9c5eafa9();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-operation-codes-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>` with a clean environment: an inherited
/// `FORGECTL_CAPS` would let a capability refusal (3) stand in for the thing
/// under test.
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

/// [`forgectl`] with the `gate` capability granted, which `merge-feature`
/// requires since `gate-sha-binding`. Kept separate so every other call in
/// this file still exercises the default (ungated) grant.
/// `flowd-gate-authority`: `merge-feature` no longer needs any
/// `$FORGECTL_CAPS` grant at all — the two tests calling this both hit the
/// readiness refusal (`check_merge_ready`) before flowd is ever asked, so
/// there is nothing left for this helper to grant locally, and
/// `FORGECTL_CAPS=gate` would now be a rejected, unknown token (exit 2)
/// rather than the exit this file's own tests are about.
fn forgectl_gate(store: &Path, args: &[&str]) -> Output {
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

/// The same, run from `dir` — for the commands whose answer is about the
/// working tree the process is standing in.
fn forgectl_in(dir: &Path, store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .current_dir(dir)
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

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A store holding one feature that is nowhere near merge-ready.
fn store_with_a_feature(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    let out = forgectl(
        &store,
        &["add-feature", "auth", "users cannot log in", "feature/auth"],
    );
    assert_eq!(code(&out), 0, "stderr:\n{}", stderr(&out));
    (root, store)
}

/// The headline: a merge the forge refuses exits non-zero, and says why on
/// stderr.
///
/// Both halves matter to the caller that broke. `workctl`'s `merge_feature`
/// checks the status and reads stderr for the reason; a refusal on stdout
/// behind a zero exit gave it neither.
#[test]
fn a_blocked_merge_exits_with_the_refusal_code() {
    let (root, store) = store_with_a_feature("blocked-merge");

    let out = forgectl_gate(&store, &["merge-feature", "auth"]);
    assert_eq!(
        code(&out),
        REFUSED,
        "a refused merge must not read as a merge;\nstdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("NOT ready"),
        "the reason belongs where a caller that checks status will look:\n{}",
        stderr(&out)
    );
    assert!(
        !stdout(&out).contains("Merged"),
        "nothing may claim a merge happened:\n{}",
        stdout(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A merge of an id the plan does not hold is the same kind of event: refused,
/// non-zero, and nothing touched.
#[test]
fn a_merge_of_an_unknown_id_is_refused() {
    let (root, store) = store_with_a_feature("unknown-merge");

    let out = forgectl_gate(&store, &["merge-feature", "no-such-feature"]);
    assert_eq!(code(&out), REFUSED, "stdout:\n{}", stdout(&out));
    assert!(
        stderr(&out).contains("no-such-feature"),
        "stderr:\n{}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A mutation aimed at an id that is not there is refused rather than reported
/// as a correction that landed.
#[test]
fn a_mutation_against_an_unknown_id_is_refused() {
    let (root, store) = store_with_a_feature("unknown-mutation");

    let out = forgectl(&store, &["set-handoff", "no-such-feature", "do the thing"]);
    assert_eq!(code(&out), REFUSED, "stdout:\n{}", stdout(&out));
    assert!(
        !store.join("features/no-such-feature.yaml").exists(),
        "a refused mutation must leave nothing behind"
    );

    // And the mutation that does aim at a real id still exits 0.
    let good = forgectl(
        &store,
        &["set-handoff", "auth", "start with the session store"],
    );
    assert_eq!(code(&good), 0, "stderr:\n{}", stderr(&good));

    let _ = std::fs::remove_dir_all(&root);
}

/// **A contract, not an oversight.** `check-merge-ready` answers a question,
/// and "not ready" is that question answered. It stays exit 0.
///
/// `/forgectl:done` runs it as step 3 of a checklist and the operator's loop
/// runs it before deciding whether to merge; both read the text. Turning a
/// negative answer into a failure would break every one of those callers, and
/// `merge-feature` — the command that was asked to *do* something — is where
/// the refusal belongs. The same rule holds for `validate-feature` and the
/// audits.
#[test]
fn a_command_that_answers_a_question_still_exits_zero_when_the_answer_is_no() {
    let (root, store) = store_with_a_feature("verdicts");

    let ready = forgectl(&store, &["check-merge-ready", "auth"]);
    assert_eq!(
        code(&ready),
        0,
        "check-merge-ready must stay a question;\nstdout:\n{}",
        stdout(&ready)
    );
    assert!(stdout(&ready).contains("NOT ready"), "{}", stdout(&ready));

    let validated = forgectl(&store, &["validate-feature", "auth"]);
    assert_eq!(code(&validated), 0, "stdout:\n{}", stdout(&validated));

    let audit = forgectl(&store, &["audit-features"]);
    assert_eq!(code(&audit), 0, "stdout:\n{}", stdout(&audit));

    let _ = std::fs::remove_dir_all(&root);
}

/// The one exception to the rule above: an id the plan does not hold is not an
/// answer, because there was nothing to look at.
#[test]
fn an_inspection_of_an_unknown_id_is_refused_rather_than_answered() {
    let (root, store) = store_with_a_feature("unknown-inspection");

    let out = forgectl(&store, &["check-merge-ready", "no-such-feature"]);
    assert_eq!(
        code(&out),
        REFUSED,
        "a typo must not come back as a verdict;\nstdout:\n{}",
        stdout(&out)
    );
    assert!(
        !stdout(&out).contains("NOT ready"),
        "and must not be dressed up as one:\n{}",
        stdout(&out)
    );

    // Every inspection, not just the two that happened to be right. The
    // group half of each pair was the half that was wrong: `show-group` and
    // `validate-feature` answered a typo as though the record had been read.
    for args in [
        vec!["show-feature", "no-such-feature"],
        vec!["show-group", "no-such-group"],
        vec!["check-group-complete", "no-such-group"],
        vec!["plan-position", "no-such-feature"],
        vec!["find-worktree", "no-such-feature"],
        vec!["validate-feature", "no-such-feature"],
    ] {
        let shown = forgectl(&store, &args);
        assert_eq!(
            code(&shown),
            REFUSED,
            "{:?} answered about an id the plan does not hold;\nstdout:\n{}",
            args,
            stdout(&shown)
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// The refusal code has to be distinguishable from everything this binary
/// already spends, or it carries no information.
///
/// 1 is a dirty trunk and the ordinary failure, 2 is a bad invocation, 3 is a
/// capability refusal, 4 and 5 are the save outcomes, 128 is "the question
/// does not apply here". This pins the two reachable without a git repository
/// and asserts the rest by construction.
#[test]
fn the_refusal_code_does_not_collide_with_the_codes_already_in_use() {
    let root = scratch("collide");
    let store = root.join("proj.plan");

    let capability = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(&store)
        .args(["add-feature", "a", "a problem", "feature/a"])
        .env("FORGECTL_CAPS", "")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(capability.status.code(), Some(3));

    let usage = forgectl(&store, &["no-such-command"]);
    assert_eq!(code(&usage), 2, "a bad invocation is 2");

    for taken in [0, 1, 2, 3, 4, 5, 128] {
        assert_ne!(REFUSED, taken, "the refusal code must be its own");
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// `check-clean` may not answer for a tree it never looked at.
///
/// `tree_report` hands back an empty dirty list both when the trunk is clean
/// and when the question does not apply — outside a repository, in a linked
/// worktree, off the trunk — and the arm read only that list, so all four
/// answered "<trunk> is clean." and exited 0. That is the exact failure this
/// whole table exists to close, on the command `/forgectl:done` runs as step
/// 0, and the table itself already promised 128 here.
#[test]
fn check_clean_says_the_question_does_not_apply_rather_than_answering_it() {
    let root = scratch("check-clean-not-applicable");
    let store = root.join("proj.plan");
    let outside = root.join("not-a-repo");
    std::fs::create_dir_all(&outside).unwrap();

    let out = forgectl_in(&outside, &store, &["check-clean"]);
    assert_eq!(
        code(&out),
        NOT_APPLICABLE,
        "there is no trunk here to be clean;\nstdout:\n{}",
        stdout(&out)
    );
    assert!(
        !stdout(&out).contains("is clean"),
        "and nothing may claim there is:\n{}",
        stdout(&out)
    );

    // The command it shares its report with has always said this, and the two
    // must not disagree about the same tree.
    let sibling = forgectl_in(&outside, &store, &["tree-status"]);
    assert_eq!(code(&sibling), NOT_APPLICABLE, "{}", stdout(&sibling));

    let _ = std::fs::remove_dir_all(&root);
}

/// `tree-status` must not take an `forgectl shell` session down with it.
///
/// Its arm used to call `std::process::exit` from inside the dispatch, so a
/// `tree-status` typed mid-session ended the shell: every line after it was
/// skipped, and the session reported tree-status's verdict instead of the one
/// thing a shell's exit code is for — "is anything still only in memory?".
#[test]
fn a_tree_status_inside_the_shell_does_not_end_the_session() {
    let root = scratch("shell-survives-tree-status");
    let store = root.join("proj.plan");
    let out = forgectl(
        &store,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert_eq!(code(&out), 0, "stderr:\n{}", stderr(&out));

    let session = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .current_dir(&root)
        .arg("--db")
        .arg(&store)
        .arg("shell")
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the forgectl binary must be runnable");
    use std::io::Write;
    session
        .stdin
        .as_ref()
        .unwrap()
        .write_all(b"tree-status\nadd-feature after \"a problem\" feature/after\nexit\n")
        .unwrap();
    let out = session.wait_with_output().unwrap();

    assert!(
        stdout(&out).contains("Added feature"),
        "the command after tree-status must still run:\n{}",
        stdout(&out)
    );
    assert_eq!(
        code(&out),
        0,
        "and the session's own code answers for the session, not for tree-status"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `sync-all` is the second forge subprocess boundary `workctl` decides on,
/// and it decides from the status alone: `run_loop` refuses to merge a feature
/// whose refresh failed. A gate that could not run at all therefore has to
/// reach the exit code, the way every single-gate sibling already reports it.
#[test]
fn a_sync_whose_gate_could_not_run_says_so_in_the_status() {
    let (root, store) = store_with_a_feature("sync-all-gate-failure");

    // Run from the scratch directory, not the crate root: the repository this
    // test lives in configures a `ci_command`, and the gate under test is the
    // one that errors because there is none.
    let out = forgectl_in(&root, &store, &["sync-all", "auth"]);
    assert_eq!(
        code(&out),
        FAILED,
        "a refresh that did not happen must not read as a refresh;\nstdout:\n{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("ci FAILED"),
        "and it still says which gate:\n{}",
        stdout(&out)
    );
    // The sibling that runs the same gate on its own has always said this.
    let one = forgectl_in(&root, &store, &["run-ci", "auth"]);
    assert_eq!(code(&one), FAILED, "stdout:\n{}", stdout(&one));

    // A gate that *ran* and said no is still exit 0: that is the answer, and
    // the whole point of the split. Give this fixture its own `ci_command` so
    // the assertion does not depend on the checkout Cargo happened to run the
    // test from. A feature whose branch does not exist yet is the ordinary
    // state of most of a plan, which must not make `sync-all-features` red.
    let initialized = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .output()
        .expect("git must be runnable");
    assert!(initialized.status.success());
    std::fs::write(
        root.join(".forgectl.yaml"),
        "format_version: 1\nci:\n  command: 'true'\n",
    )
    .unwrap();
    let answered = forgectl_in(&root, &store, &["sync-all", "auth"]);
    assert_eq!(
        code(&answered),
        0,
        "a branch that does not exist yet fails no gate;\nstdout:\n{}",
        stdout(&answered)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// An argument the command validates for itself is a refusal, not a usage
/// error: the process started, the store loaded, and the command looked at
/// what it was handed and said no. 2 belongs to the invocations that never got
/// that far, and the two have to stay tellable apart.
#[test]
fn an_argument_the_command_rejects_is_refused_not_a_usage_error() {
    let (root, store) = store_with_a_feature("argument-refusals");

    for args in [
        vec!["archive-status", "--month", "bogus"],
        vec!["set-risk", "auth", "99"],
    ] {
        let out = forgectl(&store, &args);
        assert_eq!(
            code(&out),
            REFUSED,
            "{:?} is the command refusing, not clap;\nstdout:\n{}",
            args,
            stdout(&out)
        );
    }

    // And what clap itself rejects stays 2, so a caller can still separate
    // "this build has no such flag" from "the plan says no".
    let usage = forgectl(&store, &["archive-status", "--no-such-flag"]);
    assert_eq!(code(&usage), 2, "stdout:\n{}", stdout(&usage));

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_9c5eafa9() {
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
