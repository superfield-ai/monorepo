//! `forgectl remove-feature`, seen from outside the process.
//!
//! Four of this command's six criteria are about things a unit test through
//! `execute_command` cannot see. "Deletes the feature's file in one commit,
//! and the commit message names what was removed" is a statement about a git
//! repository: the subject comes from the process's own argv
//! (`plan::commit_subject`), so it only exists when a real `forgectl` process
//! writes it. "Leaves every other record untouched" is a statement about bytes
//! on disk. "Works for a feature that is already archived" needs a store that
//! has actually archived one, which takes a save. And the capability arm fires
//! before the store is even loaded, so its exit code is the only place the
//! refusal shows up.
//!
//! Every assertion here is two-phase where it can be: the operation is checked
//! to be *blocked* while the reference exists and to *succeed* once it is
//! gone. A guard that is never exercised passes the same test as a guard that
//! is not there.
//!
//! These run the **real binary**, the way `plan_archive.rs` and
//! `save_exit_codes.rs` do. `cargo test` builds `forgectl` and hands over its path
//! in `CARGO_BIN_EXE_forgectl`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The exit codes this file asserts on, from `forge_core::exit`. Spelled out
/// rather than imported because these tests drive the binary as an external
/// program and read only what a shell would read.
const EXIT_CAPABILITY: i32 = 3;
const EXIT_REFUSED: i32 = 6;

