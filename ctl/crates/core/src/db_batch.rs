//! Composed batch methods on [`Database`] (`forgectl-merge-feature-lands-batch-local`).
//! The records live beside the speculative merge queue, in the node-local sidecar.

use crate::batches::{BatchRecord, BatchState};
use crate::Database;

/// The reasons `check-merge-ready` gives that only CI evidence answers. A batch
/// member is judged without them: the batch's own evidence for its tip answers
/// them for every member at once.
pub const CI_REASONS: [&str; 6] = [
    "ci-interrupted",
    "checks-not-green",
    "docs-ci-needed",
    "ci-stale",
    "required-check-missing",
    "tests-did-not-execute",
];

/// The executor-trust reasons a member's own CI receipt answers. A batch
/// member is judged without them too: under a policy the batch checks the
/// receipts of its own run on the tip instead
/// (`forge_core::executor_trust::sha_blockers`,
/// `forgectl-batch-ci-through-flowd`). An unreadable policy is not among
/// them: it still refuses, so the gate fails closed.
pub const RECEIPT_REASONS: [&str; 3] = [
    "executor-receipt-missing",
    "executor-receipt-untrusted",
    crate::executor_trust::JOB_EVIDENCE_REFUSED,
];

impl Database {
    /// The batch named `name`, landed or not.
    pub fn batch(&self, name: &str) -> Option<&BatchRecord> {
        self.batches.get(name)
    }

    /// The live (composed, not landed) batch that holds `feature_id`, if any.
    pub fn live_batch_of(&self, feature_id: &str) -> Option<&BatchRecord> {
        let mut live: Vec<&BatchRecord> = self
            .batches
            .values()
            .filter(|b| b.state == BatchState::Composed)
            .filter(|b| b.members.iter().any(|m| m.id == feature_id))
            .collect();
        live.sort_by(|a, b| a.name.cmp(&b.name));
        live.into_iter().next()
    }

    /// Store `record` under its name, replacing an earlier composition.
    pub fn put_batch(&mut self, record: BatchRecord) {
        self.batches.insert(record.name.clone(), record);
    }

    /// Why `feature_id` cannot land as a batch member: every reason of
    /// [`check_merge_ready`](Self::check_merge_ready) except [`CI_REASONS`]
    /// and [`RECEIPT_REASONS`].
    pub fn check_merge_ready_as_batch_member(&self, feature_id: &str) -> Vec<&'static str> {
        self.check_merge_ready(feature_id)
            .into_iter()
            .filter(|r| !CI_REASONS.contains(r) && !RECEIPT_REASONS.contains(r))
            .collect()
    }
}
