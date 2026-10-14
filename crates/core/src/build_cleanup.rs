//! `superfield-build-cleanup`: give back the cargo output of worktrees that
//! are finished with.
//!
//! Every superfield worktree lives at `~/tmp/superfield-worktrees/<repo>/<name>`
//! and builds into its own `target/`, 7 to 11 GB each. Nothing removed those
//! directories, so a merged feature's build output stayed on disk forever.
//! [`stale_targets`] lists the `target/` of every worktree under that root
//! whose work is done, and [`remove_target`] deletes one. Two cases count:
//!
//! - **merged**: the worktree's branch head was merged into trunk with a merge
//!   commit, so it is reachable from trunk but is not on trunk's first-parent
//!   line.
//! - **removed**: the directory is no longer a git worktree (its `.git` file
//!   is gone, or names a git directory that no longer exists) but its
//!   `target/` was left behind.
//!
//! Anything else is live and is never listed: a branch with commits trunk does
//! not have, a fresh branch sitting on trunk's first-parent line, trunk itself,
//! a detached head, or any worktree git cannot answer for. A fast-forward
//! merge looks exactly like a fresh branch, so it is kept too; the rule errs
//! towards a rebuild, never towards deleting live work.
//!
//! The same [`checkout_merged`] answer lets CI eviction reclaim a per-checkout
//! cache partition whose checkout still exists but whose branch is merged
//! (`crate::cache::CheckoutPartition::checkout_merged`).

use std::path::{Path, PathBuf};
use std::process::Command;

/// Where every superfield worktree lives, under `$HOME`.
pub fn default_worktrees_root() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("tmp/superfield-worktrees"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The worktree's branch is merged into trunk.
    Merged,
    /// The directory is no longer a git worktree.
    Removed,
}

impl Reason {
    pub fn label(self) -> &'static str {
        match self {
            Reason::Merged => "branch merged to trunk",
            Reason::Removed => "worktree removed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StaleTarget {
    /// The `target/` directory that would go.
    pub target: PathBuf,
    /// The worktree directory it belongs to.
    pub worktree: PathBuf,
    pub reason: Reason,
    /// Allocated bytes under `target`.
    pub bytes: u64,
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether `dir` is still a git worktree: its `.git` is a directory, or a
/// `gitdir:` file naming a directory that still exists.
pub fn is_live_worktree(dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        return true;
    }
    let Ok(text) = std::fs::read_to_string(&dot_git) else {
        return false;
    };
    let Some(gitdir) = text.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let gitdir = Path::new(gitdir.trim());
    let gitdir = if gitdir.is_relative() {
        dir.join(gitdir)
    } else {
        gitdir.to_path_buf()
    };
    gitdir.is_dir()
}

/// The trunk branch of the repository `dir` belongs to: what `origin/HEAD`
/// points at, else a local `main`, else a local `master`.
fn trunk_of(dir: &Path) -> Option<String> {
    if let Some(r) = git(
        dir,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
    ) {
        if let Some(name) = r.strip_prefix("origin/") {
            if git(
                dir,
                &["rev-parse", "-q", "--verify", &format!("refs/heads/{name}")],
            )
            .is_some()
            {
                return Some(name.to_string());
            }
        }
    }
    ["main", "master"]
        .into_iter()
        .find(|b| {
            git(
                dir,
                &["rev-parse", "-q", "--verify", &format!("refs/heads/{b}")],
            )
            .is_some()
        })
        .map(str::to_string)
}

/// What git can show about the branch checked out at a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeState {
    /// Merged into trunk with a merge commit.
    Merged,
    /// Head reachable from trunk and on trunk's first-parent line: a fresh
    /// branch, or a fast-forward merge. The two cannot be told apart, so it is
    /// kept, and reported so a later pass can decide with evidence.
    FirstParent { branch: String },
    /// Anything else: unmerged work, trunk, detached, or unknown.
    Live,
}

