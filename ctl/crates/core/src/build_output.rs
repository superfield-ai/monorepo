//! `build-output-refcount-release` (RM-5): a build output dir is freed when
//! nothing references it, never by age.
//!
//! Every build output dir made for a feature is registered in a ledger file
//! under the worktrees root (`<root>/<repo>/build-outputs.jsonl`), one JSON
//! record per line: the feature id, the owner (a worktree path or a CI user),
//! and the creation time. [`release`] frees a registered dir only when its
//! feature is merged or abandoned (wontfix) in the plan and no process has a
//! file open under it. A batch dir's record names every member feature, and
//! the dir is freed only once every member is merged or abandoned. A dir with no record is never touched: it is reported
//! as unowned. A feature missing from the plan is not "merged", so it is kept.
//!
//! A completing feature's release passes [`release_keeping`] a keeper that
//! moves the dir's logs out first (`build_logs`).
//!
//! Every path is guarded by [`checked_dir`] (CTL-N-9): it must canonicalise to
//! an existing directory, not a symlink, strictly under the one build root the
//! caller passes. [`register`] refuses anything else and stores the canonical
//! path. [`release`] checks again right before it deletes, since any process
//! can append a ledger line. Every ledger edit holds an exclusive `flock` on
//! `<ledger>.lock` from read to rename, and writes a unique temporary file
//! (CTL-N-10).
//!
//! forge-core spawns no processes: the open-file check reads `/proc`.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The ledger file name, inside `<worktrees root>/<repo>/`.
pub const LEDGER_FILE: &str = "build-outputs.jsonl";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerRecord {
    /// The feature the dir was built for. For a batch dir, the batch name:
    /// no plan feature has it, so a forgectl that predates `members` judges
    /// the record unknown and keeps the dir.
    pub feature: String,
    /// The plan features of a batch dir (`forgectl-build-output-owns-batch-dirs`).
    /// Empty for a one-feature record, whose one member is `feature`. A ledger
    /// line without it reads as a one-feature record, and one is written
    /// without it, so the old format reads and writes unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    pub dir: PathBuf,
    /// A worktree path, or `ci-user:<name>`.
    pub owner: String,
    /// Seconds since the Unix epoch.
    pub created: u64,
}

impl OwnerRecord {
    /// The plan features whose state decides this dir: `members` for a batch,
    /// else `feature`.
    pub fn member_ids(&self) -> Vec<&str> {
        if self.members.is_empty() {
            vec![self.feature.as_str()]
        } else {
            self.members.iter().map(String::as_str).collect()
        }
    }

    /// Whether `id` names this record: its feature, its batch name, or a member.
    pub fn names(&self, id: &str) -> bool {
        self.feature == id || self.members.iter().any(|m| m == id)
    }

    /// The plan's answer for the whole record. Finished only when every
    /// member is finished. Any active member keeps it active. Otherwise an
    /// unknown member keeps it unknown.
    pub fn state(&self, state: &dyn Fn(&str) -> FeatureState) -> FeatureState {
        let mut out = FeatureState::Finished;
        for id in self.member_ids() {
            match state(id) {
                FeatureState::Active => return FeatureState::Active,
                FeatureState::Unknown => out = FeatureState::Unknown,
                FeatureState::Finished => {}
            }
        }
        out
    }
}

/// The plan's answer for a feature id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureState {
    /// Merged or abandoned: its outputs are no longer referenced by the plan.
    Finished,
    /// Still a live feature.
    Active,
    /// Not in the plan.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Freed,
    /// The feature is not merged or abandoned.
    KeptActive,
    /// The feature is not in the plan.
    KeptUnknownFeature,
    /// A process has a file open under the dir.
    KeptInUse,
    /// The dir has no ledger record. Never touched.
    Unowned,
    /// The record named a dir that no longer exists. The record is dropped.
    AlreadyGone,
    /// The path is not safe to free: it is relative, a symlink, not a
    /// directory, or does not canonicalise to a path strictly under the
    /// build root. Or the delete itself failed.
    Refused(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub dir: PathBuf,
    pub feature: Option<String>,
    pub outcome: Outcome,
    /// Bytes under the dir when it was freed (or would be, on a dry run).
    /// Zero for every other outcome.
    pub bytes: u64,
}

/// Make every directory under `dir` (and `dir`) owner-readable, writable and
/// searchable, so `remove_dir_all` can delete it. Cached trees such as the
/// Go module cache and fastenv image trees are read-only. Symlinks are never
/// followed. Returns the bytes of regular files seen.
fn open_up_and_measure(dir: &Path, chmod: bool) -> u64 {
    use std::os::unix::fs::PermissionsExt;
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if chmod {
            if let Ok(m) = std::fs::symlink_metadata(&d) {
                let mut p = m.permissions();
                p.set_mode(p.mode() | 0o700);
                let _ = std::fs::set_permissions(&d, p);
            }
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len();
            }
        }
    }
    total
}

