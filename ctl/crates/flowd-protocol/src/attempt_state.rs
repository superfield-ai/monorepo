//! The persisted attempt lifecycle state ([`AttemptState`]) and the cause
//! that moves an attempt into `Stopping` ([`StopCause`]). Pure data and
//! predicates only: the transition table lives in
//! `forge_flowd::attempt_state`, next to the engine that persists it.

use serde::{Deserialize, Serialize};

/// Why an attempt left its forward path and entered `Stopping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCause {
    /// A required step exited non-zero (or exceeded its output budget).
    StepFailed,
    /// Preparation did not finish, or the daemon lost the step's outcome
    /// (crash mid-step; runner could not report).
    Interrupted,
    /// Explicit cancellation.
    Cancelled,
    /// The absolute attempt deadline passed.
    DeadlineExceeded,
    /// The lease between submissions lapsed.
    LeaseExpired,
    /// Another attempt already held the project's one slot at startup.
    Superseded,
    /// Final cleanup of a finished attempt failed; no passing evidence may
    /// be issued for it.
    CleanupFailed,
    /// Cumulative retained output exceeded the execution profile's
    /// `output_retained_bytes` (`execution-profiles-limits`). Execution is
    /// stopped and this is recorded only after confirmed termination.
    OutputLimitExceeded,
    /// On restart, the record said a step was running but no container
    /// with the attempt's persisted runtime name exists: termination is
    /// confirmed-absent, the step's outcome is lost (`runtime-name-reconcile`).
    RuntimeLost,
    /// On restart, the record was still `Preparing` and no container with
    /// the persisted runtime name exists: whether the start happened is
    /// uncertain, and it is never re-run; a retry is a new attempt.
    StartUncertain,
}

impl StopCause {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::StepFailed => "step_failed",
            Self::Interrupted => "interrupted",
            Self::Cancelled => "cancelled",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::LeaseExpired => "lease_expired",
            Self::Superseded => "superseded",
            Self::CleanupFailed => "cleanup_failed",
            Self::OutputLimitExceeded => "output_limit_exceeded",
            Self::RuntimeLost => "runtime_lost",
            Self::StartUncertain => "start_uncertain",
        }
    }
}

/// The explicit lifecycle state persisted on every attempt record
/// (`docs/code-reivew/.../02-durability-lifecycle-and-evidence.md`,
/// "Attempt state machine"). The transition table that admits or refuses
/// a move between two of these lives in `forge_flowd::attempt_state`; this
/// crate only defines the persisted shape and its pure predicates.
///
/// `Preparing → Ready(0) → Running(0) → Ready(1) → … → Finalizing →
/// Succeeded`. Failure, cancellation, deadline and lease expiry go through
/// `Stopping` and end in `Failed`, `Cancelled` or `TimedOut` only once the
/// runtime is confirmed terminated and cleanup confirmed done. An
/// uncertain runtime enters `Reconciling`, then `Unknown` when nothing can
/// be concluded within the reconcile budget. Neither uncertainty state
/// releases the slot or can produce passing evidence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AttemptState {
    #[default]
    Preparing,
    /// Waiting for manifest step `next_step` to be submitted.
    Ready {
        next_step: usize,
    },
    /// Manifest step `step` is executing in the attempt's runtime.
    Running {
        step: usize,
    },
    /// Every required step passed; workspace cleanup in progress.
    Finalizing,
    Succeeded,
    /// Termination requested for `cause`; awaiting confirmed runtime
    /// termination and cleanup.
    Stopping {
        cause: StopCause,
    },
    Failed,
    Cancelled,
    TimedOut,
    /// The runtime's fate is not established. `resumable` is true only when
    /// nothing was running (the attempt was between steps), so the next
    /// submission may continue; otherwise the interrupted step's outcome
    /// is lost and the attempt can only end.
    Reconciling {
        since: u64,
        budget_seconds: u64,
        resumable: bool,
        cause: Option<StopCause>,
    },
    /// No conclusion within the reconcile budget. Holds the slot until the
    /// runtime is confirmed gone: flowd looks again by itself, and a cancel
    /// asks the runtime to end again. Then it ends as failed, cancelled or
    /// timed out, never as a pass.
    Unknown,
}

impl AttemptState {
    /// Terminal: no further transition is legal, except that `Unknown` may
    /// still end through `Stopping` once its runtime is confirmed gone.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::TimedOut | Self::Unknown
        )
    }

    /// Whether the attempt still owns its slot and workspace. Only a
    /// confirmed terminal outcome releases them; `Unknown` never does.
    pub fn holds_slot(&self) -> bool {
        !matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::TimedOut
        )
    }

    /// The only state from which passing evidence (a receipt, a green
    /// report) may be produced.
    pub fn may_emit_success(&self) -> bool {
        *self == Self::Succeeded
    }

    pub fn is_uncertain(&self) -> bool {
        matches!(self, Self::Reconciling { .. } | Self::Unknown)
    }

    /// The manifest step index this state is about, when it names one.
    pub fn step_index(&self) -> Option<usize> {
        match self {
            Self::Ready { next_step } => Some(*next_step),
            Self::Running { step } => Some(*step),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Ready { .. } => "ready",
            Self::Running { .. } => "running",
            Self::Finalizing => "finalizing",
            Self::Succeeded => "succeeded",
            Self::Stopping { .. } => "stopping",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Reconciling { .. } => "reconciling",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for AttemptState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { next_step } => write!(f, "ready({next_step})"),
            Self::Running { step } => write!(f, "running({step})"),
            Self::Stopping { cause } => write!(f, "stopping({})", cause.as_str()),
            other => f.write_str(other.label()),
        }
    }
}
