//! Per-kind executor intents for dispatched service requests. Proposal only: no executor is registered,
//! no customer code runs in the API process, and no receipt or provenance is accepted.
//!
//! The executor transport is implemented on main: the binary-only `executor.rs` defines the `Executor` trait
//! (`submit`, `query`, `cancel` by one `op-<uuid>` operation id) with an HTTP adapter, and `dispatch.rs`
//! owns all policy. The earlier `ExecutorAdapter`/`ExecutorObservation` proposal duplicated that and was
//! removed. Each intent below is what one kind's `Executor` implementation would carry. The `audit` kind has no
//! intent here: its executor is implemented in the binary-only `blueprint.rs` (feature `platform-blueprint-audit`).
use std::num::NonZeroU64;

use crate::customer_work::DispatchRef;

// Plan: platform-task-request-executor
// Intent: an admitted pinned-source task through the native provider with a supported image/profile,
//         bounded resources and endpoints, and the declared CCSD mode; observed exit/deadline outcome.
// Approach: an implementation of main's `executor::Executor` for the `task` kind over the Melt provider
//           seam; its terminal `Report` goes back through `dispatch.rs` verification and publication.
// Status: implemented in the binary's `task_executor.rs` (`platform-task-request-executor`) over
//         `melt_runtime::native_job`. This lib-side intent stays the isolated example's seam only.
/// What a `task` executor would carry: the image, the profile, the credential mode, the allowed endpoints, and the deadline (PRD P6).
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
// Approach: the receipt is verified at the product boundary; a caller success string is never a result.
//           Platform never links ctl implementation crates.
// Status: the verifier and the binding are implemented in the binary's `ci_runs.rs` and `dispatch.rs`. This
//         lib-side intent and trait remain the isolated example's seam only. The flowd adapter behind the
//         HTTP executor contract is `ctl/crates/ci/src/platform_executor.rs` (`platform-ci-protected-flowd-dispatch`).
//         A protected flowd install is an operator step and does not exist on the development host yet.
/// What a `ci` executor would bind a result to: the commit, the workflow and policy digests, and the receipt issuer (PRD P5).
#[derive(Debug, Clone)]
pub struct ProtectedCiIntent {
    pub commit_sha: String,
    pub workflow_digest: [u8; 32],
    pub policy_digest: [u8; 32],
    pub required_receipt_issuer: String,
}
/// Verifies a signed flowd receipt against a [`ProtectedCiIntent`]. The example's seam: the binary verifies with
/// `ci_runs::verify`, and nothing implements this trait.
pub trait ProtectedReceiptVerifier {
    type VerifiedReceipt;
    type Error;
    fn verify(
        &self,
        intent: &ProtectedCiIntent,
        dispatch: &DispatchRef,
        receipt: &[u8],
    ) -> Result<Self::VerifiedReceipt, Self::Error>;
}

// Plan: platform-customer-deploy-executor
// Intent: customer deployment from a retained source and source-bound immutable artifact with explicit
//         provider/profile, endpoints, database attachment and rollback target; promotion only after
//         readiness and the runbook approval chain.
// Approach: build provenance binding artifact digest to the retained commit is verified, not asserted;
//           an unverified pair refuses before any route change.
// Status: implemented in the binary's `deploy_executor.rs` (`platform-customer-deploy-executor`) over
//         `melt_runtime::native_app`: provenance verified against a trusted builder's signature, the runbook
//         approval verified and spent at promotion, a route moved only after readiness. This lib-side intent
//         and trait stay the isolated example's seam only.
/// What a `deployment` executor would carry: the artifact digest, its build provenance, an approval, and a rollback target (PRD P7).
#[derive(Debug, Clone)]
pub struct DeploymentExecutionIntent {
    pub artifact_digest: [u8; 32],
    pub build_provenance: [u8; 32],
    pub promotion_approval: Option<[u8; 32]>,
    pub rollback_generation: Option<NonZeroU64>,
}
/// Verifies that an artifact digest was built from the retained commit. Nothing implements it yet.
pub trait DeploymentProvenance {
    type VerifiedArtifact;
    type Error;
    fn verify_provenance(
        &self,
        commit_sha: &str,
        intent: &DeploymentExecutionIntent,
    ) -> Result<Self::VerifiedArtifact, Self::Error>;
}

/// One intent of any kind, for `customer_work::DispatchRef` and the isolated example. `request_kind` mirrors
/// `requests::Kind::as_str`.
#[derive(Debug, Clone)]
pub enum ExecutorIntent {
    Task(TaskExecutionIntent),
    Ci(ProtectedCiIntent),
    Deployment(DeploymentExecutionIntent),
}
impl ExecutorIntent {
    pub fn request_kind(&self) -> &'static str {
        match self {
            ExecutorIntent::Task(_) => "task",
            ExecutorIntent::Ci(_) => "ci",
            ExecutorIntent::Deployment(_) => "deployment",
        }
    }
}
