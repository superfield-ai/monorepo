//! One writer at a time, for one plan store.
//!
//! [`hold`] has exactly one caller — [`super::save`] — and the span it covers
//! is the whole of `attempt`: the bootstrap, the conflict scan, the projection
//! onto disk, the sidecar merge and the commit. Everything the module header
//! calls a residual lives inside that span, and every one of them is a
//! check-then-act that only mutual exclusion can close.
//!
//! Just as deliberately, nothing *above* `save` locks. `load` takes nothing,
//! and no command wraps a lock around itself. `forgectl shell` and `workctl loop`
//! hold a `Database` open for minutes at a time while spawning `forgectl` children
//! against the same store, so a lock held from load to save would be a parent
//! waiting out the timeout against its own child, every time — the deadlock
//! being bought with the guarantee, at the exact call sites the guarantee
//! exists for.
//!
//! # The primitive
//!
//! `flock(2)`, reached through `File::try_lock` (stable since 1.89) in a
//! deadline poll loop. Three properties of it are load bearing.
//!
//! **The kernel owns the release.** An `flock` is dropped when the last file
//! descriptor on the open file description closes, which the kernel does on
//! exit, on panic, on `SIGKILL` and on an OOM kill alike. That is the whole of
//! this feature's crash story, and it is why there is no stale-lock recovery
//! code here and must not be any: a pid-liveness check that decides somebody
//! else's lock is stale and breaks it is not recovery, it is two writers
//! inside the window, arrived at by a longer route.
//!
//! **`try_lock` rather than `lock`.** The blocking `File::lock` waits for ever
//! with no way to bound it, which is the opposite of what a caller needs — a
//! second process must *wait*, but a wedged one must be reported rather than
//! joined. The poll loop is what turns "wait" into "wait until [`WAIT_LIMIT`],
//! then say who is ahead of you".
//!
//! **No new dependency.** `flock` through the standard library, `/proc` for
//! the holder's identity. This crate has five direct third-party
//! dependencies and the rest of this module already answers process questions
//! the same way (see `super::process_is_alive`).
//!
//! # Where the file sits
//!
//! `<store>.write-lock`, a **sibling** of the store, built the way `workctl`
//! builds `<store>.supervisor.pid`. Not inside the store, which is a git
//! checkout whose cleanliness is asserted by tests and read by humans; and not
//! under `<store>.git/forgectl/` either, however natural that looks, because a
//! lock has to be taken *before* `save` learns whether the store may be
//! written at all. Creating the sidecar directory first would put a bare
//! repository on disk for a path that `refuse_an_occupied_store_path` is about
//! to refuse, on the grounds that it belongs to somebody else. A sibling's
//! parent directory is one a store on this path needs anyway.
//!
//! # It is advisory, and only against ourselves
//!
//! `flock` excludes processes that ask for it. Every `forgectl` and `workctl`
//! build that has this code asks; a human's editor, a `git -C <store> commit`
//! typed by hand, and an older forgectl on the same machine do not. So this
//! narrows what the guards in the module header have to survive — it does not
//! retire one of them.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::paths;

/// The longest a save waits for the writer ahead of it before it stops waiting
/// and reports.
///
/// Nothing is *timed* by this: a waiter is released the instant the process
/// ahead of it drops its guard, and this only decides how long a wait that
/// will never end is allowed to look like one that has not ended yet. So it is
/// set by the worst honest queue rather than by the typical save, which is
/// under a fifth of a second: `workctl loop` fans out ten `forgectl` children at
/// once, each of them running git, on a machine that may be running the test
/// suite in three worktrees at the same time. A minute is far past any of
/// that and far short of a human deciding the tool has hung.
const WAIT_LIMIT: Duration = Duration::from_secs(60);

/// The first gap between two attempts on the lock, and the longest one.
///
/// The loop starts at the short end and doubles, because the two shapes it has
/// to serve pull in opposite directions: a sidecar-only save is over in a
/// millisecond and a waiter that slept for fifty would spend most of its life
/// asleep behind one, while a save that is committing takes long enough that
/// polling it at millisecond granularity is just spinning. Doubling gets both
/// without a knob.
const FIRST_POLL: Duration = Duration::from_millis(1);
const LONGEST_POLL: Duration = Duration::from_millis(50);

