//! Blueprint audit proposal. Reproducible audit and replaceable engines.
//! No evaluator/model call, finding, score or promotion is fabricated.
use crate::customer_work::CustomerWorkIntent;
use crate::data_rights::RightsIntent;

// Plan: platform-blueprint-audit, platform-blueprint-engine-baseline, platform-expert-model
// Intent: reproducible audit and replaceable engines retain evidence and current Dave behavior.
// Approach: pin evaluated/unevaluated rules, rights, engine and independent promotion evidence.
// Status: no evaluator/model call, finding, score or promotion is fabricated.
#[derive(Debug, Clone)]
pub struct AuditIntent { pub work: CustomerWorkIntent, pub rights: RightsIntent, pub evaluated_rule_ids: Vec<String>, pub unevaluated_rule_ids: Vec<String> }
#[derive(Debug, Clone)]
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
