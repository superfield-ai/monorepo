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

/// Test-only override of [`WAIT_LIMIT`], in milliseconds.
///
/// A test that wants to see the *timeout* has to hold the lock for the whole
/// of it, and a minute of that in a suite this size is not a test anybody
/// keeps. Read only from the test build, so no release binary has a way to
/// shorten the wait and turn a queue into a refusal.
#[cfg(test)]
pub(crate) const TEST_WAIT_LIMIT: &str = "FORGECTL_TEST_LOCK_WAIT_MS";

/// Shorten [`WAIT_LIMIT`] for the length of one test, and put the previous
/// setting back on the way out.
///
/// RAII rather than a `set_var`/`remove_var` pair for the reason
/// `GlobalConfig` is: a panic between the two leaks the variable into every
/// test that runs after it in this binary, and what leaks here is a *timeout*
/// — so the symptom would be some unrelated test's save refusing a queue it
/// should have waited out, in a run where the test that set it had already
/// been reported as the failure.
///
/// It lives beside the variable it overrides rather than beside the tests that
/// use it because two modules use it — this one's tests and `super`'s — and a
/// copy each is one copy too many. Every user takes
/// [`super::test_support::lock_process_env`] as well: the variable is
/// process-wide and `cargo test` runs a binary's tests on several threads, so
/// a test reading the wait while another sets it is the same shared-environment
/// hazard the directory and `GIT_CONFIG_GLOBAL` already have that guard for.
#[cfg(test)]
pub(crate) struct LockWait(Option<std::ffi::OsString>);

#[cfg(test)]
impl LockWait {
    pub(crate) fn of(millis: u64) -> Self {
        let previous = std::env::var_os(TEST_WAIT_LIMIT);
        std::env::set_var(TEST_WAIT_LIMIT, millis.to_string());
        LockWait(previous)
    }
}

