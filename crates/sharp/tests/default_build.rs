//! One build holds every verb (`sharp-forge-verbs-for-library-consumers`).
//!
//! Until 22 December 2026 this file held the opposite: the default build had `symbol-selection` only, and a cargo
//! feature hid every other verb. The owner decided that Platform links Sharp directly
//! (`docs/prototypes/forge-prototype-plan.md` section 3), so no flag hides a verb now. `tests/library_consumer.rs`
//! calls the same verbs as functions.

use std::process::Command;

/// The verbs of `docs/git-backed-design.md` §10 that exist.
const VERBS: [&str; 20] = [
    "read",
    "tree",
    "show",
    "log",
    "diff",
    "blame",
    "write-changeset",
    "projection",
    "dilemma",
    "resolve",
    "land",
    "undo",
    "task",
    "admit",
    "clone",
    "fetch",
    "push",
    "mono",
    "watch",
    "symbol-selection",
];

fn sharp(args: &[&str]) -> std::process::Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_sharp").unwrap().leak())
        .args(args)
        .output()
        .expect("run sharp")
}

#[test]
fn every_verb_is_in_the_default_build() {
    let help = String::from_utf8_lossy(&sharp(&["--help"]).stdout).into_owned();
    for verb in VERBS {
        let out = sharp(&[verb, "--help"]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{verb}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            help.lines()
                .any(|l| l.split_whitespace().next() == Some(verb)),
            "{verb} is not in the help: {help}"
        );
    }
}

#[test]
fn no_cargo_feature_hides_a_verb() {
    let manifest = std::fs::read_to_string(
        std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("Cargo.toml"),
    )
    .expect("read Cargo.toml");
    for line in manifest.lines() {
        assert!(
            line.trim() != "[features]" && !line.trim_start().starts_with("required-features"),
            "crates/sharp/Cargo.toml gates code again: {line}"
        );
    }
}

/// `ci/select-packages.sh` passes `--base` and `--metadata`, so the verb keeps them.
#[test]
fn symbol_selection_keeps_its_arguments() {
    let out = sharp(&["symbol-selection", "--help"]);
    let help = String::from_utf8_lossy(&out.stdout);
    for flag in ["--base", "--head", "--metadata", "--drop-trait-impls"] {
        assert!(help.contains(flag), "{flag} is gone: {help}");
    }
}
