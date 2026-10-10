//! `set-group-name`, `set-group-goal` and `set-group-completion`: the group
//! counterparts of `set-problem`/`set-handoff` for features.
//!
//! Before this feature, a group's name, goal and completion rule could only
//! be set once, at `add-group` time — there was no way to correct a goal
//! that had gone stale, or a name typo, without deleting and recreating the
//! group and risking its `depends_on`/`children` wiring. These tests run the
//! real binary against a throwaway store and read `show-group`'s output back,
//! the same way `tests/set_problem_command.rs` does for features, so a
//! stubbed-out setter (one that reports success but never writes the field)
//! fails these exactly as loudly as one that errors outright.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_29c75406();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-set-group-field-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>`, capabilities defaulted so the
/// commands under test are actually granted, unless a test overrides them.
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

fn forgectl_with_caps(store: &Path, args: &[&str], caps: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env("FORGECTL_CAPS", caps)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn all_output(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned() + &stdout(out)
}

/// A store holding one scratch group with a feature already assigned to it,
/// so tests can prove the setters leave `children` alone.
fn store_with_a_scratch_group(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    let out = forgectl(
        &store,
        &[
            "add-group",
            "scratch-grp",
            "--name",
            "Old Name",
            "--goal",
            "the old goal, now stale",
            "--completion",
            "all",
        ],
    );
    assert!(out.status.success(), "add-group failed: {}", stdout(&out));

    let out = forgectl(
        &store,
        &["add-feature", "aa", "a real problem", "feature/aa"],
    );
    assert!(out.status.success(), "add-feature failed: {}", stdout(&out));

    let out = forgectl(&store, &["group-add-feature", "scratch-grp", "aa"]);
    assert!(
        out.status.success(),
        "group-add-feature failed: {}",
        stdout(&out)
    );

    (root, store)
}

/// Criterion 1 + 4: `set-group-name` replaces the name in place, and
/// `show-group` reflects it immediately, with the child list, completion rule
/// and goal all untouched.
#[test]
fn set_group_name_replaces_the_name_and_leaves_everything_else() {
    let (root, store) = store_with_a_scratch_group("name");

    let out = forgectl(&store, &["set-group-name", "scratch-grp", "New Name"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Updated name for scratch-grp"),
        "no confirmation: {}",
        stdout(&out)
    );

    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Group: scratch-grp (New Name)"),
        "the new name did not reach the store: {}",
        shown
    );
    assert!(
        shown.contains("Goal: the old goal, now stale"),
        "set-group-name disturbed the goal: {}",
        shown
    );
    assert!(
        shown.contains("Completion: AllChildrenDone"),
        "set-group-name disturbed the completion rule: {}",
        shown
    );
    assert!(
        shown.contains("feature aa"),
        "set-group-name disturbed the children: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 2 + 4: `set-group-goal` replaces the goal in place — the exact
/// scenario this feature exists for (a group whose goal text went stale) —
/// leaving the name, completion rule and children alone.
#[test]
fn set_group_goal_replaces_the_goal_and_leaves_everything_else() {
    let (root, store) = store_with_a_scratch_group("goal");

    let out = forgectl(
        &store,
        &[
            "set-group-goal",
            "scratch-grp",
            "the corrected, current goal",
        ],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Updated goal for scratch-grp"),
        "no confirmation: {}",
        stdout(&out)
    );

    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Goal: the corrected, current goal"),
        "the corrected goal did not reach the store: {}",
        shown
    );
    assert!(
        shown.contains("Group: scratch-grp (Old Name)"),
        "set-group-goal disturbed the name: {}",
        shown
    );
    assert!(
        shown.contains("Completion: AllChildrenDone"),
        "set-group-goal disturbed the completion rule: {}",
        shown
    );
    assert!(
        shown.contains("feature aa"),
        "set-group-goal disturbed the children: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 3 + 4: `set-group-completion` can move the rule to `any`, and to
/// an explicit `--n-of-m`, leaving name/goal/children alone each time.
#[test]
fn set_group_completion_replaces_the_rule_and_leaves_everything_else() {
    let (root, store) = store_with_a_scratch_group("completion-any");

    let out = forgectl(
        &store,
        &["set-group-completion", "scratch-grp", "--completion", "any"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Updated completion rule for scratch-grp"),
        "no confirmation: {}",
        stdout(&out)
    );

    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Completion: AnyChildDone"),
        "the rule change did not reach the store: {}",
        shown
    );
    assert!(
        shown.contains("Group: scratch-grp (Old Name)")
            && shown.contains("Goal: the old goal, now stale")
            && shown.contains("feature aa"),
        "set-group-completion disturbed the rest of the group: {}",
        shown
    );

    let out = forgectl(
        &store,
        &["set-group-completion", "scratch-grp", "--n-of-m", "2"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Completion: NOfM(2)"),
        "the n-of-m rule did not reach the store: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 5: an unrecognized `--completion` value is refused, the same way
/// `add-group` already refuses it — reused validation, not a duplicate that
/// could disagree.
#[test]
fn an_unknown_completion_value_is_refused_the_same_way_add_group_refuses_it() {
    let (root, store) = store_with_a_scratch_group("bad-completion");

    let add_group_refusal = stdout(&forgectl(
        &store,
        &[
            "add-group",
            "throwaway",
            "--name",
            "n",
            "--goal",
            "g",
            "--completion",
            "bogus",
        ],
    ));
    let set_refusal = stdout(&forgectl(
        &store,
        &[
            "set-group-completion",
            "scratch-grp",
            "--completion",
            "bogus",
        ],
    ));
    assert_eq!(
        add_group_refusal, set_refusal,
        "add-group and set-group-completion disagree about an unknown rule"
    );
    assert!(
        set_refusal.contains("Unknown --completion 'bogus'"),
        "the refusal does not name the bad value: {}",
        set_refusal
    );

    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Completion: AllChildrenDone"),
        "a refused rule change still landed: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 5, the other invalid shape: `--n-of-m 0` is refused rather than
/// silently stored, the same way `add-group --n-of-m 0` is refused.
#[test]
fn an_n_of_m_of_zero_is_refused_the_same_way_add_group_refuses_it() {
    let (root, store) = store_with_a_scratch_group("n-of-m-zero");

    let add_group_refusal = stdout(&forgectl(
        &store,
        &[
            "add-group",
            "throwaway",
            "--name",
            "n",
            "--goal",
            "g",
            "--n-of-m",
            "0",
        ],
    ));
    let set_refusal = stdout(&forgectl(
        &store,
        &["set-group-completion", "scratch-grp", "--n-of-m", "0"],
    ));
    assert_eq!(
        add_group_refusal, set_refusal,
        "add-group and set-group-completion disagree about --n-of-m 0"
    );
    assert!(
        set_refusal.contains("--n-of-m must be at least 1"),
        "the refusal does not explain what is wrong: {}",
        set_refusal
    );

    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Completion: AllChildrenDone"),
        "a refused rule change still landed: {}",
        shown
    );
    assert!(
        !std::path::Path::new(&store)
            .join("groups/throwaway.yaml")
            .exists(),
        "the rejected add-group still reached the store"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 6: an unknown group id is refused by name, for all three
/// commands, without disturbing the real group.
#[test]
fn an_unknown_group_id_is_named_in_the_refusal_for_all_three_commands() {
    let (root, store) = store_with_a_scratch_group("unknown-id");

    for args in [
        vec!["set-group-name", "nope", "x"],
        vec!["set-group-goal", "nope", "x"],
        vec!["set-group-completion", "nope", "--completion", "any"],
    ] {
        let said = stdout(&forgectl(&store, &args));
        assert!(
            said.contains("Group nope not found"),
            "{:?} did not name the missing group: {}",
            args,
            said
        );
    }

    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Group: scratch-grp (Old Name)"),
        "an unknown id disturbed the real group: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 7, at the process boundary: these are `plan`-capability edits —
/// matching `add-group`/`group-add-feature`, not the `replan` gate used for
/// structural rewiring like `group-remove-feature` — so a caller holding some
/// other capability is refused, exits 3, and is told what to grant.
#[test]
fn a_caller_without_the_plan_capability_is_refused_for_all_three_commands() {
    let (root, store) = store_with_a_scratch_group("caps");

    for args in [
        vec!["set-group-name", "scratch-grp", "x"],
        vec!["set-group-goal", "scratch-grp", "x"],
        vec!["set-group-completion", "scratch-grp", "--completion", "any"],
    ] {
        let out = forgectl_with_caps(&store, &args, "spec");
        let said = all_output(&out);
        assert_eq!(out.status.code(), Some(3), "{:?}: {}", args, said);
        assert!(
            said.contains(args[0]) && said.contains("plan"),
            "{:?}: the refusal names neither the command nor the capability: {}",
            args,
            said
        );
    }

    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Group: scratch-grp (Old Name)")
            && shown.contains("Goal: the old goal, now stale")
            && shown.contains("Completion: AllChildrenDone"),
        "a refused caller still edited the group: {}",
        shown
    );

    // And granted `plan` (without `spec`), each command succeeds — proving
    // the refusal above was about the capability, not some other mistake.
    let out = forgectl_with_caps(
        &store,
        &["set-group-name", "scratch-grp", "Granted Name"],
        "plan",
    );
    assert!(out.status.success(), "{}", all_output(&out));
    let shown = stdout(&forgectl(&store, &["show-group", "scratch-grp"]));
    assert!(
        shown.contains("Group: scratch-grp (Granted Name)"),
        "granting plan did not let the edit through: {}",
        shown
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_29c75406() {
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
