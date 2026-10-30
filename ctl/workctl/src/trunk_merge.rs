//! Bring a feature branch up to trunk before the forge observes it.
//!
//! A branch behind trunk gets its CI run and its verdict against a head that
//! has not picked up trunk's latest changes, so an agent round that finished
//! cleanly still reads as blocked by `branch-behind`. The agent never sees
//! that as its own work, and the next round is spent on a hand merge. So the
//! harness merges trunk itself, in the feature's worktree, between the agent
//! round and the forge sync. A clean merge becomes the branch head. A
//! conflicting merge is aborted, and its paths are kept as the blocker the
//! next agent round must see.

use crate::execution_store::{acquire_lock, read_records, write_records};
use crate::Database;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What one attempt to merge trunk into a feature branch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrunkMerge {
    /// The branch already contains trunk. Nothing was committed.
    UpToDate,
    /// Trunk merged cleanly, and `sha` is the branch head it left behind.
    Merged { sha: String },
    /// The merge conflicted in `paths`. It was aborted, so the worktree is as
    /// it was before the attempt.
    Conflict { paths: Vec<String> },
    /// No merge was made. The reason says why, and the worktree is untouched.
    Skipped(String),
}

/// Merge `trunk` into the branch checked out in `worktree`, if the branch is
/// behind it.
///
/// Only a worktree with no changes to tracked files is merged into, because
/// a merge would otherwise mix trunk with work the agent has not committed.
/// Untracked files are left alone: git only refuses a merge that would
/// overwrite one, and that refusal comes back as `Skipped`.
pub fn merge_trunk_into_branch(worktree: &Path, trunk: &str) -> TrunkMerge {
    match try_merge(worktree, trunk) {
        Ok(outcome) => outcome,
        Err(reason) => TrunkMerge::Skipped(reason),
    }
}

fn try_merge(worktree: &Path, trunk: &str) -> Result<TrunkMerge, String> {
    let behind = git(worktree, &["rev-list", "--count", &format!("HEAD..{trunk}")])?;
    let behind: u32 = behind
        .trim()
        .parse()
        .map_err(|e| format!("could not count commits behind {trunk}: {e}"))?;
    if behind == 0 {
        return Ok(TrunkMerge::UpToDate);
    }
    if !tracked_clean(worktree)? {
        return Err(format!(
            "the branch is {behind} commit(s) behind {trunk}, but the worktree has uncommitted changes"
        ));
    }

    let merge = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["merge", "--no-edit", trunk])
        .output()
        .map_err(|e| format!("could not run git merge: {e}"))?;
    if merge.status.success() {
        let sha = git(worktree, &["rev-parse", "HEAD"])?.trim().to_string();
        return Ok(TrunkMerge::Merged { sha });
    }

    // A failed merge is either a conflict, which leaves unmerged paths to
    // name, or a refusal before any merge began, which leaves nothing behind.
    let paths = unmerged_paths(worktree)?;
    let refusal = String::from_utf8_lossy(&merge.stderr).trim().to_string();
    if merge_in_progress(worktree) {
        git(worktree, &["merge", "--abort"])?;
    }
    if !tracked_clean(worktree)? {
        return Err("the merge was aborted, but the worktree still has changes".to_string());
    }
    if paths.is_empty() {
        return Err(format!("git merge {trunk} refused: {refusal}"));
    }
    Ok(TrunkMerge::Conflict { paths })
}

/// Run git in `dir` and return its stdout, or the stderr as the error.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// True when no tracked file differs from HEAD or from the index.
pub(crate) fn tracked_clean(dir: &Path) -> Result<bool, String> {
    Ok(git(dir, &["status", "--porcelain", "--untracked-files=no"])?
        .trim()
        .is_empty())
}

/// The paths git left unmerged, sorted. Empty when there is no conflict.
pub(crate) fn unmerged_paths(dir: &Path) -> Result<Vec<String>, String> {
    let mut paths: Vec<String> = git(dir, &["diff", "--name-only", "--diff-filter=U"])?
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    paths.sort();
    Ok(paths)
}

/// True while a merge is stopped partway, which `MERGE_HEAD` records.
fn merge_in_progress(dir: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// The conflicts left by trunk merges, one list of paths per feature id.
///
/// Kept in a sidecar file beside the plan store, the same convention
/// `ExecutionStore` uses, so it survives the process that found the conflict.
/// The next agent round reads it through `PromptContext`, so the conflict is
/// the blocker that round is given.
pub struct TrunkConflicts {
    data_path: PathBuf,
    lock_path: PathBuf,
}

impl TrunkConflicts {
    pub fn at(db_path: &Path) -> Self {
        let mut data = db_path.as_os_str().to_os_string();
        data.push(".trunk-conflicts.json");
        let mut lock = db_path.as_os_str().to_os_string();
        lock.push(".trunk-conflicts.lock");
        TrunkConflicts {
            data_path: PathBuf::from(data),
            lock_path: PathBuf::from(lock),
        }
    }

    /// The conflicting paths recorded for `feature_id`, empty when none.
    pub fn get(&self, feature_id: &str) -> Result<Vec<String>, String> {
        let records: HashMap<String, Vec<String>> = read_records(&self.data_path)?;
        Ok(records.get(feature_id).cloned().unwrap_or_default())
    }

    pub fn set(&self, feature_id: &str, paths: Vec<String>) -> Result<(), String> {
        self.with_locked(|records| {
            records.insert(feature_id.to_string(), paths);
        })
    }

    /// Forget the conflict for `feature_id`. A store with nothing to forget
    /// is left unwritten.
    pub fn clear(&self, feature_id: &str) -> Result<(), String> {
        if self.get(feature_id)?.is_empty() {
            return Ok(());
        }
        self.with_locked(|records| {
            records.remove(feature_id);
        })
    }

    fn with_locked(&self, f: impl FnOnce(&mut HashMap<String, Vec<String>>)) -> Result<(), String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let mut records = read_records(&self.data_path)?;
        f(&mut records);
        write_records(&self.data_path, &records)
    }
}

