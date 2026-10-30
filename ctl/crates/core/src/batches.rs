//! Pending batch proposals. Contract only.

use crate::evidence::CandidateBinding;

// Plan: forgectl-dynamic-lanes-and-pending-batches
// Intent: derive interference from live inputs while preserving atomic admission.
// Approach: explicit interference provenance and global barriers before pending-batch composition.
// Status: contract types; the derivation, splitting and barrier logic lives in `crate::lanes`. The singleton queue remains authoritative.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InterferenceEdge {
    pub left: String,
    pub right: String,
    pub reason: Interference,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Interference {
    SharedInterface { path: String },
    Dependency,
    SharedResource { resource: String },
    UnknownFootprint,
    GlobalBarrier { path: String },
}
#[derive(Debug, Clone)]
pub struct PendingBatchIntent {
    pub expected_trunk: String,
    pub candidates: Vec<CandidateBinding>,
    pub graph_revision: String,
    pub edges: Vec<InterferenceEdge>,
}
pub trait PendingBatchComposer {
    type UnadmittedTree;
    type Error;
    fn compose(&self, intent: &PendingBatchIntent) -> Result<Self::UnadmittedTree, Self::Error>;
    fn discard_unadmitted(&self, tree: Self::UnadmittedTree) -> Result<(), Self::Error>;
}
