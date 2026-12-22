//! Plan section 4.1: branches, commits, and the trunk rule.

use super::ci::ProtectedGreen;
use super::{Component, RepoRef, Unsupported};

// Plan: docs/prototypes/forge-prototype-plan.md §4.1 "Adds"; decision 7; §4.10 Code
// Intent: an API lists a repository's branches and the commits of one branch. A commit row holds the short
//         id and the subject line, and nothing else.
// Approach: `CommitRow` has exactly those two fields, so no later reader can leak an author, a date or a
//           tree through it. The reader would shell out to `git` in the worker, as every Platform read does,
//           or call Sharp's `log` once that verb is in a build Platform can call.
// Status: proposed scaffold; not yet implemented. Nothing implements `CodeReader` but `flow::Unbuilt`.
/// One commit, as the forge shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRow {
    pub short_id: String,
    pub subject: String,
}

/// The length of a short id.
pub const SHORT_ID_LEN: usize = 12;

impl CommitRow {
    /// The row of a commit, from its full object id and its message. `None` when the id is not hex of at
    /// least [`SHORT_ID_LEN`] characters.
    pub fn of(oid: &str, message: &str) -> Option<CommitRow> {
        if oid.len() < SHORT_ID_LEN || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(CommitRow {
            short_id: oid[..SHORT_ID_LEN].to_ascii_lowercase(),
            subject: message.lines().next().unwrap_or("").trim().to_string(),
        })
    }
}

/// One branch and the commit it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRow {
    /// The short name, such as `feature-x`.
    pub name: String,
    pub head: CommitRow,
}

/// Reads a pushed repository with no checkout.
pub trait CodeReader {
    fn branches(&self, repo: &RepoRef) -> Result<Vec<BranchRow>, Unsupported>;
    fn commits(
        &self,
        repo: &RepoRef,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<CommitRow>, Unsupported>;
    /// The full object id a branch names, for a seam that must pin a commit.
    fn head_oid(&self, repo: &RepoRef, branch: &str) -> Result<String, Unsupported>;
    /// The full object id trunk names.
    fn trunk_oid(&self, repo: &RepoRef) -> Result<String, Unsupported>;
}

// Plan: docs/prototypes/forge-prototype-plan.md §4.1 "Trunk rule" and "Gap"; §5 Platform's own work (the
//       trunk rule on protected refs); §6 (canon: a fast-forward push to a protected ref lands)
// Intent: only a queue landing moves trunk.
// Approach: `refs.rs`'s `pre-receive` check would ask this rule for the default branch. A push is refused
//           even when it is a fast-forward. A queue landing does not go through `receive-pack` at all: it is
//           a compare-and-swap the queue makes, holding a `ProtectedGreen`.
// Status: proposed scaffold; not yet implemented. `refs.rs` does not call it, and a fast-forward push to
//         trunk still lands. `ProtectedGreen` has no value, so this build cannot build a `QueueLanding`
//         at all: the rule can only refuse.
/// What is trying to move a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefMover {
    /// A Git push, from any principal.
    Push,
    /// The queue, landing a candidate whose run a protected receipt made green.
    QueueLanding { green: ProtectedGreen },
}

/// Why trunk did not move.
pub const TRUNK_MOVES_ONLY_BY_QUEUE: &str = "trunk_moves_only_by_queue_landing";

/// Decide one update of trunk. `Err` names the refusal.
pub fn trunk_rule(mover: &RefMover) -> Result<(), &'static str> {
    match mover {
        RefMover::Push => Err(TRUNK_MOVES_ONLY_BY_QUEUE),
        RefMover::QueueLanding { green } => match *green {},
    }
}

/// The refusal every unbuilt code read gives.
pub(super) fn unbuilt() -> Unsupported {
    Unsupported::new(
        "forge_code_reads_unbuilt",
        Component::Platform,
        "§4.1: an API that lists branches and commits",
    )
}
