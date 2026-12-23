//! What a hosted forge asks of flowd's protocol: registering a workflow by a call, and a receipt for a reused
//! check. Hero Pass candidate (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! Both are off until an operator's policy turns them on. Both are compile only and untested. Each block names its
//! feature of `docs/prototypes/forge-prototype-plan.md` section 6. Those ids are not filed in the plan store.

use serde::{Deserialize, Serialize};

use crate::{GateFlowPin, InstallProfile, OperationId, ReceiptPayload, ReceiptStepResult};

/// Why the protocol cannot serve a hosted forge today.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgeHostUnsupported {
    #[error("a workflow registration is malformed: {0}")]
    RegistrationMalformed(&'static str),
}

// Plan: flowd-workflow-registration-by-call (forge plan §4.2, §4.3, §5 ctl; decision 5)
// Intent: an agent registers a workflow through the hosted API, and flowd will run exactly that version.
// Approach: the registration carries the same `GateFlowPin` a pinned policy holds, plus the session flowd admitted.
//           Two digests are in play. `GateFlowPin::digest` names the flow file's bytes, and it is the version's
//           name. A hosted CI run pins `ReceiptPayload::manifest_digest`, and a manifest holds its `source_oid`,
//           so that digest is new for every commit. `ResolveWorkflow` answers it for one version and one commit.
// Status: implemented, compile only, untested (Hero Pass mode). Refused unless the operator grants it.
//         `RegisterWorkflow`, `ResolveWorkflow` and `ListWorkflows` in `flowd.proto`, over
//         `forge_flowd::workflow_versions`. `forgectl-hosted-plan` makes the three calls for the hosted service.
//         Registering grants no secret. The operator grants one to one version with a `workflow_secrets` entry.
//         Off until an operator writes a `workflow_registration` entry in `policy.yaml`.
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

/// The versions a project holds, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredWorkflows {
    pub workflows: Vec<RegisteredWorkflow>,
    /// True when older versions were left out.
    pub more: bool,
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
// Approach: protected flowd decides the reuse and signs a new receipt for the new request. That receipt names the run
//           it reuses and the fingerprint that matched. One receipt still makes one green, and the hosted service
//           only verifies. A reuse names an execution receipt and never another reuse, so a result is always one
//           step from a real run.
// Status: implemented, compile only, untested (Hero Pass mode), and off. Shadow (`forge_flowd::check_reuse`) needs an
//         operator's `check_reuse` entry. Every step still runs, and `ReadReusePredictions` reads the log back.
//         Signing (`forge_flowd::reuse_enforce`) needs `mode: enforce`, which loads only with the owner's approval
//         record and that same clean sample in flowd's own shadow log. No such record exists, so `RequestReuse` is a
//         named refusal. flowd cannot see flake audits unless the operator names a file that lists them, and an
//         unseen audit means run. Platform takes it only for a project configured for it, and never to land.
/// The schema of a reuse receipt. It is not `flowd.execution-receipt.v2`, and no verifier of that schema reads it.
pub const REUSE_RECEIPT_SCHEMA: &str = "flowd.reuse-receipt.v1";
/// What the signature covers before the canonical payload: the schema and a NUL byte.
pub const REUSE_RECEIPT_DOMAIN: &[u8] = b"flowd.reuse-receipt.v1\0";
/// The only outcome a reuse receipt states. It never says that a step ran.
pub const REUSED: &str = "reused";

/// What protected flowd signs for a request whose every required step reuses one earlier run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReuseReceiptPayload {
    pub schema: String,
    pub algorithm: String,
    pub canon_version: u32,
    pub issuer: String,
    pub key_id: String,
    pub project_id: String,
    /// The new request's own ids. No attempt ran under them, and no other receipt carries them.
    pub execution_id: OperationId,
    pub attempt_id: OperationId,
    /// The commit of the new request.
    pub source_oid: String,
    pub object_format: String,
    /// The manifest a run of the new request would have had.
    pub manifest_digest: String,
    pub policy_version: String,
    pub install_profile: InstallProfile,
    /// Every required step, in manifest order. Each one is reused.
    pub required_step_ids: Vec<String>,
    /// The fingerprint of the inputs, equal for both commits.
    pub fingerprint: String,
    pub reused: ReusedRun,
    /// [`REUSED`].
    pub outcome: String,
    pub created_at: u64,
}

