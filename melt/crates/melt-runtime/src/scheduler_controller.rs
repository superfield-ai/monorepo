//! The Melt scheduler controller: scale one worker type from zero, within a ceiling, against
//! FastEnv-owned controller epochs and atomic replica reservations.
//!
//! Canonical: `melt/docs/design/scheduler.md` ("The controller"), `docs/technical/runtime-architecture/06-scheduler.md`,
//! `crates/fastenv/docs/service-seam.md` ("The controller and replica reservations, as implemented").
//!
//! Plan: melt-scheduler.
//!
//! Rules this file keeps:
//! - There is no second authority store. Epochs, the replica ceiling and the ancestry budget belong to
//!   `fastenv::reservations`. [`ControllerClient`] is the seam and [`FastenvController`] the one implementation.
//!   The only thing persisted here is [`RestartState`] (restart backoff, first-seen times, cleanup in flight),
//!   which grants no capacity and is never read as capacity.
//! - Capacity counts every held replica state (prepared, starting, running, draining, uncertain, and a replica
//!   whose cleanup is not acknowledged). A running-only count is the defeat run.
//! - Idle comes only from authenticated worker activity (`QueueApi::idle_workers`). Queue depth and CPU use
//!   never mark a worker idle. A stale, silent or unobserved worker is unknown and never drained.
//! - A queue that cannot be read is unknown, never empty: it scales nothing up beyond `min`.
//! - A drain is atomic in the queue API (`begin_drain`) before the exact incarnation is stopped. The stop
//!   names the incarnation the authority bound, never a service name.
//! - The lease is renewed on its own thread while a pass runs, so a provider call longer than the lease does not
//!   lapse it. The thread only renews the held epoch. It never acquires one.
//! - A lease that lapsed with no successor is taken back as a new epoch and is not reported as fenced.
//! - A lost epoch is never acted on. The scheduler tries one fresh acquisition: a successor's live lease makes it standby
//!   and mutates nothing. An epoch refused in the middle of a tick ends that tick.
//! - A wake only hastens the next tick. Polling at `reconcile_interval_ms` is independent of wakes, so a lost
//!   notification delays work by at most that interval.
//! - Event-source triggers (schedule, webhook, database event) never reach the controller. [`TriggerConfig::check`]
//!   refuses them: `event_sources.rs` enqueues for them and the controller scales from the queue.
//!
//! Evidence: the unit and integration tests drive the real `fastenv::reservations::Reservations` authority
//! with a fixture queue API and a fixture launcher. That is advisory developer-host evidence. No real container,
//! real Postgres queue or protected profile has run this controller.

