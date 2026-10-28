//! Independent deadline supervision seam. Proposal only; no watchdog process exists.
use crate::backend::IncarnationId;
use crate::journal::ProcessIdentity;
use std::num::NonZeroU64;

// Plan: fastenv-runtime-watchdog
// Intent: one rootless watchdog per domain keeps timed-job deadlines enforced when the request-serving
//         daemon dies; a timed job activates only after its deadline is acknowledged.
// Approach: durable deadline/cgroup enrollment pinned to the exact process identity. Loss of all
//           supervision is reported as unavailable or unknown, never as a met deadline.
// Status: proposed scaffold (Phase 2 refactor: moved out of `containment`); nothing implements it.
#[derive(Debug, Clone)]
pub struct DeadlineIntent {
    pub incarnation: IncarnationId,
    pub process: ProcessIdentity,
    pub deadline_unix_ms: NonZeroU64,
    pub kill_grace_ms: NonZeroU64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogObservation {
    Enrolled,
    Enforced {
        killed_at_unix_ms: NonZeroU64,
    },
    /// The serving daemon is gone; enforcement continues and admission is closed.
    ServingLost,
    Unavailable,
    Unknown(String),
}
pub trait IndependentWatchdog {
    type DeadlineAck;
    type Error;
    fn enroll(&self, intent: &DeadlineIntent) -> Result<Self::DeadlineAck, Self::Error>;
    fn observe(&self, incarnation: &IncarnationId) -> Result<WatchdogObservation, Self::Error>;
}
