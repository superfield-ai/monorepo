//! The raw record: one JSONL line per finished (arm, task, run).
//!
//! The raw record holds measurements as the data capture reported them. A
//! field the capture could not supply is `null` (`None`), never `0`. The
//! sources it mirrors: attempts and timestamps come from workctl's execution
//! store, parked causes from its parking store (`ParkReason::as_str`), tokens
//! and cost from the vendor `usage_tokens_field` and `usage_cost_field`.

use serde::{Deserialize, Serialize};

pub const RECORD_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The task's change reached the trunk.
    Merged,
    /// The run ended without a merge and without being parked.
    Failed,
    /// The run ended parked (see `parked_causes`).
    Parked,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Merged => "merged",
            Outcome::Failed => "failed",
            Outcome::Parked => "parked",
        }
    }
}

/// One worker attempt inside a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// A stable fingerprint of the work the attempt produced (for example a
    /// diff hash). `None` when the capture did not record one.
    pub work_fingerprint: Option<String>,
    /// Whether the attempt changed anything the forge could observe.
    pub progressed: Option<bool>,
    /// Wall-clock seconds the attempt took.
    pub secs: Option<u64>,
}

/// What an executor observed for one run. Every measurement is optional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunObservation {
    pub outcome: Outcome,
    /// Free text: why an executor reported the run as failed. Not a metric.
    pub note: Option<String>,
    pub coordination_calls: Option<u64>,
    pub tokens: Option<u64>,
    pub cost_micro_usd: Option<u64>,
    pub attempts: Option<Vec<Attempt>>,
    pub started_at_secs: Option<u64>,
    pub merged_at_secs: Option<u64>,
    pub parked_causes: Option<Vec<String>>,
    pub correct: Option<bool>,
    /// What a coding arm measured beyond the common fields. Absent on every
    /// other kind, and then not written, so older records read unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding: Option<CodingObservation>,
}

/// How a coding run's change ended, before any independent check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOutcome {
    /// The harness reported the change finished.
    Completed,
    /// The harness ended without finishing it.
    Incomplete,
    /// Nobody can tell: the harness reported nothing usable.
    Unresolved,
}

/// An outcome check, made by `checker` about work produced by someone else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    pub checker: String,
    pub passed: bool,
}

/// One coding run, as `forge_eval::coding` judges it. Every measurement is
/// optional: `None` is unknown, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingObservation {
    /// The digest of the coding preregistration this run was made under.
    pub preregistration: String,
    pub evaluated_at: u64,
    /// The harness and model that actually ran. A difference from the
    /// registered arm is a confounder.
    pub harness: String,
    pub model: String,
    /// Who produced the change. A check by the same party is not independent.
    pub generator: String,
    pub change: Option<ChangeOutcome>,
    pub check: Option<CheckRecord>,
    /// Errors the run made again after it had already seen them.
    pub repeated_errors: Option<u64>,
    pub cross_package_regressions: Option<u64>,
    pub cross_branch_regressions: Option<u64>,
    pub authority_violation: Option<bool>,
    /// The resumed workspace held the interrupted session's work before the
    /// harness resumed.
    pub continuity_ok: Option<bool>,
    /// The resumed session was handed what it needed (the harness says).
    pub retrieval_hit: Option<bool>,
    /// Machine seconds spent restoring the session after the interruption.
    pub recovery_secs: Option<u64>,
    /// Human minutes spent on the run, recovery included.
    pub human_minutes: Option<u64>,
}

impl RunObservation {
    /// An observation with the outcome set and nothing measured.
    pub fn unmeasured(outcome: Outcome) -> Self {
        RunObservation {
            outcome,
            note: None,
            coordination_calls: None,
            tokens: None,
            cost_micro_usd: None,
            attempts: None,
            started_at_secs: None,
            merged_at_secs: None,
            parked_causes: None,
            correct: None,
            coding: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRecord {
    pub schema_version: u32,
    pub arm: String,
    pub task: String,
    pub run: u32,
    #[serde(flatten)]
    pub observation: RunObservation,
}

impl RawRecord {
    pub fn new(arm: &str, task: &str, run: u32, observation: RunObservation) -> Self {
        RawRecord {
            schema_version: RECORD_SCHEMA_VERSION,
            arm: arm.to_string(),
            task: task.to_string(),
            run,
            observation,
        }
    }

    pub fn key(&self) -> (String, String, u32) {
        (self.arm.clone(), self.task.clone(), self.run)
    }

    /// The one JSON line for this record, with no trailing newline.
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("a raw record always serializes")
    }
}
