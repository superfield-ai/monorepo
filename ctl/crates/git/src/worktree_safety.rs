//! Worktree removal that never discards somebody's work: a feature worktree
//! with uncommitted or untracked changes is kept, and the `--force` path is
//! only for detached, tool-made worktrees.

use crate::{run, run_in};

/// The uncommitted and untracked changes of the worktree at `path`, as
/// `git status --porcelain` lists them (ignored files aside). `None` when git
/// cannot read the worktree at all.
pub fn git_worktree_changes(path: &str) -> Option<Vec<String>> {
    let out = run_in("git", &["status", "--porcelain"], Some(path));
    if !out.exit_ok {
        return None;
    }
    Some(
        out.stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.to_string())
            .collect(),
    )
}

/// Remove a feature worktree only when it holds nothing a commit has not
/// preserved.
///
/// Uncommitted edits and untracked files exist only in the worktree's
/// directory: no branch ref and no object holds them. So a worktree with any
/// (`git status --porcelain` non-empty) is kept, and this prints by name which
/// worktree was kept and why. A clean one is removed with plain
/// `git worktree remove` — never `--force`, so git's own refusal is a second
/// guard. Returns whether the worktree was removed.
pub fn git_worktree_remove(path: &str) -> bool {
    match git_worktree_changes(path) {
        Some(changes) if changes.is_empty() => {}
        Some(changes) => {
            println!(
                "Kept worktree {}: {} uncommitted or untracked change(s); commit or discard them, then run cleanup-worktrees",
                path,
                changes.len()
            );
            for c in changes.iter().take(10) {
                println!("  {}", c);
            }
            return false;
        }
        None => {
            println!(
                "Kept worktree {}: git could not read its status, so it is not removed",
                path
            );
            return false;
        }
    }
    run("git", &["worktree", "remove", path]).exit_ok
}

/// Whether the checkout at `path` has a branch checked out (HEAD is a
/// symbolic ref) — that is, whether it can be somebody's working copy rather
/// than a throwaway worktree detached at a sha.
pub fn git_worktree_has_branch(path: &str) -> bool {
    run_in("git", &["symbolic-ref", "-q", "HEAD"], Some(path)).exit_ok
}

/// Remove a worktree of the repository at `repo`, with `--force`.
///
/// Only for throwaway worktrees the caller itself created at a fixed sha (CI
/// runs, flowd attempt workspaces): nobody edits in them, so nothing in them
/// is anyone's work. Feature worktrees go through [`git_worktree_remove`].
///
/// Refuses (returns false, removes nothing) a worktree whose HEAD is a
/// symbolic ref: a worktree with a branch checked out is somebody's feature
/// worktree, and `--force` would destroy its uncommitted work.
pub fn git_worktree_remove_in(repo: &str, path: &str) -> bool {
    if git_worktree_has_branch(path) {
        eprintln!(
            "Refused to force-remove worktree {}: it has a branch checked out, so it may hold someone's work",
            path
        );
        return false;
    }
    run_in("git", &["worktree", "remove", "--force", path], Some(repo)).exit_ok
}

#[cfg(test)]
mod worktree_remove_in_tests {
    use super::*;

    fn sh(dir: &std::path::Path, script: &str) {
        let ok = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "`{}` failed", script);
    }

    #[test]
    fn force_removal_refuses_a_branch_worktree_and_takes_a_detached_one() {
        let root = std::env::temp_dir().join(format!("forge-git-remove-in-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -qb main && git -c user.email=t@t -c user.name=t commit -q --allow-empty -m init \
             && git branch feature/x && git worktree add -q ../branch-wt feature/x \
             && git worktree add -q --detach ../detached-wt HEAD",
        );
        let branch_wt = root.join("branch-wt");
        std::fs::write(branch_wt.join("work.txt"), "uncommitted\n").unwrap();
        let repo_s = repo.to_str().unwrap();
        assert!(
            !git_worktree_remove_in(repo_s, branch_wt.to_str().unwrap()),
            "a worktree with a branch checked out must be refused"
        );
        assert_eq!(
            std::fs::read_to_string(branch_wt.join("work.txt")).unwrap(),
            "uncommitted\n"
        );
        let detached = root.join("detached-wt");
        assert!(git_worktree_remove_in(repo_s, detached.to_str().unwrap()));
        assert!(!detached.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
