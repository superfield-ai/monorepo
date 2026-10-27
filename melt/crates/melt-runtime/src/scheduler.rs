//! Scheduler proposal.

use crate::provider_migration::Observed;
use fastenv::backend::IncarnationId;
use fastenv::reservations::ReservationIntent;
use std::num::NonZeroU64;

// Plan: melt-scheduler
// Intent: scale specialized workers from zero against FastEnv-owned epochs and atomic reservations,
//         with authenticated activity, atomic drain before stopping exact incarnations, and backoff.
// Approach: queue hints, claimed effects and controller authority stay separate; stale is never idle.
//           The reservation authority is `fastenv::reservations::ControllerReservations`; no second store.
// Status: contract only; no scheduler, timer or controller client starts.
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
pub struct WorkerActivity { pub incarnation: IncarnationId, pub sequence: NonZeroU64, pub active_claims: Vec<String> }
pub trait SchedulerAuthority {
    type DrainAcknowledgment;
    type Error;
    fn drain(&self, incarnation: &IncarnationId, controller_epoch: NonZeroU64)
        -> Result<Self::DrainAcknowledgment, Self::Error>;
    fn stop_after_drain(&self, acknowledgment: Self::DrainAcknowledgment)
        -> Result<(), Self::Error>;
}

// Plan: melt-scheduler-event-sources
// Intent: bounded schedule, webhook and database-event adapters with durable source identity and
//         idempotent enqueue through the application API.
// Approach: authenticate the source first, then enqueue once per durable source key; timezone and
//           missed-run policy are explicit. Unsupported triggers refuse before publication.
// Status: contract only; no timer, webhook listener or database listener exists.
#[derive(Debug, Clone)]
pub enum TriggerIntent {
    Schedule { timezone: String, missed_runs: MissedRuns, source_id: String },
    Webhook { source_id: String, authenticated_sender: String, max_burst: NonZeroU64 },
    DatabaseEvent { source_id: String, durable_cursor: String },
}
#[derive(Debug, Clone)]
pub enum MissedRuns { Skip, CatchUp { max: NonZeroU64 } }
pub trait TriggerSource {
    type VerifiedEvent;
    type Error;
    fn authenticate(&self, trigger: &TriggerIntent, raw: &[u8]) -> Result<Self::VerifiedEvent, Self::Error>;
    /// One queued logical task per source key, whatever the delivery count.
    fn enqueue_once(&self, event: &Self::VerifiedEvent, source_key: &str) -> Result<Observed<String>, Self::Error>;
}
