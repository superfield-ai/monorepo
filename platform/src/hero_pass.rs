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

// Plan: platform-recovery-key-provisioning, platform-owner-agent-enrollment,
//       platform-key-loss-recovery
// Intent: owner recovery-key proof exclusively authorizes organization ownership changes.
// Approach: tenant/action/target-key bound single-use challenges; browser/support do not substitute.
// Status: proposal; creates no key, owner, agent enrollment or recovery grant.
#[derive(Debug, Clone)]
pub enum OwnerAction { Provision, Rotate, Revoke, EnrollAgent, RecoverLostAgentKeys }
#[derive(Debug, Clone)]
pub struct OwnerProofIntent {
    pub tenant: Uuid,
    pub action: OwnerAction,
    pub target_key_digest: [u8; 32],
    pub challenge: [u8; 32],
    pub expires_unix_ms: NonZeroU64,
}
pub trait RecoveryOwnerAuthority {
    type VerifiedOwnerProof;
    type Error;
    fn verify_and_consume(&self, action: &OwnerProofIntent, signed_proof: &[u8])
        -> Result<Self::VerifiedOwnerProof, Self::Error>;
}

// Plan: platform-eula-training-provenance, platform-consented-audit-dataset
// Intent: each future data/training admission rechecks effective rights after withdrawals.
// Approach: versioned terms and source lineage, with no permanent training-rights boolean.
// Status: proposal; no acceptance, dataset admission, training or model retirement occurs.
#[derive(Debug, Clone)]
pub struct RightsIntent {
    pub tenant: Uuid,
    pub source_manifest: [u8; 32],
    pub terms_version: String,
    pub acceptance_record: Uuid,
    pub proposed_use: FutureUse,
}
#[derive(Debug, Clone, Copy)]
pub enum FutureUse { DatasetAdmission, Evaluation, Training, Distillation }
pub struct DatasetIntent {
    pub version: String,
    pub reviewed_label_digest: [u8; 32],
    pub independent_family: String,
    pub rights: RightsIntent,
}
pub trait CurrentRights {
    type Admission;
    type Error;
    fn recheck(&self, intent: &RightsIntent) -> Result<Self::Admission, Self::Error>;
}

// Plan: platform-customer-telemetry, platform-authorized-api-catalog,
//       platform-surface-publication
// Intent: observations and generated UI keep tenant scope and current server authority.
// Approach: immutable attribution, catalog versions and executed publication evidence.
// Status: no collector, catalog route, arbitrary UI code or publication is enabled.
#[derive(Debug, Clone)]
pub struct TelemetryQueryIntent {
    pub scope: RequestScope,
    pub deployment: Uuid,
    pub incarnation: String,
    pub retention_version: String,
    pub max_records: NonZeroU64,
}
#[derive(Debug, Clone)]
pub struct CatalogIntent { pub tenant: Uuid, pub audience: Uuid, pub policy_digest: [u8; 32], pub chord_version: String }
#[derive(Debug, Clone)]
pub struct SurfaceIntent {
    pub catalog: CatalogIntent,
    pub immutable_spec_digest: [u8; 32],
    pub preview_evidence_digest: [u8; 32],
    pub executed_role_journey_digest: [u8; 32],
    pub executed_accessibility_digest: [u8; 32],
    pub executed_responsive_digest: [u8; 32],
}
pub trait PublicationAuthority {
    type Published;
    type Error;
    fn verify_and_publish(&self, surface: &SurfaceIntent) -> Result<Self::Published, Self::Error>;
    fn revoke(&self, tenant: Uuid, spec_digest: [u8; 32]) -> Result<(), Self::Error>;
}

// Plan: platform-blueprint-audit, platform-blueprint-engine-baseline, platform-expert-model
// Intent: reproducible audit and replaceable engines retain evidence and current Dave behavior.
// Approach: pin evaluated/unevaluated rules, rights, engine and independent promotion evidence.
// Status: no evaluator/model call, finding, score or promotion is fabricated.
#[derive(Debug, Clone)]
pub struct AuditIntent { pub work: CustomerWorkIntent, pub rights: RightsIntent, pub evaluated_rule_ids: Vec<String>, pub unevaluated_rule_ids: Vec<String> }
pub struct EnginePromotionIntent {
    pub current_engine: String,
    pub candidate_engine: String,
    pub frozen_thresholds_digest: [u8; 32],
    pub held_out_report_digest: [u8; 32],
    pub client_compatibility_digest: [u8; 32],
    pub rollback_engine: String,
}

/// Review obligations used by the isolated synthesis example, never admission facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    SourceRetention, BillableAdmission, DurableDispatch, CancellationReconciliation,
    TaskExecution, ProtectedCiReceipt, DeploymentProvenance, OwnerKeyProvisioning,
    OwnerAgentEnrollment, KeyLossRecovery, EffectiveRights, ReviewedDataset,
    ScopedTelemetry, AuthorizedCatalog, ExecutedSurfacePublication,
    PinnedAudit, EngineCompatibility, IndependentEnginePromotion,
}
pub fn customer_obligations() -> Vec<Boundary> {
    vec![Boundary::SourceRetention, Boundary::BillableAdmission, Boundary::DurableDispatch,
        Boundary::CancellationReconciliation, Boundary::TaskExecution, Boundary::ProtectedCiReceipt,
        Boundary::DeploymentProvenance, Boundary::OwnerKeyProvisioning, Boundary::OwnerAgentEnrollment,
        Boundary::KeyLossRecovery, Boundary::EffectiveRights, Boundary::ReviewedDataset,
        Boundary::ScopedTelemetry, Boundary::AuthorizedCatalog, Boundary::ExecutedSurfacePublication,
        Boundary::PinnedAudit, Boundary::EngineCompatibility, Boundary::IndependentEnginePromotion]
}
