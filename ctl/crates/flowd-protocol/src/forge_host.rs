//! What a hosted forge asks of flowd's protocol: registering a workflow by a call, and a receipt for a reused
//! check. Hero Pass candidate (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! Registration is built. The reuse receipt is not: nothing signs or accepts one. Each block names its feature of `docs/prototypes/forge-prototype-plan.md` section 6. Those ids are
//! not filed in the plan store.

use serde::{Deserialize, Serialize};

use crate::{GateFlowPin, InstallProfile, OperationId, ReceiptPayload, ReceiptStepResult};

/// Why the protocol cannot serve a hosted forge today.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgeHostUnsupported {
    #[error("a workflow registration is malformed: {0}")]
    RegistrationMalformed(&'static str),
    #[error("a reuse is refused: {}", .0.join("; "))]
    ReuseRefused(Vec<&'static str>),
}

// Plan: flowd-workflow-registration-by-call (forge plan §4.2, §4.3, §5 ctl; decision 5)
// Intent: an agent registers a workflow through the hosted API, and flowd will run exactly that version.
// Approach: the registration carries the same `GateFlowPin` a pinned policy holds, plus the session flowd admitted.
//           Two digests are in play. `GateFlowPin::digest` names the flow file's bytes, and it is the version's
//           name. A hosted CI run pins `ReceiptPayload::manifest_digest`, and a manifest holds its `source_oid`,
//           so that digest is new for every commit. `ResolveWorkflow` answers it for one version and one commit.
// Status: implemented, compile only, untested (Hero Pass mode). Refused unless the operator grants it. `RegisterWorkflow` and `ResolveWorkflow` in `flowd.proto`, over `forge_flowd::workflow_versions`.
//         Off until an operator writes a `workflow_registration` entry in `policy.yaml`. The hosted service does
//         not call it yet.
/// One workflow version a project registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRegistration {
    pub project_id: String,
    /// Name, path and digest, as a pinned policy holds them.
    pub flow: GateFlowPin,
    /// The session flowd admitted. The wire request has no such field.
    pub registered_by: String,
}

/// Whether a registration is well formed and its digest is the digest of `file`. It says nothing about whether
/// the caller may register it, or whether the file parses as a flow.
pub fn check_registration(
    registration: &WorkflowRegistration,
    file: &[u8],
) -> Result<(), ForgeHostUnsupported> {
    let malformed = |why| Err(ForgeHostUnsupported::RegistrationMalformed(why));
    let flow = &registration.flow;
    if registration.project_id.is_empty() || registration.registered_by.is_empty() {
        return malformed("the project or the caller has no name");
    }
    if flow.name.trim().is_empty() {
        return malformed("the workflow has no name");
    }
    let inside = |part: &str| !matches!(part, "" | "." | "..");
    if !flow.path.split('/').all(inside) || flow.path.chars().any(char::is_control) {
        return malformed("the path is not a plain path inside the repository");
    }
    if !GateFlowPin::digest_is_sha256(&flow.digest) {
        return malformed("the digest is not `sha256:` and 64 lowercase hex");
    }
    if GateFlowPin::digest_of(file) != flow.digest {
        return malformed("the digest does not name these bytes");
    }
    Ok(())
}

/// One registered version, as flowd holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredWorkflow {
    /// `flow.digest` is the version's name.
    pub flow: GateFlowPin,
    /// The session that registered it first.
    pub registered_by: String,
    pub registered_at: u64,
    /// False when the version was there before this call.
    pub created: bool,
    pub step_ids: Vec<String>,
}

/// What a run of one registered version at one commit must pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedWorkflow {
    /// The `manifest_digest` of that run's receipt.
    pub manifest_digest: String,
    pub required_step_ids: Vec<String>,
    pub policy_version: String,
}

// Plan: flowd-reuse-receipt (forge plan §4.6 "Choice, from canon", §5 ctl; decision 2)
// Intent: a check that was not run again is still backed by protected proof.
// Approach: protected flowd decides the reuse and signs a new receipt for the new request. For each required step
//           that receipt says either what the step did in this attempt, or which run it reuses and the
//           fingerprint that matched. One receipt still makes one green, and the hosted service only verifies.
//           flowd computes both fingerprints itself. forgectl's shadow record (`forge_core::evidence_reuse`)
//           already defines a check's fingerprint, and it lets nothing gate.
//           A reuse names an execution receipt and never another reuse, so a result is always one step from a
//           real run.
// Status: the payload is a proposed shape. It is not `flowd.execution-receipt.v2`, no verifier knows its schema,
//         and nothing signs it. `obstacles` is implemented and untested. `sign_reuse` always refuses, and
//         `SignedReuse` has no value.
/// The schema name a reuse receipt would carry. No verifier accepts it.
pub const REUSE_RECEIPT_SCHEMA: &str = "flowd.reuse-receipt.v0";