/// Read the ledger. A missing file is an empty ledger. A malformed line is an error.
pub fn read_ledger(path: &Path) -> Result<Vec<OwnerRecord>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read the ledger {}: {e}", path.display())),
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| {
            serde_json::from_str(l).map_err(|e| format!("{} line {}: {e}", path.display(), i + 1))
        })
        .collect()
}

fn write_ledger(path: &Path, records: &[OwnerRecord]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut text = String::new();
    for r in records {
        text.push_str(&serde_json::to_string(r).map_err(|e| e.to_string())?);
        text.push('\n');
    }
    // A unique temporary per writer: pid, a process-wide counter, and the
    // clock. A fixed name lets two writers clobber each other's file.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| LEDGER_FILE.to_string());
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{}.{nanos}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(e) = std::fs::write(&tmp, text) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

/// How long a ledger edit waits for the writer ahead of it.
const LOCK_WAIT: Duration = Duration::from_secs(60);

/// Hold an exclusive `flock` on `<ledger>.lock` until the returned file drops.
/// The kernel releases it on exit or crash, so there is no stale-lock code.
fn lock_ledger(ledger: &Path) -> Result<File, String> {
    if let Some(parent) = ledger.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let lock_path = ledger.with_extension("jsonl.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(format!(
                    "{} is still locked after {}s; another build-output edit is stuck",
                    lock_path.display(),
                    LOCK_WAIT.as_secs()
                ))
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", lock_path.display()))
            }
        }
    }
}

/// The canonical form of `dir`, when it is safe to own and free: absolute,
/// not a symlink, an existing directory, and strictly under the canonical
/// `build_root`. A lexical check is not enough: `$HOME/tmp/..` passes a
/// component compare and names `$HOME` (CTL-N-9).
pub fn checked_dir(dir: &Path, build_root: &Path) -> Result<PathBuf, String> {
    if !dir.is_absolute() {
        return Err(format!("{} is not an absolute path", dir.display()));
    }
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("{} cannot be read: {e}", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{} is a symlink", dir.display()));
    }
    let canonical = std::fs::canonicalize(dir)
        .map_err(|e| format!("{} does not canonicalise: {e}", dir.display()))?;
    if !canonical.is_dir() {
        return Err(format!("{} is not a directory", canonical.display()));
    }
    let root = std::fs::canonicalize(build_root).map_err(|e| {
        format!(
            "the build root {} does not canonicalise: {e}",
            build_root.display()
        )
    })?;
    if canonical == root || !canonical.starts_with(&root) {
        return Err(format!(
            "{} (canonical {}) is not under the build root {}",
            dir.display(),
            canonical.display(),
            root.display()
        ));
    }
    Ok(canonical)
}

/// Register a dir for a feature. The dir must pass [`checked_dir`] against
/// `build_root`. The canonical path is stored. Registering the same dir again
/// replaces its record.
pub fn register(ledger: &Path, build_root: &Path, mut record: OwnerRecord) -> Result<(), String> {
    record.dir = checked_dir(&record.dir, build_root)?;
    let _lock = lock_ledger(ledger)?;
    let mut records = read_ledger(ledger)?;
    records.retain(|r| r.dir != record.dir);
    records.push(record);
    write_ledger(ledger, &records)
}

/// Whether any process has a file, cwd or root open under `dir`, read from `/proc`.
pub fn dir_in_use(dir: &Path) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        // Cannot see processes: assume in use, never free blind.
        return true;
    };
    for p in procs.flatten() {
        let name = p.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let base = p.path();
        for link in ["cwd", "root", "exe"] {
            if let Ok(t) = std::fs::read_link(base.join(link)) {
                if t.starts_with(dir) {
                    return true;
                }
            }
        }
        if let Ok(fds) = std::fs::read_dir(base.join("fd")) {
            for fd in fds.flatten() {
                if let Ok(t) = std::fs::read_link(fd.path()) {
                    if t.starts_with(dir) {
                        return true;
                    }
                }
            }
        }
        if let Ok(maps) = std::fs::read_to_string(base.join("maps")) {
            let needle = dir.to_string_lossy();
            if maps.lines().any(|l| {
                l.split_once('/')
                    .is_some_and(|(_, rest)| format!("/{rest}").starts_with(needle.as_ref()))
            }) {
                return true;
            }
        }
    }
    false
}

/// Why `dir` is unsafe to free, or `None` when [`checked_dir`] accepts it.
fn unsafe_path(dir: &Path, build_root: &Path) -> Option<String> {
    checked_dir(dir, build_root).err()
}

/// [`release_keeping`] with nothing to keep: `forgectl build-output release`.
pub fn release(
    ledger: &Path,
    build_root: &Path,
    feature: Option<&str>,
    also_check: &[PathBuf],
    state: &dyn Fn(&str) -> FeatureState,
    in_use: &dyn Fn(&Path) -> bool,
    dry_run: bool,
) -> Result<Vec<Line>, String> {
    release_keeping(
        ledger,
        build_root,
        feature,
        also_check,
        state,
        in_use,
        dry_run,
        &|_, _| Ok(0),
    )
}

