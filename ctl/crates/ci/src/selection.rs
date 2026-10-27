//! Selection proposal.

use forge_core::evidence::CandidateBinding;
use crate::check_evidence::CheckRecord;
use crate::flake_audit::FlakeAuditIntent;
use forge_core::evidence::CarryForwardIntent;
use forge_core::batches::PendingBatchIntent;

// Plan: ci-merge-runs-select-by-symbol-graph
// Intent: symbolic reachability remains shadow evidence until owner-approved activation.
// Approach: preserve package baseline and named unknown-input fallbacks for every comparison.
// Status: no selector or package set is changed; no scheduled full backstop is introduced.
#[derive(Debug, Clone)]
pub enum Unplaceable {
    Macro, BuildScript, Cfg, EmbeddedInput, GenericOrTraitSignature, PublicApi, AnalyzerError,
}
#[derive(Debug, Clone)]
pub struct SymbolSelectionIntent {
    pub candidate: CandidateBinding, pub package_baseline: Vec<String>,
    pub proposed_tests: Vec<String>, pub unknowns: Vec<Unplaceable>,
    pub same_candidate_comparison: Option<[u8; 32]>,
}
/// Review connection to the separate sandbox proposal; produces no run or verdict.
pub struct CiReviewPlan {
    pub protected_runner: forge_sandbox::protected_runner::ProtectedRunnerIntent,
    pub job: forge_sandbox::native_execution::NativeJobIntent,
    pub selection: SymbolSelectionIntent,
    pub checks: Vec<CheckRecord>,
    pub carry: CarryForwardIntent,
    pub flake_audits: Vec<FlakeAuditIntent>,
    pub pending_batch: PendingBatchIntent,
}

impl CiReviewPlan {
    /// Structural discrepancies only. An empty list grants neither reuse nor merge authority.
    pub fn mismatched_bindings(&self) -> Vec<&'static str> {
        let mut mismatches = Vec::new();
        if self.job.candidate != self.protected_runner.exact_candidate
            || self.job.candidate != self.selection.candidate
            || self.job.candidate != self.carry.to {
            mismatches.push("job/selection/carry target candidate");
        }
        if self.checks.iter().any(|check| check.candidate != self.job.candidate) {
            mismatches.push("check evidence exact candidate");
        }
        if self.pending_batch.expected_trunk != self.job.candidate.base
            || !self.pending_batch.candidates.contains(&self.job.candidate) {
            mismatches.push("pending batch trunk/candidate membership");
        }
        for audit in &self.flake_audits {
            if audit.fixed_tree_attempts.iter().any(|attempt| attempt.candidate != self.job.candidate) {
                mismatches.push("flake candidate attempts fixed tree");
            }
        }
        mismatches
    }
}
