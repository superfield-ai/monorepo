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
//! A worktree whose branch belongs to no plan feature owns its dir itself
//! (`build-output-owned-by-worktree`): the record's `worktree` names it, and
//! the dir is freed only once [`worktree_gone`] finds no trace of it.
//!
//! In use also means mounted: [`dir_in_use`] reads every process's mountinfo,
//! since a container shows its open files under the mount point (`/target`),
//! not under the host path. A dir that cannot be removed whole loses what can
//! go, and its record stays ([`Outcome::Partial`]).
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
    /// The worktree that owns the dir, when its branch belongs to no plan
    /// feature. `feature` is then `worktree-<name>`, which no plan feature
    /// has, so a forgectl that predates this field keeps the dir. A ledger
    /// line without it reads as before, and one is written without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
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
    /// The worktree that owns the dir exists, or git still lists it.
    KeptWorktree(PathBuf),
    /// A process has a file open under the dir, or a mount of it.
    KeptInUse,
    /// Everything that could be removed is gone. These paths are left, each
    /// with its error, and the record stays.
    Partial(Vec<(PathBuf, String)>),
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
    /// Bytes freed (or that would be, on a dry run). Zero for every outcome
    /// but [`Outcome::Freed`] and [`Outcome::Partial`].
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

/// Delete `path` whole: a file, a symlink itself, or a tree. The production
/// remover of [`Probe::remove`]. `remove_dir_all` never follows a symlink.
pub fn remove_path(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Remove everything under `path`, and `path`, that `remove` can. Returns the
/// paths left, each with its error. `remove` stops at its first error, so a
/// directory it fails on is taken child by child. A directory of which nothing
/// could go is named once, not once per child.
fn remove_what_can_go(path: &Path, remove: Remover) -> Vec<(PathBuf, String)> {
    let failed = match remove(path) {
        Ok(()) => return Vec::new(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => e.to_string(),
    };
    let whole = |why| vec![(path.to_path_buf(), why)];
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return whole(failed);
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return whole(failed);
    };
    let children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    let mut left = Vec::new();
    let mut untouched = 0;
    for child in &children {
        let below = remove_what_can_go(child, remove);
        if below.first().is_some_and(|(p, _)| p == child) {
            untouched += 1;
        }
        left.extend(below);
    }
    if left.is_empty() {
        // The children are gone, so only the directory itself can be left.
        return match remove(path) {
            Ok(()) => Vec::new(),
            Err(e) => whole(e.to_string()),
        };
    }
    if children.len() > 1 && untouched == children.len() {
        return whole(failed);
    }
    left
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

/// [`register`] for a dir that may have an owner already: a record of the dir
/// is returned and the ledger is not written.
pub fn register_if_absent(
    ledger: &Path,
    build_root: &Path,
    mut record: OwnerRecord,
) -> Result<Option<OwnerRecord>, String> {
    record.dir = checked_dir(&record.dir, build_root)?;
    let _lock = lock_ledger(ledger)?;
    let mut records = read_ledger(ledger)?;
    if let Some(at) = records.iter().position(|r| r.dir == record.dir) {
        return Ok(Some(records.swap_remove(at)));
    }
    records.push(record);
    write_ledger(ledger, &records)?;
    Ok(None)
}

/// Whether no trace is left of `worktree`, the owner of the build dir `dir`:
/// its path does not exist, and no `<common>/worktrees/*/gitdir` entry names
/// it. Entries are matched by directory name, against the worktree's and the
/// build dir's: a build dir is named after its worktree wherever that lies, so
/// a live worktree of the same name elsewhere may be building in it. Anything
/// that cannot be read, other than by not existing, counts as a trace.
pub fn worktree_gone(worktree: &Path, dir: &Path, common_dir: &Path) -> bool {
    use std::io::ErrorKind::NotFound;
    if !worktree.is_absolute()
        || !std::fs::symlink_metadata(worktree).is_err_and(|e| e.kind() == NotFound)
    {
        return false;
    }
    let entries = match std::fs::read_dir(common_dir.join("worktrees")) {
        Ok(entries) => entries,
        // git removes the directory with its last entry. A common dir that is
        // itself absent answers nothing.
        Err(e) => return e.kind() == NotFound && common_dir.is_dir(),
    };
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let text = match std::fs::read_to_string(entry.path().join("gitdir")) {
            Ok(text) => text,
            Err(e) if e.kind() == NotFound => continue,
            Err(_) => return false,
        };
        // The entry reads `<worktree>/.git`.
        let name = Path::new(text.trim()).parent().and_then(Path::file_name);
        if name.is_none() || name == worktree.file_name() || name == dir.file_name() {
            return false;
        }
    }
    true
}

/// One mount of a mountinfo file: `major:minor`, the path inside that
/// filesystem that is mounted, and where it is mounted.
struct Mount {
    device: String,
    root: PathBuf,
    point: PathBuf,
}

/// The mounts of a `/proc/<pid>/mountinfo` text (proc_pid_mountinfo(5)):
/// `<id> <parent> <major:minor> <root> <mount point> ...`.
fn mounts(text: &[u8]) -> Vec<Mount> {
    text.split(|b| *b == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|b| *b == b' ').skip(2);
            Some(Mount {
                device: String::from_utf8_lossy(fields.next()?).into_owned(),
                root: unescape(fields.next()?),
                point: unescape(fields.next()?),
            })
        })
        .collect()
}

