//! Which commits' builds used which entry (`rustc-cache-free-by-reference`,
//! docs/technical/rustc-cache.md "Freed by reference").
//!
//! A record says that every use of an entry since it was stored is known. It
//! holds the commits that used the entry and the last-use time the last
//! recorded use left on the entry's `meta.json`. The record is believed only
//! while the entry still carries that exact time. A wrapper built before this
//! module touches `meta.json` on every hit and writes no record, so its hit
//! makes the two disagree and the entry's use is unknown again. An entry with
//! no believable record is never freed by reference.
//!
//! Records live beside `entries/`, never inside an entry: an older wrapper's
//! eviction pass removes an entry that holds any writable file it does not
//! know.
//!
//! ```text
//! uses/<aa>.lock         the shard's lock, held for one read and one write
//! uses/<aa>/<key>        the record
//! uses/commits/<commit>  a build of this commit recorded its uses here
//! uses/borrowed/<key>    this store's builds restored <key> from the read-only store
//! ```

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The commit a build compiles. Whoever starts the build sets it. Unset, the
/// build's uses are unknown, as they always were.
pub const COMMIT_ENV: &str = "FORGE_RUSTC_CACHE_COMMIT";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// `meta.json`'s modification time after the last recorded use, in
    /// nanoseconds since the epoch.
    pub at: u64,
    pub commits: BTreeSet<String>,
}

fn lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A full Git object id: 40 or 64 lowercase hex digits.
pub fn is_commit(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && lower_hex(s)
}

/// A key as [`crate::key`] writes one: 64 lowercase hex digits.
pub fn is_key(s: &str) -> bool {
    s.len() == 64 && lower_hex(s)
}

/// The commit this process was told it builds. A malformed one is no commit.
pub fn commit_from_env() -> Option<String> {
    std::env::var(COMMIT_ENV).ok().filter(|c| is_commit(c))
}

fn dir(store: &Path) -> PathBuf {
    store.join("uses")
}

fn record_path(store: &Path, key: &str) -> PathBuf {
    dir(store).join(&key[..2]).join(key)
}

fn meta_path(store: &Path, key: &str) -> PathBuf {
    crate::store::Store::new(store)
        .entry_dir(key)
        .join(crate::store::META)
}

