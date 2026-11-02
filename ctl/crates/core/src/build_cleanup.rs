//! `superfield-build-cleanup`: give back the cargo output of worktrees that
//! are finished with.
//!
//! Every superfield worktree lives at `~/tmp/superfield-worktrees/<repo>/<name>`
//! and builds into its own `target/`, 7 to 11 GB each. Nothing removed those
//! directories, so a merged feature's build output stayed on disk forever.
//! [`stale_targets`] lists the `target/` of every worktree of **this repo**
//! whose work is done, and [`remove_target`] deletes one.
//!
//! `build-cleanup-scope-own-repo-only`: the worktrees root is shared with
//! other people's projects, whose sessions build there right now. So a pass
//! is bound to a [`Scope`]: one repo's own folder, `<root>/<repo>`, and that
//! repo's git common dir. No other folder under the root is ever read. Within
//! it, a `target/` goes only with proof this repo made its worktree:
//!
//! - **merged**: the worktree is a live git worktree whose `.git` file points
//!   into this repo's `<common>/worktrees/`, and its branch head was merged
//!   into trunk with a merge commit (reachable from trunk, not on trunk's
//!   first-parent line).
//! - **removed**: the directory is no longer a git worktree, but this repo
//!   recorded it: a `<common>/worktrees/*/gitdir` entry names it (git keeps
//!   it until a prune), or the ledger `<common>/forgectl-worktrees`
//!   ([`WORKTREE_LEDGER`]) that forgectl appends to on every worktree it
//!   creates lists it.  A merged worktree record also carries the branch head
//!   SHA; that lets a deleted branch be proved merged by ancestry.
//!
//! Without that proof the target is kept and listed as "cannot prove
//! ownership". Even with it, a target is kept while a build may be running in
//! it (a cargo `.cargo-lock`/`.package-cache` lock is held, or a file was
//! written within [`crate::cache_budget::IN_USE_GUARD_SECS`]), and a merged
//! worktree with uncommitted or untracked changes keeps its target.
//!
//! Anything else is live and is never listed: a branch with commits trunk does
//! not have, trunk itself, a detached head, or any worktree git cannot answer
//! for. A fast-forward merge looks exactly like a fresh branch, so it is kept
//! too; the rule errs towards a rebuild, never towards deleting live work.
//!
//! The same answer lets CI eviction reclaim a per-checkout
//! cache partition whose checkout still exists but whose branch is merged
//! (`crate::cache::CheckoutPartition::checkout_merged`).
//!
//! forge-core spawns no processes: the git queries are `forge_git::trunk_reach`
//! and `forge_git::worktree_dirty`, passed in by the caller as a [`Probe`].

use std::path::{Path, PathBuf};

/// Where every superfield worktree lives, under `$HOME`.
///
/// Panics when `FORGECTL_TEST_REAL_HOME` is set and the answer lies under that
/// home's worktrees (`tests-never-touch-real-home`): the test harness sets it
/// to the operator's real home before pointing `HOME` at a scratch one, so a
/// test path that escaped the scratch home fails loudly instead of sweeping
/// other people's worktrees.
pub fn default_worktrees_root() -> Option<PathBuf> {
    let root = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("tmp/superfield-worktrees"));
    if let (Some(root), Some(real)) = (&root, std::env::var_os("FORGECTL_TEST_REAL_HOME")) {
        refuse_real_worktrees(root, Path::new(&real));
    }
    root
}

/// The guard behind [`default_worktrees_root`], on its own for the test.
pub fn refuse_real_worktrees(root: &Path, real_home: &Path) {
    if root.starts_with(real_home.join("tmp/superfield-worktrees")) {
        panic!(
            "tests-never-touch-real-home: a test resolved the real worktrees root {} \
             (FORGECTL_TEST_REAL_HOME={}); run it under the scratch HOME",
            root.display(),
            real_home.display()
        );
    }
}

/// The ledger file, in a repo's git common dir, listing every worktree path
/// forgectl created for that repo, one per line. `forge_git` writes it with
/// the same name.
pub const WORKTREE_LEDGER: &str = "forgectl-worktrees";