/// Classify the branch checked out at `checkout` ([`MergeState`]).
pub fn merge_state(checkout: &Path) -> MergeState {
    if !checkout.is_dir() || !is_live_worktree(checkout) {
        return MergeState::Live;
    }
    let Some(branch) = git(checkout, &["symbolic-ref", "-q", "--short", "HEAD"]) else {
        return MergeState::Live; // detached
    };
    let Some(trunk) = trunk_of(checkout) else {
        return MergeState::Live;
    };
    if branch == trunk {
        return MergeState::Live;
    }
    let Some(head) = git(checkout, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]) else {
        return MergeState::Live;
    };
    if git(checkout, &["merge-base", "--is-ancestor", &head, &trunk]).is_none() {
        return MergeState::Live; // trunk lacks some of this branch
    }
    let Some(first_parent) = git(checkout, &["rev-list", "--first-parent", &trunk]) else {
        return MergeState::Live;
    };
    if first_parent.lines().any(|sha| sha == head) {
        MergeState::FirstParent { branch }
    } else {
        MergeState::Merged
    }
}

/// Whether the branch checked out at `checkout` has been merged into trunk
/// with a merge commit. `false` whenever that cannot be shown.
pub fn checkout_merged(checkout: &Path) -> bool {
    merge_state(checkout) == MergeState::Merged
}

/// A target kept because its branch head is on trunk's first-parent line
/// (possibly fast-forward merged).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KeptTarget {
    pub target: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub bytes: u64,
}

/// One pass over `<root>/<repo>/<worktree>/target`: what goes, and what is
/// kept as possibly fast-forward merged. Live, unmerged targets are in
/// neither. Symlinked directories are not followed. Both in path order.
pub fn scan(root: &Path) -> (Vec<StaleTarget>, Vec<KeptTarget>) {
    let (mut stale, mut kept) = (Vec::new(), Vec::new());
    let dirs = |p: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(p)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir() && !p.is_symlink())
                    .collect()
            })
            .unwrap_or_default()
    };
    for repo in dirs(root) {
        for worktree in dirs(&repo) {
            let target = worktree.join("target");
            if !target.is_dir() || target.is_symlink() {
                continue;
            }
            let reason = if !is_live_worktree(&worktree) {
                Reason::Removed
            } else {
                match merge_state(&worktree) {
                    MergeState::Merged => Reason::Merged,
                    MergeState::FirstParent { branch } => {
                        kept.push(KeptTarget {
                            bytes: crate::cache::dir_bytes(&target),
                            target,
                            worktree,
                            branch,
                        });
                        continue;
                    }
                    MergeState::Live => continue,
                }
            };
            stale.push(StaleTarget {
                bytes: crate::cache::dir_bytes(&target),
                target,
                worktree,
                reason,
            });
        }
    }
    stale.sort_by(|a, b| a.target.cmp(&b.target));
    kept.sort_by(|a, b| a.target.cmp(&b.target));
    (stale, kept)
}

/// Every `target/` whose worktree is merged or removed ([`scan`]).
pub fn stale_targets(root: &Path) -> Vec<StaleTarget> {
    scan(root).0
}

/// Delete one stale target; `Ok(bytes)` is what it held.
pub fn remove_target(t: &StaleTarget) -> Result<u64, String> {
    std::fs::remove_dir_all(&t.target)
        .map(|()| t.bytes)
        .map_err(|e| format!("could not remove {} ({e})", t.target.display()))
}

