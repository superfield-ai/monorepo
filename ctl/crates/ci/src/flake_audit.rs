//! Flake audit proposal.

use crate::check_evidence::CheckRecord;
use forge_core::evidence::CandidateBinding;
use std::num::NonZeroU64;

// Plan: ci-flake-audit-and-recheck-log
// Intent: no candidate-induced flake or mere mixed observation can grant a skip.
// Approach: fixed candidate/trunk grading precedes audit authority; affected admissions remain linked.
// Status: no audit is persisted, no test is skipped and no schedule is added.
#[derive(Debug, Clone, Copy)]
pub enum FlakeGrade {
    Unresolved,
    Deterministic,
    CandidateRegression,
    FlakyOnUnchangedTrunk,
}
#[derive(Debug, Clone)]
pub struct FlakeAuditIntent {
    pub repair_feature: String,
    pub test_identity: String,
    pub fixed_tree_attempts: Vec<CheckRecord>,
    pub trunk_attempts: Vec<CheckRecord>,
    pub expires_unix_ms: NonZeroU64,
    pub affected_admissions: Vec<CandidateBinding>,
    pub grade: FlakeGrade,
}
