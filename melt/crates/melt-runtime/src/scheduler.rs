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
// Status: the controller is `scheduler_controller.rs` (library, advisory evidence). This proposal type
//         is not read by it and starts nothing.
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
pub struct WorkerActivity {
    pub incarnation: IncarnationId,
    pub sequence: NonZeroU64,
    pub active_claims: Vec<String>,
}
pub trait SchedulerAuthority {
    type DrainAcknowledgment;
    type Error;
    fn drain(
        &self,
        incarnation: &IncarnationId,
        controller_epoch: NonZeroU64,
    ) -> Result<Self::DrainAcknowledgment, Self::Error>;
    fn stop_after_drain(
        &self,
        acknowledgment: Self::DrainAcknowledgment,
    ) -> Result<(), Self::Error>;
}

// Plan: melt-scheduler-event-sources
// Intent: bounded schedule, webhook and database-event adapters with durable source identity and
//         idempotent enqueue through the application API.
// Approach: authenticate the source first, then enqueue once per durable source key; timezone and
//           missed-run policy are explicit. Unsupported triggers refuse before publication.
// Status: built as a library in `event_sources.rs` (advisory evidence). No webhook listener or
//         database listener process exists, and `TriggerIntent` here is only the validated input shape.
//         The `Schedule` shape is retired (plan: melt-queue-schedule-sweep): `check_intent` refuses it
//         and points at the melt-queue schedule API, whose rows the API server sweep fires (TQ-D-010).
#[derive(Debug, Clone)]
pub enum TriggerIntent {
    /// Retired. Refused before publication by `event_sources::check_intent`.
    Schedule {
        timezone: String,
        missed_runs: MissedRuns,
        source_id: String,
    },
    Webhook {
        source_id: String,
        authenticated_sender: String,
        max_burst: NonZeroU64,
    },
    DatabaseEvent {
        source_id: String,
        durable_cursor: String,
    },
}
#[derive(Debug, Clone)]
pub enum MissedRuns {
    Skip,
    CatchUp { max: NonZeroU64 },
}
pub trait TriggerSource {
    type VerifiedEvent;
    type Error;
    fn authenticate(
        &self,
        trigger: &TriggerIntent,
        raw: &[u8],
    ) -> Result<Self::VerifiedEvent, Self::Error>;
    /// One queued logical task per source key, whatever the delivery count.
    fn enqueue_once(
        &self,
        event: &Self::VerifiedEvent,
        source_key: &str,
    ) -> Result<Observed<String>, Self::Error>;
}

// Plan: melt-scheduler-recovery-acceptance
// Intent: independent real-worker recovery proof for the scheduler: persisted controller epochs,
//         reservations and worker/API state reconcile across scheduler and service death with no
//         duplicate capacity or stale authority, and one business effect survives a lost completion.
// Approach: the feature's run (scheduler, API and Worker loops on real native containers and Postgres)
//           is checked against this contract with FastEnv's shared acceptance shape, not a copy. The
//           destination's own deduplication or fence is a required case, independent of queue tokens.
// Status: proposed scaffold. No run, test or fixture exists; the contract is a proposal and refuses
//         every run with `ContractIsProposal`.
use fastenv::conformance::acceptance::{
    AcceptanceContract, CaseRole, RequiredCase, PROPOSED_VERSION,
};
use fastenv::conformance::EvidenceTier;
const SCHEDULER_LOOPS: &[&str] = &[
    "melt-scheduler",
    "melt-api",
    "melt-worker",
    "postgres",
    "fastenv",
];
pub const RECOVERY_ACCEPTANCE: AcceptanceContract = AcceptanceContract {
    feature: "melt-scheduler-recovery-acceptance",
    version: PROPOSED_VERSION,
    // Real native containers: a fixture, Docker or local-launcher run never satisfies it.
    minimum_tier: EvidenceTier::Grant,
    protected_required: true,
    cases: &[
        RequiredCase { id: "sched-epoch-reservation-reconcile", role: CaseRole::Positive,
            claim: "after scheduler and service death, epochs, reservations and worker/API state reconcile without duplicate capacity", real_processes: SCHEDULER_LOOPS },
        RequiredCase { id: "sched-lost-completion-one-effect", role: CaseRole::Positive,
            claim: "a completion lost after a durable effect leaves exactly one business effect", real_processes: SCHEDULER_LOOPS },
        RequiredCase { id: "sched-stale-worker-fenced", role: CaseRole::Refusal,
            claim: "a resumed stale worker cannot act under its old authority", real_processes: SCHEDULER_LOOPS },
        RequiredCase { id: "sched-slow-readiness-and-backoff", role: CaseRole::Positive,
            claim: "slow readiness and restart backoff do not double-start or abandon work", real_processes: SCHEDULER_LOOPS },
        RequiredCase { id: "sched-claim-drain-race", role: CaseRole::Positive,
            claim: "a claim racing a drain is either completed or released, never lost", real_processes: SCHEDULER_LOOPS },
        RequiredCase { id: "sched-defeat-no-destination-dedup", role: CaseRole::DefeatRun,
            claim: "with destination deduplication removed, the duplicate effect is detected", real_processes: SCHEDULER_LOOPS },
        RequiredCase { id: "sched-defeat-adopt-by-name", role: CaseRole::DefeatRun,
            claim: "adopting by service name instead of incarnation is detected as wrong-incarnation control", real_processes: SCHEDULER_LOOPS },
    ],
};
