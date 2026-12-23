//! wham-font must not reach ttf-parser (RUSTSEC-2026-0192, unmaintained, no fixed release) or
//! fontdue, which pulls it in. A consumer's `cargo audit` fails on either without an ignore.
//! Defeat run: add `ttf-parser` to wham-font's dependencies and this test fails.

use std::path::Path;

#[test]
fn lock_file_has_no_ttf_parser_or_fontdue() {
    let manifest = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let lock = manifest
        .ancestors()
        .map(|dir| dir.join("Cargo.lock"))
        .find(|p| p.exists())
        .expect("a Cargo.lock above wham-font");
    let text = std::fs::read_to_string(&lock).unwrap();
    for banned in ["ttf-parser", "fontdue"] {
        assert!(
            !text.contains(&format!("name = \"{banned}\"")),
            "{} lists {banned}",
            lock.display()
        );
    }
}
