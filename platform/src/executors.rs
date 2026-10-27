//! Executor adapter seams for dispatched service requests. Proposal only: no executor is registered,
//! no customer code runs in the API process, and no receipt or provenance is accepted.
use std::num::NonZeroU64;

use crate::blueprint_audit::AuditExecutionIntent;
use crate::dispatch::OperationIdentity;

// Plan: platform-service-request-dispatch
// Intent: executor adapters separate from dispatch policy.
// Approach: submit once under the dispatcher's operation id, then query that same id.
// Status: trait only; nothing implements it.
#[derive(Debug, Clone)]
pub enum ExecutorObservation {
    Pending,
    Running { incarnation: String },
    Unknown,
    Refused(String),
    Terminal { exit: Option<i32>, result_digest: [u8; 32] },
}
pub trait ExecutorAdapter<I> {
    type Error;
    fn submit(&self, operation: &OperationIdentity, intent: &I) -> Result<ExecutorObservation, Self::Error>;
    fn query_same(&self, operation: &OperationIdentity) -> Result<ExecutorObservation, Self::Error>;
}

// Plan: platform-task-request-executor
// Intent: an admitted pinned-source task through the native provider with a supported image/profile,
//         bounded resources and endpoints, and the declared CCSD mode; observed exit/deadline outcome.
// Approach: an `ExecutorAdapter<TaskExecutionIntent>` over the Melt provider seam; outputs are published
//           through the existing `requests.rs` artifact/result paths.
// Status: proposed scaffold; no adapter exists and no task runs.
#[derive(Debug, Clone)]
pub struct TaskExecutionIntent {
    pub image_digest: [u8; 32],
    pub profile: String,
    pub credential_mode: String,
    pub approved_endpoint_names: Vec<String>,
    pub deadline_unix_ms: NonZeroU64,
}

// Plan: platform-ci-request-executor
// Intent: customer CI requests on installed protected flowd, bound to source SHA, workflow and policy,
//         with verified signed receipts; stale, replayed, wrong-project and developer-profile receipts fail.
// Approach: the receipt is verified at the product boundary by `ProtectedReceiptVerifier`; a caller
//           success string is never a result. Platform never links ctl implementation crates.
// Status: proposed scaffold; no flowd transport or verifier exists.
#[derive(Debug, Clone)]
pub struct ProtectedCiIntent {
    pub commit_sha: String,
    pub workflow_digest: [u8; 32],
    pub policy_digest: [u8; 32],
    pub required_receipt_issuer: String,
}
pub trait ProtectedReceiptVerifier {
    type VerifiedReceipt;
    type Error;
    fn verify(&self, intent: &ProtectedCiIntent, operation: &OperationIdentity, receipt: &[u8])
        -> Result<Self::VerifiedReceipt, Self::Error>;
}

// Plan: platform-customer-deploy-executor
// Intent: customer deployment from a retained source and source-bound immutable artifact with explicit
//         provider/profile, endpoints, database attachment and rollback target; promotion only after
//         readiness and the runbook approval chain.
// Approach: build provenance binding artifact digest to the retained commit is verified, not asserted;
//           an unverified pair refuses before any route change.
// Status: proposed scaffold; no verifier, approval check, route or rollback exists.
#[derive(Debug, Clone)]
pub struct DeploymentExecutionIntent {
    pub artifact_digest: [u8; 32],
    pub build_provenance: [u8; 32],
    pub promotion_approval: Option<[u8; 32]>,
    pub rollback_generation: Option<NonZeroU64>,
}
pub trait DeploymentProvenance {
    type VerifiedArtifact;
    type Error;
    fn verify_provenance(&self, commit_sha: &str, intent: &DeploymentExecutionIntent)
        -> Result<Self::VerifiedArtifact, Self::Error>;
}

/// Throwaway union used by the isolated example. `request_kind` mirrors `requests::Kind::as_str`.
#[derive(Debug, Clone)]
pub enum ExecutorIntent {
    Task(TaskExecutionIntent),
    Ci(ProtectedCiIntent),
    Deployment(DeploymentExecutionIntent),
    Audit(AuditExecutionIntent),
}
impl ExecutorIntent {
    pub fn request_kind(&self) -> &'static str {
        match self {
            ExecutorIntent::Task(_) => "task",
            ExecutorIntent::Ci(_) => "ci",
            ExecutorIntent::Deployment(_) => "deployment",
            ExecutorIntent::Audit(_) => "audit",
        }
    }
}
