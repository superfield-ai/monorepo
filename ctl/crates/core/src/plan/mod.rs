//! The plan store: the ledger as a directory of YAML files under its own git
//! repository, rather than one opaque binary blob.
//!
//! `Database::load` and `Database::save` keep their signatures and delegate
//! here, so nothing above `crates/core/src/db.rs` knows the store changed.
//!
//! Submodules land one per implementation step; only the ones whose files
//! exist are declared, so the tree always compiles.
//!
//! # Concurrency: what a save guarantees, and exactly what it does not
//!
//! Several `forgectl` and `workctl` processes write one store at the same time as
//! a matter of course — `workctl loop` drives a handful of `forgectl` children,
//! agents run in parallel worktrees, and a sync fans out — so this is not a
//! corner case to be waved at. Two things answer it, and they answer different
//! halves.
//!
//! [`save`] holds an `flock` on `<store>.write-lock` across the whole of its
//! work, so **two forgectl processes do not overlap inside one store at all**:
//! the second waits for the first and then runs against what the first left
//! behind. See [`lock`] for the shape of that, and for what it deliberately
//! does not cover: no read path takes it, and nothing holds it from a load
//! through to the save that follows.
//!
//! That lock is **advisory**, and everything below is why the guards it sits
//! on top of are still here rather than retired by it. `flock` excludes the
//! processes that ask for it, which is every build of `forgectl` and `workctl`
//! carrying this code — and *nothing else*. The checkout is a directory a
//! human stands in: an editor writing `features/x.yaml`, a `git -C <store>
//! commit` typed by hand, and an older forgectl still on the machine are all
//! unexcluded writers of the same bytes. So [`still_as_inspected`] and the
//! sidecar read-back are not belt-and-braces on the lock, they are the only
//! thing standing between those writers and a silent overwrite.
//!
//! What is underneath rests on one decision, and every guarantee below is a
//! consequence of it: **a commit's content comes from the projection this save
//! rendered, never from the working tree.** Each written file's blob is hashed
//! out of the temporary this process wrote and nobody else can name (see
//! [`hash_staged`]) and reaches the index through `update-index --cacheinfo`,
//! so no `git add` ever reads the checkout. That one change retires a whole
//! family of failures at once, because while the commit was `git add -A --
//! <path>` every race in a shared directory was also a race in the published
//! history: a losing save committed the winner's bytes under its own subject,
//! and a winning save died outright with "pathspec did not match any files"
//! when a loser's undo removed the file between its `rename` and its stage.
//!
//! On top of that there are four guards, each closing a different window.
//!
//! 1. **Plan files, at read time.** [`Inspection::of`] re-reads every path the
//!    save means to touch and compares it against the bytes this database
//!    loaded. A path somebody else has written — or created under an id we
//!    were about to create — is *contested*: it is left alone, named in the
//!    error, and the entities nobody was contending for are still saved. This
//!    is the per-entity replacement for the old whole-store `(mtime, len)`
//!    stamp, and it is also what keeps a save from writing over a human's
//!    uncommitted edit in the checkout.
//! 2. **Plan files, at write time.** The check above is a check-then-act on
//!    its own: three concurrent `forgectl set-handoff x` processes measured out as
//!    two clean successes, two commits, two different values for one field and
//!    not a word to anybody. So [`still_as_inspected`] re-asks the same
//!    question immediately before each `rename`, with the temporary already
//!    written and flushed, and a save that has been overtaken refuses.
//! 3. **The branch, which is the arbiter.** [`record_one_commit`] publishes
//!    with an exact compare-and-swap on the tip it built on, and before every
//!    rebuild [`taken_from_us`] asks whether the branch's blob for any path
//!    this save is writing has moved since the save began. A tip that moved
//!    without touching our paths is somebody else's entity and we rebuild on
//!    it; a tip that changed a path we are writing is a genuine conflict and
//!    the save is **refused by name**, with the retryable exit code, its
//!    mutation still in the caller's hands. Nothing this save does can replace
//!    a commit that has landed, and nothing it is asked to do can be lost
//!    without somebody being told.
//! 4. **The sidecars.** `derived.json` and `local.json` are merged entry by
//!    entry against what is on disk, published with the same compare-and-swap,
//!    and then **read back**: an entry this process wrote that has since gone
//!    back to its pre-write value was taken by somebody who merged from stale
//!    bytes, and it is re-applied. See [`sidecar::write`]. This is the *only*
//!    guard a sync, a claim or any other empty-change-set save gets, because
//!    those return before guards 1 to 3 ever run.
//!
//! ## Why the disk is written before the branch
//!
//! The checkout is what every `load` reads, so the two have to be kept in
//! agreement, and the order they are written in decides what a crash and a
//! concurrent reader see. This save writes the files first and publishes the
//! commit second, which means the checkout is never *behind* the branch for a
//! path this save touched. Two things follow, and both are why the reverse
//! order — publish, then materialise the checkout from the new tip — was not
//! taken: a process killed between the two would leave a checkout reading as
//! the old value while the branch held the new one, with every later load
//! believing the checkout; and any concurrent save whose conflict check ran
//! inside that same gap would see a file still matching its baseline and
//! conclude, correctly by every test available to it, that nobody had touched
//! the entity.
//!
//! A save that stops after writing therefore owes an undo, and [`reconcile`]
//! is careful about how much of one it is entitled to. It touches only the
//! paths this save actually *published* — not the ones it merely intended,
//! which is how an undo used to revert a file the save had been refused before
//! it ever wrote it — and it decides what belongs on each of them by asking
//! the branch rather than by comparing the file against what we projected.
//! That comparison is what could not work: two agents running the same command
//! project identical bytes, so "the file still holds what I wrote" is equally
//! true of the winner's file, and 28 stores in 30 ended with the checkout
//! permanently disagreeing with `refs/heads/plan`.
//!
//! ## The residual
//!
//! Guards 2 and 4 are built out of a re-read and a `rename`, and POSIX has no
//! conditional rename, so each leaves a window of exactly one syscall: two
//! processes can both re-read, both see what they expect, and both rename.
//! Being one syscall wide is *not* the same as being rare — short processes
//! started together run the same code at the same speed and arrive at the
//! check in phase.
//!
//! What that costs is now bounded, and the bound is the point. Guard 4 answers
//! it with the read-back. For plan files, both writers go on to guard 3, where
//! the branch decides: one publishes and the other is refused by name and
//! reconciled to what the branch holds. So the surviving cost of that window
//! is a *refusal a re-run fixes*, not a lost mutation and not a checkout that
//! disagrees with its branch — which is the guarantee the whole-store stamp
//! this replaced used to give, restored at per-entity granularity.
//!
//! Two residuals are honestly still here, and the write lock keeps both of
//! them to writers it does not exclude. A save that stops for a reason of its
//! own — a full disk, an unwritable repository — while another process is
//! inside that one-syscall window on the same path can put back what it found
//! over bytes that process is about to commit; [`reconcile`] leaves the file
//! alone whenever it has evidence of a contender, but a `Failed` save with no
//! such evidence has nothing to go on. And two writers of the same *sidecar
//! entry* settle on the last one to write, which is the granularity that file
//! has always offered and is not a defect.
//!
//! **What the lock closes, and what stays open.** Between two forgectl
//! processes, that one-syscall window is gone: the second one's conflict check
//! and its `rename` are both on the far side of the first one's release, so
//! "the bytes I checked are the bytes I replace" is true rather than very
//! probable, and a save that would have been refused for losing a race is
//! simply delayed until it can win one. What the lock cannot do anything about
//! is the writer that never asked for it. A human's editor, a hand-typed `git
//! -C <store> commit`, and an older `forgectl` on the same machine still land in
//! that window, and against them the answer is the one it always was: guard 2
//! refuses rather than overwrites, guard 3 lets the branch arbitrate, and
//! guard 4 reads back what it published. The bound is unchanged for them — a
//! refusal a re-run fixes — and the lock is what makes reaching it rare.

