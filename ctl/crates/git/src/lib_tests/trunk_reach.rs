use super::*;
use std::path::{Path, PathBuf};

fn git(dir: &Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(st.status.success(), "git {args:?}: {st:?}");
}

fn commit(dir: &Path, file: &str) {
    std::fs::write(dir.join(file), file).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", file]);
}

/// `build-cleanup-scope-own-repo-only`: `worktree_dirty` sees an edit
/// and an untracked file, and the ledger records a worktree path.
#[test]
fn worktree_dirty_and_the_worktree_ledger() {
    let base: PathBuf = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("wt-dirty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let repo = std::fs::canonicalize(&base).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, "a");
    assert!(!worktree_dirty(&repo));
    std::fs::write(repo.join("a"), "edited").unwrap();
    assert!(worktree_dirty(&repo), "an edit is dirty");
    git(&repo, &["checkout", "-q", "--", "a"]);
    std::fs::write(repo.join("new"), "x").unwrap();
    assert!(worktree_dirty(&repo), "an untracked file is dirty");
    assert!(
        worktree_dirty(&repo.join("missing")),
        "unanswerable is dirty"
    );
    let common = repo.join(".git");
    record_worktree_in(&common, &repo);
    let ledger = std::fs::read_to_string(common.join(WORKTREE_LEDGER)).unwrap();
    assert_eq!(ledger, format!("{}\n", repo.display()));
    let _ = std::fs::remove_dir_all(&base);
}

/// `superfield-build-cleanup`: the real git queries against real
/// worktrees — a merge-commit-merged branch, a live branch, a fresh
/// branch on trunk's first-parent line, and trunk itself.
#[test]
fn trunk_reach_tells_merged_live_and_first_parent_branches_apart() {
    // Under this crate's build tree in $HOME, not the system temp dir.
    let base: PathBuf = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("trunk-reach-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let repo = std::fs::canonicalize(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, "a");
    let add = |name: &str| {
        let p = repo.parent().unwrap().join(name);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                name,
                p.to_str().unwrap(),
                "main",
            ],
        );
        p
    };
    let merged = add("merged");
    commit(&merged, "m");
    let live = add("live");
    commit(&live, "l");
    let fresh = add("fresh");
    git(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "merged"]);
    commit(&repo, "b");

    assert_eq!(trunk_reach(&merged), TrunkReach::MergeCommit);
    assert!(merged_into_trunk(&merged));
    assert_eq!(trunk_reach(&live), TrunkReach::NotReached);
    assert!(!merged_into_trunk(&live));
    assert_eq!(
        trunk_reach(&fresh),
        TrunkReach::FirstParent {
            branch: "fresh".into()
        }
    );
    assert!(!merged_into_trunk(&fresh));
    assert_eq!(trunk_reach(&repo), TrunkReach::NotReached, "trunk itself");
    let _ = std::fs::remove_dir_all(&base);
}