/// One repo's share of the worktrees root: the only folder a pass reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// `<root>/<repo>`.
    pub repo_dir: PathBuf,
    /// The repo's git common dir (`git rev-parse --git-common-dir`).
    pub common_dir: PathBuf,
}

impl Scope {
    /// The scope of the repo whose common dir is `common_dir`, under `root`:
    /// the folder named after the common dir's parent.
    pub fn for_repo(root: &Path, common_dir: &Path) -> Option<Scope> {
        let common_dir = common_dir.canonicalize().ok()?;
        let name = common_dir.parent()?.file_name()?.to_owned();
        Some(Scope {
            repo_dir: root.join(name),
            common_dir,
        })
    }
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

/// Whether `dir` is still a git worktree: its `.git` is a directory, or a
/// `gitdir:` file naming a directory that still exists.
pub fn is_live_worktree(dir: &Path) -> bool {
    worktree_gitdir(dir).is_some_and(|g| g.is_dir())
}

/// The git dir `dir/.git` names: itself when a directory, else the target of
/// its `gitdir:` line, made absolute.
fn worktree_gitdir(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = Path::new(text.trim().strip_prefix("gitdir:")?.trim());
    Some(if gitdir.is_relative() {
        dir.join(gitdir)
    } else {
        gitdir.to_path_buf()
    })
}

/// A live worktree of this repo: its `.git` file points at an admin dir
/// directly under `<common>/worktrees/`.
fn is_own_live_worktree(dir: &Path, common: &Path) -> bool {
    let Some(admin) = worktree_gitdir(dir).and_then(|g| g.canonicalize().ok()) else {
        return false;
    };
    admin.parent() == Some(&common.join("worktrees"))
}

/// This repo recorded `dir` as one of its worktrees: a `gitdir` entry in its
/// worktree metadata names `dir/.git`, or the [`WORKTREE_LEDGER`] lists it.
fn recorded_by_repo(dir: &Path, common: &Path) -> bool {
    let same = |p: &Path| p == dir || p.canonicalize().ok().as_deref() == Some(dir);
    let meta = std::fs::read_dir(common.join("worktrees"))
        .map(|rd| {
            rd.flatten().any(|e| {
                std::fs::read_to_string(e.path().join("gitdir"))
                    .ok()
                    .and_then(|t| Path::new(t.trim()).parent().map(Path::to_path_buf))
                    .is_some_and(|p| same(&p))
            })
        })
        .unwrap_or(false);
    meta || std::fs::read_to_string(common.join(WORKTREE_LEDGER))
        .map(|t| {
            t.lines()
                .map(|l| l.split_once('\t').map_or(l, |(p, _)| p))
                .any(|l| !l.trim().is_empty() && same(Path::new(l.trim())))
        })
        .unwrap_or(false)
}

/// Return the branch head recorded for `dir`, if its ledger entry includes
/// one.  The original ledger format was one path per line, so those entries
/// remain valid ownership records but have no ancestry proof.
fn recorded_worktree_head(dir: &Path, common: &Path) -> Option<String> {
    let same = |p: &Path| p == dir || p.canonicalize().ok().as_deref() == Some(dir);
    std::fs::read_to_string(common.join(WORKTREE_LEDGER))
        .ok()?
        .lines()
        .filter_map(|line| {
            let (path, head) = line.split_once('\t')?;
            same(Path::new(path.trim())).then(|| head.trim().to_string())
        })
        .find(|head| !head.is_empty())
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

/// Answers [`MergeState`] for a checkout. forge-core spawns no processes,
/// so the git queries live in forge-git (`forge_git::trunk_reach`) and the
/// caller passes them in; this module only decides.
pub type Classify<'a> = &'a dyn Fn(&Path) -> MergeState;

/// Whether a checkout has uncommitted or untracked changes
/// (`forge_git::worktree_dirty`); an unanswerable checkout must say `true`.
pub type Dirty<'a> = &'a dyn Fn(&Path) -> bool;

/// Whether a recorded, deleted worktree head is reachable from trunk.
pub type RecordedHeadMerged<'a> = &'a dyn Fn(&str) -> bool;

/// The questions a pass asks that forge-core cannot answer itself.
pub struct Probe<'a> {
    pub classify: Classify<'a>,
    pub dirty: Dirty<'a>,
    pub recorded_head_merged: RecordedHeadMerged<'a>,
    /// Unix seconds now, for the in-use guard.
    pub now: u64,
}

/// Why a target that might have gone was kept.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kept {
    /// Branch head on trunk's first-parent line: possibly fast-forward merged.
    FirstParent { branch: String },
    /// Nothing shows this repo created the worktree.
    NoOwnershipProof,
    /// A build may be running in it.
    BuildRunning { why: String },
    /// The worktree has uncommitted or untracked changes.
    Uncommitted,
}