/// The run a reuse stands on, as its own execution receipt states it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReusedRun {
    pub receipt_digest: String,
    pub key_id: String,
    pub execution_id: OperationId,
    pub attempt_id: OperationId,
    /// The commit that run tested.
    pub source_oid: String,
    pub manifest_digest: String,
    pub finished_at: u64,
}

impl ReuseReceiptPayload {
    /// The bytes the key signs: [`REUSE_RECEIPT_DOMAIN`], then the restricted JCS text of the payload.
    pub fn signed_message(&self) -> Result<Vec<u8>, crate::jcs::JcsError> {
        let mut message = REUSE_RECEIPT_DOMAIN.to_vec();
        message.extend(self.canonical_json()?.into_bytes());
        Ok(message)
    }

    pub fn canonical_json(&self) -> Result<String, crate::jcs::JcsError> {
        let value = serde_json::to_value(self)
            .map_err(|e| crate::jcs::JcsError::Unsupported(e.to_string()))?;
        crate::jcs::canonicalize_restricted(&value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReuseReceipt {
    pub payload: ReuseReceiptPayload,
    /// Lowercase hex Ed25519 over [`ReuseReceiptPayload::signed_message`].
    pub signature: String,
}

/// The schema of [`ReusePredictions`].
pub const REUSE_PREDICTIONS_SCHEMA: &str = "flowd.reuse-predictions.v1";

/// What flowd predicted in shadow, newest run first. It is a log and never evidence: no check was skipped for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReusePredictions {
    /// [`REUSE_PREDICTIONS_SCHEMA`].
    pub schema: String,
    pub project_id: String,
    /// `shadow`, or `enforce` once the owner approved it.
    pub mode: String,
    /// True in `shadow`. In `enforce` a signed reuse receipt may answer a request in place of a run.
    pub every_check_still_runs: bool,
    pub runs: Vec<PredictedRun>,
    /// True when older runs were left out.
    pub more: bool,
    /// Records flowd could not read. They may belong to this project or to another.
    pub unreadable: u32,
    /// Where the project stands against the rule that turns a reuse on. Absent from a flowd that states none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalState>,
}

// Plan: flowd-reuse-receipt and platform-forge-ci-memory (forge plan §4.6); checklist "Next, in order" item 2.
// Intent: a reader sees, for every step of every run, what flowd predicted from the step's declared inputs, what the
//         step was seen to read, and what running it said.
// Approach: a second, weaker prediction beside `would_reuse`. It is made only for a step whose flow file declares
//           `inputs:`, from the newest earlier run of the same workflow version whose declared inputs are the same
//           files. The step read record of that run must show no open outside the declaration. Nothing reads it but
//           a log: `forge_flowd::reuse_enforce` signs from `would_reuse` alone, and no approval record names it.
// Status: prototype. Ran on the forge demo on 23 December 2026, no test.
/// What flowd predicted for one step from its declared inputs, and what the step then did. A log, never evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPrediction {
    /// The step's `inputs:` in its flow file. Empty when it declares none, and then nothing is predicted.
    pub declared: Vec<String>,
    /// The digest of the declared paths in this run's commit: each file's path, mode and blob.
    pub digest: Option<String>,
    /// `reuse` or `run`. The step runs either way.
    pub prediction: String,
    /// Why `run`. Empty with `reuse`.
    pub because: Vec<String>,
    /// The earlier run whose result would have stood, with `reuse`. With `run`, the run this one was compared with.
    pub source: Option<InputSource>,
    /// Declared paths that differ from `source`, when the declared inputs changed. At most 20.
    pub changed: Vec<String>,
    /// What the step was seen to read. `None` until the step ended, and when the runtime records nothing.
    pub reads: Option<SeenReads>,
    /// How long the step ran, when the runtime says.
    pub millis: Option<u64>,
    /// `hit` (a reuse was predicted and the step passed), `miss` (predicted and failed), `ran` (no reuse was
    /// predicted). `None` until the step ended.
    pub outcome: Option<String>,
    /// What flowd can say about a miss.
    pub miss_cause: Vec<String>,
}

/// The run an input prediction names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputSource {
    pub execution_id: OperationId,
    pub source_oid: String,
    pub decided_at: u64,
}