pub mod git;
pub(crate) mod lock;
pub mod merge_driver;
pub mod note;
pub mod paths;
pub(crate) mod repair;
pub mod results;
pub mod schema;
pub mod shared;
pub mod sidecar;
pub mod yaml;

pub use note::{find_noted_commit, CommitNote};
pub(crate) use paths::is_live_checkout;
pub use paths::{bootstrap, Bootstrapped, PLAN_BRANCH};
pub use sidecar::{
    adopt_baseline, dormant_feature_ids, dormant_group_ids, load, sync_plan_from, thaw_feature,
    thaw_group, wake_feature, wake_group, Dormancy, DormantFile, StoreState,
};
pub(crate) use yaml::write_atomically;
pub use yaml::{save, SaveOutcome, EXIT_SAVE_FAILED, EXIT_SAVE_REFUSED};

#[cfg(test)]
pub(crate) use git::{
    block_until_released, rendezvous_path, PAUSE_BEFORE_COMMITTING, PAUSE_BEFORE_WRITING,
    RENDEZVOUS_TIMEOUT, TEST_PAUSE,
};

/// Public plan-store facade. The path module remains an implementation detail
/// of the store orchestration rather than being glob-re-exported here.
pub fn resolve_plan_path(explicit: Option<PathBuf>) -> PathBuf {
    paths::resolve_plan_path(explicit)
}

pub fn is_plan_checkout(root: &Path) -> bool {
    paths::is_plan_checkout(root)
}

pub fn sibling_plan_path(root: &Path) -> PathBuf {
    paths::sibling_plan_path(root)
}

pub fn bare_dir(store: &Path) -> PathBuf {
    paths::bare_dir(store)
}

pub fn write_lock_path(store: &Path) -> PathBuf {
    paths::write_lock_path(store)
}

pub fn sidecar_dir(store: &Path) -> PathBuf {
    paths::sidecar_dir(store)
}

pub fn is_managed(store: &Path) -> bool {
    paths::is_managed(store)
}

use std::path::{Path, PathBuf};

#[cfg(test)]
use crate::db::Database;
#[cfg(test)]
use crate::types::{Feature, GroupChild};
#[cfg(test)]
use git::{body_of, branch_content, reconcile, subject_of, PAUSE_INSIDE_SIDECAR};
#[cfg(test)]
use paths::{BOOTSTRAP_SUBJECT, PLAN_REF};
#[cfg(test)]
use schema::{commit_date, completion_dates, Dates};
#[cfg(test)]
use sidecar::{index, now_secs};
#[cfg(test)]
use std::collections::BTreeMap;
#[cfg(test)]
use std::io::Write;
#[cfg(test)]
use yaml::{stages_in_flight, temporary_for, Changes, Failure, Inspection, Published};
include!("test_support.rs");

#[cfg(test)]
mod tests {
    include!("tests/store.rs");
    include!("tests/bound_audits.rs");
    include!("tests/archive_and_races.rs");
    include!("tests/process_races.rs");
    include!("tests/contention.rs");
}
