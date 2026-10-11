//! The context-operation record and its transitions (`architecture.md`
//! §7.2). State names describe context operations; execution attempts keep
//! their own lifecycle. `transition` is the one pure function every driver
//! calls; nothing persists or dispatches inside it.

use super::plan::{CapacityPool, OperationPlan};
use forge_flowd_protocol::OperationId;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// The §7.2 states, one variant each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OperationState {
    Queued,
    Running {
        step: String,
    },
    Waiting {
        reason: String,
        until: u64,
    },
    CandidateReady {
        candidate_digest: String,
    },
    Validating {
        candidate_digest: String,
    },
    Completed {
        publication_receipt: Option<String>,
    },
    Superseded {
        reason: String,
    },
    Blocked {
        reason: String,
    },
    Failed {
        error: String,
    },
    CancelRequested {
        fence: u64,
        from: Box<OperationState>,
    },
    Cancelled {
        disposition: String,
    },
}

impl OperationState {
    pub fn name(&self) -> &'static str {
        match self {
            OperationState::Queued => "queued",
            OperationState::Running { .. } => "running",
            OperationState::Waiting { .. } => "waiting",
            OperationState::CandidateReady { .. } => "candidate_ready",
            OperationState::Validating { .. } => "validating",
            OperationState::Completed { .. } => "completed",
            OperationState::Superseded { .. } => "superseded",
            OperationState::Blocked { .. } => "blocked",
            OperationState::Failed { .. } => "failed",
            OperationState::CancelRequested { .. } => "cancel_requested",
            OperationState::Cancelled { .. } => "cancelled",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            OperationState::Completed { .. }
                | OperationState::Superseded { .. }
                | OperationState::Failed { .. }
                | OperationState::Cancelled { .. }
        )
    }

    /// Holds a capacity slot: the states in which an executor may be busy.
    pub fn occupies_capacity(&self) -> bool {
        matches!(self, OperationState::Running { .. })
    }
}

/// An executor's lease on a running operation; the fence token is what a
/// late publication is checked against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub holder: String,
    pub fence: u64,
    pub expires_at: u64,
}

/// Resource usage, accumulated per operation and rolled up per domain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub wall_time_secs: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub tokens: u64,
    pub model_calls: u64,
    pub cost_units: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.wall_time_secs += other.wall_time_secs;
        self.input_bytes += other.input_bytes;
        self.output_bytes += other.output_bytes;
        self.tokens += other.tokens;
        self.model_calls += other.model_calls;
        self.cost_units += other.cost_units;
    }
}

/// One step's durable progress.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    pub step_id: String,
    pub status: forge_flow_model::types::StepStatus,
    pub conclusion: Option<forge_flow_model::types::StepConclusion>,
    pub attempt: u32,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub output_digest: Option<String>,
    pub usage: Usage,
}

/// Where the operation's inputs came from: a pinned namespace snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputSnapshotRef {
    pub namespace: String,
    pub commit_seq: u64,
    pub digest: String,
}

/// A blocked or parked operation says why in two registers: `public` is
/// what any reader with access to the operation sees; `private` is for the
/// owner only and never leaves the record through the visible view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkReason {
    pub owner: String,
    pub public: String,
    #[serde(default)]
    pub private: Option<String>,
}

/// The durable record: everything written before dependent work dispatches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub format_version: u32,
    pub operation_id: OperationId,
    pub causation_id: String,
    pub namespace: String,
    pub domain: String,
    pub pool: CapacityPool,
    pub idempotency_key: String,
    pub request_digest: String,
    pub plan: OperationPlan,
    pub input_snapshot: InputSnapshotRef,
    pub state: OperationState,
    pub attempt: u32,
    pub lease: Option<Lease>,
    /// Monotonic per operation; every lease grant takes the next value.
    pub last_fence: u64,
    /// A cancellation fence, recorded before any cancellation is acknowledged.
    pub cancellation_fence: Option<u64>,
    pub steps: Vec<StepRecord>,
    pub usage: Usage,
    pub last_error: Option<String>,
    pub park: Option<ParkReason>,
    pub output_digests: Vec<String>,
    pub admitted_at: u64,
    pub updated_at: u64,
}

pub const RECORD_FORMAT_VERSION: u32 = 1;

/// What a driver asks the state machine to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A lease was granted: `queued → running` on the next step.
    LeaseGranted {
        step: String,
    },
    /// The running step needs a retry or external evidence.
    Wait {
        reason: String,
        until: u64,
    },
    /// A waiting operation is eligible again under the limits.
    Eligible,
    /// The running step retained its output; the plan is done.
    OutputRetained {
        candidate_digest: String,
    },
    /// A step finished; another step follows (stays running on it).
    StepAdvanced {
        next_step: String,
    },
    /// contextctl took the candidate for acceptance.
    ValidationStarted,
    Accepted {
        publication_receipt: Option<String>,
    },
    Superseded {
        reason: String,
    },
    Blocked {
        reason: ParkReason,
    },
    Resumed,
    Failed {
        error: String,
    },
    /// A durable cancellation fence was recorded.
    CancelFenced {
        fence: u64,
    },
    CancelCleanup {
        disposition: String,
    },
    /// A publication receipt predating the cancellation was found.
    CancelFoundPublication {
        publication_receipt: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTransition {
    pub from: &'static str,
    pub event: String,
}

impl std::fmt::Display for InvalidTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no transition from {} on {}", self.from, self.event)
    }
}

