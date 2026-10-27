//! Proposed check evidence path, disconnected from the current collector and verdicts.
use forge_core::hero_pass::CandidateBinding;
use std::num::NonZeroU64;
// Plan: ci-run-records-oom-kill-as-infrastructure-failure,
//       ci-infrastructure-failure-classes-and-per-check-outcomes
// Intent: retain measured infrastructure causes and each check outcome, including missing evidence.
// Approach: preserve original attempts and distinguish memory working set from current peak metric.
// Status: shapes only; no runtime classifier, automatic rerun or report parser is changed.
pub struct MemoryObservation { pub peak_bytes: Option<u64>, pub anon_plus_shmem_bytes: Option<u64>, pub oom_kills: Option<u64> }
pub enum InfrastructureClass { Memory, NonblockingStdout, Transport, LostProcess, MissingReport, Unknown(String) }
pub enum CheckOutcome { Passed { executed: NonZeroU64 }, Failed { failures: NonZeroU64 }, Skipped { reason: String }, Interrupted(InfrastructureClass), Unknown }
pub struct CheckRecord {
    pub candidate: CandidateBinding, pub package: String, pub binary: String,
    pub check: String, pub attempt: NonZeroU64, pub outcome: CheckOutcome,
    pub memory: MemoryObservation,
}
// Plan: ci-flake-audit-and-recheck-log
// Intent: no candidate-induced flake or mere mixed observation can grant a skip.
// Approach: fixed candidate/trunk grading precedes audit authority; affected admissions remain linked.
// Status: no audit is persisted, no test is skipped and no schedule is added.
pub enum FlakeGrade { Unresolved, Deterministic, CandidateRegression, FlakyOnUnchangedTrunk }
pub struct FlakeAuditIntent {
    pub repair_feature: String, pub test_identity: String,
    pub fixed_tree_attempts: Vec<CheckRecord>, pub trunk_attempts: Vec<CheckRecord>,
    pub expires_unix_ms: NonZeroU64, pub affected_admissions: Vec<CandidateBinding>,
    pub grade: FlakeGrade,
}
// Plan: ci-merge-runs-select-by-symbol-graph
// Intent: symbolic reachability remains shadow evidence until owner-approved activation.
// Approach: preserve package baseline and named unknown-input fallbacks for every comparison.
// Status: no selector or package set is changed; no scheduled full backstop is introduced.
pub enum Unplaceable {
    Macro, BuildScript, Cfg, EmbeddedInput, GenericOrTraitSignature, PublicApi, AnalyzerError,
}
pub struct SymbolSelectionIntent {
    pub candidate: CandidateBinding, pub package_baseline: Vec<String>,
    pub proposed_tests: Vec<String>, pub unknowns: Vec<Unplaceable>,
    pub same_candidate_comparison: Option<[u8; 32]>,
}
/// Review connection to the separate sandbox proposal; produces no run or verdict.
pub struct CiReviewPlan {
    pub protected_runner: forge_sandbox::hero_pass::ProtectedRunnerIntent,
    pub job: forge_sandbox::hero_pass::NativeJobIntent,
    pub selection: SymbolSelectionIntent,
    pub checks: Vec<CheckRecord>,
    pub carry: forge_core::hero_pass::CarryForwardIntent,
    pub flake_audits: Vec<FlakeAuditIntent>,
    pub pending_batch: forge_core::hero_pass::PendingBatchIntent,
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
