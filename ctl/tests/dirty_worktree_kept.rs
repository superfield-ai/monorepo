//! `merge-feature-never-discards-dirty-worktree`: no forgectl command removes
//! a feature worktree that holds uncommitted or untracked changes. Those
//! changes live only in the worktree's directory, so a merge has not
//! preserved them; on 2026-10-15 a `--force` removal during a merge destroyed
//! a worker's uncommitted test edits.
//!
//! Real `forgectl` binary, real in-process flowd, real scratch git
//! repositories. Defeat: put `--force` back in `forge_git::git_worktree_remove`
//! (and drop its status check) and every "survives" assertion here fails,
//! because git then deletes the edits.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

const EDITED: &str = "fn login() { /* uncommitted edit */ }\n";
const UNTRACKED: &str = "#[test] fn new_test() {}\n";

fn scratch(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("forgectl-dirty-wt-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} failed:\n{}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn forgectl(dir: &Path, store: &Path, xdg: &Path, args: &[&str]) -> Output {
    support::forgectl()
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env("FORGECTL_AGENT", "dirty-wt-test")
        .env("XDG_CONFIG_HOME", xdg)
        .output()
        .expect("the forgectl binary must be runnable")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    store: PathBuf,
    wt: PathBuf,
    xdg: PathBuf,
}

/// A ready feature `auth` on `feature/auth`, checked out in its own linked
/// worktree, merged through a scratch flowd. When `dirty`, the worktree holds
/// an uncommitted edit to a tracked file and an untracked file at merge time.
fn merged_feature(name: &str, dirty: bool) -> (Fixture, Output) {
    let root = scratch(name);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let store = root.join("proj.plan");
    let wt = root.join("wt-auth");

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "start\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["branch", "feature/auth"]);
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            wt.to_str().unwrap(),
            "feature/auth",
        ],
    );
    std::fs::write(wt.join("auth.rs"), "fn login() {}\n").unwrap();
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-qm", "auth"]);

    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: if the set-ci round trip is removed, grant only
    // merge-feature here; the scratch flowd stays for merge-feature.
    let (socket, _log_root) = start_scratch_flowd_granting(&["set-ci", "merge-feature"], None);
    let xdg = xdg_config_home_for(&socket);
    for args in [
        vec!["add-feature", "auth", "users cannot log in", "feature/auth"],
        vec!["set-criteria", "auth", "--criterion", "login works"],
        vec!["sync-branch", "auth"],
        vec!["set-ci", "auth", "--green", "true", "--executed", "1"],
    ] {
        let out = forgectl(&repo, &store, &xdg, &args);
        assert!(out.status.success(), "{:?} failed:\n{}", args, text(&out));
    }

    if dirty {
        std::fs::write(wt.join("auth.rs"), EDITED).unwrap();
        std::fs::write(wt.join("new_test.rs"), UNTRACKED).unwrap();
    }

    let out = forgectl(&repo, &store, &xdg, &["merge-feature", "auth", "--no-push"]);
    assert!(
        out.status.success(),
        "the merge must land even with a dirty worktree:\n{}",
        text(&out)
    );
    (
        Fixture {
            root,
            repo,
            store,
            wt,
            xdg,
        },
        out,
    )
}

fn assert_survives(f: &Fixture, out: &Output, command: &str) {
    assert!(
        f.wt.exists(),
        "{} removed a dirty worktree:\n{}",
        command,
        text(out)
    );
    assert_eq!(
        std::fs::read_to_string(f.wt.join("auth.rs")).unwrap(),
        EDITED,
        "{} lost the uncommitted edit",
        command
    );
    assert_eq!(
        std::fs::read_to_string(f.wt.join("new_test.rs")).unwrap(),
        UNTRACKED,
        "{} lost the untracked file",
        command
    );
    assert!(
        git(&f.repo, &["branch", "--list", "feature/auth"]).contains("feature/auth"),
        "{} deleted the branch of a kept worktree",
        command
    );
    let shown = text(out);
    assert!(
        shown.contains("Kept worktree") && shown.contains(f.wt.to_str().unwrap()),
        "{} must name the kept worktree:\n{}",
        command,
        shown
    );
}

fn on_trunk(repo: &Path) -> bool {
    git(repo, &["ls-tree", "--name-only", "main"])
        .lines()
        .any(|l| l == "auth.rs")
}

#[test]
fn merge_feature_lands_the_merge_and_keeps_a_dirty_worktree() {
    let (f, out) = merged_feature("merge", true);
    assert!(on_trunk(&f.repo), "the merge must land on trunk");
    assert_survives(&f, &out, "merge-feature");
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn cleanup_worktrees_keeps_a_dirty_worktree_then_removes_it_once_clean() {
    let (f, _) = merged_feature("cleanup", true);
    let out = forgectl(&f.repo, &f.store, &f.xdg, &["cleanup-worktrees"]);
    assert_survives(&f, &out, "cleanup-worktrees");

    // The worker commits nothing more and discards the edits: now clean, the
    // deferred removal and branch delete both happen.
    std::fs::remove_file(f.wt.join("new_test.rs")).unwrap();
    std::fs::write(f.wt.join("auth.rs"), "fn login() {}\n").unwrap();
    let out = forgectl(&f.repo, &f.store, &f.xdg, &["cleanup-worktrees"]);
    assert!(
        !f.wt.exists(),
        "a clean merged worktree must still be removed:\n{}",
        text(&out)
    );
    assert!(
        !git(&f.repo, &["branch", "--list", "feature/auth"]).contains("feature/auth"),
        "the deferred branch delete must run once the worktree is removed:\n{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn tick_keeps_a_dirty_worktree() {
    let (f, _) = merged_feature("tick", true);
    let out = forgectl(&f.repo, &f.store, &f.xdg, &["tick"]);
    assert_survives(&f, &out, "tick");
    let _ = std::fs::remove_dir_all(&f.root);
}

#[test]
fn merge_feature_still_removes_a_clean_worktree_and_its_branch() {
    let (f, out) = merged_feature("clean", false);
    assert!(on_trunk(&f.repo));
    assert!(
        !f.wt.exists(),
        "a clean merged worktree must be removed:\n{}",
        text(&out)
    );
    assert!(
        !git(&f.repo, &["branch", "--list", "feature/auth"]).contains("feature/auth"),
        "the merged branch must be deleted:\n{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&f.root);
}