/// `EOPNOTSUPP` and `ENOLCK` as Linux numbers them — the only two answers from
/// `flock` that mean "this filesystem does not do locking" rather than "this
/// store is broken". See [`filesystem_cannot_lock`].
const EOPNOTSUPP: i32 = 95;
const ENOLCK: i32 = 37;

/// Test-only override of [`WAIT_LIMIT`], in milliseconds; `0` means none.
///
/// A test that wants to see the *timeout* has to hold the lock for the whole
/// of it, and a minute of that in a suite this size is not a test anybody
/// keeps. Compiled only into the test build, so no release binary has a way
/// to shorten the wait and turn a queue into a refusal.
///
/// `tests-never-mutate-process-env`: this was the environment variable
/// `FORGECTL_TEST_LOCK_WAIT_MS`, set with `std::env::set_var` while other test
/// threads read the environment — undefined behaviour. Every reader is in this
/// process (the test build's own [`wait_limit`]), so an atomic carries it.
#[cfg(test)]
static TEST_WAIT_LIMIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Shorten [`WAIT_LIMIT`] for the length of one test, and put the previous
/// setting back on the way out.
///
/// RAII rather than a set/reset pair: a panic between the two leaks the
/// override into every test that runs after it in this binary, and what leaks
/// here is a *timeout* — so the symptom would be some unrelated test's save
/// refusing a queue it should have waited out, in a run where the test that
/// set it had already been reported as the failure.
///
/// It lives beside the value it overrides rather than beside the tests that
/// use it because two modules use it — this one's tests and `super`'s — and a
/// copy each is one copy too many. Every user takes
/// [`super::test_support::lock_process_env`] as well: the override is
/// process-wide and `cargo test` runs a binary's tests on several threads, so
/// a test reading the wait while another shortens it would see the wrong one.
#[cfg(test)]
pub(crate) struct LockWait(u64);

#[cfg(test)]
impl LockWait {
    pub(crate) fn of(millis: u64) -> Self {
        LockWait(TEST_WAIT_LIMIT_MS.swap(millis, std::sync::atomic::Ordering::SeqCst))
    }
}

#[cfg(test)]
impl Drop for LockWait {
    fn drop(&mut self) {
        TEST_WAIT_LIMIT_MS.store(self.0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Why a save could not take the store's write lock, and which of the two
/// dispositions in [`super::SaveOutcome`] that is.
///
/// The split is made here rather than reconstructed from the message by the
/// caller, for the reason every other refusal in this module is: the place
/// that knows *why* is the only place that can classify honestly.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// Somebody else is writing this store and still was when the wait ran
    /// out. Nothing is wrong; the same command run again is the whole fix.
    Busy(String),
    /// The lock file could not be opened, or `flock` failed for a reason that
    /// is not "this filesystem has no locks". Re-running does the same nothing
    /// again until a human deals with it.
    Broken(String),
}

/// A held write lock, released when this is dropped.
///
/// There is nothing to call on it. It exists to tie the lock's lifetime to a
/// scope, so that every path out of a save — the returns, the `?`s and a panic
/// — releases it without anybody having to remember to.
pub(crate) struct PlanLock {
    /// The open file whose descriptor *is* the lock, and the key this thread
    /// registered under, or `None` when there is nothing of ours to release:
    /// a re-entrant guard, or a filesystem that could not lock at all.
    held: Option<(File, PathBuf)>,
}

impl Drop for PlanLock {
    fn drop(&mut self) {
        if let Some((file, key)) = self.held.take() {
            HELD.with(|held| held.borrow_mut().retain(|other| other != &key));
            // Closing the file would release the lock on its own; unlocking
            // first says so at the point it happens rather than leaving the
            // release to be inferred from a drop.
            let _ = file.unlock();
        }
    }
}

thread_local! {
    /// The store locks this thread is inside, by canonical lock path.
    ///
    /// Re-entrancy is not hypothetical and it is not safe to leave to luck: a
    /// second `flock` on a *second* descriptor conflicts with the first even
    /// within one process, so a caller that already holds a store's guard and
    /// calls `save` would queue behind itself and then be told, after a
    /// minute, that the process holding the lock is itself. Nothing nested
    /// calls `save` today, and this is what keeps that from being a rule
    /// someone has to know: a thread that already holds the lock is handed a
    /// guard that releases nothing, so the outermost holder still owns the
    /// release.
    ///
    /// Per thread, not per process, and that distinction is the whole
    /// correctness of it. Two *threads* of one process saving one store must
    /// genuinely serialise, and they do — each has its own registration, so
    /// the second one waits on the `flock` exactly as a second process would.
    static HELD: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Take the write lock for `store`, waiting up to [`WAIT_LIMIT`] for whoever
/// has it.
pub(crate) fn hold(store: &Path) -> Result<PlanLock, Refusal> {
    let path = paths::write_lock_path(store);
    let file = open(&path)?;

    // Canonical, so that two spellings of one store — a relative `--db` and
    // the absolute path a subprocess is handed — register as the one lock they
    // actually are. Safe to unwrap the fallback: the file was just opened, so
    // there is something there to canonicalise.
    let key = std::fs::canonicalize(&path).unwrap_or(path.clone());
    if HELD.with(|held| held.borrow().iter().any(|other| other == &key)) {
        return Ok(PlanLock { held: None });
    }

    let limit = wait_limit();
    let deadline = Instant::now() + limit;
    let mut gap = FIRST_POLL;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) if filesystem_cannot_lock(&e) => {
                // The one degrade there is, and it is this narrow on purpose.
                // Carrying on unlocked removes mutual exclusion for every
                // process that *is* locking this store correctly, so it may
                // only happen where locking is impossible for everyone —
                // an NFS mount with no lock daemon, a FUSE filesystem that
                // implements no locking — and never as a way past a store
                // whose permissions or disk are the real problem.
                eprintln!(
                    "forgectl: {} cannot be locked on this filesystem ({e}), so this save \
                     is running without exclusion from other forgectl processes. \
                     Concurrent writers fall back to the per-entity conflict checks, \
                     which refuse a lost update rather than preventing one.",
                    path.display()
                );
                return Ok(PlanLock { held: None });
            }
            Err(TryLockError::Error(e)) => {
                return Err(Refusal::Broken(format!(
                    "could not lock {}: {e}. The plan store cannot be written safely \
                     until that is dealt with, and running this command again will not \
                     change it.",
                    path.display()
                )))
            }
        }
        if Instant::now() >= deadline {
            return Err(Refusal::Busy(busy_message(store, &path, &file, limit)));
        }
        std::thread::sleep(gap);
        gap = (gap * 2).min(LONGEST_POLL);
    }

