//! Scheduler proposal.

use crate::provider_migration::Observed;
use fastenv::reservations::ReservationIntent;
use std::num::NonZeroU64;

// Plan: melt-scheduler, melt-scheduler-event-sources
// Intent: scale against FastEnv capacity and authenticated worker activity, and deduplicate inputs.
// Approach: separate queue hints, claimed effects and controller authority; stale is never idle.
// Status: contract only; no scheduler, timer, webhook or database listener starts.
#[derive(Debug, Clone)]
pub struct SchedulerIntent {
    pub reservation: ReservationIntent,
    pub min_replicas: u64,
    pub idle_after_ms: NonZeroU64,
    pub drain_grace_ms: NonZeroU64,
    pub restart_budget: NonZeroU64,
    pub activity: Observed<WorkerActivity>,
}
#[derive(Debug, Clone)]
pub struct WorkerActivity { pub incarnation: String, pub sequence: NonZeroU64, pub active_claims: Vec<String> }
#[derive(Debug, Clone)]
pub enum TriggerIntent {
    Schedule { timezone: String, missed_runs: MissedRuns, source_id: String },
    Webhook { source_id: String, authenticated_sender: String, max_burst: NonZeroU64 },
    DatabaseEvent { source_id: String, durable_cursor: String },
}
#[derive(Debug, Clone)]
pub enum MissedRuns { Skip, CatchUp { max: NonZeroU64 } }
pub trait SchedulerAuthority {
    type DrainAcknowledgment;
    type Error;
    fn drain(&self, incarnation: &str, controller_epoch: NonZeroU64)
        -> Result<Self::DrainAcknowledgment, Self::Error>;
    fn stop_after_drain(&self, acknowledgment: Self::DrainAcknowledgment)
        -> Result<(), Self::Error>;
}