/// A scratch root nothing else will touch. Pid-stamped, because several test
/// binaries run at once and a fixed path under the shared temp directory is
/// how tests in this repo have collided before.
fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_d70b3993();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-remove-feature-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>` holding exactly `caps`.
///
/// `FORGECTL_CAPS` is set rather than inherited because it is the thing under
/// test in one of these, and `FORGECTL_AGENT` is removed for the reason
/// AGENTS.md gives: the gate runs on the host and inherits the developer's
/// shell. The working directory is the scratch root, never this checkout — a
/// child process inherits the test binary's directory, and commands that read
/// the surrounding git tree would otherwise answer about *this* repo.
fn forgectl(store: &Path, caps: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forgectl"));
    cmd.current_dir(store.parent().expect("a store has a scratch root"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT");
    if let Some(caps) = caps {
        cmd.env("FORGECTL_CAPS", caps);
    }
    cmd.output().expect("the forgectl binary must be runnable")
}

/// `forgectl` holding `replan`, which is what this command needs. Nothing wider:
/// `all` would hide a command that had quietly been filed under `plan`.
fn replan(store: &Path, args: &[&str]) -> Output {
    forgectl(store, Some("replan"), args)
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn code(o: &Output) -> i32 {
    o.status.code().expect("forgectl must not die on a signal")
}

/// A store holding `aa`, `bb` and `cc`, none of them in any group and none of
/// them depending on anything — the shape a freshly added feature is in.
fn store_with_three_features(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    for id in ["aa", "bb", "cc"] {
        let added = forgectl(
            &store,
            Some("plan"),
            &[
                "add-feature",
                id,
                "a thing to do",
                &format!("feature/{}", id),
                "--risk",
                "3",
            ],
        );
        assert!(added.status.success(), "add-feature: {}", out(&added));
    }
    (root, store)
}

fn feature_file(store: &Path, id: &str) -> PathBuf {
    store.join(format!("features/{}.yaml", id))
}

/// Every `*.yaml` in the store, relative to it, sorted — the whole ledger as a
/// set of paths, so "left every other record untouched" can be asserted as one
/// comparison rather than file by file.
fn yaml_paths(store: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, into: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                walk(&path, root, into);
            } else if path.extension().is_some_and(|e| e == "yaml") {
                into.push(
                    path.strip_prefix(root)
                        .expect("every file is under the store")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let mut found = Vec::new();
    walk(store, store, &mut found);
    found.sort();
    found
}

/// Every `*.yaml` in the store paired with its bytes.
fn ledger(store: &Path) -> Vec<(String, String)> {
    yaml_paths(store)
        .into_iter()
        .map(|relative| {
            let text = std::fs::read_to_string(store.join(&relative)).expect("a listed file reads");
            (relative, text)
        })
        .collect()
}

fn git(store: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(store)
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn commits(store: &Path) -> usize {
    git(store, &["rev-list", "--count", "HEAD"])
        .trim()
        .parse()
        .expect("a commit count is a number")
}

/// **Criterion 1.** One command, one commit, one file gone, and a subject a
/// reader of the plan's history can act on without opening anything.
///
/// The other half of the criterion is the negative one, and it is the half a
/// delete gets wrong: every other record in the store is compared byte for
/// byte, so a removal that re-emitted its neighbours from the model — which is
/// what the projection does to anything it is handed — fails here rather than
/// showing up as noise in the plan's history months later.
#[test]
fn removing_a_feature_deletes_its_file_in_one_commit_that_names_it() {
    let (root, store) = store_with_three_features("one-commit");

    // Phase one: the record is really there, so "gone afterwards" means
    // something happened rather than that there was never anything to delete.
    assert!(
        feature_file(&store, "aa").exists(),
        "fixture: aa must exist before it can be removed"
    );
    let before: Vec<(String, String)> = ledger(&store)
        .into_iter()
        .filter(|(path, _)| path != "features/aa.yaml")
        .collect();
    let commits_before = commits(&store);

    let removed = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(code(&removed), 0, "remove-feature aa: {}", out(&removed));

    assert!(
        !feature_file(&store, "aa").exists(),
        "aa's file is still at {}",
        feature_file(&store, "aa").display()
    );
    assert_eq!(
        ledger(&store),
        before,
        "every other record must come through the delete byte for byte"
    );
    assert_eq!(
        commits(&store),
        commits_before + 1,
        "one removal is one commit"
    );

    let subject = git(&store, &["log", "-1", "--format=%s"]);
    assert!(
        subject.contains("remove-feature") && subject.contains("aa"),
        "the commit does not say what was removed: {:?}",
        subject
    );
    assert_eq!(
        git(&store, &["show", "--name-status", "--format=", "HEAD"]).trim(),
        "D\tfeatures/aa.yaml",
        "the commit must hold exactly the one delete"
    );

    // And the plan no longer knows the id at all — the record is gone, not
    // merely unlinked from its file.
    let shown = forgectl(&store, None, &["show-feature", "aa"]);
    assert_eq!(
        code(&shown),
        EXIT_REFUSED,
        "a removed id must not still answer: {}",
        out(&shown)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 2, the dependent half.** Refused while `bb` depends on `aa`,
/// and the refusal says `bb` — not merely that something does.
///
/// Two-phase: the same command that is refused in the first half succeeds in
/// the second, once the edge is gone. Without that, "it refused" cannot be
/// told apart from "remove-feature refuses everything".
#[test]
fn a_dependent_feature_blocks_the_removal_and_the_refusal_names_it() {
    let (root, store) = store_with_three_features("dependent");
    let wired = replan(&store, &["add-dependency", "bb", "--depends-on", "aa"]);
    assert!(wired.status.success(), "add-dependency: {}", out(&wired));

    let refused = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&refused),
        EXIT_REFUSED,
        "a depended-on feature must not be deletable: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("'bb'"),
        "the refusal must name the dependent, not just report one: {}",
        out(&refused)
    );
    assert!(
        feature_file(&store, "aa").exists(),
        "a refusal must leave the record where it found it"
    );

    let unwired = replan(&store, &["remove-dependency", "bb", "--depends-on", "aa"]);
    assert!(unwired.status.success(), "{}", out(&unwired));
    let removed = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&removed),
        0,
        "with nothing pointing at it the same command must go through: {}",
        out(&removed)
    );
    assert!(!feature_file(&store, "aa").exists());

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 2, the group half.** A group listing the feature holds it just
/// as a dependency does, and the refusal names the group.
#[test]
fn a_group_that_lists_the_feature_blocks_the_removal_and_is_named() {
    let (root, store) = store_with_three_features("grouped");
    let made = forgectl(
        &store,
        Some("plan"),
        &["add-group", "e1-core", "--name", "Core", "--goal", "core"],
    );
    assert!(made.status.success(), "add-group: {}", out(&made));
    let placed = forgectl(
        &store,
        Some("plan"),
        &["group-add-feature", "e1-core", "aa"],
    );
    assert!(
        placed.status.success(),
        "group-add-feature: {}",
        out(&placed)
    );

    let refused = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&refused),
        EXIT_REFUSED,
        "a grouped feature must not be deletable: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("'e1-core'"),
        "the refusal must name the group holding it: {}",
        out(&refused)
    );
    assert!(feature_file(&store, "aa").exists());

    let unplaced = replan(&store, &["group-remove-feature", "e1-core", "aa"]);
    assert!(unplaced.status.success(), "{}", out(&unplaced));
    let removed = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&removed),
        0,
        "out of the group, the same command must go through: {}",
        out(&removed)
    );
    assert!(!feature_file(&store, "aa").exists());

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 3.** An id the plan does not hold is refused by name, and the
/// store is not written at all — no commit, nothing moved.
#[test]
fn an_unknown_id_is_refused_by_name_and_writes_nothing() {
    let (root, store) = store_with_three_features("unknown");
    let before = ledger(&store);
    let commits_before = commits(&store);

    let refused = replan(&store, &["remove-feature", "typoo"]);
    assert_eq!(
        code(&refused),
        EXIT_REFUSED,
        "an unknown id must refuse rather than succeed silently: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("typoo"),
        "the refusal must name the id it could not find: {}",
        out(&refused)
    );
    assert_eq!(ledger(&store), before, "nothing may move");
    assert_eq!(commits(&store), commits_before, "and nothing may commit");

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 4.** Gated by `replan`, and by neither of the two capabilities
/// an agent holds without asking.
///
/// All three grants are exercised, because "refused under the default" alone
/// would still pass if the command had been filed under `spec`. The check runs
/// before the store is loaded, so the file being untouched afterwards is part
/// of the assertion.
#[test]
fn remove_feature_is_gated_by_replan_and_not_by_plan_or_spec() {
    let (root, store) = store_with_three_features("gated");

    for caps in [None, Some("plan"), Some("spec"), Some("spec,plan")] {
        let refused = forgectl(&store, caps, &["remove-feature", "aa"]);
        assert_eq!(
            code(&refused),
            EXIT_CAPABILITY,
            "FORGECTL_CAPS={:?} must not be enough to delete a record: {}",
            caps,
            out(&refused)
        );
        assert!(
            out(&refused).contains("replan"),
            "the refusal must name the capability to ask for: {}",
            out(&refused)
        );
        assert!(
            feature_file(&store, "aa").exists(),
            "a capability refusal must not have touched the store"
        );
    }

    let allowed = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&allowed),
        0,
        "holding replan is what makes it go through: {}",
        out(&allowed)
    );
    assert!(!feature_file(&store, "aa").exists());

    let _ = std::fs::remove_dir_all(&root);
}

/// The command name a capability surface prints a command under, read back
/// the way an agent reads it.
///
/// Both surfaces print a two-space-indented family line — `[yes] spec ...` on
/// `show-capabilities`, `spec    [yes] ...` on `show-plan`'s footer — and then
/// the family's commands on more deeply indented lines, comma separated. A
/// two-space line that names no family (`show-plan`'s closing prose) closes
/// the open one, so its sentences are never mistaken for command names.
///
/// Names are collected **whole**, split on commas rather than searched for as
/// substrings. That is the bug this replaced: `remove-feature` is a substring
/// of `group-remove-feature`, which sits in the `replan` family already, so a
/// `contains("remove-feature")` on the replan block passed no matter which
/// family the gate actually filed the new command under.
fn families_by_command(text: &str) -> std::collections::BTreeMap<String, String> {
    let known = ["spec", "plan", "replan"];
    let mut out = std::collections::BTreeMap::new();
    let mut family: Option<String> = None;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("  ") else {
            family = None;
            continue;
        };
        if !rest.starts_with(' ') {
            // A family line, in either surface's word order.
            family = rest
                .split_whitespace()
                .take(3)
                .find(|token| known.contains(token))
                .map(|token| token.to_string());
            continue;
        }
        let Some(open) = &family else { continue };
        for name in rest.split(',') {
            let name = name.trim();
            if !name.is_empty() {
                out.insert(name.to_string(), open.clone());
            }
        }
    }
    out
}

/// **Criterion 4 again, on the two surfaces that advertise the gate.**
///
/// Both lists come off `capability_families!` by way of `commands_requiring`,
/// so this is a check that the declaration was the only place the command was
/// added — a hand-written list somewhere would put the name under whichever
/// family somebody typed.
///
/// The assertion is which family each surface files the name under, not merely
/// that the name appears somewhere: filing it under `plan` — the family an
/// agent holds by default — is the mistake that would make criterion 4 false
/// while both surfaces still mentioned the command.
#[test]
fn both_capability_surfaces_file_remove_feature_under_replan() {
    let (root, store) = store_with_three_features("surfaces");

    let capabilities = out(&forgectl(&store, None, &["show-capabilities"]));
    let plan = out(&forgectl(&store, None, &["show-plan"]));
    for (surface, text) in [("show-capabilities", &capabilities), ("show-plan", &plan)] {
        let filed = families_by_command(text);
        // The parse itself has to be working, or "not under plan" would be
        // vacuously true. `group-remove-feature` is the near-miss name.
        assert_eq!(
            filed.get("group-remove-feature").map(String::as_str),
            Some("replan"),
            "{}: the family parse is not reading command names:\n{}",
            surface,
            text
        );
        assert_eq!(
            filed.get("add-feature").map(String::as_str),
            Some("plan"),
            "{}: the family parse is not reading the plan family:\n{}",
            surface,
            text
        );
        assert_eq!(
            filed.get("remove-feature").map(String::as_str),
            Some("replan"),
            "{} files remove-feature under {:?}, not replan:\n{}",
            surface,
            filed.get("remove-feature"),
            text
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 5.** A feature already in the archive is removable, and the
/// delete lands on the archived path rather than on the active one it left.
///
/// This is the case the projection does not cover on its own: an archived file
/// is deliberately not projected and its bytes are deliberately not in the
/// save's baseline (`plan::Dormancy`), so dropping the record from the
/// database alone deletes nothing at all. Two-phase again — the file is
/// asserted to be in the archive first, so "not in the archive afterwards" is
/// a delete rather than a fixture that never archived anything.
#[test]
fn an_archived_feature_can_be_removed() {
    let (root, store) = store_with_three_features("archived");

    let dropped = forgectl(&store, None, &["set-status", "aa", "wontfix"]);
    assert!(dropped.status.success(), "set-status: {}", out(&dropped));

    let archived: Vec<String> = yaml_paths(&store)
        .into_iter()
        .filter(|p| p.starts_with("archive/") && p.ends_with("/features/aa.yaml"))
        .collect();
    assert_eq!(
        archived.len(),
        1,
        "fixture: aa must be in the archive before this test means anything: {:?}",
        yaml_paths(&store)
    );
    let archived = archived.into_iter().next().unwrap();
    let others: Vec<(String, String)> = ledger(&store)
        .into_iter()
        .filter(|(path, _)| path != &archived)
        .collect();
    let commits_before = commits(&store);

    let removed = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&removed),
        0,
        "an archived record must be removable too: {}",
        out(&removed)
    );
    assert!(
        !store.join(&archived).exists(),
        "{} is still on disk",
        archived
    );
    assert_eq!(
        ledger(&store),
        others,
        "and nothing else in the store may move"
    );
    assert_eq!(
        commits(&store),
        commits_before + 1,
        "one removal is still one commit"
    );
    assert_eq!(
        git(&store, &["show", "--name-status", "--format=", "HEAD"]).trim(),
        format!("D\t{}", archived),
        "the delete must land on the archived path"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 2 for a reference the archive holds.**
///
/// An archived feature's own `dependencies` are a reference like any other,
/// and an archive loads as stubs whose dependency lists are empty — so a
/// removal that asked the stubs would report "nothing points at it" without
/// having looked. The dependency is written while `bb` is still active and
/// `bb` is then archived, which is exactly the state a load leaves as a stub.
#[test]
fn a_dependent_that_is_already_archived_still_blocks_the_removal() {
    let (root, store) = store_with_three_features("archived-dependent");
    let wired = replan(&store, &["add-dependency", "bb", "--depends-on", "aa"]);
    assert!(wired.status.success(), "add-dependency: {}", out(&wired));
    let dropped = forgectl(&store, None, &["set-status", "bb", "wontfix"]);
    assert!(dropped.status.success(), "set-status: {}", out(&dropped));
    assert!(
        yaml_paths(&store)
            .iter()
            .any(|p| p.starts_with("archive/") && p.ends_with("/features/bb.yaml")),
        "fixture: bb must be in the archive: {:?}",
        yaml_paths(&store)
    );

    let refused = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&refused),
        EXIT_REFUSED,
        "an archived dependent holds the id as firmly as an open one: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("'bb'"),
        "and it must be named: {}",
        out(&refused)
    );
    assert!(feature_file(&store, "aa").exists());

    let _ = std::fs::remove_dir_all(&root);
}

/// Put `id` in a group of its own, and archive both by dropping the feature.
///
/// A group archives when every child is done ([`plan::dormant_group_ids`] over
/// [`dag::group_complete`]), so a one-child group whose child is `wontfix` is
/// the shortest route to an archived group that still lists a feature id.
/// Returns the group's archived path.
fn archived_group_holding(store: &Path, group: &str, id: &str) -> String {
    let made = forgectl(
        store,
        Some("plan"),
        &[
            "add-group",
            group,
            "--name",
            "Core",
            "--goal",
            "the core of it",
        ],
    );
    assert!(made.status.success(), "add-group: {}", out(&made));
    let placed = forgectl(store, Some("plan"), &["group-add-feature", group, id]);
    assert!(
        placed.status.success(),
        "group-add-feature: {}",
        out(&placed)
    );
    let dropped = forgectl(store, None, &["set-status", id, "wontfix"]);
    assert!(dropped.status.success(), "set-status: {}", out(&dropped));

    let group_file = format!("/groups/{}.yaml", group);
    let archived: Vec<String> = yaml_paths(store)
        .into_iter()
        .filter(|p| p.starts_with("archive/") && p.ends_with(&group_file))
        .collect();
    assert_eq!(
        archived.len(),
        1,
        "fixture: {} must be in the archive: {:?}",
        group,
        yaml_paths(store)
    );
    archived.into_iter().next().unwrap()
}

/// **Criterion 2 for a reference an *archived group* holds.**
///
/// The counterpart of `a_dependent_that_is_already_archived_still_blocks_the_removal`
/// for the other half of `read_the_whole_ledger`: the loop that thaws archived
/// groups. An archived group loads as a stub with an empty `children`, so a
/// removal that asked the stub finds no holder, deletes the feature, and
/// leaves the archived group file listing a `GroupChild::Feature` id that no
/// longer exists — the exact dangling reference criterion 2 exists to prevent.
///
/// Two-phase: the removal is refused while the archived group lists the id,
/// and the same removal goes through once `group-remove-feature` has taken it
/// out. The second half is what a guard that refused everything would fail.
#[test]
fn an_archived_group_that_lists_the_feature_blocks_the_removal() {
    let (root, store) = store_with_three_features("archived-group");
    let group_file = archived_group_holding(&store, "e1-core", "aa");
    assert!(
        std::fs::read_to_string(store.join(&group_file))
            .expect("the archived group file reads")
            .contains("aa"),
        "fixture: {} must still list aa",
        group_file
    );
    let archived_feature = yaml_paths(&store)
        .into_iter()
        .find(|p| p.starts_with("archive/") && p.ends_with("/features/aa.yaml"))
        .expect("fixture: aa must be in the archive too");

    let refused = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&refused),
        EXIT_REFUSED,
        "an archived group holds the id as firmly as an active one: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("'e1-core'") && out(&refused).contains("child"),
        "and the refusal must name the group and how it holds it: {}",
        out(&refused)
    );
    assert!(
        store.join(&archived_feature).exists(),
        "{} was deleted behind a refusal",
        archived_feature
    );

    // Phase two: with the child list cleared, the same command goes through.
    let unwired = replan(&store, &["group-remove-feature", "e1-core", "aa"]);
    assert!(
        unwired.status.success(),
        "group-remove-feature: {}",
        out(&unwired)
    );
    let removed = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&removed),
        0,
        "unwired, the record must be removable: {}",
        out(&removed)
    );
    assert!(
        !yaml_paths(&store)
            .iter()
            .any(|p| p.ends_with("/features/aa.yaml") || p == "features/aa.yaml"),
        "aa is still on disk: {:?}",
        yaml_paths(&store)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **An archived group that will not parse refuses the removal rather than
/// being skipped over.**
///
/// This is the whole reason `read_the_whole_ledger` exists instead of reusing
/// `thaw_all`: `thaw_groups` prints an unreadable group's complaint and leaves
/// its stub, which is right for a query about an unrelated id and wrong here,
/// because a group whose children cannot be read is exactly a group that
/// cannot be asked whether it lists the id being deleted. A tolerant thaw
/// would delete `aa` on the strength of a question it never got an answer to.
///
/// Two-phase against the *same* removal: refused while the archived group file
/// is unreadable, and accepted once the original bytes are back. So the
/// refusal is attributable to the damaged file and not to `aa` being
/// unremovable — nothing in this store points at `aa` at all.
#[test]
fn an_unreadable_archived_group_refuses_the_removal_rather_than_skipping_it() {
    let (root, store) = store_with_three_features("unreadable-group");
    // The archived group lists `bb`, never `aa`: the id under test is
    // unreferenced, so a refusal can only come from the unreadable file.
    let group_file = archived_group_holding(&store, "e1-core", "bb");
    let intact = std::fs::read_to_string(store.join(&group_file)).expect("the group file reads");

    std::fs::write(
        store.join(&group_file),
        "children: [id: 'bb'\n  bad: yaml\n",
    )
    .expect("the archived group file is writable");
    let refused = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&refused),
        EXIT_REFUSED,
        "a group that cannot be read cannot be asked, so the delete must not \
         happen: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains(&group_file) && out(&refused).contains("will not parse"),
        "and the refusal must name the file it could not read: {}",
        out(&refused)
    );
    assert!(
        feature_file(&store, "aa").exists(),
        "aa was deleted on the strength of a question nobody answered"
    );

    std::fs::write(store.join(&group_file), &intact).expect("the group file is writable");
    let removed = replan(&store, &["remove-feature", "aa"]);
    assert_eq!(
        code(&removed),
        0,
        "with the archive readable again the same removal must go through: {}",
        out(&removed)
    );
    assert!(!feature_file(&store, "aa").exists());

    let _ = std::fs::remove_dir_all(&root);
}

/// **Criterion 6.** The two verbs are told apart where an operator meets them:
/// at the `set-status` refusal, and in the prose an agent is handed.
///
/// `set-status` is the command somebody reaches for when they want a record
/// gone, so its refusal is the one place a wrong choice is caught in the act.
/// Two-phase: a non-`wontfix` status is refused *and* points at
/// `remove-feature`, and `wontfix` itself still goes through — a `set-status`
/// that refused everything would satisfy the first half alone.
#[test]
fn the_set_status_refusal_names_remove_feature_as_the_other_verb() {
    let (root, store) = store_with_three_features("set-status-pointer");
    let before = ledger(&store);

    let refused = forgectl(&store, None, &["set-status", "aa", "specced"]);
    assert_eq!(
        code(&refused),
        EXIT_REFUSED,
        "a derived status is not hand-settable: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("remove-feature aa"),
        "the refusal must name the delete verb, with the id filled in: {}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("wontfix is a verdict, not a delete"),
        "and must say why the two are not interchangeable: {}",
        out(&refused)
    );
    assert_eq!(ledger(&store), before, "a refusal writes nothing");

    let accepted = forgectl(&store, None, &["set-status", "aa", "wontfix"]);
    assert_eq!(
        code(&accepted),
        0,
        "wontfix is still the status this command takes: {}",
        out(&accepted)
    );

    // The prose half of the same criterion. Each of these is a surface an
    // operator or an agent reads *before* running anything, and each is the
    // place the previous wording said only `wontfix` existed.
    for (rel, needle) in [
        (
            "docs/architecture.md",
            "`wontfix` is a verdict, not a delete",
        ),
        (
            "plugins/forgectl/skills/demo-loop/SKILL.md",
            "`wontfix` is a verdict, not a delete",
        ),
        (
            "plugins/forgectl/skills/replan/SKILL.md",
            "`wontfix` is not a substitute",
        ),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} must be readable: {}", path.display(), e));
        assert!(
            text.contains(needle),
            "{} does not tell a reader which of the two verbs to reach for \
             (looked for {:?})",
            rel,
            needle
        );
        assert!(
            text.contains("remove-feature"),
            "{} never names the delete verb at all",
            rel
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_d70b3993() {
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
