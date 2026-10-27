//! Proposed customer-work boundary. Values here are requests and evidence
//! requirements, never verified authority. No database, executor or route is wired.
use std::num::NonZeroU64;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct RequestScope { pub tenant: Uuid, pub project: Uuid, pub request: Uuid }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind { Audit, Ci, Task, Deployment }

// Plan: platform-source-snapshot-pinning
// Intent: queued work retains the exact authorized Superfield source across ref changes.
// Approach: snapshot manifest and retention identity are separate from the mutable ref.
// Status: request shape only; no source is read, retained or authorized here.
#[derive(Debug, Clone)]
pub struct SourceIntent {
    pub repository: Uuid,
    pub commit: [u8; 20],
    pub content_manifest: [u8; 32],
    pub retention_operation: Uuid,
}
pub trait SnapshotAuthority {
    type RetainedSnapshot;
    type Error;
    fn retain(&self, scope: &RequestScope, source: &SourceIntent)
        -> Result<Self::RetainedSnapshot, Self::Error>;
}

// Plan: platform-billable-service-admission
// Intent: authorize/quota/402 checks precede expensive work and usage stays idempotent.
// Approach: an admission implementation returns its own token; strings are not permission.
// Status: no quota, charge, payment or admission decision is implemented.
#[derive(Debug, Clone)]
pub struct AdmissionIntent {
    pub caller: Uuid,
    pub policy_digest: [u8; 32],
    pub price_version: String,
    pub usage_id: Uuid,
    pub service: ServiceKind,
}
pub trait ServiceAdmission<S> {
    type Admitted;
    type Error;
    fn admit(&self, scope: &RequestScope, snapshot: &S, intent: &AdmissionIntent)
        -> Result<Self::Admitted, Self::Error>;
}

// Plan: platform-service-request-dispatch, platform-request-cancel-reconcile
// Intent: durable outbox ownership survives uncertain submission and cancellation.
// Approach: reuse the exact operation identity; retain cleanup, artifacts and usage obligations.
// Status: state vocabulary only; no transition is persisted or executed.
#[derive(Debug, Clone)]
pub struct OperationIdentity { pub request: Uuid, pub executor_operation: Uuid, pub incarnation: Option<String> }
#[derive(Debug, Clone)]
pub enum DispatchState {
    AwaitingAdmission, PendingSubmission, Submitted(OperationIdentity),
    Unknown(OperationIdentity), CancelPending(OperationIdentity),
    CleanupPending(OperationIdentity), ObservedTerminal { operation: OperationIdentity, result_digest: [u8; 32] },
}
pub trait DurableDispatch<A> {
    type Error;
    fn submit_or_query_same(&self, scope: &RequestScope, admitted: &A, operation: &OperationIdentity)
        -> Result<DispatchState, Self::Error>;
    fn cancel(&self, scope: &RequestScope, operation: &OperationIdentity)
        -> Result<DispatchState, Self::Error>;
}

// Plan: platform-task-request-executor, platform-ci-request-executor,
//       platform-customer-deploy-executor
// Intent: product executors bind source, profile and evidence without running customer code in API.
// Approach: distinct runtime-task, protected-CI and provenance/approval deployment requirements.
// Status: external adapter requirements; no executor is registered, no receipt is accepted.
#[derive(Debug, Clone)]
pub enum ExecutorIntent {
    Task { image_digest: [u8; 32], profile: String, deadline_unix_ms: NonZeroU64 },
    Ci { workflow_digest: [u8; 32], policy_digest: [u8; 32], required_receipt_issuer: String },
    Deployment { artifact_digest: [u8; 32], build_provenance: [u8; 32],
        promotion_approval: [u8; 32], rollback_generation: Option<NonZeroU64> },
    Audit { blueprint_release: String, rules_digest: [u8; 32], profile: String },
}
#[derive(Debug, Clone)]
pub struct CustomerWorkIntent {
    pub scope: RequestScope,
    pub source: SourceIntent,
    pub admission: AdmissionIntent,
    pub operation: OperationIdentity,
    pub executor: ExecutorIntent,
}
