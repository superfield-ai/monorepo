//! The workspace must not reach ttf-parser (RUSTSEC-2026-0192, unmaintained, no fixed release) or fontdue, which
//! pulls it in. lopdf 0.42 linked ttf-parser unconditionally, and melt-inference's PDF text brought it back once
//! (melt/docs/decisions.md, 2026-11-06). The check reads the whole Cargo.lock, so it holds for every melt crate, not
//! only this one. wham/crates/wham-font/tests/no_ttf_parser.rs holds the same rule for wham-font.
//!
//! Defeat run: set melt-inference's `lopdf` back to `=0.42.0` (or add `ttf-parser` to its dependencies), let cargo
//! rewrite Cargo.lock, and `lock_file_has_no_ttf_parser_or_fontdue` fails. The in-suite defeat run
//! `defeat_run_a_lock_with_lopdf_0_42_is_refused` feeds the lock entry lopdf 0.42 wrote to the same check.

use std::path::Path;

const BANNED: [&str; 2] = ["ttf-parser", "fontdue"];

/// The banned packages `lock` lists, by name.
fn banned_in(lock: &str) -> Vec<&'static str> {
    BANNED
        .into_iter()
        .filter(|name| {
            lock.lines()
                .any(|line| line.trim() == format!("name = \"{name}\""))
        })
        .collect()
}

#[test]
fn lock_file_has_no_ttf_parser_or_fontdue() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = manifest
        .ancestors()
        .map(|dir| dir.join("Cargo.lock"))
        .find(|p| p.exists())
        .expect("a Cargo.lock above melt-inference");
    let text = std::fs::read_to_string(&lock).unwrap();
    assert!(
        text.contains("name = \"melt-inference\""),
        "{} is not the workspace lock",
        lock.display()
    );
    let found = banned_in(&text);
    assert!(found.is_empty(), "{} lists {found:?}", lock.display());
}

#[test]
fn defeat_run_a_lock_with_lopdf_0_42_is_refused() {
    let lock = r#"
[[package]]
name = "lopdf"
version = "0.42.0"
dependencies = [
 "nom 8.0.0",
 "ttf-parser",
]

[[package]]
name = "ttf-parser"
version = "0.25.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
    assert_eq!(banned_in(lock), vec!["ttf-parser"]);
    assert_eq!(
        banned_in("[[package]]\nname = \"fontdue\"\n"),
        vec!["fontdue"]
    );
    assert!(banned_in("[[package]]\nname = \"lopdf\"\nversion = \"0.47.0\"\n").is_empty());
}
