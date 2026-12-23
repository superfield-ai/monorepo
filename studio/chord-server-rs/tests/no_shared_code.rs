//! Structural guard: chord-server-rs must share zero code with the TS/JS
//! tree. Fails the build if any file under `chord-server-rs/src` or
//! `chord-server-rs/tests` textually references `fabric/`, `testkit/`, or
//! `chord-server-ts/` (an import, a path literal, a doc comment pointing
//! there as a dependency, etc.), and if `Cargo.toml` declares a path/git
//! dependency on any of them.
//!
//! Doc comments are allowed to name those directories only in the sanctioned
//! "shares zero code with X" / "never imports from X" phrasing used
//! throughout this crate — the banned-token scan below matches on the
//! directory-with-trailing-slash form (`fabric/`, `testkit/`,
//! `chord-server-ts/`), which is exactly the shape a real path dependency or
//! `include!`/`mod` path would take, and is otherwise a self-referential
//! false positive we avoid by not writing that literal token elsewhere in
//! this file. This file itself is exempt from its own scan (see
//! `SELF_EXEMPT_FILE`).

use std::fs;
use std::path::{Path, PathBuf};

const BANNED_TOKENS: [&str; 3] = ["fabric/", "testkit/", "chord-server-ts/"];

fn crate_root() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.exists() {
        return;
    }
    for entry in
        fs::read_dir(dir).unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()))
    {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn src_and_tests_never_reference_fabric_testkit_or_chord_server_ts() {
    let root = crate_root();
    let self_exempt_file = root.join("tests").join("no_shared_code.rs");

    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);
    collect_rs_files(&root.join("tests"), &mut files);
    assert!(
        !files.is_empty(),
        "expected to find .rs files under src/ and tests/"
    );

    for file in files {
        if file == self_exempt_file {
            continue;
        }
        let contents = fs::read_to_string(&file)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file.display()));
        for token in BANNED_TOKENS {
            assert!(
                !contents.contains(token),
                "{} references '{token}' — chord-server-rs must share zero code/import \
                 surface with the JS/TS tree",
                file.display()
            );
        }
    }
}

#[test]
fn cargo_toml_declares_no_path_or_git_dependency_on_the_ts_tree() {
    let root = crate_root();
    let cargo_toml = root.join("Cargo.toml");
    let contents = fs::read_to_string(&cargo_toml)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", cargo_toml.display()));
    for token in BANNED_TOKENS {
        assert!(
            !contents.contains(token),
            "Cargo.toml references '{token}' — chord-server-rs must not path/git-depend \
             on the JS/TS tree"
        );
    }
}
