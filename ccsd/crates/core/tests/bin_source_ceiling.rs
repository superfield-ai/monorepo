//! Every Rust file under `src/bin` stays under the repository's 2000 line
//! ceiling (`ccsd-bin-ccsd-rs-over-line-ceiling`). The only other check of the
//! ceiling is ctl's `every_source_file_stays_under_the_navigation_ceiling`, which
//! covers ctl's eval crate only. `ccsd.rs` keeps its flag parsing in
//! `src/bin/ccsd/args.rs`, its start sequence in `src/bin/ccsd/start.rs` and its
//! tests in `src/bin/ccsd/tests.rs`. The test has
//! no allowlist: split the file instead of listing it.

use std::path::{Path, PathBuf};

const CEILING: usize = 2000;

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_bin_source_file_stays_under_the_line_ceiling() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src/bin"),
        &mut files,
    );
    assert!(!files.is_empty(), "no binary sources found");
    for f in files {
        let lines = std::fs::read_to_string(&f).expect("read").lines().count();
        assert!(lines < CEILING, "{} has {lines} lines", f.display());
    }
}