/// The payload protected flowd would sign for a request that reuses at least one check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReuseReceiptPayload {
    /// [`REUSE_RECEIPT_SCHEMA`].
    pub schema: String,
    pub issuer: String,
    pub key_id: String,
    pub project_id: String,
    /// The new request's own attempt. Unique, so one receipt makes one green.
    pub execution_id: OperationId,
    pub attempt_id: OperationId,
    /// The commit of the new request.
    pub source_oid: String,
    pub expected_trunk_oid: String,
    pub manifest_digest: String,
    pub policy_version: String,
    pub install_profile: InstallProfile,
    /// Every required step of the new request, in manifest order.
    pub steps: Vec<StepProof>,
    pub created_at: u64,
}

/// What backs one required step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "proof", rename_all = "kebab-case", deny_unknown_fields)]
pub enum StepProof {
    /// The step ran in this attempt.
    Ran { result: ReceiptStepResult },
    /// The step did not run. An earlier run's result stands.
    Reused { reuse: ReusedStep },
}

/// One reused step: the run it reuses, and why that result still holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReusedStep {
    pub step_id: String,
    /// The digest of the execution receipt whose result is reused.
    pub reused_receipt_digest: String,
    pub reused_execution_id: OperationId,
    pub reused_attempt_id: OperationId,
    /// The commit that run tested.
    pub reused_source_oid: String,
    /// The fingerprint of the check's inputs, equal at both commits.
    pub fingerprint: String,
}

/// What flowd would hold when it decides one reuse.
#[derive(Debug, Clone, Copy)]
pub struct ReuseQuestion<'a> {
    pub project_id: &'a str,
    pub policy_version: &'a str,
    pub step: &'a ReusedStep,
    /// The fingerprint flowd computed for the new commit.
    pub fingerprint_now: &'a str,
    /// The receipt the step names, already verified under a trusted key.
    pub source: &'a ReceiptPayload,
}

/// Every structural reason this reuse cannot stand. An empty answer accepts nothing: freshness, key trust and
/// both fingerprints are the authority's own work, and [`sign_reuse`] still refuses.
pub fn obstacles(question: &ReuseQuestion<'_>) -> Vec<&'static str> {
    let ReuseQuestion { step, source, .. } = question;
    let mut found = Vec::new();
    let mut refuse_when = |refused: bool, why| {
        if refused {
            found.push(why);
        }
    };
    refuse_when(
        source.install_profile != InstallProfile::Protected,
        "the reused receipt is not from a protected install",
    );
    refuse_when(
        source.outcome != "succeeded" || !source.cleanup_confirmed,
        "the reused run is not a whole, clean success",
    );
    refuse_when(
        source.project_id != question.project_id,
        "the reused run belongs to another project",
    );
    refuse_when(
        source.policy_version != question.policy_version,
        "the policy changed since the reused run",
    );
    refuse_when(
        source.digest().ok().as_deref() != Some(step.reused_receipt_digest.as_str())
            || source.execution_id != step.reused_execution_id
            || source.attempt_id != step.reused_attempt_id
            || source.source_oid != step.reused_source_oid,
        "the step names a different run than the receipt",
    );
    refuse_when(
        !source
            .required_step_results
            .iter()
            .any(|r| r.step_id == step.step_id && r.exit_code == Some(0)),
        "the reused run holds no passing result for this step",
    );
    refuse_when(
        step.fingerprint.is_empty() || step.fingerprint != question.fingerprint_now,
        "the fingerprints differ or are unknown, so the check must run",
    );
    found
}

/// A signed reuse. It has no value: nothing in this build can sign or accept one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedReuse {}

/// Sign a receipt for a reused check. Always refused, with every obstacle listed.
pub fn sign_reuse(question: &ReuseQuestion<'_>) -> Result<SignedReuse, ForgeHostUnsupported> {
    let mut why = obstacles(question);
    why.push("flowd has no reuse receipt form, and no verifier accepts one");
    Err(ForgeHostUnsupported::ReuseRefused(why))
}