/// `find-worktree`'s answer for one feature: its path, or `None` when the forge
/// has no worktree for it.
pub fn find_worktree(forge: &str, db_path: &Path, feature_id: &str) -> Result<Option<PathBuf>, String> {
    let find = std::process::Command::new(forge)
        .args(["find-worktree", feature_id, "--db"])
        .arg(db_path)
        .output()
        .map_err(|e| format!("could not run {}: {}", forge, e))?;
    let out = String::from_utf8_lossy(&find.stdout);
    // `find-worktree` prints "<id>: <path>" or "<id>: no worktree found".
    Ok(out
        .split_once(':')
        .map(|(_, p)| p.trim())
        .filter(|p| !p.is_empty() && *p != "no worktree found")
        .map(PathBuf::from))
}

/// Bring the feature's branch up to trunk in its worktree, before the forge
/// observes that branch in `sync-all`.
///
/// A clean merge becomes the branch head. A conflict is aborted, kept as the
/// blocker the next agent round is given, and returned: the caller stops
/// before `sync-all`, because CI on a branch that cannot take trunk spends a
/// full run on a verdict the merge gate refuses anyway
/// (`workctl-round-outcomes-honest`). A skipped merge does not stop the sync:
/// the forge observes the branch as it stands and reports `branch-behind`.
pub fn merge_trunk_before_sync(db: &Database, db_path: &Path, forge: &str, feature_id: &str) -> Option<Vec<String>> {
    let worktree = match find_worktree(forge, db_path, feature_id) {
        Ok(Some(path)) => path,
        // No worktree means no branch checkout to merge into.
        Ok(None) => return None,
        Err(e) => {
            eprintln!("[sync] {}: trunk merge skipped: {}", feature_id, e);
            return None;
        }
    };
    let trunk = db.effective_default_branch();
    let conflicts = TrunkConflicts::at(db_path);
    let mut conflicted = None;
    let recorded = match merge_trunk_into_branch(&worktree, trunk) {
        TrunkMerge::UpToDate => conflicts.clear(feature_id),
        TrunkMerge::Merged { sha } => {
            println!("[sync] {}: merged {} into the branch at {}", feature_id, trunk, sha);
            conflicts.clear(feature_id)
        }
        TrunkMerge::Conflict { paths } => {
            eprintln!(
                "[sync] {}: merging {} conflicts in {}; sync and CI stop here, and the next round is told",
                feature_id,
                trunk,
                paths.join(", ")
            );
            conflicted = Some(paths.clone());
            conflicts.set(feature_id, paths)
        }
        TrunkMerge::Skipped(reason) => {
            eprintln!("[sync] {}: trunk merge skipped: {}", feature_id, reason);
            Ok(())
        }
    };
    if let Err(e) = recorded {
        eprintln!("[sync] {}: could not record the trunk merge result: {}", feature_id, e);
    }
    conflicted
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway repository with a `main` branch and a feature branch
    /// checked out in a linked worktree, under a unique scratch directory.
    struct Repo {
        dir: PathBuf,
        worktree: PathBuf,
    }

    impl Repo {
        fn new(name: &str) -> Repo {
            let dir = std::env::temp_dir().join(format!(
                "workctl-unit-trunk-merge-{}-{}",
                name,
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let repo = Repo {
                worktree: dir.join("wt-feature"),
                dir,
            };
            repo.git(&["init", "-q", "-b", "main"]);
            repo.git(&["config", "user.name", "workctl test"]);
            repo.git(&["config", "user.email", "workctl@test.invalid"]);
            repo.write("shared.txt", "base\n");
            repo.write("trunk.txt", "base\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-q", "-m", "base"]);
            repo.git(&["branch", "feature/auth"]);
            let worktree = repo.worktree.to_str().unwrap().to_string();
            repo.git(&["worktree", "add", "-q", &worktree, "feature/auth"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        fn write(&self, path: &str, body: &str) {
            std::fs::write(self.dir.join(path), body).unwrap();
        }

        /// Commit `body` to `path` on `main`, the repository's trunk checkout.
        fn trunk_commit(&self, path: &str, body: &str) {
            self.write(path, body);
            self.git(&["add", path]);
            self.git(&["commit", "-q", "-m", &format!("trunk: {path}")]);
        }

        /// Commit `body` to `path` on the feature branch, in its worktree.
        fn feature_commit(&self, path: &str, body: &str) {
            std::fs::write(self.worktree.join(path), body).unwrap();
            let wt = self.worktree.to_str().unwrap();
            assert!(Command::new("git").args(["-C", wt, "add", path]).status().unwrap().success());
            assert!(Command::new("git")
                .args(["-C", wt, "commit", "-q", "-m", &format!("feature: {path}")])
                .status()
                .unwrap()
                .success());
        }

        fn worktree_git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.worktree)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
            Command::new("git")
                .arg("-C")
                .arg(&self.dir)
                .args(["merge-base", "--is-ancestor", ancestor, descendant])
                .status()
                .unwrap()
                .success()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_behind_branch_with_a_clean_merge_takes_trunk_into_its_head() {
        let repo = Repo::new("clean");
        repo.feature_commit("feature.txt", "work\n");
        repo.trunk_commit("trunk.txt", "trunk moved\n");
        let trunk_head = repo.git(&["rev-parse", "main"]).trim().to_string();

        let outcome = merge_trunk_into_branch(&repo.worktree, "main");

        let TrunkMerge::Merged { sha } = outcome else {
            panic!("expected a clean merge, got {outcome:?}");
        };
        assert_eq!(sha, repo.worktree_git(&["rev-parse", "HEAD"]).trim());
        assert!(repo.is_ancestor(&trunk_head, &sha), "the merged head must contain trunk");
        assert_eq!(repo.worktree_git(&["status", "--porcelain"]).trim(), "");
        let parents = repo.worktree_git(&["log", "-1", "--format=%P"]);
        assert_eq!(parents.split_whitespace().count(), 2, "diverged history merges into a merge commit");
    }

    #[test]
    fn a_branch_that_already_has_trunk_is_left_alone() {
        let repo = Repo::new("up-to-date");
        repo.feature_commit("feature.txt", "work\n");
        let before = repo.worktree_git(&["rev-parse", "HEAD"]);

        let outcome = merge_trunk_into_branch(&repo.worktree, "main");

        assert_eq!(outcome, TrunkMerge::UpToDate);
        assert_eq!(repo.worktree_git(&["rev-parse", "HEAD"]), before);
    }

    #[test]
    fn a_conflicting_merge_is_aborted_and_names_the_conflicting_paths() {
        let repo = Repo::new("conflict");
        repo.feature_commit("shared.txt", "feature side\n");
        repo.trunk_commit("shared.txt", "trunk side\n");
        let before = repo.worktree_git(&["rev-parse", "HEAD"]);

        let outcome = merge_trunk_into_branch(&repo.worktree, "main");

        assert_eq!(
            outcome,
            TrunkMerge::Conflict { paths: vec!["shared.txt".to_string()] }
        );
        assert_eq!(repo.worktree_git(&["rev-parse", "HEAD"]), before, "no merge commit may remain");
        assert_eq!(repo.worktree_git(&["status", "--porcelain"]).trim(), "", "the worktree must be clean");
        let merge_head = Command::new("git")
            .arg("-C")
            .arg(&repo.worktree)
            .args(["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .status()
            .unwrap();
        assert!(!merge_head.success(), "no merge may be left in progress");
    }

    #[test]
    fn uncommitted_work_in_the_worktree_is_never_merged_into() {
        let repo = Repo::new("dirty");
        repo.trunk_commit("trunk.txt", "trunk moved\n");
        std::fs::write(repo.worktree.join("shared.txt"), "agent edit, not committed\n").unwrap();
        let before = repo.worktree_git(&["rev-parse", "HEAD"]);

        let outcome = merge_trunk_into_branch(&repo.worktree, "main");

        let TrunkMerge::Skipped(reason) = outcome else {
            panic!("expected the merge to be skipped, got {outcome:?}");
        };
        assert!(reason.contains("uncommitted changes"), "{reason}");
        assert_eq!(repo.worktree_git(&["rev-parse", "HEAD"]), before);
        assert_eq!(
            std::fs::read_to_string(repo.worktree.join("shared.txt")).unwrap(),
            "agent edit, not committed\n"
        );
    }

    #[test]
    fn trunk_conflicts_are_kept_per_feature_until_cleared() {
        let dir = std::env::temp_dir().join(format!("workctl-unit-trunk-conflicts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conflicts = TrunkConflicts::at(&dir.join("plan"));

        assert!(conflicts.get("auth").unwrap().is_empty());
        conflicts.set("auth", vec!["shared.txt".to_string()]).unwrap();
        conflicts.set("billing", vec!["ledger.rs".to_string()]).unwrap();
        assert_eq!(conflicts.get("auth").unwrap(), vec!["shared.txt".to_string()]);

        conflicts.clear("auth").unwrap();
        assert!(conflicts.get("auth").unwrap().is_empty());
        assert_eq!(conflicts.get("billing").unwrap(), vec!["ledger.rs".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