/// Sweep `root`: list (dry run) or delete every stale target, one line each,
/// then a total. Returns the lines and whether every removal succeeded.
pub fn sweep(root: &Path, dry_run: bool) -> (Vec<String>, bool) {
    let verb = if dry_run { "would remove" } else { "removed" };
    let mut lines = Vec::new();
    let (mut freed, mut count, mut ok) = (0u64, 0usize, true);
    let (stale, kept) = scan(root);
    for t in stale {
        let bytes = if dry_run {
            Ok(t.bytes)
        } else {
            remove_target(&t)
        };
        match bytes {
            Ok(b) => {
                lines.push(format!(
                    "  {verb} {} ({b} bytes, {})",
                    t.target.display(),
                    t.reason.label()
                ));
                freed += b;
                count += 1;
            }
            Err(e) => {
                lines.push(format!("  {e}"));
                ok = false;
            }
        }
    }
    lines.push(format!(
        "  {verb} {count} worktree target dir(s) under {}, {freed} bytes",
        root.display()
    ));
    if !kept.is_empty() {
        lines.push("  kept, possibly fast-forward merged:".to_string());
        for k in &kept {
            lines.push(format!(
                "    {} (branch {}, {} bytes)",
                k.target.display(),
                k.branch,
                k.bytes
            ));
        }
    }
    (lines, ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory under this crate's build tree in `$HOME`, never
    /// the system temp directory.
    fn scratch(name: &str) -> PathBuf {
        let d = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-scratch")
            .join(format!("build-cleanup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn run(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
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
        run(dir, &["add", file]);
        run(dir, &["commit", "-q", "-m", file]);
    }

    fn fill_target(wt: &Path) {
        std::fs::create_dir_all(wt.join("target/debug")).unwrap();
        std::fs::write(wt.join("target/debug/blob"), vec![1u8; 8192]).unwrap();
    }

    /// The test plan: a merged branch, a removed worktree and a live branch;
    /// only the first two targets go, a dry run lists exactly those two and
    /// deletes nothing, and the bytes freed are reported.
    #[test]
    fn only_merged_and_removed_worktree_targets_are_cleaned() {
        let base = scratch("plan");
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "a");
        let root = base.join("worktrees");
        let wts = root.join("repo");
        std::fs::create_dir_all(&wts).unwrap();
        let add = |name: &str| {
            let p = wts.join(name);
            run(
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
        let removed = add("removed");
        run(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "merged"]);
        commit(&repo, "b"); // trunk moves on: `fresh` now sits behind it
        for wt in [&merged, &live, &fresh, &removed] {
            fill_target(wt);
        }
        // Removed: git forgets the worktree, its target is left on disk.
        std::fs::remove_file(removed.join(".git")).unwrap();
        run(&repo, &["worktree", "prune"]);

        assert!(checkout_merged(&merged));
        assert!(!checkout_merged(&live));
        assert!(!checkout_merged(&fresh));
        assert!(!checkout_merged(&repo), "trunk is never merged");

        let (lines, ok) = sweep(&root, true);
        assert!(ok);
        // The fresh branch sits on trunk's first-parent line: kept, and
        // listed with path, branch and size; the live branch is not listed.
        let at = lines
            .iter()
            .position(|l| l.contains("kept, possibly fast-forward merged:"))
            .unwrap_or_else(|| panic!("{lines:?}"));
        let kept_lines = &lines[at + 1..];
        assert_eq!(kept_lines.len(), 1, "{lines:?}");
        let fresh_target = fresh.join("target").display().to_string();
        assert!(
            kept_lines[0].contains(&fresh_target) && kept_lines[0].contains("branch fresh, "),
            "{lines:?}"
        );
        assert!(!kept_lines[0].contains(" 0 bytes"), "{lines:?}");
        let listed: Vec<_> = stale_targets(&root).into_iter().map(|t| t.target).collect();
        assert_eq!(
            listed,
            vec![merged.join("target"), removed.join("target")],
            "{lines:?}"
        );
        assert!(merged.join("target").exists(), "a dry run deletes nothing");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("would remove 2 worktree target")),
            "{lines:?}"
        );

        let (lines, ok) = sweep(&root, false);
        assert!(ok, "{lines:?}");
        assert!(!merged.join("target").exists());
        assert!(!removed.join("target").exists());
        assert!(live.join("target/debug/blob").exists(), "live target kept");
        assert!(
            fresh.join("target/debug/blob").exists(),
            "fresh branch target kept"
        );
        assert!(merged.join("m").exists(), "only target/ goes, never source");
        let total = lines
            .iter()
            .find(|l| l.contains("worktree target dir(s)"))
            .unwrap();
        assert!(total.contains("removed 2 worktree target"), "{total}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("possibly fast-forward merged")),
            "the normal run reports kept targets too: {lines:?}"
        );
        assert!(
            !total.ends_with(", 0 bytes"),
            "bytes freed are reported: {total}"
        );

        // Criterion 2: CI eviction reclaims a per-checkout partition whose
        // checkout still exists once its branch is merged; the live
        // checkout's partition stays.
        let cache_root = base.join("cache");
        let mounts = vec![crate::cache::CacheMount {
            name: "target".into(),
            key: String::new(),
            paths: vec!["/workspace/target".into()],
            ephemeral: false,
        }];
        for wt in [&merged, &live] {
            crate::cache::prepare_mounts_in(&cache_root, "ci", &mounts, wt, "/workspace").unwrap();
        }
        let (gone, failed) = crate::cache_budget::reclaim_dead(&cache_root, u64::MAX / 2, 0, None);
        assert!(failed.is_empty(), "{failed:?}");
        let parts = crate::cache::checkout_partitions(&cache_root, u64::MAX / 2);
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert_eq!(parts.len(), 1, "{parts:?}");
        assert!(
            crate::cache::same_checkout(&parts[0].checkout, &live),
            "{parts:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
