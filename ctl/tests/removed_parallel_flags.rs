//! The commands and the flag that set the serialising plan data the owner
//! removed on 12 November 2026 (`ctl/docs/decisions.md`, quoted there
//! verbatim): every feature is presumed parallel safe, and forgectl stores
//! and reports while integrators enforce.
//! Each survives only as a hidden stub that refuses, exits nonzero, writes
//! nothing, and prints the decision with the command that replaces it,
//! `add-dependency`. An old script then fails loudly instead of silently.
//!
//! Real binary, because the subject is the exit status, the store on disk and
//! the line printed.
//!
//! Run with `cargo test -p forgectl --test binary removed_parallel_flags::`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;

use crate::support;

const SERIAL: &str = "removed by owner decision 12 November 2026 (ctl/docs/decisions.md): \
     every feature is presumed parallel safe; record an ordering with add-dependency";
const GROUPS: &str = "removed by owner decision 12 November 2026 (ctl/docs/decisions.md): \
     forgectl stores and reports, integrators enforce; record an ordering with add-dependency";

/// A fresh plan store under this test binary's scratch home, which is
/// pid-stamped and owned by `support`.
fn store(name: &str) -> PathBuf {
    let root = support::scratch_home().join(format!("removed-parallel-flags-{}", name));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.join("proj.plan")
}

fn forgectl(store: &Path, args: &[&str]) -> Output {
    support::forgectl()
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn ok(out: &Output) -> String {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        stdout(out),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(out)
}

/// Every file in the store, by relative path, with its bytes. `.git` is
/// included, so a commit the refused command made would change the snapshot.
fn snapshot(store: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(store, store, &mut out);
    out
}

/// A store holding one feature `a` in one group `g`.
fn seeded(name: &str) -> PathBuf {
    let store = store(name);
    ok(&forgectl(
        &store,
        &["add-group", "g", "--name", "G", "--goal", "a goal"],
    ));
    ok(&forgectl(
        &store,
        &[
            "add-feature",
            "a",
            "a problem",
            "feature/a",
            "--touchpoints",
            "src/a.rs",
        ],
    ));
    ok(&forgectl(&store, &["group-add-feature", "g", "a"]));
    store
}

/// The refusal contract, for one invocation: nonzero exit, the decision
/// message on stdout, and not one byte of the store changed.
fn refused(store: &Path, args: &[&str], message: &str) {
    let before = snapshot(store);
    let out = forgectl(store, args);
    let text = stdout(&out);
    assert_ne!(
        out.status.code(),
        Some(0),
        "`forgectl {}` must refuse:\n{}",
        args.join(" "),
        text
    );
    assert!(
        text.contains(message),
        "`forgectl {}` must print the decision:\n{}{}",
        args.join(" "),
        text,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("add-dependency"), "{}", text);
    assert!(
        before == snapshot(store),
        "`forgectl {}` must write nothing to the store",
        args.join(" ")
    );
}

#[test]
fn add_feature_with_the_removed_flag_is_refused_and_adds_nothing() {
    let store = seeded("add-feature");
    for value in ["true", "false"] {
        refused(
            &store,
            &[
                "add-feature",
                "b",
                "additive work",
                "feature/b",
                "--parallel-safe",
                value,
            ],
            SERIAL,
        );
    }
    let missing = forgectl(&store, &["show-feature", "b"]);
    assert_ne!(missing.status.code(), Some(0), "b was never added");
}

#[test]
fn the_feature_and_group_serial_setters_are_refused() {
    let store = seeded("serial");
    refused(
        &store,
        &["set-parallel-safe", "a", "--safe", "false"],
        SERIAL,
    );
    refused(
        &store,
        &["set-group-parallel", "g", "--parallel", "false"],
        SERIAL,
    );
    refused(
        &store,
        &["set-group-serialization-reason", "g", "x"],
        SERIAL,
    );
}

#[test]
fn the_grouping_commands_are_refused() {
    let store = seeded("groups");
    refused(&store, &["set-parallel-group", "a", "--group", "x"], GROUPS);
    refused(&store, &["add-parallel-group", "g", "writers", "a"], GROUPS);
    refused(&store, &["remove-parallel-group", "g", "writers"], GROUPS);
}

/// The stubs are hidden: `--help` does not offer a command that only refuses.
#[test]
fn the_stubs_are_hidden_from_help() {
    let store = store("help");
    let help = stdout(&forgectl(&store, &["--help"]));
    for name in [
        "set-parallel-safe",
        "set-group-parallel",
        "set-group-serialization-reason",
        "set-parallel-group",
        "add-parallel-group",
        "remove-parallel-group",
    ] {
        assert!(
            !help.contains(name),
            "{} is listed in --help:\n{}",
            name,
            help
        );
    }
    let add = stdout(&forgectl(&store, &["add-feature", "--help"]));
    assert!(!add.contains("--parallel-safe"), "{}", add);
}

/// show-feature and show-group no longer print the removed data.
#[test]
fn show_feature_and_show_group_print_no_removed_field() {
    let store = seeded("show");
    let feature = ok(&forgectl(&store, &["show-feature", "a"]));
    assert!(!feature.contains("Parallel safe"), "{}", feature);
    assert!(!feature.contains("Parallel group"), "{}", feature);
    let group = ok(&forgectl(&store, &["show-group", "g"]));
    assert!(!group.contains("Parallelizable"), "{}", group);
    assert!(!group.contains("Serialization reason"), "{}", group);
    assert!(!group.contains("Parallel groups"), "{}", group);
}