fn nanos(t: SystemTime) -> Option<u64> {
    u64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

fn last_use(store: &Path, key: &str) -> Option<u64> {
    nanos(
        std::fs::metadata(meta_path(store, key))
            .ok()?
            .modified()
            .ok()?,
    )
}

/// One shard's lock. Closing the file releases it, and so does a crash.
pub(crate) struct Lock(#[allow(dead_code)] std::fs::File);

pub(crate) fn lock(store: &Path, key: &str) -> io::Result<Lock> {
    std::fs::create_dir_all(dir(store))?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir(store).join(format!("{}.lock", &key[..2])))?;
    loop {
        // SAFETY: the descriptor is open for the duration of the call.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(Lock(f));
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn read(store: &Path, key: &str) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(record_path(store, key)).ok()?).ok()
}

/// Write `bytes` at `path` through a rename, so a reader sees all or nothing.
pub(crate) fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().expect("a file has a parent");
    std::fs::create_dir_all(parent)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = parent.join(format!(".{name}.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn write(store: &Path, key: &str, record: &Record) -> io::Result<()> {
    write_whole(&record_path(store, key), &serde_json::to_vec(record)?)
}

/// The commits that used the entry `key`, or `None` when any use of it is
/// unknown. Call it with the shard's [`lock`] held to act on the answer.
pub fn known_commits(store: &Path, key: &str) -> Option<BTreeSet<String>> {
    let r = read(store, key)?;
    (last_use(store, key) == Some(r.at)).then_some(r.commits)
}

/// Drop what is known about `key`.
pub(crate) fn forget(store: &Path, key: &str) {
    let _ = std::fs::remove_file(record_path(store, key));
}

/// The entry `key` is being used now, by `commit` when that is known. Sets
/// the entry's last-use time in every case.
///
/// Every failure leaves the use unknown, never unrecorded: the time moves
/// first, so a record that was not rewritten stops matching it.
pub fn record_use(store: &Path, key: &str, commit: Option<&str>) -> io::Result<()> {
    let meta = meta_path(store, key);
    let touch = |now| std::fs::File::open(&meta).and_then(|f| f.set_modified(now));
    let Some(commit) = commit else {
        // A store no build ever named a commit for has no records and takes
        // no lock.
        let _guard = dir(store).exists().then(|| lock(store, key));
        forget(store, key);
        return touch(SystemTime::now());
    };
    let guard = match lock(store, key) {
        Ok(g) => g,
        Err(e) => {
            touch(SystemTime::now())?;
            return Err(e);
        }
    };
    let known = known_commits(store, key);
    let now = SystemTime::now();
    if let Err(e) = touch(now) {
        forget(store, key);
        return Err(e);
    }
    let result = match (known, nanos(now)) {
        (Some(mut commits), Some(at)) => {
            commits.insert(commit.to_string());
            write(store, key, &Record { at, commits })
        }
        _ => {
            forget(store, key);
            Ok(())
        }
    };
    drop(guard);
    result
}

/// `commit`'s build stored the entry `key`, whose `meta.json` carries the
/// time `stamp`. Commits recorded for an earlier entry of the same key stay.
pub fn record_stored(store: &Path, key: &str, commit: &str, stamp: SystemTime) -> io::Result<()> {
    let _guard = lock(store, key)?;
    let mut commits = read(store, key).map(|r| r.commits).unwrap_or_default();
    commits.insert(commit.to_string());
    let at = nanos(stamp).ok_or(io::ErrorKind::InvalidInput)?;
    write(store, key, &Record { at, commits })
}

fn commit_mark(store: &Path, commit: &str) -> PathBuf {
    dir(store).join("commits").join(commit)
}

/// A build of `commit` records its uses in this store.
pub fn mark_commit(store: &Path, commit: &str) -> io::Result<()> {
    let at = commit_mark(store, commit);
    if at.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(at.parent().expect("a mark has a parent"))?;
    std::fs::write(at, b"")
}

pub fn has_commit(store: &Path, commit: &str) -> bool {
    commit_mark(store, commit).is_file()
}

fn borrowed_dir(store: &Path) -> PathBuf {
    dir(store).join("borrowed")
}

/// This store's build is about to restore `key` from the read-only store,
/// which it cannot write.
pub fn record_borrowed(store: &Path, key: &str) -> io::Result<()> {
    let d = borrowed_dir(store);
    std::fs::create_dir_all(&d)?;
    std::fs::write(d.join(key), b"")
}

/// The keys this store's builds restored from the read-only store. Only the
/// names are read: a job wrote this directory.
pub fn borrowed(store: &Path) -> io::Result<BTreeSet<String>> {
    let rd = match std::fs::read_dir(borrowed_dir(store)) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e),
    };
    let mut keys = BTreeSet::new();
    for e in rd {
        if let Ok(name) = e?.file_name().into_string() {
            if is_key(&name) {
                keys.insert(name);
            }
        }
    }
    Ok(keys)
}

/// Whether a job's store holds a trace of a wrapper at work.
fn was_used(job_store: &Path) -> bool {
    ["events.log", "entries", "uses"]
        .iter()
        .any(|n| std::fs::symlink_metadata(job_store.join(n)).is_ok())
}

/// Record in `store` the entries a job of `commit` restored from it, as the
/// job's own store lists them. Call it once nothing of the job is alive and
/// before the job's store is removed. Returns how many uses were recorded.
///
/// `commit` is the caller's word. The keys are the job's, so a job can only
/// add uses under its own commit: that keeps entries, and never frees one.
/// Until every use is in, `store` does not count `commit` as recorded.
pub fn record_job(store: &Path, job_store: &Path, commit: &str) -> io::Result<u64> {
    let refuse = |why: String| Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    if !is_commit(commit) {
        return refuse(format!("{commit:?} is not a full commit id"));
    }
    if was_used(job_store) && !has_commit(job_store, commit) {
        return refuse(format!(
            "the wrapper that wrote {} was not told it builds {commit} ({COMMIT_ENV}), so what it \
             used is unknown",
            job_store.display()
        ));
    }
    let keys = borrowed(job_store)?;
    match std::fs::remove_file(commit_mark(store, commit)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut n = 0;
    for key in keys {
        // An entry the budget removed since has no use to record.
        if meta_path(store, &key).is_file() {
            record_use(store, &key, Some(commit))?;
            n += 1;
        }
    }
    mark_commit(store, commit)?;
    Ok(n)
}
