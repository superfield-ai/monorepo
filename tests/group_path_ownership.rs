//! `set-group-paths` and what reads it: `show-group`, `show-plan` and
//! `audit-groups`. These run the real binary against a throwaway store, so a
//! setter that reports success without writing, or an audit that never looks
//! at the paths, fails here.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("forgectl-gpo-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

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

fn run(store: &Path, args: &[&str]) -> String {
    let out = forgectl(store, args);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{:?} failed: {}", args, text);
    text
}

fn commits(store: &Path) -> usize {
    let out = Command::new("git")
        .arg("-C")
        .arg(store)
        .args(["rev-list", "--count", "--all"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

/// Two groups, each with one feature whose touchpoint is `tp`.
fn two_groups(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    for (g, f, tp) in [("ga", "fa", "crates/a/src"), ("gb", "fb", "crates/b/src")] {
        run(&store, &["add-group", g, "--name", g, "--goal", "a goal"]);
        run(
            &store,
            &["add-feature", f, "a problem", &format!("feature/{}", f)],
        );
        run(&store, &["set-touchpoints", f, tp]);
        run(&store, &["group-add-feature", g, f]);
    }
    (root, store)
}

#[test]
fn set_group_paths_is_one_plan_commit_and_shows_in_show_group_and_show_plan() {
    let (root, store) = two_groups("show");
    let before = commits(&store);
    run(&store, &["set-group-paths", "ga", "crates/a/**", "docs/a"]);
    assert_eq!(commits(&store), before + 1, "one change is one plan commit");

    let shown = run(&store, &["show-group", "ga"]);
    assert!(shown.contains("Paths: crates/a/**, docs/a"), "{}", shown);
    assert!(!run(&store, &["show-group", "gb"]).contains("Paths:"));
    let plan = run(&store, &["show-plan"]);
    assert!(plan.contains("paths: crates/a/**, docs/a"), "{}", plan);

    // Setting the same list again changes nothing and commits nothing.
    run(&store, &["set-group-paths", "ga", "crates/a/**", "docs/a"]);
    assert_eq!(commits(&store), before + 1);

    // No arguments clears them.
    run(&store, &["set-group-paths", "ga"]);
    assert!(!run(&store, &["show-group", "ga"]).contains("Paths:"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn set_group_paths_refuses_an_unknown_group() {
    let (root, store) = two_groups("unknown");
    let out = forgectl(&store, &["set-group-paths", "nope", "src"]);
    assert!(!out.status.success());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn audit_reports_overlap_and_touchpoints_outside_the_paths() {
    let (root, store) = two_groups("audit");
    assert!(run(&store, &["audit-groups"]).contains("All groups OK"));

    run(&store, &["set-group-paths", "ga", "crates/a/**"]);
    run(&store, &["set-group-paths", "gb", "crates/b/**"]);
    let clean = run(&store, &["audit-groups"]);
    assert!(clean.contains("All groups OK"), "{}", clean);

    // gb also claims part of ga's tree, and fb points outside gb's paths.
    run(&store, &["set-group-paths", "gb", "crates/a/src", "docs"]);
    let audit = run(&store, &["audit-groups"]);
    assert!(
        audit.contains("ga: path 'crates/a/**' overlaps group 'gb'"),
        "{}",
        audit
    );
    assert!(
        audit.contains("gb: feature 'fb' touchpoint 'crates/b/src' is outside the group's paths"),
        "{}",
        audit
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_plan_written_before_paths_existed_loads_and_roundtrips_without_the_key() {
    let (root, store) = two_groups("legacy");
    // No set-group-paths was ever run, so the file is what the old binary wrote.
    let file = store.join("groups").join("ga.yaml");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        !text.contains("paths"),
        "an empty list must not be written: {}",
        text
    );
    // Any later write of the group keeps the key out.
    run(&store, &["set-group-goal", "ga", "new goal"]);
    assert!(!std::fs::read_to_string(&file).unwrap().contains("paths"));
    let shown = run(&store, &["show-group", "ga"]);
    assert!(shown.contains("new goal"), "{}", shown);
    // And once set, the key is persisted and read back.
    run(&store, &["set-group-paths", "ga", "x/y"]);
    assert!(std::fs::read_to_string(&file).unwrap().contains("paths"));
    assert!(run(&store, &["show-group", "ga"]).contains("Paths: x/y"));
    let _ = std::fs::remove_dir_all(&root);
}