    // Best effort, and it has to be: the lock is held and the save is safe
    // whether or not anybody can ever be told whose it is. A record that
    // cannot be written costs the *next* waiter a name in its message and
    // nothing else.
    let _ = file.write_all_at(record().as_bytes(), 0);

    HELD.with(|held| held.borrow_mut().push(key.clone()));
    Ok(PlanLock {
        held: Some((file, key)),
    })
}

/// Open the lock file, creating it and its parent directory if this is the
/// first save this store has ever seen.
///
/// The directory is the store's own parent, which is the directory
/// `bootstrap` would create a moment later anyway — so nothing exists after
/// this that a save into a fresh path was not going to create regardless. What
/// is deliberately *not* created is the store directory or its bare repo:
/// `refuse_an_occupied_store_path` runs later and has to see the path exactly
/// as the user left it.
fn open(path: &Path) -> Result<File, Refusal> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.is_dir() {
            std::fs::create_dir_all(parent).map_err(|e| {
                Refusal::Broken(format!("could not create {}: {e}", parent.display()))
            })?;
        }
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| {
            Refusal::Broken(format!(
                "could not open the plan store's write lock at {}: {e}. Every command \
                 that writes this store takes that lock first, so nothing has been \
                 changed and re-running will not help until the path is writable.",
                path.display()
            ))
        })
}

/// Whether an `flock` error means the filesystem has no locking at all, as
/// opposed to this particular store being unusable.
///
/// Two errno values and one `ErrorKind`, and nothing wider: every other error
/// — a descriptor problem, an interrupted call the standard library did not
/// retry, anything a future kernel invents — is treated as a fault of the
/// store, because degrading to no lock on a guess is how one broken mount
/// takes mutual exclusion away from every correctly-locking process on the
/// same store.
fn filesystem_cannot_lock(e: &std::io::Error) -> bool {
    e.kind() == ErrorKind::Unsupported
        || matches!(e.raw_os_error(), Some(EOPNOTSUPP) | Some(ENOLCK))
}

/// How long to wait, honouring the test override.
fn wait_limit() -> Duration {
    #[cfg(test)]
    {
        let ms = TEST_WAIT_LIMIT_MS.load(std::sync::atomic::Ordering::SeqCst);
        if ms != 0 {
            return Duration::from_millis(ms);
        }
    }
    WAIT_LIMIT
}

