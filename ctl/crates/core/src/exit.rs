//! What a command did, and the exit code it owes its caller.
//!
//! Both binaries are driven by other programs far more often than by a human:
//! `workctl` shells out to `forgectl` across six subprocess boundaries, the
//! supervisor restarts a vendor loop on what it thinks it sees, and the
//! Claude Code plugin's command files and hooks branch on what they get back.
//! For all of those the exit status is the whole of the report — nobody parses
//! prose — so a command that refused to do the thing it was asked to do and
//! then exited 0 is not merely untidy, it is a lie that the next step in the
//! chain acts on. A refused merge reported as success is how a correct refusal
//! becomes a bad merge downstream.
//!
//! # The table
//!
//! | Code | Meaning |
//! |------|---------|
//! | 0 | The command did what it was asked, **or** answered the question it was asked — including when the answer is "no". |
//! | 1 | [`EXIT_FAILED`] — the command tried and the operation failed unexpectedly: git refused, a subprocess died, a file would not open. |
//! | 2 | [`EXIT_USAGE`] — the tool could not start: unparseable arguments or configuration. Nothing was read and nothing was written. |
//! | 3 | [`EXIT_CAPABILITY`] — flowd's gate policy refused a gate-family command (`set-ci`, `merge-feature`, `import`, ...). Nothing in forgectl gates plan edits. |
//! | 4 | [`EXIT_SAVE_REFUSED`] — the work happened in memory and the store refused the write. Running the same command again is the fix. |
//! | 5 | [`EXIT_SAVE_FAILED`] — the work happened in memory and the write failed. Running it again will not help. |
//! | 6 | [`EXIT_REFUSED`] — the command started, checked, and correctly refused. A precondition was not met and **nothing was done**. |
//! | 7 | [`EXIT_BUILD_REPLACED`] — a resident loop found that the build it is running is no longer the build installed at its own path. It stopped dispatching and exited so a supervisor can restart it on the new one. |
//! | 128 | [`EXIT_NOT_APPLICABLE`] — the question does not apply here: no plan store, or not a git repository. |
//!
//! # The three lines that matter
//!
//! - **Refused (6) versus failed (1).** 6 says the tool is fine, the world is
//!   fine, and the answer is no: the feature is not merge-ready, the id is not
//!   in the plan, the trunk has uncommitted work. Re-running changes nothing
//!   until the caller changes something. 1 says something went wrong that
//!   neither the tool nor the caller predicted, and a human has to look.
//!   Scripts want the split because 6 is a normal branch in a workflow and 1
//!   is an incident.
//! - **Refused (6) versus could-not-start (2 and 3).** 2 and 3 fire before the
//!   command runs at all, so they say nothing about the plan. 6 is a verdict
//!   about the plan. An argument the *command* validates rather than clap —
//!   `archive-status --month bogus`, a risk outside 1-10, an unknown
//!   `--completion` — is therefore 6 and not 2: the process started, the
//!   store loaded, and the command looked at what it was given and said no.
//! - **Refused (6) versus a negative answer (0).** A command whose job is to
//!   *do* something exits non-zero when it did not do it. A command whose job
//!   is to *answer* something exits 0 when it answered, however unwelcome the
//!   answer: `check-merge-ready` on a feature that is not ready has done its
//!   job perfectly. Naming an entity the plan does not contain is the one case
//!   where an inspection command still refuses (6), because then it did not
//!   answer — there was nothing to look at.
//!
//! # What a supervisor does with a refusal
//!
//! The split above is only worth having if the code that restarts things
//! honours it. `forge-supervisor` therefore treats [`EXIT_REFUSED`] as a
//! stopping answer rather than a crash: restarting a process that refused
//! spends a restart budget on a condition the module doc says re-running will
//! not change, and then reports the refusal as "failed N times in a row". A
//! loop that is meant to outlive the condition — `auto-loop --max 0`, the
//! supervisor's own default vendor — keeps polling in its own process
//! instead, where the next iteration can actually notice the world changed.
//!
//! # Two deliberate asymmetries
//!
//! - **A push that fails after the work already landed is not that command's
//!   failure.** `merge-feature` and `capture --push` both exit 0 with the
//!   push reported on stdout: the merge, or the commit, already happened
//!   locally and has to stay happened whatever the network did. `backup`
//!   exits 1 for the same event, because pushing is the whole of its job and
//!   `forgectl backup` is itself the retry.
//! - **`check-clean` and `tree-status` predate this table** and keep the codes
//!   their callers already match on: 1 for a dirty trunk, 128 for "not
//!   forge-managed". A dirty trunk is a refusal in spirit, but
//!   `plugins/forgectl/scripts/trunk-clean-check.sh` matches 1 exactly
//!   and blocks the session on it, so renumbering it would silently unblock
//!   the hook it exists to drive. Both answer 128 for the three states in
//!   which the question does not apply — not a git repository, a linked
//!   worktree, or a HEAD that is not on the trunk — because "clean" and "not
//!   looked at" are the two answers a caller must never confuse.

