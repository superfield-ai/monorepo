//! Where a CI result gets its executor receipt
//! (`executor-trust-receipts-producer`).
//!
//! Both result writers (`worker::run_once` and the local `run_ci` step) ask
//! [`receipt_for_result`]. It answers `None`, so the result is written
//! exactly as before, unless every one of these holds: the plan store has an
//! executor trust policy, the step succeeded, its cleanup is confirmed and
//! this node holds a receipt key. Signing goes through
//! `forge_core::receipt_key::sign_ci_step`, which uses `ReceiptKey::sign_attempt`.
//! Nothing here verifies: verification stays at the merge gate.

use crate::manifest::{build_manifest_for_commit, pin_policy_from_trunk, PinSpec};
use forge_core::executor_trust;
use forge_core::receipt_key::{sign_ci_manifest, sign_ci_step, CiStepClaim, ReceiptKey};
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
    /// The code repository the step ran against. Read only when the trust
    /// policy pins a manifest digest (`executor-trust-receipts-manifest-digest`).
    pub repo: Option<&'a Path>,
    /// The trunk ref whose `.forgectl.yaml` is the approved gate. `None`
    /// means the branch the repository's HEAD names.
    pub trunk_ref: Option<&'a str>,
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
    // A pinned digest means only the manifest the pinned policy names may be
    // signed. Build it from trunk, compare, and never fall back to the
    // synthetic one: any error or mismatch is no receipt.
    if let Some(pinned) = policy.pinned_manifest() {
        let repo = done.repo?.to_str()?;
        let object_format =
            forge_git::run_in("git", &["rev-parse", "--show-object-format"], Some(repo));
        let spec = PinSpec {
            object_format: if object_format.exit_ok {
                object_format.stdout.trim().to_string()
            } else {
                "sha1".to_string()
            },
            execution_profile: profile.clone(),
            policy_version: policy.policy_version.clone(),
            secret_versions: Default::default(),
        };
        let trunk_ref = match done.trunk_ref {
            Some(r) => r.to_string(),
            None => repo_trunk_ref(done.repo?),
        };
        let pinned_policy = pin_policy_from_trunk(repo, &trunk_ref, &spec).ok()?;
        let built =
            build_manifest_for_commit(repo, &pinned_policy, &policy.project_id, repo, done.sha)
                .ok()?;
        if built.manifest.digest().ok()? != pinned {
            return None;
        }
        return sign_ci_manifest(key, built.manifest, &claim, true, true, done.finished_at).ok();
    }
    sign_ci_step(key, &claim, true, true, done.finished_at).ok()
}

/// The trunk ref of a code repository: the branch its HEAD names. Empty when
/// HEAD is detached or unreadable, which makes a pinned policy fail closed.
pub fn repo_trunk_ref(repo: &Path) -> String {
    let Some(repo) = repo.to_str() else {
        return String::new();
    };
    let out = forge_git::run_in("git", &["symbolic-ref", "--short", "HEAD"], Some(repo));
    if out.exit_ok {
        out.stdout.trim().to_string()
    } else {
        String::new()
    }
}

/// This node's receipt key for a producer, from `FORGECTL_RECEIPT_KEY`.
/// `None` when the node has no key; no key is ever generated here.
pub fn node_key(issuer: &str) -> Option<ReceiptKey> {
    forge_core::receipt_key::node_receipt_key(issuer)
}

#[cfg(test)]
#[path = "receipt_producer_tests.rs"]
mod receipt_producer_tests;

#[cfg(test)]
#[path = "receipt_producer_pinned_tests.rs"]
mod receipt_producer_pinned_tests;
