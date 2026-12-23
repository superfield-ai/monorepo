//! Every Rust file under `src/bin` and under `src/programs` (the code of the
//! shipped programs) stays under the repository's 2000 line
//! ceiling (`ccsd-bin-ccsd-rs-over-line-ceiling`). The only other check of the
//! ceiling is ctl's `every_source_file_stays_under_the_navigation_ceiling`, which
//! covers ctl's eval crate only. `ccsd` keeps its flag parsing in
//! `src/programs/ccsd/args.rs`, its start sequence in
//! `src/programs/ccsd/start.rs` and its tests in `src/programs/ccsd/tests.rs`.
//! The test has no allowlist: split the file instead of listing it.
//!
//! It also checks the two ends of each shipped program: its binary is one call
//! of its entry function, and no program module ends the process itself.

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

fn source(dir: &str) -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("src")
        .join(dir)
}

#[test]
fn every_bin_source_file_stays_under_the_line_ceiling() {
    for dir in ["bin", "programs"] {
        let mut files = Vec::new();
        rust_files(&source(dir), &mut files);
        assert!(!files.is_empty(), "no sources found under src/{dir}");
        for f in files {
            let lines = std::fs::read_to_string(&f).expect("read").lines().count();
            assert!(lines < CEILING, "{} has {lines} lines", f.display());
        }
    }
}

#[test]
fn each_shipped_binary_is_one_call_of_its_entry_function() {
    for name in ccsd_core::artifacts::BINARIES {
        let text = std::fs::read_to_string(source("bin").join(format!("{name}.rs"))).expect("read");
        let code: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .flat_map(str::split_whitespace)
            .collect();
        let want = format!(
            "fnmain()->std::process::ExitCode{{ccsd_core::programs::{}(std::env::args_os().skip(1).collect())}}",
            name.replace('-', "_")
        );
        assert_eq!(code, want, "src/bin/{name}.rs");
    }
}

#[test]
fn no_program_module_ends_the_process() {
    let mut files = Vec::new();
    rust_files(&source("programs"), &mut files);
    assert!(!files.is_empty(), "no program sources found");
    let ends: Vec<_> = files
        .iter()
        .filter(|f| {
            std::fs::read_to_string(f)
                .expect("read")
                .contains("process::exit")
        })
        .collect();
    assert!(ends.is_empty(), "std::process::exit in {ends:?}");
}