impl std::error::Error for InvalidTransition {}

/// The §7.2 diagram, arrow by arrow. Anything not drawn is refused.
pub fn transition(
    state: &OperationState,
    event: &Event,
) -> Result<OperationState, InvalidTransition> {
    use OperationState as S;
    let refuse = || InvalidTransition {
        from: state.name(),
        event: format!("{event:?}"),
    };
    Ok(match (state, event) {
        (S::Queued, Event::LeaseGranted { step }) => S::Running { step: step.clone() },
        (S::Queued, Event::CancelFenced { .. }) => S::Cancelled {
            disposition: "cancelled before any step ran".to_string(),
        },
        (S::Running { .. }, Event::StepAdvanced { next_step }) => S::Running {
            step: next_step.clone(),
        },
        (S::Running { .. }, Event::Wait { reason, until }) => S::Waiting {
            reason: reason.clone(),
            until: *until,
        },
        (S::Running { .. }, Event::OutputRetained { candidate_digest }) => S::CandidateReady {
            candidate_digest: candidate_digest.clone(),
        },
        (S::Running { .. }, Event::Failed { error }) => S::Failed {
            error: error.clone(),
        },
        // The outcome of an external effect is unknown: parked, never retried
        // until the owning system reconciles it.
        (S::Running { .. }, Event::Blocked { reason }) => S::Blocked {
            reason: reason.public.clone(),
        },
        (S::Blocked { .. }, Event::Failed { error }) => S::Failed {
            error: error.clone(),
        },
        (S::Waiting { .. }, Event::Eligible) => S::Queued,
        (S::CandidateReady { candidate_digest }, Event::ValidationStarted) => S::Validating {
            candidate_digest: candidate_digest.clone(),
        },
        (
            S::Validating { .. },
            Event::Accepted {
                publication_receipt,
            },
        ) => S::Completed {
            publication_receipt: publication_receipt.clone(),
        },
        (S::Validating { .. }, Event::Superseded { reason }) => S::Superseded {
            reason: reason.clone(),
        },
        (S::Validating { .. }, Event::Blocked { reason }) => S::Blocked {
            reason: reason.public.clone(),
        },
        (S::Blocked { .. }, Event::Resumed) => S::Queued,
        (
            S::Running { .. }
            | S::Waiting { .. }
            | S::CandidateReady { .. }
            | S::Validating { .. }
            | S::Blocked { .. },
            Event::CancelFenced { fence },
        ) => S::CancelRequested {
            fence: *fence,
            from: Box::new(state.clone()),
        },
        (S::CancelRequested { .. }, Event::CancelCleanup { disposition }) => S::Cancelled {
            disposition: disposition.clone(),
        },
        (
            S::CancelRequested { .. },
            Event::CancelFoundPublication {
                publication_receipt,
            },
        ) => S::Completed {
            publication_receipt: Some(publication_receipt.clone()),
        },
        _ => return Err(refuse()),
    })
}

impl OperationRecord {
    /// Step ids that have concluded successfully.
    pub fn done_steps(&self) -> HashSet<String> {
        self.steps
            .iter()
            .filter(|s| s.conclusion.as_ref().is_some_and(|c| c.is_success()))
            .map(|s| s.step_id.clone())
            .collect()
    }

    pub fn step_mut(&mut self, id: &str) -> Option<&mut StepRecord> {
        self.steps.iter_mut().find(|s| s.step_id == id)
    }
}

/// The view any authorized reader gets: the public reason of a blocked or
/// parked operation, never the private label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleOperation {
    pub operation_id: OperationId,
    pub namespace: String,
    pub domain: String,
    pub pool: CapacityPool,
    pub state: String,
    pub attempt: u32,
    pub current_step: Option<String>,
    pub blocked_reason: Option<String>,
    pub park_owner: Option<String>,
    pub usage: Usage,
    pub last_error: Option<String>,
    pub updated_at: u64,
}

impl From<&OperationRecord> for VisibleOperation {
    fn from(r: &OperationRecord) -> Self {
        let current_step = match &r.state {
            OperationState::Running { step } => Some(step.clone()),
            _ => None,
        };
        let blocked_reason = match &r.state {
            OperationState::Blocked { reason } => Some(reason.clone()),
            OperationState::Waiting { reason, .. } => Some(reason.clone()),
            _ => r.park.as_ref().map(|p| p.public.clone()),
        };
        VisibleOperation {
            operation_id: r.operation_id,
            namespace: r.namespace.clone(),
            domain: r.domain.clone(),
            pool: r.pool,
            state: r.state.name().to_string(),
            attempt: r.attempt,
            current_step,
            blocked_reason,
            park_owner: r.park.as_ref().map(|p| p.owner.clone()),
            usage: r.usage,
            last_error: r.last_error.clone(),
            updated_at: r.updated_at,
        }
    }
}
