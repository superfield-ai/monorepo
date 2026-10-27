//! Proposed check evidence path, disconnected from the current collector and verdicts.
use forge_core::evidence::CandidateBinding;
use std::num::NonZeroU64;
// Plan: ci-run-records-oom-kill-as-infrastructure-failure,
//       ci-infrastructure-failure-classes-and-per-check-outcomes
// Intent: retain measured infrastructure causes and each check outcome, including missing evidence.
// Approach: preserve original attempts and distinguish memory working set from current peak metric.
// Status: shapes only; no runtime classifier, automatic rerun or report parser is changed.
#[derive(Debug, Clone)]
pub struct MemoryObservation { pub peak_bytes: Option<u64>, pub anon_plus_shmem_bytes: Option<u64>, pub oom_kills: Option<u64> }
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