impl Kept {
    pub fn label(&self) -> String {
        match self {
            Kept::FirstParent { branch } => {
                format!("possibly fast-forward merged (branch {branch})")
            }
            Kept::NoOwnershipProof => "cannot prove ownership".into(),
            Kept::BuildRunning { why } => format!("build running ({why})"),
            Kept::Uncommitted => "uncommitted or untracked changes".into(),
        }
    }
}

/// A target kept, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KeptTarget {
    pub target: PathBuf,
    pub worktree: PathBuf,
    pub why: Kept,
    pub bytes: u64,
}

/// Whether a build may be running in `target`: a cargo lock file under it is
/// held (a non-blocking shared `flock` fails), or a file under it was
/// modified within the in-use guard window. Symlinks are not followed.
pub fn build_running(target: &Path, now: u64) -> Option<String> {
    let guard = crate::cache_budget::IN_USE_GUARD_SECS;
    let mut stack = vec![target.to_path_buf()];
    let mut recent = None;
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(e.path());
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let name = e.file_name();
            if (name == ".cargo-lock" || name == ".package-cache") && lock_held(&e.path()) {
                return Some(format!("{} is locked", e.path().display()));
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            if recent.is_none() && now.saturating_sub(mtime) < guard {
                recent = Some(format!(
                    "{} written within {} minutes",
                    e.path().display(),
                    guard / 60
                ));
            }
        }
    }
    recent
}

/// A non-blocking shared `flock` on `path` fails: someone holds it
/// exclusively, as cargo does for the length of a build.
fn lock_held(path: &Path) -> bool {
    let Ok(f) = std::fs::File::open(path) else {
        return false;
    };
    match f.try_lock_shared() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        // A lock that cannot even be asked about: assume a build holds it.
        Err(std::fs::TryLockError::Error(_)) => true,
    }
}

/// One pass over `<repo_dir>/<worktree>/target`: what goes, and what is
/// kept and why. Live, unmerged targets are in neither. Nothing outside the
/// scope's own folder is read; symlinked directories are not followed. Both
/// in path order.
pub fn scan(scope: &Scope, probe: &Probe) -> (Vec<StaleTarget>, Vec<KeptTarget>) {
    let (mut stale, mut kept) = (Vec::new(), Vec::new());
    let worktrees: Vec<PathBuf> = std::fs::read_dir(&scope.repo_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir() && !p.is_symlink())
                .collect()
        })
        .unwrap_or_default();
    let common = &scope.common_dir;
    for worktree in worktrees {
        let target = worktree.join("target");
        if !target.is_dir() || target.is_symlink() {
            continue;
        }
        let worktree = worktree.canonicalize().unwrap_or(worktree);
        let verdict = if is_live_worktree(&worktree) {
            if !is_own_live_worktree(&worktree, common) {
                Err(Kept::NoOwnershipProof)
            } else {
                match (probe.classify)(&worktree) {
                    MergeState::Merged if (probe.dirty)(&worktree) => Err(Kept::Uncommitted),
                    MergeState::Merged => Ok(Reason::Merged),
                    MergeState::FirstParent { branch } => Err(Kept::FirstParent { branch }),
                    MergeState::Live => continue,
                }
            }
        } else if recorded_by_repo(&worktree, common) {
            match recorded_worktree_head(&worktree, common) {
                Some(head) if !(probe.recorded_head_merged)(&head) => Err(Kept::NoOwnershipProof),
                _ => Ok(Reason::Removed),
            }
        } else {
            Err(Kept::NoOwnershipProof)
        };
        let verdict = match verdict {
            Ok(r) => match build_running(&target, probe.now) {
                Some(why) => Err(Kept::BuildRunning { why }),
                None => Ok(r),
            },
            e => e,
        };
        let bytes = crate::cache::dir_bytes(&target);
        match verdict {
            Ok(reason) => stale.push(StaleTarget {
                bytes,
                target,
                worktree,
                reason,
            }),
            Err(why) => kept.push(KeptTarget {
                bytes,
                target,
                worktree,
                why,
            }),
        }
    }
    stale.sort_by(|a, b| a.target.cmp(&b.target));
    kept.sort_by(|a, b| a.target.cmp(&b.target));
    (stale, kept)
}

