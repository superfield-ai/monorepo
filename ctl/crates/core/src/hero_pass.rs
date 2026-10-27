//! Inert evidence/coordination proposals. Not persisted in the plan or consulted by gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateBinding {
    pub head: String, pub base: String, pub tree: String,
    pub workflow_digest: String, pub policy_revision: String,
}
// Plan: ci-per-check-evidence-carry-forward
// Intent: carry immutable evidence by verified input linkage, never relabel an old execution.
// Approach: require closure/read/global/environment fingerprints on both candidate trees.
// Status: proposal; no reuse policy/config key or merge-gate behavior is enabled.
#[derive(Debug, Clone)]
pub struct InputFingerprint {
    pub dependency_closure: [u8; 32], pub read_inputs: [u8; 32],
    pub global_inputs: [u8; 32], pub environment: [u8; 32],
}
pub enum FingerprintState { Known(InputFingerprint), Unknown(String) }
pub enum EvidenceMode { Off, Shadow, Enforce }
pub struct CarryForwardIntent {
    pub from: CandidateBinding, pub to: CandidateBinding,
    pub old_inputs: FingerprintState, pub new_inputs: FingerprintState,
    pub trunk_policy_mode: EvidenceMode,
}
// Plan: forgectl-dynamic-lanes-and-pending-batches
// Intent: derive interference from live inputs while preserving atomic admission.
// Approach: explicit interference provenance and global barriers before pending-batch composition.
// Status: contract only; the existing speculative singleton queue remains authoritative.
pub struct InterferenceEdge { pub left: String, pub right: String, pub reason: Interference }
pub enum Interference {
    SharedInterface { path: String }, Dependency, SharedResource { resource: String },
    UnknownFootprint, GlobalBarrier { path: String },
}
pub struct PendingBatchIntent {
    pub expected_trunk: String, pub candidates: Vec<CandidateBinding>,
    pub graph_revision: String, pub edges: Vec<InterferenceEdge>,
}
pub trait PendingBatchComposer {
    type UnadmittedTree;
    type Error;
    fn compose(&self, intent: &PendingBatchIntent) -> Result<Self::UnadmittedTree, Self::Error>;
    fn discard_unadmitted(&self, tree: Self::UnadmittedTree) -> Result<(), Self::Error>;
}
