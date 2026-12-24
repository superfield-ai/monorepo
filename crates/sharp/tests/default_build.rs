//! The default build holds only `symbol-selection` (`sharp-non-selection-verbs-behind-cargo-feature`).
//!
//! Defeat run: a verb behind the `non-selection-verbs` feature is refused by name in the default build. The
//! file is absent when the feature is on, because then the verb exists.
#![cfg(not(feature = "non-selection-verbs"))]

use std::process::Command;

fn sharp(args: &[&str]) -> std::process::Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_sharp").unwrap().leak())
        .args(args)
        .output()
        .expect("run sharp")
}

#[test]
fn a_gated_verb_is_refused_by_name_in_the_default_build() {
    for verb in [
        "land",
        "task",
        "mono",
        "projection",
        "undo",
        "clone",
        "read",
    ] {
        let out = sharp(&[verb, "--help"]);
        assert_eq!(out.status.code(), Some(1), "{verb} must be refused");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(&format!("unrecognized subcommand '{verb}'")),
            "{verb}: {err}"
        );
    }
}

#[test]
fn symbol_selection_is_the_only_verb_in_the_default_build() {
    let out = sharp(&["symbol-selection", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    let out = sharp(&["--help"]);
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("symbol-selection"));
    for verb in ["land", "task", "mono", "episode"] {
        assert!(
            !help.lines().any(|l| l.trim_start().starts_with(verb)),
            "{verb} listed in default help"
        );
    }
}
