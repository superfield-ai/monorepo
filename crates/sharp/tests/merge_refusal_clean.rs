//! A refused Rust merge leaves the caller's workspace as it was.
//!
//! [`semantic_merge_rust`] gates its output with `cargo check` in a scratch
//! directory (`docs/git-backed-design.md` §7). These tests hash the caller's
//! workspace before and after a merge and require the hashes to match, for a
//! refusal and for a success. A successful merge hands its files back in
//! [`sharp::semantic_merge::MergeResult::files`], which is where a caller's
//! code-change step reads them.
//!
//! The hash covers every file except the gate's documented build cache:
//! `<workspace_root>/target` for a plain directory, and `<git-dir>/sharp` for
//! a git checkout. The git case mirrors a caller's code-change step, which
//! passes a real checkout and names files relative to it.

use sha2::{Digest, Sha256};
use sharp::semantic_merge::{semantic_merge_rust, FileVersion, MergeOptions};
use sharp::SharpError;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

mod support;
use support::{require_cargo, require_rust_analyzer, require_tool};

const MANIFEST: &str = "[package]\nname = \"refusal-clean\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[[bin]]\nname = \"refusal-clean\"\npath = \"src/main.rs\"\n";
const BASE: &str = "fn main() { let _x: i32 = 1; }\n";
const BAD: &str = "fn main() { let _x: i32 = \"type error here\"; }\n";
const GOOD: &str = "fn main() { let _x: i32 = 2; }\n";

/// A plain project directory whose `src/main.rs` holds `main`.
fn plain_project(main: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join("Cargo.toml"), MANIFEST).expect("write manifest");
    std::fs::create_dir_all(dir.path().join("src")).expect("create src");
    std::fs::write(dir.path().join("src/main.rs"), main).expect("write main.rs");
    dir
}

/// A git checkout with `BASE` committed, then `main` and an untracked note
/// written over it, so the work tree differs from `HEAD`.
fn git_checkout(main: &str) -> TempDir {
    let git = require_tool("git", "install git");
    let dir = plain_project(BASE);
    let run = |args: &[&str]| {
        let out = Command::new(&git)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "base"]);
    std::fs::write(dir.path().join("src/main.rs"), main).expect("write main.rs");
    std::fs::write(dir.path().join("NOTES.txt"), "uncommitted\n").expect("write note");
    dir
}

/// SHA-256 over every file under `root`, by sorted relative path, skipping
/// the relative paths in `skip` and everything under them.
fn tree_hash(root: &Path, skip: &[&str]) -> String {
    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| {
            let rel = e.path().strip_prefix(root).unwrap();
            !skip.iter().any(|s| rel == Path::new(s))
        })
        .map(|e| e.expect("walk"))
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().strip_prefix(root).unwrap().to_path_buf())
        .collect();
    files.sort();
    let mut h = Sha256::new();
    for rel in files {
        let bytes = std::fs::read(root.join(&rel)).expect("read");
        h.update(rel.to_string_lossy().as_bytes());
        h.update([0]);
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }
    hex::encode(h.finalize())
}

fn versions(path: &Path, base: &str, ours: &str, theirs: &str) -> [Vec<FileVersion>; 3] {
    let v = |c: &str| {
        vec![FileVersion {
            path: path.to_path_buf(),
            content: c.to_string(),
        }]
    };
    [v(base), v(ours), v(theirs)]
}

fn options(root: &Path) -> MergeOptions {
    MergeOptions {
        workspace_root: root.to_path_buf(),
        rust_analyzer_path: Some(require_rust_analyzer()),
        ra_timeout_ms: 90_000,
        // Trusted fixtures: the host check, not the sandbox (`tests/merge_runs_no_build_script.rs` holds the sandbox tests).
        check: std::sync::Arc::new(sharp::cargo_check::HostCheck),
    }
}

#[tokio::test]
async fn refused_merge_leaves_plain_workspace_byte_identical() {
    require_cargo();
    let dir = plain_project(BASE);
    let skip = ["target"];
    let before = tree_hash(dir.path(), &skip);

    let [base, ours, theirs] = versions(&dir.path().join("src/main.rs"), BASE, BAD, BASE);
    let result = semantic_merge_rust(&base, &ours, &theirs, &options(dir.path())).await;

    assert!(
        matches!(result, Err(SharpError::MergeRefused { .. })),
        "a non-compiling merge must be refused: {result:?}"
    );
    assert_eq!(
        tree_hash(dir.path(), &skip),
        before,
        "a refused merge changed the workspace"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/main.rs")).unwrap(),
        BASE
    );
}

#[tokio::test]
async fn refused_merge_leaves_git_checkout_byte_identical() {
    require_cargo();
    let dir = git_checkout(GOOD);
    let skip = [".git/sharp"];
    let before = tree_hash(dir.path(), &skip);

    // A caller names the proposed file relative to the checkout.
    let [base, ours, theirs] = versions(Path::new("src/main.rs"), BASE, BAD, BASE);
    let result = semantic_merge_rust(&base, &ours, &theirs, &options(dir.path())).await;

    assert!(
        matches!(result, Err(SharpError::MergeRefused { .. })),
        "a non-compiling merge must be refused: {result:?}"
    );
    assert_eq!(
        tree_hash(dir.path(), &skip),
        before,
        "a refused merge changed the checkout"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/main.rs")).unwrap(),
        GOOD
    );
}

#[tokio::test]
async fn successful_merge_returns_its_files_and_leaves_checkout_unchanged() {
    require_cargo();
    let dir = git_checkout(BASE);
    let skip = [".git/sharp"];
    let before = tree_hash(dir.path(), &skip);

    let [base, ours, theirs] = versions(Path::new("src/main.rs"), BASE, GOOD, BASE);
    let result = semantic_merge_rust(&base, &ours, &theirs, &options(dir.path()))
        .await
        .expect("a compiling merge must succeed");

    assert_eq!(result.files.len(), 1);
    assert_eq!(result.files[0].path, Path::new("src/main.rs"));
    assert_eq!(result.files[0].content, GOOD);
    assert_eq!(
        tree_hash(dir.path(), &skip),
        before,
        "the merge wrote into the checkout"
    );
}