#[cfg(test)]
impl Drop for LockWait {
    fn drop(&mut self) {
        match self.0.take() {
            Some(previous) => std::env::set_var(TEST_WAIT_LIMIT, previous),
            None => std::env::remove_var(TEST_WAIT_LIMIT),
        }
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
    if let Some(ms) = std::env::var(TEST_WAIT_LIMIT)
        .ok()
        .and_then(|text| text.parse().ok())
    {
        return Duration::from_millis(ms);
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
    use super::*;

    use super::super::test_support::lock_process_env;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(super::super::test_support::scratch_name(&format!(
            "forgectl-lock-{name}"
        )));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// The record a holder writes must name that holder back.
    #[test]
    fn a_live_holders_record_names_it() {
        // `hold` reads the process environment for the wait override, and the
        // tests in `super` set it from other threads of this same binary.
        let _guard = lock_process_env();
        let root = scratch("record");
        let store = root.join("proj.plan");
        let guard = hold(&store).expect("an unheld store must lock");

        let file = File::open(paths::write_lock_path(&store)).expect("the lock file must be there");
        let who = holder(&file).expect("the holder is this very process and must be identifiable");
        assert!(
            who.contains(&format!("pid {}", std::process::id())),
            "the record named somebody else: {who}"
        );

        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A record whose start time does not match the process now wearing that
    /// pid must name nobody.
    ///
    /// This is the recycled-pid case, forced rather than waited for: the pid
    /// in the record is this process, which is unarguably alive, and only the
    /// start time says the record was written by something else. A holder
    /// check built on liveness alone reports this process as the writer; the
    /// pair rejects it, which is the whole reason the pair is recorded.
    #[test]
    fn a_record_whose_start_time_has_moved_on_names_nobody() {
        let root = scratch("recycled-pid");
        let path = root.join("proj.plan.write-lock");
        let body = format!("forgectl write-lock pid={} start=1", std::process::id());
        std::fs::write(&path, format!("{body:<width$}\n", width = RECORD - 1)).unwrap();

        let file = File::open(&path).expect("the lock file must be readable");
        assert!(
            holder(&file).is_none(),
            "a pid whose start time disagrees is not the process that wrote the record"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An empty lock file — the whole of what an older forgectl leaves behind
    /// — is not read as a holder.
    #[test]
    fn a_lock_file_with_no_record_names_nobody() {
        let root = scratch("no-record");
        let path = root.join("proj.plan.write-lock");
        std::fs::write(&path, "").unwrap();

        let file = File::open(&path).expect("the lock file must be readable");
        assert!(holder(&file).is_none(), "there is nothing there to name");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Only the two errno values that mean "no locking here" may degrade.
    ///
    /// Pinned as a test because the cost of getting it wrong is invisible: a
    /// wider match turns a permission problem or a full disk into a save that
    /// runs with no mutual exclusion and says so in one line nobody reads.
    #[test]
    fn only_a_filesystem_without_locks_may_degrade() {
        use std::io::Error;
        for unlockable in [EOPNOTSUPP, ENOLCK] {
            assert!(filesystem_cannot_lock(&Error::from_raw_os_error(
                unlockable
            )));
        }
        // EPERM, EIO, EACCES, ENOSPC.
        for fault in [1, 5, 13, 28] {
            assert!(
                !filesystem_cannot_lock(&Error::from_raw_os_error(fault)),
                "errno {fault} is a broken store, not a filesystem without locks"
            );
        }
    }

    /// The sentence a waiter falls back to when the record names nobody is
    /// reachable, and this is the state that reaches it.
    ///
    /// An empty lock file is not a contrivance: `open` creates it, the holder
    /// takes the `flock`, and only then writes its record — so a waiter that
    /// polls in between reads exactly this. Pinned because the alternative to
    /// having the arm is asserting a pid nothing has confirmed, which is the
    /// one thing a "who is ahead of you" message must never do.
    #[test]
    fn a_waiter_that_cannot_name_the_holder_says_so_rather_than_guessing() {
        let root = scratch("unnamed-holder");
        let store = root.join("proj.plan");
        let path = paths::write_lock_path(&store);
        std::fs::write(&path, "").unwrap();

        let file = File::open(&path).expect("the lock file must be readable");
        let said = busy_message(&store, &path, &file, Duration::from_secs(60));
        assert!(
            said.contains("could not be identified"),
            "a waiter with no record to read must say so: {said}"
        );
        assert!(
            said.contains("re-run this command"),
            "and still owe the caller the remedy: {said}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A thread that already holds a store's lock may take it again.
    ///
    /// Not a hypothetical politeness: `flock` conflicts between two
    /// descriptors of one process exactly as it does between two processes, so
    /// without the registration this call would queue behind itself for the
    /// whole of [`WAIT_LIMIT`] and then report that the process in its way is
    /// the one asking.
    #[test]
    fn a_thread_that_holds_the_lock_can_take_it_again() {
        let _guard = lock_process_env();
        // Shortened so that losing the registration is a refusal in a quarter
        // of a second rather than a test binary that sits out the real minute
        // and has to be killed.
        let _wait = LockWait::of(250);
        let root = scratch("reentrant");
        let store = root.join("proj.plan");
        let outer = hold(&store).expect("an unheld store must lock");
        let inner = hold(&store).expect("a re-entrant take must not queue behind itself");

        // The inner guard owns no release, so the outer one is still the
        // holder after it goes.
        drop(inner);
        assert!(
            File::open(paths::write_lock_path(&store))
                .expect("the lock file must be there")
                .try_lock()
                .is_err(),
            "dropping the re-entrant guard released a lock it never took"
        );

        drop(outer);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The lock file is a sibling of the store, and taking it creates neither
    /// the store nor its bare repository.
    ///
    /// The design this replaced put the lock under `<store>.git/forgectl/`,
    /// which meant a save had to `create_dir_all` a bare repository's
    /// directory before it was allowed to find out whether the store path was
    /// somebody else's — leaving a repository behind on a path forgectl had
    /// just refused to touch.
    #[test]
    fn taking_the_lock_creates_nothing_the_store_does_not_already_have() {
        let _guard = lock_process_env();
        let root = scratch("sibling");
        let store = root.join("proj.plan");
        let guard = hold(&store).expect("an unheld store must lock");

        assert!(
            root.join("proj.plan.write-lock").is_file(),
            "the lock must be a sibling of the store, at <store>.write-lock"
        );
        assert!(!store.exists(), "the store directory was created early");
        assert!(
            !paths::bare_dir(&store).exists(),
            "a bare repository was created before the save could refuse the path"
        );

        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }
}
