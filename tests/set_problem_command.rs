//! What `forgectl set-problem` prints, and to whom it refuses to print it.
//!
//! The arm itself is unit-tested through `execute_command`, which sees whether
//! a mutation happened but not a word of what was said about it. That gap is
//! the whole point of two of this command's acceptance criteria: an unknown id
//! and a blank statement are both required to produce a *named* refusal rather
//! than a silent no-op, and "silent no-op" and "refused with a message" are
//! indistinguishable to a test that only reads the dirty flag. A refactor that
//! dropped the `println!` would keep every unit test green.
//!
//! So these run the real binary against a throwaway store and read its output.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// A store nothing else will touch.
///
/// The pid is in the path on purpose: several test binaries run at once, this
/// one spawns child processes of its own, and a fixed path under the shared
/// temp directory is how sibling tests in this repo have collided before.
fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_b658be1f();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-set-problem-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>`. `--db` is never omitted: the default store
/// is this project's own live plan, and a test must not be one typo away from
/// writing to it.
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

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A store holding one feature with a problem statement that has gone false.
fn store_with_a_stale_problem(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    let out = forgectl(
        &store,
        &[
            "add-feature",
            "aa",
            "the branch is merely stale",
            "feature/aa",
            "--risk",
            "3",
        ],
    );
    assert!(out.status.success(), "add-feature failed: {}", stdout(&out));
    (root, store)
}

/// Criterion 1, end to end: the statement a feature is stored with is the one
/// `show-feature` reads back.
#[test]
fn set_problem_replaces_the_statement_in_the_store() {
    let (root, store) = store_with_a_stale_problem("replaces");

    let out = forgectl(&store, &["set-problem", "aa", "the branch is gone"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Updated problem for aa"),
        "no confirmation: {}",
        stdout(&out)
    );

    let shown = stdout(&forgectl(&store, &["show-feature", "aa"]));
    assert!(
        shown.contains("Problem: the branch is gone"),
        "the correction did not reach the store: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 3: an unknown id is refused *by name*. The message is the only
/// thing separating this from a silent no-op, so it is what gets asserted.
#[test]
fn an_unknown_id_is_named_in_the_refusal() {
    let (root, store) = store_with_a_stale_problem("unknown-id");

    let out = forgectl(&store, &["set-problem", "nope", "something true"]);
    let said = stdout(&out);
    assert!(
        said.contains("Feature nope not found"),
        "the refusal does not name the missing feature: {}",
        said
    );

    let shown = stdout(&forgectl(&store, &["show-feature", "aa"]));
    assert!(
        shown.contains("Problem: the branch is merely stale"),
        "an unknown id disturbed a feature that does exist: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 4: the same, for a statement that is nothing but whitespace.
#[test]
fn a_blank_statement_is_refused_with_a_reason() {
    let (root, store) = store_with_a_stale_problem("blank");

    for blank in ["", "   ", "\n\t "] {
        let said = stdout(&forgectl(&store, &["set-problem", "aa", blank]));
        assert!(
            said.contains("Problem must not be empty"),
            "a blank statement {:?} was refused without saying why: {}",
            blank,
            said
        );
    }

    let shown = stdout(&forgectl(&store, &["show-feature", "aa"]));
    assert!(
        shown.contains("Problem: the branch is merely stale"),
        "a refused blank statement still landed: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Both arguments wrong at once reports the id, not the text.
///
/// Only one refusal can be printed, and the id is the argument whose mistake
/// costs more: told only that the text was empty, an operator fixes the text
/// and runs the same wrong id again.
#[test]
fn a_wrong_id_is_reported_before_an_empty_statement() {
    let (root, store) = store_with_a_stale_problem("both-wrong");

    let said = stdout(&forgectl(&store, &["set-problem", "nope", ""]));
    assert!(
        said.contains("Feature nope not found"),
        "the wrong id went unmentioned: {}",
        said
    );
    assert!(
        !said.contains("Problem must not be empty"),
        "the operator was sent to fix the argument that matters less: {}",
        said
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 2, at the process boundary: `set-problem` is a spec edit, so a
/// caller holding some other capability is refused, exits 3, and is told what
/// to grant.
#[test]
fn a_caller_without_the_spec_capability_is_refused() {
    let (root, store) = store_with_a_stale_problem("caps");

    let out = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(&store)
        .args(["set-problem", "aa", "the branch is gone"])
        .env("FORGECTL_CAPS", "plan")
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable");
    let said = String::from_utf8_lossy(&out.stderr).into_owned() + &stdout(&out);
    assert_eq!(out.status.code(), Some(3), "{}", said);
    assert!(
        said.contains("set-problem") && said.contains("spec"),
        "the refusal names neither the command nor the capability: {}",
        said
    );

    let shown = stdout(&forgectl(&store, &["show-feature", "aa"]));
    assert!(
        shown.contains("Problem: the branch is merely stale"),
        "a refused caller still edited the spec: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 5: a mistyped kind is refused with the valid ones named, so the
/// operator who typed `--kind bug` learns what to type from the error itself.
#[test]
fn a_mistyped_kind_is_refused_with_the_valid_kinds_named() {
    let (root, store) = store_with_a_stale_problem("kind");

    let out = forgectl(&store, &["set-kind", "aa", "bug"]);
    let said = String::from_utf8_lossy(&out.stderr).into_owned() + &stdout(&out);
    assert!(!out.status.success(), "a bad kind was accepted: {}", said);
    for kind in ["feature", "dev-scout", "chore"] {
        assert!(
            said.contains(kind),
            "the rejection omits {}: {}",
            kind,
            said
        );
    }

    let help = stdout(&forgectl(&store, &["set-kind", "--help"]));
    for kind in ["feature", "dev-scout", "chore"] {
        assert!(help.contains(kind), "--help omits {}: {}", kind, help);
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// The rule `set-problem` enforces is a property of the store, so the other
/// way a statement gets in has to enforce it too.
#[test]
fn add_feature_refuses_a_blank_problem_as_well() {
    let root = scratch("add-feature-blank");
    let store = root.join("proj.plan");

    let out = forgectl(&store, &["add-feature", "bb", "  ", "feature/bb"]);
    let said = stdout(&out);
    assert!(
        said.contains("Problem must not be empty"),
        "add-feature accepted a blank problem: {}",
        said
    );
    assert!(
        !said.contains("Added feature"),
        "add-feature reported success: {}",
        said
    );
    assert!(
        !store.join("features/bb.yaml").exists(),
        "the feature reached the store anyway"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_b658be1f() {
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