/// What a step read under its checkout, from the runtime's step read record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenReads {
    /// Files the step opened. At most 200 are kept. A listed folder ends in a slash.
    pub paths: Vec<String>,
    pub path_count: u64,
    /// What the record did not observe, in the runtime's own words.
    pub gaps: Vec<String>,
    /// Opened paths that the step's declaration does not cover. At most 20.
    pub outside_declared: Vec<String>,
    /// Opened paths that the commit does not hold, such as a file an earlier step wrote. At most 20.
    pub not_in_commit: Vec<String>,
    /// The runtime's digest of everything else the step could see: the image layer, the command, the limits.
    pub outside: Option<String>,
    /// Whether a later run may be predicted from this record. False names why in `unusable_because`.
    pub usable: bool,
    pub unusable_because: Vec<String>,
}

/// The state of the rule that lets a reuse count (`docs/engineering-strategy.md`, "Enforce stays off").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalState {
    /// Whether flowd lets an earlier result stand for this project today.
    pub enforced: bool,
    /// The predictions the rule counts: a whole pinned gate on an identical tree (`would_reuse`).
    pub counted: SampleState,
    /// The predictions by declared inputs. No rule counts them.
    pub by_declared_inputs: SampleState,
    /// What the rule still asks for, in words.
    pub missing: Vec<String>,
}

/// The comparisons of one kind of prediction with what running the step said.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleState {
    pub comparisons: u64,
    pub hits: u64,
    pub misses: u64,
    /// Unix seconds of the first and the last comparison.
    pub first_at: Option<u64>,
    pub last_at: Option<u64>,
    /// The shortest span, over the steps, from a step's first comparison after its last miss to its last one. The
    /// rule asks for 14 days of it.
    pub clean_secs: u64,
    /// The milliseconds the steps with a hit ran. A reuse would have saved them.
    pub hit_millis: u64,
}

/// The predictions for one run of the pinned gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictedRun {
    pub execution_id: OperationId,
    pub source_oid: String,
    /// `None` when some input was unknown.
    pub fingerprint: Option<String>,
    pub decided_at: u64,
    pub checks: Vec<PredictedCheck>,
    /// The registered workflow version the run used. Empty for the pinned gate.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workflow_version: String,
    /// Inputs of the run that are named and not pinned, such as an image named by a tag.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_pinned: Vec<String>,
}

/// One check: what was predicted, and what running it said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictedCheck {
    pub step_id: String,
    /// Always `run`: these are attempts that began, and an attempt runs every step.
    pub decision: String,
    pub because: Vec<String>,
    /// The earlier run whose result would have stood for this check.
    pub would_reuse: Option<ReusedRun>,
    /// What running the check said. `None` while it has no result.
    pub passed: Option<bool>,
    /// A reuse was predicted and the check failed.
    pub miss: bool,
    /// The prediction from the step's declared inputs, for a run of a registered workflow version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<InputPrediction>,
}

/// One request to reuse an earlier result, as the authority admitted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReuseRequest {
    pub execution_id: OperationId,
    pub project_id: String,
    pub source_oid: String,
    /// A registered workflow version, or empty for the pinned gate flow.
    pub workflow_version: String,
}

/// flowd's answer. No receipt means the request must run, and `rerun_because` says why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReuseAnswer {
    pub receipt: Option<ReuseReceipt>,
    pub manifest_digest: String,
    pub rerun_because: Vec<String>,
}

/// Every reason `source` cannot stand for the request. `source` is a receipt whose signature was checked. An empty
/// answer is not a decision: the fingerprints, the age and the key's trust are the authority's own work.
pub fn obstacles(source: &ReceiptPayload, project_id: &str, steps: &[String]) -> Vec<&'static str> {
    let ran = &source.required_step_results;
    let passed = |r: &ReceiptStepResult| {
        r.exit_code == Some(0) && r.status == crate::AttemptStepStatus::Succeeded
    };
    [
        (
            source.install_profile != InstallProfile::Protected,
            "the earlier receipt is not from a protected install",
        ),
        (
            source.outcome != "succeeded" || !source.cleanup_confirmed || !ran.iter().all(passed),
            "the earlier run is not a whole, clean success",
        ),
        (
            source.project_id != project_id,
            "the earlier run belongs to another project",
        ),
        (
            !ran.iter().map(|r| &r.step_id).eq(steps),
            "the earlier run has other steps",
        ),
    ]
    .into_iter()
    .filter_map(|(refused, why)| refused.then_some(why))
    .collect()
}