/// Every `target/` in scope that would go ([`scan`]).
pub fn stale_targets(scope: &Scope, probe: &Probe) -> Vec<StaleTarget> {
    scan(scope, probe).0
}

/// Delete one stale target; `Ok(bytes)` is what it held.
pub fn remove_target(t: &StaleTarget) -> Result<u64, String> {
    std::fs::remove_dir_all(&t.target)
        .map(|()| t.bytes)
        .map_err(|e| format!("could not remove {} ({e})", t.target.display()))
}

/// Sweep `scope`: list (dry run) or delete every stale target, one line each,
/// then a total, then every kept target with its reason. Returns the lines
/// and whether every removal succeeded.
pub fn sweep(scope: &Scope, dry_run: bool, probe: &Probe) -> (Vec<String>, bool) {
    let verb = if dry_run { "would remove" } else { "removed" };
    let mut lines = Vec::new();
    let (mut freed, mut count, mut ok) = (0u64, 0usize, true);
    let (stale, kept) = scan(scope, probe);
    for t in stale {
        // Re-check just before deleting: a build may have started since.
        if !dry_run {
            if let Some(why) = build_running(&t.target, probe.now) {
                lines.push(format!(
                    "  kept: build running ({why}): {}",
                    t.target.display()
                ));
                continue;
            }
        }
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
        scope.repo_dir.display()
    ));
    for k in &kept {
        lines.push(format!(
            "  kept: {}: {} ({} bytes)",
            k.why.label(),
            k.target.display(),
            k.bytes
        ));
    }
    (lines, ok)
}

// ---------------------------------------------------------------------------
// `build-cleanup-tmp-target-dirs`: cargo target dirs left directly under
// `$HOME/tmp` (outside the worktrees root), which no worktree scope reaches.
// ---------------------------------------------------------------------------

/// Whether a folder directly under `$HOME/tmp` must never be read or removed:
/// a session folder, anything with keys in its name, a lock folder, or the
/// worktrees root itself. Decided from the name alone, before any read.
pub fn tmp_name_is_protected(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("claude-")
        || lower.contains("key")
        || lower.starts_with("rm-target-lock-")
        || lower.starts_with("retarget-unit-noloader-")
        || lower == "superfield-worktrees"
}

/// Whether `dir` looks like a cargo target dir: it holds cargo's
/// `.rustc_info.json` or its `CACHEDIR.TAG`.
fn looks_like_cargo_target(dir: &Path) -> bool {
    dir.join(".rustc_info.json").is_file() || dir.join("CACHEDIR.TAG").is_file()
}