use crate::provider_migration::Observed;
use crate::scheduler::TriggerIntent;
use fastenv::backend::{
    DeploymentId, Generation, IncarnationId, RequestId, Scope, ServiceId, SessionId,
};
use fastenv::journal::Clock;
use fastenv::reservations::{
    ControllerIdentity, Replica, ReplicaState, ReservationError, ReservationIntent, Reservations,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

/// Chapter 6 defaults.
pub const DEFAULT_RENEW_EVERY_MS: u64 = 5_000;
pub const BACKOFF_BASE_MS: u64 = 1_000;
pub const BACKOFF_CAP_MS: u64 = 300_000;
/// Three successive failures mark the type degraded.
pub const DEGRADED_AFTER: u32 = 3;
const STATE_VERSION: u32 = 1;
/// A replica stop that has failed this many times in a row is reported by name ([`TickReport::stop_failing`]),
/// and one whose last stop then has no answer is marked [`ReplicaState::Uncertain`]. A launcher asks the provider
/// to try that many stops at once, and then one every [`STOP_RETRY_EVERY`].
pub const STOP_TRIES: u32 = 3;
pub const STOP_RETRY_EVERY: Duration = Duration::from_secs(30);

// ---- configuration --------------------------------------------------------------------------------

/// How long a new replica has to report ready before it is stopped and counted as a failed start. Kept grant-host
/// runs showed starts of up to 63 s on a host under disk load: this is about twice that
/// (`docs/design/scheduler.md`, "The readiness wait").
pub const DEFAULT_READY_BUDGET_MS: u64 = 120_000;

/// The three budgets are separate SLOs to validate (chapter 6), never one number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    /// Native launch segment: from reservation to the launcher returning an incarnation.
    pub launch_ms: u64,
    /// Preparation, binding, initialization and registration: from the start to `accepting` activity.
    pub ready_ms: u64,
    /// Detection plus claim delay. Observed as the age of the oldest pending task.
    pub queue_to_work_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ScaleConfig {
    pub agent_type: String,
    pub min: u64,
    pub max: u64,
    /// Concurrency slots one replica serves.
    pub slots_per_replica: u64,
    pub idle_after_ms: u64,
    /// A report older than this is unknown, never idle.
    pub stale_after_ms: u64,
    pub reconcile_interval_ms: u64,
    pub renew_every_ms: u64,
    pub drain_grace_ms: u64,
    pub budgets: Budgets,
    /// A failure count resets only after a worker stays ready this long.
    pub stable_after_ms: u64,
    pub memory_bytes: u64,
    pub pids: u64,
    /// Seeds the backoff jitter. Tests pin it.
    pub jitter_seed: u64,
}

impl ScaleConfig {
    pub fn new(agent_type: &str, min: u64, max: u64) -> ScaleConfig {
        ScaleConfig {
            agent_type: agent_type.to_owned(),
            min,
            max,
            slots_per_replica: 1,
            idle_after_ms: 120_000,
            stale_after_ms: 15_000,
            reconcile_interval_ms: 1_000,
            renew_every_ms: DEFAULT_RENEW_EVERY_MS,
            drain_grace_ms: 30_000,
            budgets: Budgets {
                launch_ms: 500,
                ready_ms: DEFAULT_READY_BUDGET_MS,
                queue_to_work_ms: 3_000,
            },
            stable_after_ms: 60_000,
            memory_bytes: 64 << 20,
            pids: 32,
            jitter_seed: 0x9e37_79b9_7f4a_7c15,
        }
    }

    /// A configuration that cannot be honoured is refused before any side effect.
    pub fn validate(&self) -> Result<(), String> {
        if !valid_type(&self.agent_type) {
            return Err("agent_type must be 1 to 64 of [A-Za-z0-9_-]".into());
        }
        if self.max == 0 {
            return Err("max must be at least 1".into());
        }
        if self.min > self.max {
            return Err(format!("min {} exceeds max {}", self.min, self.max));
        }
        let nonzero = [
            ("slots_per_replica", self.slots_per_replica),
            ("idle_after_ms", self.idle_after_ms),
            ("stale_after_ms", self.stale_after_ms),
            ("reconcile_interval_ms", self.reconcile_interval_ms),
            ("renew_every_ms", self.renew_every_ms),
            ("drain_grace_ms", self.drain_grace_ms),
            ("launch_budget", self.budgets.launch_ms),
            ("ready_budget", self.budgets.ready_ms),
            ("queue_to_work_budget", self.budgets.queue_to_work_ms),
            ("memory_bytes", self.memory_bytes),
            ("pids", self.pids),
        ];
        for (name, v) in nonzero {
            if v == 0 {
                return Err(format!("{name} must be nonzero"));
            }
        }
        // Readiness includes the launch segment, so a ready budget below the launch budget is a typo.
        if self.budgets.ready_ms < self.budgets.launch_ms {
            return Err("ready_budget must cover launch_budget".into());
        }
        Ok(())
    }
}

fn valid_type(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What triggers worker capacity. Only the queue is built.
#[derive(Debug, Clone)]
pub enum TriggerConfig {
    /// Pending tasks of the agent type in `melt-queue`.
    Queue,
    /// Schedule, webhook and database-event adapters belong to `melt-scheduler-event-sources`.
    Event(TriggerIntent),
}

impl TriggerConfig {
    /// `Ok` only for a supported trigger. An unsupported one is refused before anything is published.
    pub fn check(&self) -> Result<(), Unsupported> {
        match self {
            TriggerConfig::Queue => Ok(()),
            TriggerConfig::Event(t) => Err(Unsupported {
                trigger: match t {
                    TriggerIntent::Schedule { .. } => "schedule",
                    TriggerIntent::Webhook { .. } => "webhook",
                    TriggerIntent::DatabaseEvent { .. } => "database_event",
                },
                reason: "no adapter exists; it is owned by melt-scheduler-event-sources",
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported {
    pub trigger: &'static str,
    pub reason: &'static str,
}

// ---- seams ----------------------------------------------------------------------------------------

/// Why the controller authority refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtlError {
    /// The authority holds another epoch, or none: another controller took the deployment. The caller stops acting.
    Fenced(String),
    /// The authority still holds this epoch, but its lease expired. No successor took it. The caller does nothing
    /// more under it and acquires a new one.
    Lapsed(String),
    /// Another session holds a live lease.
    Held,
    /// Cleanup of the bound incarnation is not reconciled (live or unknown). Capacity stays held.
    CleanupPending(String),
    /// Any other refusal: ceiling, budget, generation, state diagram.
    Refused(String),
    /// The authority cannot answer. Never read as free capacity.
    Unavailable(String),
}

/// The controller authority. FastEnv owns it; nothing here stores epochs or capacity.
pub trait ControllerClient {
    /// A fresh epoch for this controller, or its own live lease back.
    fn acquire(&self) -> Result<u64, CtlError>;
    fn renew(&self, epoch: u64) -> Result<(), CtlError>;
    /// Every replica reservation held for the deployment, in every state.
    fn replicas(&self) -> Result<Vec<Replica>, CtlError>;
    fn reserve(&self, epoch: u64, request: &str, max: u64) -> Result<Replica, CtlError>;
    fn set_state(
        &self,
        epoch: u64,
        replica: &str,
        to: ReplicaState,
        incarnation: Option<&IncarnationId>,
    ) -> Result<Replica, CtlError>;
    /// Frees capacity only once the authority reconciles cleanup.
    fn release(&self, epoch: u64, replica: &str) -> Result<(), CtlError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerReg {
    Starting,
    Accepting,
    Draining,
    Stopped,
}

/// One registry row, from the authenticated worker API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerView {
    /// The replica ID the scheduler allocated.
    pub worker_id: String,
    pub incarnation: String,
    pub state: WorkerReg,
    pub slots: u64,
    pub free_slots: u64,
    /// Time since the last authenticated report. None until the first.
    pub report_age_ms: Option<u64>,
    pub reported_claims: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueView {
    pub pending: u64,
    pub oldest_pending_age_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueRefusal {
    /// The worker holds live claims or is not in the expected state.
    NotAccepting,
    UnknownWorker,
    Unavailable(String),
}

/// The queue API the scheduler may call (`melt-queue`'s registry, over the authenticated transport).
/// Workers hold no database credentials and neither does the scheduler.
pub trait QueueApi {
    fn pending(&self, agent_type: &str) -> Observed<QueueView>;
    fn workers(&self, agent_type: &str) -> Observed<Vec<WorkerView>>;
    /// `Queue::idle_workers`: accepting, fresh, no claims, idle long enough.
    fn idle_workers(
        &self,
        agent_type: &str,
        idle_after_ms: u64,
        stale_after_ms: u64,
    ) -> Observed<Vec<String>>;
    /// `Queue::begin_drain`: atomic against a claim in flight. Returns every live claim.
    fn begin_drain(&self, worker_id: &str, incarnation: &str) -> Result<Vec<String>, QueueRefusal>;
    /// `Queue::finish_drain`. Returns claims handed to the sweep when `forced`.
    fn finish_drain(
        &self,
        worker_id: &str,
        incarnation: &str,
        forced: bool,
    ) -> Result<Vec<String>, QueueRefusal>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchError {
    /// The launcher says nothing was started.
    Failed(String),
    /// The launcher cannot say whether a process exists. Capacity stays held.
    Unknown(String),
}

/// The container provider. Every call names an exact incarnation, never a service name.
pub trait Launcher {
    fn start(&self, replica: &Replica) -> Result<IncarnationId, LaunchError>;
    /// The incarnation the provider holds for this replica ID, if any. `Known(None)` is proof of none.
    fn lookup(&self, replica_id: &str) -> Observed<Option<IncarnationId>>;
    fn liveness(&self, incarnation: &IncarnationId) -> Observed<bool>;
    fn stop(&self, incarnation: &IncarnationId) -> Result<(), String>;
    /// Whether the last stop asked of this incarnation got no answer and left it not proven gone. A launcher that
    /// cannot tell says no.
    fn stop_unanswered(&self, _incarnation: &IncarnationId) -> bool {
        false
    }
}

// ---- the FastEnv controller client ----------------------------------------------------------------

/// The controller client over the real `fastenv::reservations::Reservations` authority.
pub struct FastenvController {
    pub authority: Arc<Reservations>,
    pub who: ControllerIdentity,
    pub scope: Scope,
    pub generation: Generation,
    pub memory_bytes: NonZeroU64,
    pub pids: NonZeroU64,
}

impl FastenvController {
    pub fn new(
        authority: Arc<Reservations>,
        principal: &str,
        deployment: &str,
        service: &str,
        session: &str,
        generation: u64,
        cfg: &ScaleConfig,
    ) -> Result<FastenvController, String> {
        let deployment = DeploymentId::parse(deployment).map_err(|e| e.to_string())?;
        Ok(FastenvController {
            authority,
            who: ControllerIdentity {
                principal: principal.to_owned(),
                deployment: deployment.clone(),
                session: SessionId::parse(session).map_err(|e| e.to_string())?,
            },
            scope: Scope {
                deployment_id: deployment,
                service_id: ServiceId::parse(service).map_err(|e| e.to_string())?,
            },
            generation: Generation::new(generation).ok_or("generation starts at 1")?,
            memory_bytes: NonZeroU64::new(cfg.memory_bytes).ok_or("memory_bytes is zero")?,
            pids: NonZeroU64::new(cfg.pids).ok_or("pids is zero")?,
        })
    }
}

fn map_err(e: ReservationError) -> CtlError {
    match e {
        ReservationError::EpochStale { .. } | ReservationError::NoController => {
            CtlError::Fenced(format!("{e:?}"))
        }
        // The authority checks the epoch first, so an expired lease is still this controller's epoch.
        ReservationError::LeaseExpired { .. } => CtlError::Lapsed(format!("{e:?}")),
        ReservationError::ControllerHeld { .. } => CtlError::Held,
        ReservationError::CleanupNotReconciled { .. } | ReservationError::CleanupUnknown { .. } => {
            CtlError::CleanupPending(format!("{e:?}"))
        }
        ReservationError::PersistenceFailed(_) | ReservationError::Corrupt(_) => {
            CtlError::Unavailable(format!("{e:?}"))
        }
        other => CtlError::Refused(format!("{other:?}")),
    }
}

fn nz(n: u64) -> Result<NonZeroU64, CtlError> {
    NonZeroU64::new(n).ok_or_else(|| CtlError::Refused("epoch is zero".into()))
}

impl ControllerClient for FastenvController {
    fn acquire(&self) -> Result<u64, CtlError> {
        self.authority
            .acquire_controller(&self.who)
            .map(|l| l.epoch.get())
            .map_err(map_err)
    }

    fn renew(&self, epoch: u64) -> Result<(), CtlError> {
        self.authority
            .renew_controller(&self.who, nz(epoch)?)
            .map(|_| ())
            .map_err(map_err)
    }

    fn replicas(&self) -> Result<Vec<Replica>, CtlError> {
        Ok(self
            .authority
            .replicas_of(&self.who.principal, &self.who.deployment)
            .into_iter()
            .filter(|r| r.scope == self.scope)
            .collect())
    }

    fn reserve(&self, epoch: u64, request: &str, max: u64) -> Result<Replica, CtlError> {
        let intent = ReservationIntent {
            scope: self.scope.clone(),
            generation: self.generation,
            controller_epoch: nz(epoch)?,
            requested_bytes: self.memory_bytes,
            requested_pids: self.pids,
            max_replicas: nz(max)?,
            request: RequestId::parse(request).map_err(|e| CtlError::Refused(e.to_string()))?,
        };
        self.authority
            .reserve_replica(&self.who, &intent)
            .map_err(map_err)
    }

    fn set_state(
        &self,
        epoch: u64,
        replica: &str,
        to: ReplicaState,
        incarnation: Option<&IncarnationId>,
    ) -> Result<Replica, CtlError> {
        self.authority
            .set_replica_state(&self.who, nz(epoch)?, replica, to, incarnation)
            .map_err(map_err)
    }

    fn release(&self, epoch: u64, replica: &str) -> Result<(), CtlError> {
        self.authority
            .release_replica(&self.who, nz(epoch)?, replica)
            .map(|_| ())
            .map_err(map_err)
    }
}

// ---- persisted restart state ----------------------------------------------------------------------

/// What the scheduler persists. It is not capacity and not authority: losing it only loses backoff, so a
/// file that cannot be read refuses to start the scheduler rather than resetting it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartState {
    pub version: u32,
    /// Successive failed starts and crashes of this worker type.
    pub failures: u32,
    /// Earliest time a start is allowed. A wake cannot bypass it.
    pub next_allowed_ms: u64,
    pub degraded: bool,
    /// When a ready worker was first seen after a failure. Cleared on a new failure.
    pub stable_since_ms: Option<u64>,
    /// First time the scheduler saw a replica that was not yet ready.
    pub first_seen_ms: BTreeMap<String, u64>,
    pub drain_started_ms: BTreeMap<String, u64>,
    /// Replicas being stopped and released. `true` when the stop already counted as a failure.
    pub cleanup: BTreeMap<String, bool>,
}

pub struct RestartStore {
    path: PathBuf,
    pub state: RestartState,
    fail_writes: bool,
}

impl RestartStore {
    pub fn open(dir: &Path, agent_type: &str) -> Result<RestartStore, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("scheduler-{agent_type}.json"));
        let state = match std::fs::read(&path) {
            Ok(b) => {
                let s: RestartState = serde_json::from_slice(&b)
                    .map_err(|e| format!("restart state does not parse, not reset: {e}"))?;
                if s.version != STATE_VERSION {
                    return Err(format!("restart state version {} is unknown", s.version));
                }
                s
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RestartState {
                version: STATE_VERSION,
                ..RestartState::default()
            },
            Err(e) => return Err(e.to_string()),
        };
        Ok(RestartStore {
            path,
            state,
            fail_writes: false,
        })
    }

    /// Test hook: make writes fail.
    pub fn set_write_failure(&mut self, on: bool) {
        self.fail_writes = on;
    }

    /// Atomic and durable: temp file, fsync, rename, fsync the directory.
    pub fn save(&self) -> Result<(), String> {
        if self.fail_writes {
            return Err("injected write failure".into());
        }
        let tmp = self.path.with_extension("tmp");
        let bytes = serde_json::to_vec(&self.state).map_err(|e| e.to_string())?;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(&bytes).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())?;
        if let Some(dir) = self.path.parent() {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }
}

/// Backoff for the nth successive failure: 1 s doubling to a 5 minute cap, plus up to 25% jitter, never
/// above the cap.
pub fn backoff_ms(failures: u32, seed: u64) -> u64 {
    if failures == 0 {
        return 0;
    }
    let exp = (failures - 1).min(20);
    let base = BACKOFF_BASE_MS
        .saturating_mul(1u64 << exp)
        .min(BACKOFF_CAP_MS);
    // splitmix64 on the seed and the count: deterministic for a test, spread for a fleet.
    let mut z = seed.wrapping_add(u64::from(failures).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let jitter = z % (base / 4 + 1);
    (base + jitter).min(BACKOFF_CAP_MS)
}

// ---- the decision ---------------------------------------------------------------------------------

/// The pure scale-up decision. Bounded by `room`, never by the queue.
pub fn replicas_to_start(
    min: u64,
    slots_per_replica: u64,
    pending: Option<u64>,
    free_supply_slots: u64,
    non_draining: u64,
    room: u64,
) -> u64 {
    // An unobserved queue is unknown, not empty: it justifies `min` and nothing more.
    let missing = pending.unwrap_or(0).saturating_sub(free_supply_slots);
    let for_queue = missing.div_ceil(slots_per_replica.max(1));
    let for_min = min.saturating_sub(non_draining);
    for_queue.max(for_min).min(room)
}

/// A switch that turns one protection off so a defeat run can show it is load-bearing.
#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Capacity counts only running replicas, the way a status-API reader would.
    CountRunningOnly,
    /// Never renew or re-acquire: keep acting on the first epoch.
    NoFence,
    /// Treat every drain's grace as already expired: force a drain with live claims at once.
    NoDrainGrace,
    /// Renew only at the start of a pass, never while it runs.
    NoHeartbeat,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BudgetReport {
    /// Reservation to launcher return, per replica started this tick.
    pub launch_ms: Vec<u64>,
    /// Start to first `accepting` report, per replica that became ready this tick.
    pub ready_ms: Vec<u64>,
    /// Age of the oldest pending task. A proxy for queue-to-work: it is not the first useful work.
    pub oldest_pending_ms: Option<u64>,
    pub launch_exceeded: bool,
    pub ready_exceeded: bool,
    pub queue_to_work_exceeded: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TickReport {
    pub epoch: Option<u64>,
    /// The authority holds another controller's epoch, or none. Nothing more was mutated under the old one.
    pub fenced: bool,
    /// This controller's own lease expired with no successor, and why. Nothing more was done under that epoch.
    pub lapsed: Option<String>,
    /// Another controller holds the lease.
    pub standby: bool,
    pub started: Vec<String>,
    pub ready: Vec<String>,
    pub draining: Vec<String>,
    pub stopped: Vec<String>,
    pub released: Vec<String>,
    pub failed: Vec<String>,
    /// Replica and the claims a forced drain handed to the sweep. Their effects are not known undone.
    pub forced: Vec<(String, Vec<String>)>,
    /// One line, once, for each replica whose stop has now failed [`STOP_TRIES`] times in a row. It names the
    /// replica, the incarnation and the last answer, and says so when the replica is marked `uncertain`. The
    /// capacity stays held and the stop is still retried.
    pub stop_failing: Vec<String>,
    /// One line for each replica stopped in this tick because it was alive and not ready within `ready_budget`.
    /// It names the replica, the budget and how long the replica was waited for.
    pub not_ready: Vec<String>,
    pub backed_off_until_ms: Option<u64>,
    pub degraded: bool,
    /// Every explicit degraded or unknown observation. Empty means nothing was unknown.
    pub observations: Vec<String>,
    pub budgets: BudgetReport,
    /// Replicas held after the tick, every state.
    pub held: u64,
}

// ---- the scheduler --------------------------------------------------------------------------------

pub struct Scheduler<C, Q, L> {
    cfg: ScaleConfig,
    ctl: Arc<C>,
    queue: Q,
    launcher: L,
    clock: Arc<dyn Clock>,
    store: RestartStore,
    epoch: Option<u64>,
    renewed_ms: u64,
    last_tick_ms: Option<u64>,
    hint: bool,
    /// Set by [`Scheduler::retire_tick`] and never cleared: every replica is drained and stopped, none is started.
    retiring: bool,
    /// Stops that failed in a row, by replica, since this process started. It is only counted to report.
    stop_failures: BTreeMap<String, u32>,
    #[cfg(any(test, debug_assertions))]
    defeat: Defeat,
}

fn is_held_state(s: ReplicaState) -> bool {
    // Every state holds capacity. The match is exhaustive so a new state cannot be forgotten.
    match s {
        ReplicaState::Prepared
        | ReplicaState::Starting
        | ReplicaState::Running
        | ReplicaState::Draining
        | ReplicaState::Uncertain => true,
    }
}

fn new_request_id() -> String {
    let mut b = [0u8; 16];
    // If the OS RNG fails the buffer stays zero. The authority then returns the stored reservation for the
    // repeated ID or refuses it, so a failed RNG can never add capacity.
    let _ = getrandom::fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Renew `epoch` every `every_ms` of `clock` until `done` is signalled or dropped. Returns the time of the last
/// renewal. It only renews: a refusal ends it, and the next mutation of the pass is refused by the authority.
fn heartbeat<C: ControllerClient>(
    ctl: &C,
    clock: &dyn Clock,
    epoch: u64,
    every_ms: u64,
    mut renewed_ms: u64,
    done: mpsc::Receiver<()>,
) -> u64 {
    // The clock is looked at several times in each renewal period, and an idle wait ends as soon as the pass does.
    let look = Duration::from_millis((every_ms / 5).clamp(10, 250));
    while done.recv_timeout(look) == Err(RecvTimeoutError::Timeout) {
        let now = clock.now_ms();
        if now.saturating_sub(renewed_ms) < every_ms {
            continue;
        }
        match ctl.renew(epoch) {
            Ok(()) => renewed_ms = now,
            // The authority could not answer. The lease may still be live: ask again.
            Err(CtlError::Unavailable(_)) => {}
            Err(_) => break,
        }
    }
    renewed_ms
}

impl<C: ControllerClient + Send + Sync, Q: QueueApi, L: Launcher> Scheduler<C, Q, L> {
    pub fn new(
        cfg: ScaleConfig,
        trigger: &TriggerConfig,
        ctl: C,
        queue: Q,
        launcher: L,
        clock: Arc<dyn Clock>,
        state_dir: &Path,
    ) -> Result<Scheduler<C, Q, L>, String> {
        trigger
            .check()
            .map_err(|u| format!("unsupported trigger {}: {}", u.trigger, u.reason))?;
        cfg.validate()?;
        let store = RestartStore::open(state_dir, &cfg.agent_type)?;
        Ok(Scheduler {
            cfg,
            ctl: Arc::new(ctl),
            queue,
            launcher,
            clock,
            store,
            epoch: None,
            renewed_ms: 0,
            last_tick_ms: None,
            hint: false,
            retiring: false,
            stop_failures: BTreeMap::new(),
            #[cfg(any(test, debug_assertions))]
            defeat: Defeat::None,
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub fn set_defeat(&mut self, d: Defeat) {
        self.defeat = d;
    }

    pub fn restart_state(&self) -> &RestartState {
        &self.store.state
    }

    pub fn store_mut(&mut self) -> &mut RestartStore {
        &mut self.store
    }

    /// A wake is a hint to run a tick now. It never bypasses backoff and never replaces polling.
    pub fn wake(&mut self) {
        self.hint = true;
    }

    /// Whether a tick is due: a hint, or the reconcile interval elapsed. The interval does not depend on
    /// wakes, so a lost notification delays work by at most `reconcile_interval_ms`.
    pub fn due(&self) -> bool {
        let now = self.clock.now_ms();
        self.hint
            || self
                .last_tick_ms
                .is_none_or(|t| now.saturating_sub(t) >= self.cfg.reconcile_interval_ms)
    }

    /// The latest time the next tick may run, whatever happens to wakes.
    pub fn poll_deadline_ms(&self) -> u64 {
        self.last_tick_ms
            .map_or(0, |t| t.saturating_add(self.cfg.reconcile_interval_ms))
    }

    fn persist(&mut self, r: &mut TickReport) -> bool {
        match self.store.save() {
            Ok(()) => true,
            Err(e) => {
                r.observations
                    .push(format!("restart state not persisted ({e}): no new starts"));
                false
            }
        }
    }

    /// Run `work` while the held lease is renewed every `renew_every_ms` on its own thread, so work that blocks
    /// longer than the lease does not lapse it. With no epoch held, `work` just runs. A tick does this itself;
    /// the caller uses it for provider work it does between ticks.
    ///
    /// The lease is held for as long as `work` runs: work that never returns keeps it.
    pub fn keeping_lease<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        #[cfg(any(test, debug_assertions))]
        if matches!(self.defeat, Defeat::NoFence | Defeat::NoHeartbeat) {
            return work(self);
        }
        let Some(epoch) = self.epoch else {
            return work(self);
        };
        let (ctl, clock) = (Arc::clone(&self.ctl), Arc::clone(&self.clock));
        let (every_ms, renewed_ms) = (self.cfg.renew_every_ms, self.renewed_ms);
        std::thread::scope(|s| {
            let (done, wait) = mpsc::channel();
            let beat =
                s.spawn(move || heartbeat(&*ctl, &*clock, epoch, every_ms, renewed_ms, wait));
            let out = work(self);
            drop(done);
            // `work` may have lost or replaced the epoch. The heartbeat's time belongs to the one it renewed.
            match beat.join() {
                Ok(at) if self.epoch == Some(epoch) => self.renewed_ms = self.renewed_ms.max(at),
                Ok(_) => {}
                Err(panic) => std::panic::resume_unwind(panic),
            }
            out
        })
    }

    /// Returns true when the epoch is held and the tick may continue.
    fn ensure_lease(&mut self, r: &mut TickReport) -> bool {
        let now = self.clock.now_ms();
        #[cfg(any(test, debug_assertions))]
        if self.defeat == Defeat::NoFence && self.epoch.is_some() {
            return true;
        }
        match self.epoch {
            Some(e) if now.saturating_sub(self.renewed_ms) < self.cfg.renew_every_ms => {
                let _ = e;
                true
            }
            Some(e) => match self.ctl.renew(e) {
                Ok(()) => {
                    self.renewed_ms = now;
                    true
                }
                Err(lost @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                    // The epoch is lost. Nothing is done under it. One fresh acquisition decides whether
                    // this controller is still the one: a successor's live lease makes it standby.
                    let lapsed = matches!(lost, CtlError::Lapsed(_));
                    self.lose(r, lost);
                    match self.ctl.acquire() {
                        Ok(e) => {
                            self.epoch = Some(e);
                            self.renewed_ms = now;
                            true
                        }
                        Err(CtlError::Held) => {
                            // A lapsed lease another controller then took is a fence.
                            r.fenced |= lapsed;
                            r.standby = true;
                            false
                        }
                        Err(other) => {
                            r.observations
                                .push(format!("controller lease not re-acquired: {other:?}"));
                            false
                        }
                    }
                }
                Err(CtlError::Held) => {
                    self.epoch = None;
                    r.standby = true;
                    false
                }
                Err(other) => {
                    r.observations
                        .push(format!("lease renewal not answered: {other:?}"));
                    false
                }
            },
            None => match self.ctl.acquire() {
                Ok(e) => {
                    self.epoch = Some(e);
                    self.renewed_ms = now;
                    true
                }
                Err(CtlError::Held) => {
                    r.standby = true;
                    false
                }
                Err(other) => {
                    r.observations
                        .push(format!("controller lease not acquired: {other:?}"));
                    false
                }
            },
        }
    }

    /// Give up the held epoch after the authority refused it.
    fn lose(&mut self, r: &mut TickReport, refusal: CtlError) {
        self.epoch = None;
        let why = match refusal {
            CtlError::Lapsed(why) => {
                r.lapsed = Some(why.clone());
                format!("controller lease lapsed, no further mutation under this epoch: {why}")
            }
            other => {
                r.fenced = true;
                format!("fenced, no further mutation: {other:?}")
            }
        };
        r.observations.push(why);
    }

    fn record_failure(&mut self, now: u64, r: &mut TickReport) {
        let st = &mut self.store.state;
        st.failures = st.failures.saturating_add(1);
        st.stable_since_ms = None;
        let delay = backoff_ms(st.failures, self.cfg.jitter_seed);
        st.next_allowed_ms = now.saturating_add(delay);
        if st.failures >= DEGRADED_AFTER {
            st.degraded = true;
        }
        r.failed.push(self.cfg.agent_type.clone());
    }

    /// Run one reconcile pass. Every mutation presents the epoch the authority holds, and the lease is renewed
    /// while the pass runs.
    pub fn tick(&mut self) -> TickReport {
        let now = self.clock.now_ms();
        self.hint = false;
        self.last_tick_ms = Some(now);
        let mut r = TickReport::default();
        if !self.ensure_lease(&mut r) {
            r.degraded = self.store.state.degraded;
            return r;
        }
        self.keeping_lease(|s| s.reconcile(now, r))
    }

    /// One pass that ends the worker type, for `melt deploy stop` (`docs/design/deploy.md`, "Stopping a
    /// deployment"). It reconciles as [`Scheduler::tick`] does, then drains every replica it holds, stops each by
    /// its exact incarnation and releases it. It starts none. A drain with a live claim waits up to `drain_grace`
    /// and is then forced. A replica the registry holds no running worker for is stopped at once. Past the grace a
    /// stop is asked for every replica with a process, whatever the queue API answers, because the caller asked for
    /// the processes to end. A replica the provider refuses to stop, or does not stop, stays held.
    /// Call it until the authority holds no replica.
    pub fn retire_tick(&mut self) -> TickReport {
        self.retiring = true;
        self.tick()
    }

    /// Every replica the authority holds now.
    pub fn held_replicas(&self) -> Result<Vec<Replica>, CtlError> {
        self.ctl.replicas()
    }

    /// The pass itself, under the epoch [`Scheduler::tick`] holds.
    fn reconcile(&mut self, now: u64, mut r: TickReport) -> TickReport {
        let Some(epoch) = self.epoch else {
            return r;
        };
        r.epoch = Some(epoch);

        let replicas = match self.ctl.replicas() {
            Ok(v) => v,
            Err(e) => {
                // Capacity that cannot be read is unknown, never free.
                r.observations.push(format!(
                    "replica snapshot unavailable, nothing mutated: {e:?}"
                ));
                return r;
            }
        };
        let pending = self.queue.pending(&self.cfg.agent_type);
        let workers = self.queue.workers(&self.cfg.agent_type);
        let queue_view = match &pending {
            Observed::Known(v) => {
                r.budgets.oldest_pending_ms = v.oldest_pending_age_ms;
                r.budgets.queue_to_work_exceeded = v
                    .oldest_pending_age_ms
                    .is_some_and(|a| a > self.cfg.budgets.queue_to_work_ms);
                Some(v.pending)
            }
            other => {
                r.observations.push(format!(
                    "queue depth not observed ({other:?}): not read as empty"
                ));
                None
            }
        };
        let worker_list: Option<Vec<WorkerView>> = match &workers {
            Observed::Known(w) => Some(w.clone()),
            other => {
                r.observations.push(format!(
                    "worker activity not observed ({other:?}): nothing is idle, nothing is ready"
                ));
                None
            }
        };

        // Forget bookkeeping for replicas the authority no longer holds.
        let held_ids: BTreeSet<&str> = replicas.iter().map(|x| x.id.as_str()).collect();
        self.store
            .state
            .first_seen_ms
            .retain(|k, _| held_ids.contains(k.as_str()));
        self.store
            .state
            .drain_started_ms
            .retain(|k, _| held_ids.contains(k.as_str()));
        self.store
            .state
            .cleanup
            .retain(|k, _| held_ids.contains(k.as_str()));
        self.stop_failures
            .retain(|k, _| held_ids.contains(k.as_str()));

        let find = |rep: &Replica| -> Option<WorkerView> {
            let inc = rep.incarnation.as_ref()?;
            worker_list
                .as_ref()?
                .iter()
                .find(|w| w.worker_id == rep.id && w.incarnation == inc.as_str())
                .cloned()
        };
        let stale_after = self.cfg.stale_after_ms;
        let fresh = |w: &WorkerView| w.report_age_ms.is_some_and(|a| a <= stale_after);

        // 1. Reconcile every replica against launcher and registry.
        let mut free_supply: u64 = 0;
        for rep in &replicas {
            if self.store.state.cleanup.contains_key(&rep.id) {
                continue;
            }
            let wv = find(rep);
            let first = *self
                .store
                .state
                .first_seen_ms
                .entry(rep.id.clone())
                .or_insert(now);
            let age = now.saturating_sub(first);
            match rep.state {
                ReplicaState::Prepared => {
                    // No incarnation bound. Only the provider can say whether a process exists.
                    match self.launcher.lookup(&rep.id) {
                        Observed::Known(Some(inc)) => {
                            match self.ctl.set_state(
                                epoch,
                                &rep.id,
                                ReplicaState::Starting,
                                Some(&inc),
                            ) {
                                Ok(_) => r
                                    .observations
                                    .push(format!("adopted {} by incarnation {inc}", rep.id)),
                                Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                                    self.lose(&mut r, e);
                                    return r;
                                }
                                Err(e) => r
                                    .observations
                                    .push(format!("adopt {} refused: {e:?}", rep.id)),
                            }
                            free_supply += self.cfg.slots_per_replica;
                        }
                        Observed::Known(None) if age > self.cfg.budgets.launch_ms => {
                            // Provably nothing launched, and older than a start could still be in flight.
                            match self.ctl.release(epoch, &rep.id) {
                                Ok(()) => r.released.push(rep.id.clone()),
                                Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                                    self.lose(&mut r, e);
                                    return r;
                                }
                                Err(e) => r
                                    .observations
                                    .push(format!("release {} refused: {e:?}", rep.id)),
                            }
                        }
                        Observed::Known(None) => free_supply += self.cfg.slots_per_replica,
                        other => {
                            // It may be a live worker: it counts as supply so the start is not repeated.
                            r.observations.push(format!(
                                "{} reserved with no incarnation, start outcome unknown ({other:?}): capacity held",
                                rep.id
                            ));
                            free_supply += self.cfg.slots_per_replica;
                        }
                    }
                }
                ReplicaState::Starting => {
                    let inc = rep.incarnation.clone();
                    let alive = inc.as_ref().map(|i| self.launcher.liveness(i));
                    match (&alive, &wv) {
                        (Some(Observed::Known(false)), _) => {
                            // Died while starting: a failed start.
                            self.store.state.cleanup.insert(rep.id.clone(), true);
                            self.record_failure(now, &mut r);
                        }
                        (_, Some(w)) if w.state == WorkerReg::Accepting && fresh(w) => {
                            match self.ctl.set_state(
                                epoch,
                                &rep.id,
                                ReplicaState::Running,
                                inc.as_ref(),
                            ) {
                                Ok(_) => {
                                    r.ready.push(rep.id.clone());
                                    r.budgets.ready_ms.push(age);
                                    if age > self.cfg.budgets.ready_ms {
                                        r.budgets.ready_exceeded = true;
                                    }
                                    self.store.state.first_seen_ms.remove(&rep.id);
                                    if self.store.state.failures > 0
                                        && self.store.state.stable_since_ms.is_none()
                                    {
                                        self.store.state.stable_since_ms = Some(now);
                                    }
                                    free_supply += w.free_slots;
                                }
                                Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                                    self.lose(&mut r, e);
                                    return r;
                                }
                                Err(e) => r
                                    .observations
                                    .push(format!("mark {} running refused: {e:?}", rep.id)),
                            }
                        }
                        _ if age > self.cfg.budgets.ready_ms => {
                            // Slow beyond the readiness budget: clean up before the capacity is released.
                            r.budgets.ready_exceeded = true;
                            r.not_ready.push(format!(
                                "{} was not ready within the ready budget of {} ms (waited {age} ms): stopping it",
                                rep.id, self.cfg.budgets.ready_ms
                            ));
                            self.store.state.cleanup.insert(rep.id.clone(), true);
                            self.record_failure(now, &mut r);
                        }
                        _ => {
                            // A slow start still counts as supply, so it is never started twice.
                            free_supply += self.cfg.slots_per_replica;
                        }
                    }
                }
                ReplicaState::Running => {
                    let gone = rep.incarnation.as_ref().map(|i| self.launcher.liveness(i));
                    if let Some(Observed::Known(false)) = gone {
                        // Crash: the exact incarnation is gone and we did not drain it.
                        self.store.state.cleanup.insert(rep.id.clone(), true);
                        self.record_failure(now, &mut r);
                        continue;
                    }
                    match &wv {
                        Some(w) if w.state == WorkerReg::Draining => {
                            // The worker closed its own gate (SIGTERM). Capacity stays held while it drains.
                            match self.ctl.set_state(epoch, &rep.id, ReplicaState::Draining, rep.incarnation.as_ref()) {
                                Ok(_) => {
                                    self.store.state.drain_started_ms.entry(rep.id.clone()).or_insert(now);
                                    r.draining.push(rep.id.clone());
                                }
                                Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                                    self.lose(&mut r, e);
                                    return r;
                                }
                                Err(e) => r.observations.push(format!("mark {} draining refused: {e:?}", rep.id)),
                            }
                        }
                        Some(w) if w.state == WorkerReg::Accepting && fresh(w) => {
                            free_supply += w.free_slots;
                            if self.store.state.failures > 0 {
                                let since = *self.store.state.stable_since_ms.get_or_insert(now);
                                if now.saturating_sub(since) >= self.cfg.stable_after_ms {
                                    self.store.state.failures = 0;
                                    self.store.state.degraded = false;
                                    self.store.state.next_allowed_ms = 0;
                                    self.store.state.stable_since_ms = None;
                                }
                            }
                        }
                        Some(w) => r.observations.push(format!(
                            "{} activity is stale or not accepting ({:?}, age {:?}): unknown, not idle",
                            rep.id, w.state, w.report_age_ms
                        )),
                        None => r.observations.push(format!(
                            "{} has no matching authenticated registration: unknown, not idle",
                            rep.id
                        )),
                    }
                }
                ReplicaState::Draining => {
                    self.store
                        .state
                        .drain_started_ms
                        .entry(rep.id.clone())
                        .or_insert(now);
                }
                ReplicaState::Uncertain => {
                    match rep.incarnation.as_ref().map(|i| self.launcher.liveness(i)) {
                        Some(Observed::Known(false)) => {
                            self.store.state.cleanup.insert(rep.id.clone(), true);
                            self.record_failure(now, &mut r);
                        }
                        _ => r.observations.push(format!(
                            "{} is uncertain: its capacity is held, never free",
                            rep.id
                        )),
                    }
                }
            }
        }

        // Retiring replaces the drain pass: every replica that may run a process is drained and then stopped, in
        // this pass or a later one, whatever the queue API answers once `drain_grace` has passed.
        if self.retiring {
            for rep in &replicas {
                if self.store.state.cleanup.contains_key(&rep.id) {
                    continue;
                }
                let Some(inc) = rep.incarnation.as_ref() else {
                    continue;
                };
                let started = *self
                    .store
                    .state
                    .drain_started_ms
                    .entry(rep.id.clone())
                    .or_insert(now);
                let expired = now.saturating_sub(started) >= self.cfg.drain_grace_ms;
                // Closing the claim gate is asked on every pass: repeating it is safe, and a call the queue API did
                // not answer is not taken as closed.
                match self.queue.begin_drain(&rep.id, inc.as_str()) {
                    Ok(_) => {}
                    // The registry holds no worker that may claim under this incarnation: it never registered, or it
                    // is stopped. There is nothing to wait for.
                    Err(QueueRefusal::UnknownWorker | QueueRefusal::NotAccepting) => {
                        self.store.state.cleanup.insert(rep.id.clone(), false);
                        continue;
                    }
                    Err(e) => {
                        r.observations.push(format!(
                            "begin_drain {} not answered while stopping: {e:?}",
                            rep.id
                        ));
                        if expired {
                            self.store.state.cleanup.insert(rep.id.clone(), false);
                        }
                        continue;
                    }
                }
                // Recorded as draining only once the registry's gate is closed, so a successor can finish it.
                if rep.state != ReplicaState::Draining {
                    match self
                        .ctl
                        .set_state(epoch, &rep.id, ReplicaState::Draining, Some(inc))
                    {
                        Ok(_) => r.draining.push(rep.id.clone()),
                        Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                            self.lose(&mut r, e);
                            return r;
                        }
                        Err(e) => r
                            .observations
                            .push(format!("mark {} draining refused: {e:?}", rep.id)),
                    }
                }
                match self.queue.finish_drain(&rep.id, inc.as_str(), false) {
                    Ok(_) | Err(QueueRefusal::UnknownWorker) => {
                        self.store.state.cleanup.insert(rep.id.clone(), false);
                    }
                    Err(_) if expired => {
                        match self.queue.finish_drain(&rep.id, inc.as_str(), true) {
                            Ok(abandoned) => r.forced.push((rep.id.clone(), abandoned)),
                            Err(e) => r.observations.push(format!(
                                "{} is stopped after drain_grace without a recorded drain: {e:?}",
                                rep.id
                            )),
                        }
                        self.store.state.cleanup.insert(rep.id.clone(), false);
                    }
                    // Live claims remain and the grace has not expired: wait.
                    Err(QueueRefusal::NotAccepting) => {}
                    Err(e) => r
                        .observations
                        .push(format!("drain of {} not finished: {e:?}", rep.id)),
                }
            }
        }

        // 2. Drain pass: finish what is draining, stop only the exact incarnation.
        let draining: Vec<Replica> = replicas
            .iter()
            .filter(|x| !self.retiring && x.state == ReplicaState::Draining)
            .cloned()
            .collect();
        for rep in draining {
            if self.store.state.cleanup.contains_key(&rep.id) {
                continue;
            }
            let Some(inc) = rep.incarnation.clone() else {
                r.observations.push(format!(
                    "{} is draining with no incarnation bound: held",
                    rep.id
                ));
                continue;
            };
            let started = *self
                .store
                .state
                .drain_started_ms
                .get(&rep.id)
                .unwrap_or(&now);
            #[allow(unused_mut)]
            let mut expired = now.saturating_sub(started) >= self.cfg.drain_grace_ms;
            #[cfg(any(test, debug_assertions))]
            if self.defeat == Defeat::NoDrainGrace {
                expired = true;
            }
            match self.queue.finish_drain(&rep.id, inc.as_str(), false) {
                Ok(_) | Err(QueueRefusal::UnknownWorker) => {
                    // Zero live claims (or the worker never registered): intentional, not a crash.
                    self.store.state.cleanup.insert(rep.id.clone(), false);
                }
                Err(QueueRefusal::NotAccepting) if expired => {
                    match self.queue.finish_drain(&rep.id, inc.as_str(), true) {
                        Ok(abandoned) => {
                            r.forced.push((rep.id.clone(), abandoned));
                            self.store.state.cleanup.insert(rep.id.clone(), false);
                        }
                        Err(e) => r
                            .observations
                            .push(format!("forced drain of {} refused: {e:?}", rep.id)),
                    }
                }
                Err(QueueRefusal::NotAccepting) => {
                    // Live claims remain and the grace has not expired: wait. Never stop under a claim.
                }
                Err(e) => r
                    .observations
                    .push(format!("drain of {} not finished: {e:?}", rep.id)),
            }
        }

        // 3. Idle drain. Only authenticated, fresh, claim-free activity counts, and never below `min`.
        let non_draining_ids: Vec<&Replica> = replicas
            .iter()
            .filter(|x| {
                matches!(
                    x.state,
                    ReplicaState::Prepared | ReplicaState::Starting | ReplicaState::Running
                ) && !self.store.state.cleanup.contains_key(&x.id)
            })
            .collect();
        let mut non_draining = non_draining_ids.len() as u64;
        if !self.retiring && worker_list.is_some() && non_draining > self.cfg.min {
            match self.queue.idle_workers(
                &self.cfg.agent_type,
                self.cfg.idle_after_ms,
                self.cfg.stale_after_ms,
            ) {
                Observed::Known(idle) => {
                    for rep in &non_draining_ids {
                        if non_draining <= self.cfg.min {
                            break;
                        }
                        if rep.state != ReplicaState::Running || !idle.contains(&rep.id) {
                            continue;
                        }
                        let Some(inc) = rep.incarnation.as_ref() else {
                            continue;
                        };
                        match self.queue.begin_drain(&rep.id, inc.as_str()) {
                            Ok(_owned) => {
                                match self.ctl.set_state(
                                    epoch,
                                    &rep.id,
                                    ReplicaState::Draining,
                                    Some(inc),
                                ) {
                                    Ok(_) => {
                                        self.store
                                            .state
                                            .drain_started_ms
                                            .insert(rep.id.clone(), now);
                                        r.draining.push(rep.id.clone());
                                        non_draining -= 1;
                                    }
                                    Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                                        self.lose(&mut r, e);
                                        return r;
                                    }
                                    Err(e) => r.observations.push(format!(
                                        "{} drained in the queue but not recorded: {e:?}",
                                        rep.id
                                    )),
                                }
                            }
                            Err(e) => r
                                .observations
                                .push(format!("begin_drain {} refused: {e:?}", rep.id)),
                        }
                    }
                }
                other => r.observations.push(format!(
                    "idle workers not observed ({other:?}): none drained"
                )),
            }
        }

        // 4. Cleanup: stop the exact incarnation, then release once the authority reconciles.
        let cleaning: Vec<(String, bool)> = self
            .store
            .state
            .cleanup
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (id, _crash) in cleaning {
            let Some(rep) = replicas.iter().find(|x| x.id == id) else {
                continue;
            };
            if let Some(inc) = rep.incarnation.as_ref() {
                match self.launcher.stop(inc) {
                    Ok(()) => {
                        self.stop_failures.remove(&id);
                        r.stopped.push(id.clone());
                    }
                    Err(e) => {
                        r.observations
                            .push(format!("stop of {inc} for {id} failed: {e}: capacity held"));
                        let failures = self.stop_failures.entry(id.clone()).or_default();
                        *failures = failures.saturating_add(1);
                        let failures = *failures;
                        // Still no answer after the bounded tries: the authority records that nobody can say
                        // what the replica is. It keeps its capacity, and it is still stopped.
                        let unanswered =
                            failures >= STOP_TRIES && self.launcher.stop_unanswered(inc);
                        let mut marked = rep.state == ReplicaState::Uncertain;
                        if unanswered && !marked {
                            match self
                                .ctl
                                .set_state(epoch, &id, ReplicaState::Uncertain, Some(inc))
                            {
                                Ok(_) => marked = true,
                                Err(lost @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                                    self.lose(&mut r, lost);
                                    return r;
                                }
                                Err(refused) => r
                                    .observations
                                    .push(format!("mark {id} uncertain refused: {refused:?}")),
                            }
                        }
                        if failures == STOP_TRIES {
                            let mark = if unanswered && marked {
                                ", and it is marked uncertain"
                            } else {
                                ""
                            };
                            r.stop_failing.push(format!(
                                "stop of {id} (incarnation {inc}) failed {STOP_TRIES} times: {e}: capacity held until the replica is gone{mark}"
                            ));
                        }
                        continue;
                    }
                }
            }
            match self.ctl.release(epoch, &id) {
                Ok(()) => {
                    self.store.state.cleanup.remove(&id);
                    r.released.push(id);
                }
                Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                    self.lose(&mut r, e);
                    return r;
                }
                Err(e) => r.observations.push(format!("release of {id} waits: {e:?}")),
            }
        }

        // 5. Scale up. A retiring pass starts nothing.
        if self.retiring {
            let _ = self.persist(&mut r);
            r.degraded = self.store.state.degraded;
            r.held = self.ctl.replicas().map(|v| v.len() as u64).unwrap_or(0);
            return r;
        }
        let persisted = self.persist(&mut r);
        let snapshot_after: Vec<Replica> = match self.ctl.replicas() {
            Ok(v) => v,
            Err(e) => {
                r.observations.push(format!(
                    "replica snapshot unavailable before scale-up: {e:?}"
                ));
                r.degraded = self.store.state.degraded;
                return r;
            }
        };
        let held = |rep: &&Replica| is_held_state(rep.state);
        #[allow(unused_mut)]
        let mut counted = snapshot_after.iter().filter(held).count() as u64;
        #[cfg(any(test, debug_assertions))]
        if self.defeat == Defeat::CountRunningOnly {
            counted = snapshot_after
                .iter()
                .filter(|x| x.state == ReplicaState::Running)
                .count() as u64;
        }
        let supply_non_draining = snapshot_after
            .iter()
            .filter(|x| {
                matches!(
                    x.state,
                    ReplicaState::Prepared | ReplicaState::Starting | ReplicaState::Running
                ) && !self.store.state.cleanup.contains_key(&x.id)
            })
            .count() as u64;
        let room = self.cfg.max.saturating_sub(counted);
        let want = replicas_to_start(
            self.cfg.min,
            self.cfg.slots_per_replica,
            queue_view,
            free_supply,
            supply_non_draining,
            room,
        );
        let blocked_until = self.store.state.next_allowed_ms;
        if want > 0 && now < blocked_until {
            // A wake or a new task cannot bypass the persisted backoff.
            r.backed_off_until_ms = Some(blocked_until);
        } else if want > 0 && !persisted {
            // Backoff cannot be recorded, so no capacity is added.
        } else {
            for _ in 0..want {
                let t0 = self.clock.now_ms();
                let rep = match self.ctl.reserve(epoch, &new_request_id(), self.cfg.max) {
                    Ok(rep) => rep,
                    Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                        self.lose(&mut r, e);
                        break;
                    }
                    Err(e) => {
                        r.observations.push(format!("reservation refused: {e:?}"));
                        break;
                    }
                };
                self.store.state.first_seen_ms.insert(rep.id.clone(), now);
                match self.launcher.start(&rep) {
                    Ok(inc) => {
                        let launch = self.clock.now_ms().saturating_sub(t0);
                        r.budgets.launch_ms.push(launch);
                        if launch > self.cfg.budgets.launch_ms {
                            r.budgets.launch_exceeded = true;
                        }
                        match self.ctl.set_state(epoch, &rep.id, ReplicaState::Starting, Some(&inc)) {
                            Ok(_) => r.started.push(rep.id.clone()),
                            Err(e @ (CtlError::Fenced(_) | CtlError::Lapsed(_))) => {
                                self.lose(&mut r, e);
                                break;
                            }
                            Err(e) => r.observations.push(format!(
                                "{} launched as {inc} but not bound: {e:?}: adopted by lookup next tick",
                                rep.id
                            )),
                        }
                    }
                    Err(LaunchError::Failed(why)) => {
                        // Nothing started: the reservation is released and the failure counts.
                        match self.ctl.release(epoch, &rep.id) {
                            Ok(()) => r.released.push(rep.id.clone()),
                            Err(e) => r
                                .observations
                                .push(format!("release after failed start waits: {e:?}")),
                        }
                        r.observations
                            .push(format!("start of {} failed: {why}", rep.id));
                        self.record_failure(now, &mut r);
                        break;
                    }
                    Err(LaunchError::Unknown(why)) => {
                        r.observations.push(format!(
                            "start of {} has an unknown outcome ({why}): capacity held, reconciled by lookup",
                            rep.id
                        ));
                        break;
                    }
                }
            }
        }
        let _ = self.persist(&mut r);
        r.degraded = self.store.state.degraded;
        r.held = self.ctl.replicas().map(|v| v.len() as u64).unwrap_or(0);
        r
    }
}