pub use crate::plan::{EXIT_SAVE_FAILED, EXIT_SAVE_REFUSED};

/// The operation was attempted and failed in a way nobody predicted.
pub const EXIT_FAILED: i32 = 1;

/// The invocation itself was unusable, so no operation was ever attempted.
pub const EXIT_USAGE: i32 = 2;

/// flowd's gate policy refused a gate-family command. The name predates the
/// removal of forgectl's own capability families (4 November 2026); flowd's
/// refusal is the only thing that exits 3 now.
pub const EXIT_CAPABILITY: i32 = 3;

/// The operation was correctly refused and nothing was done.
///
/// 6 rather than 1 because "the plan says no" and "something broke" are
/// different events to every caller that branches on them, and rather than a
/// number below it because 1 through 5 and 128 are all spoken for — see the
/// module documentation for the whole table, and [`EXIT_SAVE_REFUSED`] for the
/// argument that established the numbering.
pub const EXIT_REFUSED: i32 = 6;

/// A resident loop is running a build that is no longer the installed one,
/// so it stopped dispatching and exited for a supervisor to restart.
///
/// Its own number rather than [`EXIT_FAILED`] because it is the one failure
/// whose fix is mechanical and whose fix is *restarting the same command*: a
/// supervisor that cannot tell this apart from a crash either spends its
/// restart budget treating a crash as a version bump, or — the defect this
/// exists for — treats a nine-hour stale runner as a healthy process. `7`
/// because 1 through 6 and 128 are all spoken for; see the module
/// documentation for the whole table.
pub const EXIT_BUILD_REPLACED: i32 = 7;

/// The question this command answers does not apply here.
pub const EXIT_NOT_APPLICABLE: i32 = 128;

/// What one dispatched command did: whether it changed the database, and what
/// the process owes its caller as an exit status.
///
/// This replaced a bare `bool` that meant "the database is dirty, save it".
/// The bool was never a success channel and was repeatedly read as one, which
/// is the whole defect this type exists to close: a refusal returned `false`
/// and a merge whose push failed returned `true`, so the two values did not
/// even correlate with whether the command had worked.
///
/// Modelled on [`crate::plan::SaveOutcome`] and on `forgectl`'s own
/// `BackupReport`: an outcome value that carries its own exit code, computed
/// where the facts are and rendered by whoever is holding it. Carrying the
/// code rather than calling `std::process::exit` from inside a command arm is
/// what lets `forgectl shell` survive a refusal — an arm that exits takes the
/// interactive session down with it, and any mutation it had not yet saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "an outcome that is dropped is a save that never happens or a failure nobody hears about"]
pub struct CommandOutcome {
    dirty: bool,
    code: i32,
}

