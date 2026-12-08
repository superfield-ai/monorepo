// quota/durable.rs — the small durable state file that admission and volumes share.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("State and recovery",
//     "Admission and quotas")
//   - crates/fastenv/docs/service-seam.md ("Admission and volumes, as implemented")
//
// One directory holds one JSON state file and one lock file. A write goes to a
// temporary file in the same directory, is fsynced, is renamed over the state
// file, and the directory is fsynced. A reader therefore sees the old state or the
// new state, never a torn one. An exclusive, non-blocking flock on the lock file
// refuses a second process on the same directory. A state file that does not parse
// is an error, never an empty state: the caller refuses new work.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{flock, FlockOperation};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// Why a durable store could not open or write.
#[derive(Debug)]
pub enum StoreError {
    /// Another process holds the directory.
    Locked(PathBuf),
    /// The state file exists and does not parse. The store is not reset.
    Corrupt(String),
    /// The write was refused or failed. The previous state is intact.
    Io(io::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Locked(p) => write!(f, "{} is held by another process", p.display()),
            StoreError::Corrupt(m) => write!(f, "the state file is corrupt: {m}"),
            StoreError::Io(e) => write!(f, "the state file cannot be written: {e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

/// A directory with one locked, atomically replaced state file.
const LOCK_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);

#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    file: PathBuf,
    _lock: File,
    /// Test hook: while set, every write fails before it touches the disk.
    fail_writes: AtomicBool,
    /// Test hook: the next this-many writes fail, then writes succeed again.
    fail_next: std::sync::atomic::AtomicU32,
}

impl Store {
    /// Open the directory (created if absent, owner-only) and take its lock.
    /// Returns the stored state, or `None` for a directory that never held one.
    pub fn open<T: DeserializeOwned>(
        dir: &Path,
        name: &str,
    ) -> Result<(Store, Option<T>), StoreError> {
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join(format!("{name}.lock")))?;
        // A child forked by this process holds a copy of the lock until it execs. A
        // short grace rides out that window; a live competing holder is still refused.
        let started = std::time::Instant::now();
        while flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
            if started.elapsed() > LOCK_GRACE {
                return Err(StoreError::Locked(dir.to_path_buf()));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let file = dir.join(format!("{name}.json"));
        let state = match fs::read(&file) {
            Ok(bytes) => Some(
                serde_json::from_slice(&bytes)
                    .map_err(|e| StoreError::Corrupt(format!("{}: {e}", file.display())))?,
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // A leftover temporary file is a write that never renamed. It holds nothing
        // the state file does not.
        let _ = fs::remove_file(dir.join(format!("{name}.json.tmp")));
        Ok((
            Store {
                dir: dir.to_path_buf(),
                file,
                _lock: lock,
                fail_writes: AtomicBool::new(false),
                fail_next: std::sync::atomic::AtomicU32::new(0),
            },
            state,
        ))
    }

    /// Replace the state durably. On `Err` the previous state is still the stored one.
    pub fn write<T: Serialize>(&self, state: &T) -> Result<(), StoreError> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(StoreError::Io(io::Error::other(
                "write refused (test hook)",
            )));
        }
        if self
            .fail_next
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(StoreError::Io(io::Error::other(
                "write refused once (test hook)",
            )));
        }
        let bytes = serde_json::to_vec(state).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        let tmp = self.file.with_extension("json.tmp");
        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.file)?;
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    /// Make every later write fail (true) or succeed (false). For tests of the
    /// refusal that a failed write must cause.
    pub fn set_write_failure(&self, on: bool) {
        self.fail_writes.store(on, Ordering::SeqCst);
    }

    /// Make the next `n` writes fail, then let writes succeed again.
    pub fn fail_next_writes(&self, n: u32) {
        self.fail_next.store(n, Ordering::SeqCst);
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}