/// Whether a live `cargo` or `rustc` process names `dir` in its command line,
/// environment, or working directory. Read from `/proc`; spawns nothing.
/// A process that cannot be inspected is not counted: the lock and recent
/// write checks in [`build_running`] still guard the dir.
pub fn live_cargo_process_in(dir: &Path) -> Option<String> {
    let needle = dir.to_string_lossy().into_owned();
    let rd = std::fs::read_dir("/proc").ok()?;
    for e in rd.flatten() {
        let pid = e.file_name();
        if !pid.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let p = e.path();
        let Ok(comm) = std::fs::read_to_string(p.join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        if comm != "cargo" && comm != "rustc" && !comm.starts_with("cargo-") {
            continue;
        }
        let mentions = |f: &str| {
            std::fs::read(p.join(f))
                .map(|b| String::from_utf8_lossy(&b).contains(&needle))
                .unwrap_or(false)
        };
        let in_cwd = std::fs::read_link(p.join("cwd")).is_ok_and(|c| c.starts_with(dir));
        if in_cwd || mentions("cmdline") || mentions("environ") {
            return Some(format!("{comm} pid {} uses it", pid.to_string_lossy()));
        }
    }
    None
}

/// One cargo target dir directly under `$HOME/tmp`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TmpTarget {
    pub dir: PathBuf,
    pub bytes: u64,
    /// `Some(why)` when it is kept: a build may be running in it.
    pub kept: Option<String>,
}

/// List the cargo target dirs directly under `tmp` (which must lie under
/// `home`). Protected names are skipped without being read, as are symlinks
/// and anything that resolves outside `home`. `live` answers whether a cargo
/// or rustc process uses a dir ([`live_cargo_process_in`] in production).
pub fn scan_tmp_targets(
    home: &Path,
    tmp: &Path,
    now: u64,
    live: &dyn Fn(&Path) -> Option<String>,
) -> Vec<TmpTarget> {
    let (Ok(home), Ok(tmp)) = (home.canonicalize(), tmp.canonicalize()) else {
        return Vec::new();
    };
    if tmp.parent() != Some(home.as_path()) {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(&tmp) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        if tmp_name_is_protected(&e.file_name().to_string_lossy()) {
            continue;
        }
        let dir = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() || !looks_like_cargo_target(&dir) {
            continue;
        }
        let kept = live(&dir).or_else(|| build_running(&dir, now));
        out.push(TmpTarget {
            bytes: crate::cache::dir_bytes(&dir),
            dir,
            kept,
        });
    }
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    out
}

/// Sweep the cargo target dirs directly under `tmp`: one line per dir with
/// its bytes (a dry run prints them all before anything is deleted), then a
/// total. A dir that cannot be removed is listed by name with the reason.
/// Returns the lines and whether every removal succeeded.
pub fn sweep_tmp_targets(
    home: &Path,
    tmp: &Path,
    dry_run: bool,
    now: u64,
    live: &dyn Fn(&Path) -> Option<String>,
) -> (Vec<String>, bool) {
    let verb = if dry_run { "would remove" } else { "removed" };
    let mut lines = Vec::new();
    let (mut freed, mut count, mut ok) = (0u64, 0usize, true);
    let found = scan_tmp_targets(home, tmp, now, live);
    for t in found.iter().filter(|t| t.kept.is_none()) {
        if dry_run {
            lines.push(format!(
                "  {verb} {} ({} bytes, unused cargo target dir)",
                t.dir.display(),
                t.bytes
            ));
            freed += t.bytes;
            count += 1;
            continue;
        }
        // Re-check just before deleting: a build may have started since.
        if let Some(why) = live(&t.dir).or_else(|| build_running(&t.dir, now)) {
            lines.push(format!(
                "  kept: build running ({why}): {}",
                t.dir.display()
            ));
            continue;
        }
        match std::fs::remove_dir_all(&t.dir) {
            Ok(()) => {
                lines.push(format!(
                    "  {verb} {} ({} bytes, unused cargo target dir)",
                    t.dir.display(),
                    t.bytes
                ));
                freed += t.bytes;
                count += 1;
            }
            Err(e) => {
                lines.push(format!("  could not remove {} ({e})", t.dir.display()));
                ok = false;
            }
        }
    }
    lines.push(format!(
        "  {verb} {count} cargo target dir(s) directly under {}, {freed} bytes",
        tmp.display()
    ));
    for t in found.iter().filter(|t| t.kept.is_some()) {
        lines.push(format!(
            "  kept: build running ({}): {} ({} bytes)",
            t.kept.as_deref().unwrap_or_default(),
            t.dir.display(),
            t.bytes
        ));
    }
    (lines, ok)
}

#[cfg(test)]
mod tests {
    include!("build_cleanup_tests.rs");
}
