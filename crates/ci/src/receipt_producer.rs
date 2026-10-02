//! Where a CI result gets its executor receipt
//! (`executor-trust-receipts-producer`).
//!
//! Both result writers (`worker::run_once` and the local `run_ci` step) ask
//! [`receipt_for_result`]. It answers `None`, so the result is written
//! exactly as before, unless every one of these holds: the plan store has an
//! executor trust policy, the step succeeded, its cleanup is confirmed and
//! this node holds a receipt key. Signing goes through
//! `forge_flowd::receipt::sign_ci_step`, which uses `ReceiptKey::sign_attempt`.
//! Nothing here verifies: verification stays at the merge gate.

use forge_core::executor_trust;
use forge_flowd::receipt::{sign_ci_step, CiStepClaim, ReceiptKey};
use forge_flowd_protocol::ExecutionReceipt;
use std::path::Path;

/// What the producer needs to know about the finished step.
pub struct FinishedStep<'a> {
    pub sha: &'a str,
    pub step: &'a str,
    pub succeeded: bool,
    pub cleanup_confirmed: bool,
    pub started_at: u64,
    pub finished_at: u64,
}

/// The receipt for a finished step, or `None` when none is owed or possible.
pub fn receipt_for_result(
    store: &Path,
    key: Option<&ReceiptKey>,
    done: &FinishedStep<'_>,
) -> Option<ExecutionReceipt> {
    // No policy (or an unreadable one, which the gate fails closed on) means
    // the project did not opt in: write exactly what was written before.
    let policy = executor_trust::read_policy(store).ok().flatten()?;
    if !done.succeeded || !done.cleanup_confirmed {
        return None;
    }
    let key = key?;
    let profile = policy
        .executors
        .iter()
        .find(|e| e.key_id == key.key_id())
        .and_then(|e| e.allowed_profiles.first().cloned())
        .unwrap_or_else(|| "local".to_string());
    let claim = CiStepClaim {
        project_id: &policy.project_id,
        source_oid: done.sha,
        step_id: done.step,
        execution_profile: &profile,
        policy_version: &policy.policy_version,
        started_at: done.started_at,
        finished_at: done.finished_at,
    };
    sign_ci_step(key, &claim, true, true, done.finished_at).ok()
}

/// This node's receipt key for a producer, from `FORGECTL_RECEIPT_KEY`.
/// `None` when the node has no key; no key is ever generated here.
pub fn node_key(issuer: &str) -> Option<ReceiptKey> {
    forge_flowd::receipt::node_receipt_key(issuer)
}

#[cfg(test)]
#[path = "receipt_producer_tests.rs"]
mod receipt_producer_tests;