impl CommandOutcome {
    /// The command did its job and left the database alone.
    pub fn ok() -> Self {
        CommandOutcome {
            dirty: false,
            code: 0,
        }
    }

    /// The command did its job and changed the database, which must be saved.
    pub fn changed() -> Self {
        CommandOutcome {
            dirty: true,
            code: 0,
        }
    }

    /// The command checked, refused, and changed nothing.
    pub fn refused() -> Self {
        CommandOutcome {
            dirty: false,
            code: EXIT_REFUSED,
        }
    }

    /// The command tried and the operation failed.
    pub fn failed() -> Self {
        CommandOutcome {
            dirty: false,
            code: EXIT_FAILED,
        }
    }

    /// An outcome carrying a code some other type already decided — a
    /// `BackupReport`, or a command whose number its callers already match on.
    pub fn with_code(code: i32) -> Self {
        CommandOutcome { dirty: false, code }
    }

    /// The same outcome, but the database was changed and must be saved.
    ///
    /// Failure and dirtiness are independent: a command that retried CI for
    /// four features and could not run it for the fifth both changed the plan
    /// and did not do all of what it was asked.
    pub fn and_changed(self) -> Self {
        CommandOutcome {
            dirty: true,
            ..self
        }
    }

    /// Bridge for a helper that still answers the old "is it dirty" question
    /// and has no way to fail.
    pub fn from_dirty(dirty: bool) -> Self {
        CommandOutcome { dirty, code: 0 }
    }

    /// Both outcomes, as one: anything either of them changed still needs
    /// saving, and the first failure is the one reported.
    ///
    /// The first rather than the worst, because a later code is usually a
    /// consequence of the earlier one — a tick that refused on a dirty trunk
    /// and then failed to sync is a story that starts at the refusal.
    pub fn then(self, next: Self) -> Self {
        CommandOutcome {
            dirty: self.dirty || next.dirty,
            code: if self.code == 0 { next.code } else { self.code },
        }
    }

    /// Whether the database holds changes that are not on disk yet.
    pub fn is_dirty(self) -> bool {
        self.dirty
    }

    /// The status the process owes its caller, `0` when all went well.
    pub fn exit_code(self) -> i32 {
        self.code
    }

    /// Whether the command did what it was asked.
    pub fn succeeded(self) -> bool {
        self.code == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_codes_are_all_distinct() {
        let codes = [
            EXIT_FAILED,
            EXIT_USAGE,
            EXIT_CAPABILITY,
            EXIT_SAVE_REFUSED,
            EXIT_SAVE_FAILED,
            EXIT_REFUSED,
            EXIT_BUILD_REPLACED,
            EXIT_NOT_APPLICABLE,
        ];
        let mut seen = codes.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), codes.len(), "two meanings share one exit code");
        assert!(
            !codes.contains(&0),
            "0 is success and cannot mean anything else"
        );
    }

    #[test]
    fn a_refusal_reports_a_non_zero_status_and_saves_nothing() {
        let refused = CommandOutcome::refused();
        assert!(!refused.succeeded());
        assert_eq!(refused.exit_code(), EXIT_REFUSED);
        assert!(!refused.is_dirty());
    }

    #[test]
    fn work_that_landed_before_a_failure_is_still_saved() {
        let partial = CommandOutcome::failed().and_changed();
        assert!(partial.is_dirty(), "the mutation must not be thrown away");
        assert_eq!(partial.exit_code(), EXIT_FAILED);
    }

    #[test]
    fn folding_outcomes_keeps_the_first_failure_and_any_dirt() {
        let run = CommandOutcome::changed()
            .then(CommandOutcome::refused())
            .then(CommandOutcome::failed());
        assert!(run.is_dirty());
        assert_eq!(
            run.exit_code(),
            EXIT_REFUSED,
            "the refusal came first and explains the rest"
        );
        assert!(CommandOutcome::ok().then(CommandOutcome::ok()).succeeded());
    }
}
