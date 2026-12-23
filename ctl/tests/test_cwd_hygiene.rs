//! `trunk-arbiter-doc-test-cwd-race`: a test binary whose tests change the
//! process working directory (`in_dir`, `in_clean_trunk`, `set_current_dir`)
//! must not also contain a test that reads a repository file by a
//! cwd-relative path. Rust runs the tests of one binary on threads of one
//! process, and `set_current_dir` is process-wide, so such a read lands in a
//! scratch repo whenever the scheduler interleaves it with a chdir — a
//! NotFound that appears only under CI's parallelism and never on a quiet
//! host. Repository files are read through `(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())`.
//!
//! This scans `tests/*.rs` by text. It is deliberately narrow: only string
//! literals handed straight to `std::fs` readers or `Path::new`, and only in
//! files that also change directory. A false positive is fixed by making the
//! path absolute, which is the rule anyway.

use std::path::{Path, PathBuf};

fn tests_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests")
}

fn changes_cwd(src: &str) -> bool {
    ["in_dir(", "in_clean_trunk(", "set_current_dir("]
        .iter()
        .any(|needle| src.contains(needle))
}

/// A string literal passed as the first argument to a filesystem reader,
/// when that literal is a relative path into the repository (its first
/// component is a directory or file at the repository root).
fn cwd_relative_repo_reads(src: &str) -> Vec<(usize, String)> {
    const READERS: [&str; 7] = [
        "read_to_string(\"",
        "fs::read(\"",
        "File::open(\"",
        "metadata(\"",
        "read_dir(\"",
        "Path::new(\"",
        "PathBuf::from(\"",
    ];
    let repo_root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let mut hits = Vec::new();
    for (i, line) in src.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        for reader in READERS {
            let Some(start) = line.find(reader) else {
                continue;
            };
            let rest = &line[start + reader.len()..];
            let Some(end) = rest.find('"') else { continue };
            let literal = &rest[..end];
            if literal.is_empty() || literal.starts_with('/') || literal.contains('{') {
                continue;
            }
            let first = Path::new(literal)
                .components()
                .next()
                .map(|c| c.as_os_str().to_os_string());
            let Some(first) = first else { continue };
            if repo_root.join(&first).exists() {
                hits.push((i + 1, literal.to_string()));
            }
        }
    }
    hits
}

#[test]
fn chdir_test_binaries_never_read_repository_files_by_relative_path() {
    let mut offenders = Vec::new();
    let mut scanned = 0;
    for entry in std::fs::read_dir(tests_dir()).expect("tests dir") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        // This file carries the broken shape as a fixture and names the
        // chdir helpers in its own prose; it changes no directory itself.
        if path.file_name().and_then(|n| n.to_str()) == Some("test_cwd_hygiene.rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("read test source");
        if !changes_cwd(&src) {
            continue;
        }
        scanned += 1;
        for (line, literal) in cwd_relative_repo_reads(&src) {
            offenders.push(format!(
                "{}:{}: reads {:?} relative to the process cwd in a binary that calls \
                 in_dir/set_current_dir; resolve it through env!(\"CARGO_MANIFEST_DIR\")",
                path.file_name().unwrap().to_string_lossy(),
                line,
                literal
            ));
        }
    }
    assert!(
        scanned > 0,
        "no test binary changes directory any more; retire this check"
    );
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}

/// The detector itself has to bite on the shape that caused the CI failure,
/// and stay quiet on the fixed shape and on paths that are not in the repo.
#[test]
fn the_detector_flags_the_original_race_and_accepts_the_fix() {
    let broken = r#"
        fn t() { let doc = std::fs::read_to_string("docs/technical/multimaster-forge.md").unwrap(); }
    "#;
    let hits = cwd_relative_repo_reads(broken);
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].1, "docs/technical/multimaster-forge.md");

    let fixed = r#"
        let doc_path = Path::new((&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())).join("docs/technical/multimaster-forge.md");
        let doc = std::fs::read_to_string(&doc_path).unwrap();
        let scratch = Path::new("feature/x");
        let abs = std::fs::read_to_string("/etc/hostname");
        // read_to_string("docs/in-a-comment.md")
    "#;
    assert!(
        cwd_relative_repo_reads(fixed).is_empty(),
        "{:?}",
        cwd_relative_repo_reads(fixed)
    );
}
