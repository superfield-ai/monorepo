//! Inert evidence/coordination proposals. Not persisted in the plan or consulted by gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateBinding {
    pub head: String,
    pub base: String,
    pub tree: String,
    pub workflow_digest: String,
    pub policy_revision: String,
}
// Plan: ci-per-check-evidence-carry-forward
// Intent: carry immutable evidence by verified input linkage, never relabel an old execution.
// Approach: require closure/read/global/environment fingerprints on both candidate trees.
// Status: delivered in shadow mode by `crate::evidence_reuse` (the fingerprints, the rule, the record) and
//         `forge_workflow::evidence_reuse` (git and store); these inert types stay for `CiReviewPlan`. No merge gate reads them.
#[derive(Debug, Clone)]
pub struct InputFingerprint {
    pub dependency_closure: [u8; 32],
    pub read_inputs: [u8; 32],
    pub global_inputs: [u8; 32],
    pub environment: [u8; 32],
}
#[derive(Debug, Clone)]
pub enum FingerprintState {
    Known(InputFingerprint),
    Unknown(String),
}
#[derive(Debug, Clone, Copy)]
pub enum EvidenceMode {
    Off,
    Shadow,
    Enforce,
}
#[derive(Debug, Clone)]
pub struct CarryForwardIntent {
    pub from: CandidateBinding,
    pub to: CandidateBinding,
    pub old_inputs: FingerprintState,
    pub new_inputs: FingerprintState,
    pub trunk_policy_mode: EvidenceMode,
}