/// Release the outputs of `feature` (or of every feature, when `None`), and
/// report each of `also_check` that has no record as unowned.
///
/// `state` answers the plan's view of a feature. `in_use` answers whether a
/// process has a file open under a dir ([`dir_in_use`] in production).
/// `dry_run` reports what would be freed and changes nothing.
///
/// `keep` runs right before a dir is deleted, after every guard has passed,
/// with the canonical path the delete will use. It moves out what must outlive
/// the dir and returns the bytes it moved. When it fails the dir stays and so
/// does its record. A dry run never calls it.
#[allow(clippy::too_many_arguments)]
pub fn release_keeping(
    ledger: &Path,
    build_root: &Path,
    feature: Option<&str>,
    also_check: &[PathBuf],
    state: &dyn Fn(&str) -> FeatureState,
    in_use: &dyn Fn(&Path) -> bool,
    dry_run: bool,
    keep_first: &dyn Fn(&OwnerRecord, &Path) -> Result<u64, String>,
) -> Result<Vec<Line>, String> {
    let _lock = lock_ledger(ledger)?;
    let records = read_ledger(ledger)?;
    let mut lines = Vec::new();
    let mut keep = Vec::new();
    let mut known: BTreeSet<PathBuf> = BTreeSet::new();
    for r in records {
        known.insert(r.dir.clone());
        if feature.is_some_and(|f| !r.names(f)) {
            keep.push(r);
            continue;
        }
        let mut line = |outcome| {
            lines.push(Line {
                dir: r.dir.clone(),
                feature: Some(r.feature.clone()),
                outcome,
                bytes: 0,
            })
        };
        if !r.dir.is_absolute() {
            line(Outcome::Refused(format!(
                "{} is not an absolute path",
                r.dir.display()
            )));
            keep.push(r.clone());
            continue;
        }
        match r.state(state) {
            FeatureState::Active => {
                line(Outcome::KeptActive);
                keep.push(r.clone());
                continue;
            }
            FeatureState::Unknown => {
                line(Outcome::KeptUnknownFeature);
                keep.push(r.clone());
                continue;
            }
            FeatureState::Finished => {}
        }
        if std::fs::symlink_metadata(&r.dir)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            line(Outcome::AlreadyGone);
            if dry_run {
                keep.push(r.clone());
            }
            continue;
        }
        if let Some(why) = unsafe_path(&r.dir, build_root) {
            line(Outcome::Refused(why));
            keep.push(r.clone());
            continue;
        }
        if in_use(&r.dir) {
            line(Outcome::KeptInUse);
            keep.push(r.clone());
            continue;
        }
        if dry_run {
            let bytes = open_up_and_measure(&r.dir, false);
            lines.push(Line {
                dir: r.dir.clone(),
                feature: Some(r.feature.clone()),
                outcome: Outcome::Freed,
                bytes,
            });
            keep.push(r.clone());
            continue;
        }
        // Re-check right before the delete, and delete only the canonical
        // path the check returns: a ledger line can be appended by any
        // process, and the tree can change between the checks above and here.
        let target = match checked_dir(&r.dir, build_root) {
            Ok(t) => t,
            Err(why) => {
                line(Outcome::Refused(why));
                keep.push(r.clone());
                continue;
            }
        };
        let bytes = open_up_and_measure(&target, true);
        let moved = match keep_first(&r, &target) {
            Ok(m) => m,
            Err(why) => {
                line(Outcome::Refused(format!(
                    "the logs could not be kept, so the dir stays: {why}"
                )));
                keep.push(r.clone());
                continue;
            }
        };
        // The keeper takes time: nothing may replace the dir meanwhile.
        if checked_dir(&target, build_root).as_ref() != Ok(&target) {
            line(Outcome::Refused(format!(
                "{} changed while its logs were kept",
                target.display()
            )));
            keep.push(r.clone());
            continue;
        }
        let bytes = bytes.saturating_sub(moved);
        match std::fs::remove_dir_all(&target) {
            Ok(()) => lines.push(Line {
                dir: r.dir.clone(),
                feature: Some(r.feature.clone()),
                outcome: Outcome::Freed,
                bytes,
            }),
            Err(e) => {
                line(Outcome::Refused(format!("remove failed: {e}")));
                keep.push(r.clone());
            }
        }
    }
    for d in also_check {
        let canonical = std::fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        if !known.contains(d) && !known.contains(&canonical) {
            lines.push(Line {
                dir: d.clone(),
                feature: None,
                outcome: Outcome::Unowned,
                bytes: 0,
            });
        }
    }
    if !dry_run {
        write_ledger(ledger, &keep)?;
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    include!("build_output_tests.rs");
}