/// A mountinfo path: space, tab, newline and backslash are `\ooo`, in octal.
fn unescape(field: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        let octal = (field[i] == b'\\')
            .then(|| field.get(i + 1..i + 4))
            .flatten()
            .and_then(|d| std::str::from_utf8(d).ok())
            .and_then(|d| u8::from_str_radix(d, 8).ok());
        out.push(octal.unwrap_or(field[i]));
        i += if octal.is_some() { 4 } else { 1 };
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// Where `dir` lies: the device of the filesystem that holds it, and its path
/// inside that filesystem. `None` when no mount holds it, or when something is
/// mounted at or under it: a delete would go through that mount.
fn place_of(dir: &Path, own: &[Mount]) -> Option<(String, PathBuf)> {
    if own.iter().any(|m| m.point.starts_with(dir)) {
        return None;
    }
    // The last of the deepest mounts: a later mount hides an earlier one.
    let holder = own
        .iter()
        .filter(|m| dir.starts_with(&m.point))
        .max_by_key(|m| m.point.components().count())?;
    let inside = dir.strip_prefix(&holder.point).ok()?;
    Some((holder.device.clone(), holder.root.join(inside)))
}

/// Whether any process has a file, cwd or root open under `dir`, or has `dir`
/// or a dir under it mounted anywhere, read from `/proc`.
pub fn dir_in_use(dir: &Path) -> bool {
    dir_in_use_in(Path::new("/proc"), dir)
}

fn dir_in_use_in(proc: &Path, dir: &Path) -> bool {
    let Ok(procs) = std::fs::read_dir(proc) else {
        // Cannot see processes: assume in use, never free blind.
        return true;
    };
    let own = std::fs::read(proc.join("self/mountinfo")).unwrap_or_default();
    let Some((device, inside)) = place_of(dir, &mounts(&own)) else {
        // Cannot tell a mount of the dir from another: assume in use.
        return true;
    };
    for p in procs.flatten() {
        let name = p.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let base = p.path();
        match std::fs::read(base.join("mountinfo")) {
            Ok(text) => {
                if mounts(&text)
                    .iter()
                    .any(|m| m.device == device && m.root.starts_with(&inside))
                {
                    return true;
                }
            }
            // The mounts of a running process are hidden: assume the worst. Any
            // other error is a process that has ended or is a zombie.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return true,
            Err(_) => {}
        }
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

/// Deletes one path whole, or fails.
pub type Remover<'a> = &'a dyn Fn(&Path) -> std::io::Result<()>;

/// The questions a release asks, and the two things it does to a dir.
pub struct Probe<'a> {
    /// The plan's view of a feature.
    pub state: &'a dyn Fn(&str) -> FeatureState,
    /// Whether no trace is left of the worktree (first) that owns the dir
    /// (second): [`worktree_gone`] in production.
    pub worktree_gone: &'a dyn Fn(&Path, &Path) -> bool,
    /// Whether a process uses a dir: [`dir_in_use`] in production.
    pub in_use: &'a dyn Fn(&Path) -> bool,
    /// Runs right before a dir is deleted, after every guard has passed, with
    /// the canonical path the delete will use. It moves out what must outlive
    /// the dir and returns the bytes it moved. When it fails the dir stays and
    /// so does its record. A dry run never calls it.
    pub keep_first: &'a dyn Fn(&OwnerRecord, &Path) -> Result<u64, String>,
    /// [`remove_path`] in production.
    pub remove: Remover<'a>,
}

/// Which records a release considers. The others are left alone, unreported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Select<'a> {
    All,
    /// The records that name this feature, batch or member.
    Named(&'a str),
    /// The records a worktree owns.
    WorktreeOwned,
}

impl Select<'_> {
    fn takes(&self, r: &OwnerRecord) -> bool {
        match self {
            Select::All => true,
            Select::Named(id) => r.names(id),
            Select::WorktreeOwned => r.worktree.is_some(),
        }
    }
}

/// Release the outputs `select` names, and report each of `also_check` that
/// has no record as unowned. `dry_run` reports what would be freed and changes
/// nothing.
pub fn release(
    ledger: &Path,
    build_root: &Path,
    select: Select,
    also_check: &[PathBuf],
    probe: &Probe,
    dry_run: bool,
) -> Result<Vec<Line>, String> {
    let _lock = lock_ledger(ledger)?;
    let records = read_ledger(ledger)?;
    let mut lines = Vec::new();
    let mut keep = Vec::new();
    let mut known: BTreeSet<PathBuf> = BTreeSet::new();
    for r in records {
        known.insert(r.dir.clone());
        if !select.takes(&r) {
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
        let kept = match &r.worktree {
            Some(w) if (probe.worktree_gone)(w, &r.dir) => None,
            Some(w) => Some(Outcome::KeptWorktree(w.clone())),
            None => match r.state(probe.state) {
                FeatureState::Active => Some(Outcome::KeptActive),
                FeatureState::Unknown => Some(Outcome::KeptUnknownFeature),
                FeatureState::Finished => None,
            },
        };
        if let Some(outcome) = kept {
            line(outcome);
            keep.push(r.clone());
            continue;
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
        let canonical = match checked_dir(&r.dir, build_root) {
            Ok(c) => c,
            Err(why) => {
                line(Outcome::Refused(why));
                keep.push(r.clone());
                continue;
            }
        };
        if (probe.in_use)(&canonical) {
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
        let moved = match (probe.keep_first)(&r, &target) {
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
        let left = remove_what_can_go(&target, probe.remove);
        let (outcome, bytes) = if left.is_empty() {
            (Outcome::Freed, bytes)
        } else {
            keep.push(r.clone());
            let still = open_up_and_measure(&target, false);
            (Outcome::Partial(left), bytes.saturating_sub(still))
        };
        lines.push(Line {
            dir: r.dir.clone(),
            feature: Some(r.feature.clone()),
            outcome,
            bytes,
        });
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
