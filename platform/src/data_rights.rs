//! Data rights proposal. Rechecks effective rights over time.
//! No acceptance, dataset admission, training or model retirement occurs.
use uuid::Uuid;

// Plan: platform-consented-audit-dataset, platform-blueprint-audit, platform-expert-model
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
#[derive(Debug, Clone)]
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