/// What a waiter that ran out of patience tells its caller.
fn busy_message(store: &Path, path: &Path, file: &File, limit: Duration) -> String {
    format!(
        "another forgectl or workctl process has been writing the plan store at {} for \
         longer than {}s, and this command waited for it rather than writing over it. {} \
         Nothing has been changed — re-run this command.",
        store.display(),
        limit.as_secs_f32(),
        match holder(file) {
            Some(who) => format!("The lock at {} is held by {who}.", path.display()),
            // Not "nobody holds it": somebody does, or the wait would have
            // ended. What is missing is a *record* naming a process that is
            // still running, and the window that produces one is narrow but
            // real — `record()` is written after the `flock` succeeds and is
            // deliberately best effort, so a waiter can read the file in
            // between and find it empty (the first save this store has ever
            // had), or find the *previous* holder's record whose start time no
            // longer matches, or find nothing because the write itself failed
            // on a full disk. Deliberately not blamed on an older forgectl: an
            // older build has no lock code at all, so it never holds this and
            // never leaves a record here to be missing.
            None => format!(
                "The process holding {} could not be identified from the record beside it.",
                path.display()
            ),
        }
    )
}

// --- Who holds it ---

/// The fixed width of the record a holder writes into its own lock file.
///
/// Fixed, and written in one `write_all_at` at offset zero, because the reader
/// is a *concurrent* process with no lock of its own to take: the obvious
/// `set_len(0)` followed by a write leaves a window in which the file is empty
/// or half a record long, and a reader landing in it reports nobody rather
/// than the process that is plainly there. A same-width overwrite has no such
/// window to land in, and a short read is then evidence of a record that was
/// never written rather than of one being replaced.
const RECORD: usize = 64;

/// What this process writes into the lock file when it takes the lock.
///
/// A pid **and** the start time the kernel gives that pid, for the reason
/// `workctl`'s `SupervisorPids` carries the same pair: a pid on its own is a
/// number the OS reuses, and a record nothing clears on release keeps naming
/// its writer long after that writer has finished. Only the two together
/// identify a process, so only the two together are ever reported.
fn record() -> String {
    let started = match stat_of(std::process::id()) {
        Some((_, started)) => started,
        // The reader compares this against what `/proc` says now and will
        // never match a real start time, so an unidentifiable holder stays
        // unidentified rather than being asserted from a pid alone.
        None => "unknown".to_string(),
    };
    let body = format!(
        "forgectl write-lock pid={} start={started}",
        std::process::id()
    );
    debug_assert!(body.len() < RECORD, "the holder record must be fixed width");
    format!("{body:<width$}\n", width = RECORD - 1)
}

/// The process named by the record in `file`, if it is both still running and
/// still the same process the record was written by.
fn holder(file: &File) -> Option<String> {
    let mut bytes = [0u8; RECORD];
    let read = file.read_at(&mut bytes, 0).ok()?;
    let text = String::from_utf8_lossy(&bytes[..read]);

    let mut pid = None;
    let mut recorded = None;
    for field in text.split_whitespace() {
        if let Some(value) = field.strip_prefix("pid=") {
            pid = value.parse::<u32>().ok();
        }
        if let Some(value) = field.strip_prefix("start=") {
            recorded = Some(value.to_string());
        }
    }
    let (pid, recorded) = (pid?, recorded?);

    let (command, started) = stat_of(pid)?;
    (started == recorded).then(|| format!("pid {pid} ({command})"))
}

/// A live pid's command name and start time, from `/proc/<pid>/stat`.
///
/// The start time is field 22, taken as the opaque identity token it is for
/// this purpose rather than converted into a wall-clock time: it is only ever
/// compared for equality against what the same file said when the record was
/// written. `/proc` answers both without a `libc` dependency, which is how
/// every other process question in this crate is answered.
///
/// The parse starts from the *last* `)` rather than splitting on whitespace,
/// because field 2 is the executable's name in parentheses and a program is
/// free to have spaces and brackets in it. After that closing bracket the
/// fields line up: the first one is field 3, so field 22 is nineteen along.
fn stat_of(pid: u32) -> Option<(String, String)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let command = text.get(open + 1..close)?.to_string();
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    Some((command, (*fields.get(19)?).to_string()))
}

#[cfg(test)]
mod tests {
    include!("tests/lock.rs");
}
