//! Proposed check evidence path, disconnected from the current collector and verdicts.
use forge_core::evidence::CandidateBinding;
use std::num::NonZeroU64;
// Plan: ci-infrastructure-failure-classes-and-per-check-outcomes, ci-per-check-evidence-carry-forward
// Intent: retain measured infrastructure causes and each check outcome, including missing evidence.
// Approach: one record per check attempt, bound to the exact candidate; memory fields mirror what
//           `watch.rs` already measures (OOM kill and working-set peak are implemented there).
// Status: proposed scaffold; no classifier, automatic rerun or report parser reads or writes this type.
#[derive(Debug, Clone)]
/// Same fields and meaning as `watch::RunSummary`; `None` is absent evidence, never zero.
pub struct MemoryObservation { pub peak_memory_bytes: Option<u64>, pub peak_working_set_bytes: Option<u64>, pub oom_kill: Option<u64> }
#[derive(Debug, Clone)]
pub enum InfrastructureClass { Memory, NonblockingStdout, Transport, LostProcess, MissingReport, Unknown(String) }
#[derive(Debug, Clone)]
pub enum CheckOutcome { Passed { executed: NonZeroU64 }, Failed { failures: NonZeroU64 }, Skipped { reason: String }, Interrupted(InfrastructureClass), Unknown }
#[derive(Debug, Clone)]
pub struct CheckRecord {
    pub candidate: CandidateBinding, pub package: String, pub binary: String,
    pub check: String, pub attempt: NonZeroU64, pub outcome: CheckOutcome,
    pub memory: MemoryObservation,
}
