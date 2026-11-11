// reservations.rs — the deployment controller lease, its monotonically fenced
// epochs, and atomic worker-type and ancestry-budget replica reservations.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/06-scheduler.md ("One fenced controller")
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("Admission and quotas")
//   - crates/fastenv/docs/service-seam.md ("The controller and replica
//     reservations, as implemented")
//
// This is the capacity authority the scheduler calls. It is a library plus the
// three controller operations and two replica operations the version 1 server
// serves (`wire_server`). It keeps no second store of generations or processes:
// the journal owns those, the admission ledger owns the ancestry-charged
// resource budget, and this file owns the lease, the epoch and the replica.
//
// Rules this file keeps:
//   - One controller per `(principal, deployment)`. `acquire_controller`
//     allocates a strictly increasing epoch from a durable high-water mark. A
//     live lease held by another session is refused; it is never stolen.
//   - Every reservation mutation presents an epoch. An epoch the record does
//     not hold is refused, even when the process that held it is alive again.
//     The high-water mark never decreases, so an epoch is never reissued.
//   - A daemon restart conservatively expires every controller lease and
//     preserves every replica reservation. The previous epoch is dead: a
//     resumed controller must acquire a new one, and it is handed every
//     outstanding reservation so it can account for them before allocating
//     another.
//   - `reserve_replica` validates the epoch, the current deployment
//     generation, the operator-configured worker-type `max` and the
//     ancestry-charged budget in one step, then allocates a replica ID.
//     Nothing is charged by a refusal, and nothing is recorded that is not
//     durable.
//   - Prepared, starting, running, draining and uncertain replicas all hold
//     their capacity. A replica is released only after cleanup is reconciled
//     against the durable record: a bound incarnation that is still live, or
//     that the record cannot speak for, keeps its capacity. Absent evidence is
//     never free capacity.
//   - A repeated request ID with the same body returns the stored reservation.
//     The same ID with another body is refused.
//
// Out of scope here, and not claimed: the scheduler loop itself (observe,
// drain, stop, backoff) is `melt-scheduler`; the worker drain gate lives in the
// queue API and this file only counts what a controller reports. A replica
// reservation and the workload reservation `prepare` takes are two separate
// charges today, so a replica that is also prepared is charged twice — the
// conservative direction. Handing one over to the other needs the scheduler
// integration that owns `prepare` for a reserved replica.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::backend::{
    canonical_json, DeploymentId, Generation, IncarnationId, Lifecycle, Refusal, RequestId, Scope,
    SessionId,
};
use crate::journal::{Clock, Journal};
use crate::quota::admission::{AdmissionError, Class, Kind, Ledger, ReserveRequest, Resources};
use crate::quota::durable::{Store, StoreError};

/// The lease a controller holds, in milliseconds. Chapter 6's default.
pub const DEFAULT_LEASE_MS: u64 = 15_000;
/// How often a controller is expected to renew. Chapter 6's default.
pub const DEFAULT_RENEW_MS: u64 = 5_000;
/// The state file's version. A file from another version is not reset.
const STATE_VERSION: u32 = 1;

/// The operations this module serves, as the socket grant names them.
pub const SERVED_OPERATIONS: [&str; 5] = [
    "acquire_controller",
    "renew_controller",
    "reserve_replica",
    "replica_state",
    "release_replica",
];

/// Whether `op` is one of [`SERVED_OPERATIONS`].
pub fn is_controller_op(op: &str) -> bool {
    SERVED_OPERATIONS.contains(&op)
}

// ---- the seam the scheduler consumes ----------------------------------------

/// What one replica reservation asks for. The grant it is charged to is not
/// here: it derives from the lease, which derives from the enrolled peer.
#[derive(Debug, Clone)]
pub struct ReservationIntent {
    pub scope: Scope,
    pub generation: Generation,
    pub controller_epoch: NonZeroU64,
    pub requested_bytes: NonZeroU64,
    pub requested_pids: NonZeroU64,
    pub max_replicas: NonZeroU64,
    /// The durable request ID. The same ID and body returns the stored
    /// reservation; the same ID with another body is refused.
    pub request: RequestId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "capacity", rename_all = "snake_case")]
pub enum CapacityState {
    Available {
        free_bytes: u64,
        free_pids: u64,
        /// Replicas of this worker type that still hold capacity.
        counted: u64,
        max: u64,
    },
    Constrained {
        reason: String,
    },
    /// Absent evidence is never read as free capacity.
    Unknown,
}

/// Who a controller is. The principal and the session come from the gate and
/// the durable session record, never from a request field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerIdentity {
    pub principal: String,
    pub deployment: DeploymentId,
    pub session: SessionId,
}

pub trait ControllerReservations {
    type ControllerLease;
    type Reservation;
    type Error;
    /// Acquire a fresh epoch, or renew the one `held` names. A stale epoch is
    /// refused; a restart-overlapping acquisition cannot exceed `max_replicas`,
    /// because the reservations of the previous epoch are preserved and counted.
    fn acquire_or_renew(
        &self,
        who: &ControllerIdentity,
        held: Option<NonZeroU64>,
    ) -> Result<Self::ControllerLease, Self::Error>;
    fn reserve(
        &self,
        lease: &Self::ControllerLease,
        intent: &ReservationIntent,
    ) -> Result<Self::Reservation, Self::Error>;
    /// Capacity returns only after reconciled cleanup of the reserved incarnation.
    fn release_after_cleanup(
        &self,
        lease: &Self::ControllerLease,
        reservation: Self::Reservation,
    ) -> Result<CapacityState, Self::Error>;
}

// ---- the durable record this file reads, and never copies -------------------

/// What the daemon's durable record says about one process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// It may still own a process. Its capacity is not released.
    Live,
    /// It reached a terminal state. Cleanup is reconciled.
    Gone,
    /// The record cannot speak for it. Never read as cleaned up.
    Unknown,
}

/// The generation and process facts a reservation is validated against. The
/// journal is the implementation the service uses; nothing here keeps a copy.
pub trait DurableRecord: Send + Sync {
    fn current_generation(&self, principal: &str, scope: &Scope) -> Option<Generation>;
    /// Whether the record holds this incarnation under this principal and
    /// scope at all. A replica binds only to one it holds: a name is not a
    /// process. An incarnation it holds but cannot speak for (`uncertain`)
    /// still binds, and keeps its capacity.
    fn holds(&self, principal: &str, scope: &Scope, inc: &IncarnationId) -> bool;
    fn liveness(&self, principal: &str, scope: &Scope, inc: &IncarnationId) -> Liveness;
}

/// The journal as the durable record.
pub struct JournalRecord(pub Arc<Journal>);

impl DurableRecord for JournalRecord {
    fn current_generation(&self, principal: &str, scope: &Scope) -> Option<Generation> {
        self.0.current_generation(principal, scope)
    }

    fn holds(&self, principal: &str, scope: &Scope, inc: &IncarnationId) -> bool {
        self.0
            .incarnation(inc)
            .is_some_and(|v| v.principal == principal && &v.scope == scope)
    }

    fn liveness(&self, principal: &str, scope: &Scope, inc: &IncarnationId) -> Liveness {
        let Some(view) = self.0.incarnation(inc) else {
            // The journal has never seen it. That is not a cleaned-up process.
            return Liveness::Unknown;
        };
        if view.principal != principal || &view.scope != scope {
            return Liveness::Unknown;
        }
        match view.lifecycle {
            Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed => Liveness::Gone,
            Lifecycle::Uncertain => Liveness::Unknown,
            _ => Liveness::Live,
        }
    }
}

// ---- leases, replicas and their states --------------------------------------

/// A controller's authority over one deployment for a bounded time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerLease {
    pub principal: String,
    pub deployment: DeploymentId,
    pub epoch: NonZeroU64,
    /// The durable session that holds it.
    pub session: SessionId,
    pub expires_ms: u64,
}

/// The lifecycle phase of a reserved replica. Every one of them holds its
/// reservation (chapter 6, "Capacity, idle, and drain").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaState {
    /// Reserved, nothing launched. Chapter 6's "already reserved start".
    Prepared,
    Starting,
    Running,
    Draining,
    /// The controller cannot say what the replica is. Never read as free.
    Uncertain,
}

impl ReplicaState {
    pub fn name(self) -> &'static str {
        match self {
            ReplicaState::Prepared => "prepared",
            ReplicaState::Starting => "starting",
            ReplicaState::Running => "running",
            ReplicaState::Draining => "draining",
            ReplicaState::Uncertain => "uncertain",
        }
    }
}

/// Whether the replica state diagram allows the move. It never moves backwards.
pub fn can_move(from: ReplicaState, to: ReplicaState) -> bool {
    use ReplicaState::*;
    matches!(
        (from, to),
        (Prepared, Starting | Running | Draining | Uncertain)
            | (Starting, Running | Draining | Uncertain)
            | (Running, Draining | Uncertain)
            | (Draining, Uncertain)
            | (Uncertain, Draining)
    )
}

/// One replica reservation, as a caller sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replica {
    pub id: String,
    pub scope: Scope,
    pub generation: Generation,
    /// The epoch that reserved it. Kept for audit: its capacity does not
    /// depend on the epoch still being current.
    pub epoch: u64,
    pub state: ReplicaState,
    /// The exact process this replica became, once the controller bound one.
    pub incarnation: Option<IncarnationId>,
    pub memory_bytes: u64,
    pub pids: u64,
}

// ---- refusals ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReservationError {
    /// A live lease is held by another session.
    ControllerHeld { epoch: u64, expires_ms: u64 },
    /// No lease exists for the deployment.
    NoController,
    /// The epoch presented is not the one the record holds.
    EpochStale { held: u64, presented: u64 },
    /// The lease exists and its time is up, or a restart expired it.
    LeaseExpired { epoch: u64 },
    /// A policy-tightening transaction fences this deployment's controller: it acquires, renews and
    /// mutates nothing until the transaction commits.
    PolicyFenced { deployment: String },
    /// The caller's generation is not the deployment's current one.
    GenerationStale {
        expected: Option<u64>,
        current: Option<u64>,
    },
    /// The operator configured no replica ceiling for this worker type.
    WorkerTypeUnconfigured { service: String },
    /// The worker type is at its ceiling counting every held state.
    WorkerTypeMax {
        service: String,
        max: u64,
        counted: u64,
    },
    /// A budget on the chain from the grant to the domain lacks room.
    BudgetExhausted(AdmissionError),
    /// No such replica under this principal and deployment.
    UnknownReplica { id: String },
    /// A move the state diagram does not allow.
    StateBackwards {
        from: ReplicaState,
        to: ReplicaState,
    },
    /// Leaving `prepared` names the exact incarnation. A name is not a process.
    IncarnationRequired,
    /// The durable record holds no such incarnation under this scope.
    UnknownIncarnation { incarnation: String },
    /// A replica is bound to one incarnation, immutably.
    AlreadyBound { bound: String },
    /// The bound incarnation may still own a process.
    CleanupNotReconciled { incarnation: String },
    /// The durable record cannot speak for the bound incarnation.
    CleanupUnknown { incarnation: String },
    /// The same request ID with another body.
    RequestChanged { request: String },
    /// The request ID allocated a reservation that has since been released.
    RequestSpent { request: String },
    /// The state cannot be written. Nothing is charged and new work is refused.
    PersistenceFailed(String),
    /// The state file does not parse. Nothing is reset.
    Corrupt(String),
    /// Another process holds the directory.
    Locked(String),
}

impl ReservationError {
    /// The refusal a caller receives. Every variant is refused by field.
    pub fn refusal(&self) -> Refusal {
        use ReservationError as E;
        match self {
            E::ControllerHeld { epoch, expires_ms } => Refusal::new(
                "controller",
                &format!("controller-held: epoch {epoch} is live until {expires_ms}"),
                None,
            ),
            E::NoController => Refusal::new(
                "controller",
                "no-controller: no lease exists for this deployment",
                None,
            ),
            E::EpochStale { held, presented } => Refusal::new(
                "epoch",
                &format!("epoch-stale: the record holds {held}, the request presented {presented}"),
                None,
            ),
            E::LeaseExpired { epoch } => Refusal::new(
                "epoch",
                &format!("lease-expired: epoch {epoch} is over; acquire a new one"),
                None,
            ),
            E::PolicyFenced { deployment } => Refusal::new(
                "controller",
                &format!("policy-fenced: a policy-tightening transaction fences {deployment}"),
                None,
            ),
            E::GenerationStale { expected, current } => Refusal::new(
                "expected_generation",
                &format!("generation-stale: the request expects {expected:?}, the deployment is at {current:?}"),
                None,
            ),
            E::WorkerTypeUnconfigured { service } => Refusal::new(
                "scope.service_id",
                &format!("worker-type-unconfigured: no replica ceiling is configured for {service:?}"),
                Some("replica-ceiling"),
            ),
            E::WorkerTypeMax { service, max, counted } => Refusal::new(
                "max_replicas",
                &format!("worker-type-max: {service:?} holds {counted} of {max} replicas"),
                None,
            ),
            E::BudgetExhausted(e) => e.refusal(),
            E::UnknownReplica { id } => Refusal::new(
                "replica",
                &format!("unknown-replica: {id:?} is not reserved here"),
                None,
            ),
            E::StateBackwards { from, to } => Refusal::new(
                "state",
                &format!(
                    "replica-state-backwards: {} cannot move to {}",
                    from.name(),
                    to.name()
                ),
                None,
            ),
            E::IncarnationRequired => Refusal::new(
                "incarnation",
                "incarnation-required: a replica that starts names the exact incarnation",
                None,
            ),
            E::UnknownIncarnation { incarnation } => Refusal::new(
                "incarnation",
                &format!("unknown-incarnation: the record holds no {incarnation} in this scope"),
                None,
            ),
            E::AlreadyBound { bound } => Refusal::new(
                "incarnation",
                &format!("replica-bound: this replica is {bound}, immutably"),
                None,
            ),
            E::CleanupNotReconciled { incarnation } => Refusal::new(
                "replica",
                &format!("cleanup-not-reconciled: incarnation {incarnation} may still own a process"),
                None,
            ),
            E::CleanupUnknown { incarnation } => Refusal::new(
                "replica",
                &format!("cleanup-unknown: the durable record cannot speak for incarnation {incarnation}"),
                None,
            ),
            E::RequestChanged { request } => Refusal::new(
                "request",
                &format!("request-changed: {request} was seen with another body"),
                None,
            ),
            E::RequestSpent { request } => Refusal::new(
                "request",
                &format!("request-spent: the reservation {request} allocated was released"),
                None,
            ),
            E::PersistenceFailed(m) => Refusal::new("reservation", &format!("persistence-failed: {m}"), None),
            E::Corrupt(m) => Refusal::new("reservation", &format!("state-corrupt: {m}"), None),
            E::Locked(m) => Refusal::new("reservation", &format!("state-locked: {m}"), None),
        }
    }
}

impl std::fmt::Display for ReservationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.refusal())
    }
}

impl std::error::Error for ReservationError {}

fn from_store(e: StoreError) -> ReservationError {
    match e {
        StoreError::Locked(p) => ReservationError::Locked(p.display().to_string()),
        StoreError::Corrupt(m) => ReservationError::Corrupt(m),
        StoreError::Io(e) => ReservationError::PersistenceFailed(e.to_string()),
    }
}

// ---- the durable state ------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ControllerRec {
    principal: String,
    deployment: String,
    epoch: u64,
    session: String,
    granted_ms: u64,
    expires_ms: u64,
    /// Set by `open`: a daemon restart expires a lease conservatively, and the
    /// epoch it names can never act again.
    expired_at_restart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReplicaRec {
    id: String,
    principal: String,
    scope: Scope,
    generation: u64,
    epoch: u64,
    state: ReplicaState,
    /// The grant node the charge is on. Kept so a release frees the same one.
    node: String,
    memory_bytes: u64,
    pids: u64,
    incarnation: Option<String>,
    reserved_ms: u64,
}

impl ReplicaRec {
    fn view(&self) -> Replica {
        Replica {
            id: self.id.clone(),
            scope: self.scope.clone(),
            generation: Generation::new(self.generation).unwrap_or_else(|| {
                // A stored generation is always at least 1: `reserve` refuses
                // anything the journal did not report as current.
                Generation::new(1).expect("1 is a generation")
            }),
            epoch: self.epoch,
            state: self.state,
            incarnation: self
                .incarnation
                .as_deref()
                .and_then(|s| IncarnationId::parse(s).ok()),
            memory_bytes: self.memory_bytes,
            pids: self.pids,
        }
    }
}

/// What one durable request ID allocated. The replica is `None` once that
/// reservation was released: the ID is spent, and a replay of it never
/// reserves a second time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RequestRec {
    digest: String,
    replica: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    version: u32,
    /// By `<principal>/<deployment>`.
    controllers: BTreeMap<String, ControllerRec>,
    /// The high-water epoch per `<principal>/<deployment>`. Never decreases.
    epochs: BTreeMap<String, u64>,
    /// By replica ID.
    replicas: BTreeMap<String, ReplicaRec>,
    /// The next replica sequence of this daemon. One counter for every worker
    /// type of every principal, so a replica ID is unique in the store and in
    /// the admission ledger it is a holder of. A deployment label is not
    /// authority, so two principals may name the same one.
    next_replica: u64,
    /// Durable request IDs by `<principal>/<request>`.
    requests: BTreeMap<String, RequestRec>,
}

fn controller_key(principal: &str, deployment: &DeploymentId) -> String {
    format!("{principal}/{deployment}")
}

fn request_key(principal: &str, request: &RequestId) -> String {
    format!("{principal}/{request}")
}

/// The digest of everything a request ID is bound to, so a repeat with another
/// body is refused rather than answered from the record.
fn intent_digest(intent: &ReservationIntent) -> String {
    let v = json!({
        "scope": intent.scope,
        "generation": intent.generation,
        "memory_bytes": intent.requested_bytes.get(),
        "pids": intent.requested_pids.get(),
        "max_replicas": intent.max_replicas.get(),
    });
    let mut out = String::new();
    canonical_json(&v, &mut out);
    let mut h = Sha256::new();
    h.update(out.as_bytes());
    format!("sha256:{}", hex::encode(h.finalize()))
}

// ---- configuration and the restart report -----------------------------------

/// What one daemon's reservation authority is: which grant it charges, how wide
/// that grant is, how long a lease lasts, and the operator's replica ceiling
/// per worker type. A worker type absent from `worker_max` has no ceiling and
/// therefore no reservation authority: it is refused by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub grant_node: String,
    pub grant_limits: Resources,
    pub lease_ms: u64,
    pub renew_ms: u64,
    pub worker_max: BTreeMap<String, u64>,
}

impl Settings {
    pub fn new(grant_node: &str, grant_limits: Resources) -> Settings {
        Settings {
            grant_node: grant_node.to_owned(),
            grant_limits,
            lease_ms: DEFAULT_LEASE_MS,
            renew_ms: DEFAULT_RENEW_MS,
            worker_max: BTreeMap::new(),
        }
    }

    pub fn with_worker_max(mut self, service: &str, max: u64) -> Settings {
        self.worker_max.insert(service.to_owned(), max);
        self
    }
}

/// What opening the authority after a restart decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restart {
    /// `(deployment, epoch)` of every lease a restart expired. None of those
    /// epochs can ever act again.
    pub expired_controllers: Vec<(String, u64)>,
    /// The replica IDs the restart preserved. A new controller accounts for
    /// each of them before it allocates another.
    pub preserved_replicas: Vec<String>,
}

/// A switch that turns one protection off so a test can show it is
/// load-bearing. It exists only when debug assertions are on.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Count only `running` replicas against the worker-type ceiling, the way
    /// a scheduler that reads "healthy replicas" from a status API does.
    /// Prepared, starting, draining and uncertain starts then look free.
    CountRunningOnly,
    /// Stop fencing epochs: every reservation mutation is admitted whatever
    /// epoch it presents, so a stale controller keeps acting.
    NoEpochFence,
}

// ---- the authority ----------------------------------------------------------

pub struct Reservations {
    store: Store,
    state: Mutex<State>,
    ledger: Arc<Ledger>,
    record: Arc<dyn DurableRecord>,
    clock: Arc<dyn Clock>,
    settings: Settings,
    /// `<principal>/<deployment>` keys a policy-tightening transaction fences. In memory: the
    /// transaction's own journal is the durable record and re-fences on recovery.
    policy_fenced: Mutex<BTreeSet<String>>,
    #[cfg(debug_assertions)]
    defeat: Mutex<Defeat>,
}

impl std::fmt::Debug for Reservations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservations")
            .field("dir", &self.store.dir())
            .finish()
    }
}

impl Reservations {
    /// Open or create the authority in `dir`. Every controller lease the
    /// previous daemon held is expired, and every replica reservation it held
    /// is preserved. The expiry is durable before this returns: a lease that
    /// could still be renewed after a restart would let two controllers scale
    /// one deployment.
    pub fn open(
        dir: &Path,
        ledger: Arc<Ledger>,
        record: Arc<dyn DurableRecord>,
        clock: Arc<dyn Clock>,
        settings: Settings,
    ) -> Result<(Reservations, Restart), ReservationError> {
        let (store, stored) = Store::open::<State>(dir, "controllers").map_err(from_store)?;
        let mut state = match stored {
            Some(s) if s.version != STATE_VERSION => {
                return Err(ReservationError::Corrupt(format!(
                    "unknown state version {}",
                    s.version
                )))
            }
            Some(s) => s,
            None => State {
                version: STATE_VERSION,
                ..State::default()
            },
        };
        let mut restart = Restart::default();
        for rec in state.controllers.values_mut() {
            if rec.expired_at_restart {
                continue;
            }
            rec.expired_at_restart = true;
            rec.expires_ms = 0;
            restart
                .expired_controllers
                .push((rec.deployment.clone(), rec.epoch));
        }
        // The high-water mark is at least every epoch ever handed out, so the
        // next acquisition is strictly greater than any epoch a resumed
        // controller could still be holding.
        let mut floors: BTreeMap<String, u64> = state.epochs.clone();
        for rec in state.controllers.values() {
            let key = format!("{}/{}", rec.principal, rec.deployment);
            let floor = floors.entry(key).or_insert(0);
            *floor = (*floor).max(rec.epoch);
        }
        state.epochs = floors;
        restart.preserved_replicas = state.replicas.keys().cloned().collect();
        store.write(&state).map_err(from_store)?;
        Ok((
            Reservations {
                store,
                state: Mutex::new(state),
                ledger,
                record,
                clock,
                settings,
                policy_fenced: Mutex::new(BTreeSet::new()),
                #[cfg(debug_assertions)]
                defeat: Mutex::new(Defeat::None),
            },
            restart,
        ))
    }

    /// Test-only: remove one enforcement mechanism so a defeat run can show
    /// the capacity it bounds is exceeded without it.
    #[cfg(debug_assertions)]
    pub fn set_defeat(&self, d: Defeat) {
        *self.defeat.lock().unwrap_or_else(|p| p.into_inner()) = d;
    }

    #[cfg(debug_assertions)]
    fn defeat(&self) -> Defeat {
        *self.defeat.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Test hook: make the next state writes fail.
    pub fn set_write_failure(&self, on: bool) {
        self.store.set_write_failure(on);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock means a panic mid-update. The state in memory was
        // only ever replaced after a successful write, so it is still a state
        // that was stored.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn commit(&self, guard: &mut State, next: State) -> Result<(), ReservationError> {
        self.store.write(&next).map_err(from_store)?;
        *guard = next;
        Ok(())
    }

    // ---- the controller lease ----------------------------------------------

    /// Acquire a fresh epoch for `who`, or return the live lease the same
    /// session already holds. A live lease another session holds is refused:
    /// it is never stolen and never shared.
    pub fn acquire_controller(
        &self,
        who: &ControllerIdentity,
    ) -> Result<ControllerLease, ReservationError> {
        let now = self.clock.now_ms();
        let key = controller_key(&who.principal, &who.deployment);
        self.check_policy_fence(&key, &who.deployment)?;
        let mut g = self.lock();
        if let Some(rec) = g.controllers.get(&key) {
            let live = !rec.expired_at_restart && now < rec.expires_ms;
            if live && rec.session == who.session.as_str() {
                // The same controller asking again: its own lease, unchanged.
                // A lost reply does not burn an epoch.
                return Ok(lease_of(rec, who));
            }
            if live {
                return Err(ReservationError::ControllerHeld {
                    epoch: rec.epoch,
                    expires_ms: rec.expires_ms,
                });
            }
        }
        let floor = state_epoch_floor(&g.epochs, &key)
            .max(g.controllers.get(&key).map(|r| r.epoch).unwrap_or(0));
        let epoch = floor.checked_add(1).ok_or_else(|| {
            ReservationError::PersistenceFailed("the epoch space is spent".into())
        })?;
        let rec = ControllerRec {
            principal: who.principal.clone(),
            deployment: who.deployment.to_string(),
            epoch,
            session: who.session.to_string(),
            granted_ms: now,
            expires_ms: now.saturating_add(self.settings.lease_ms),
            expired_at_restart: false,
        };
        let mut next = g.clone();
        next.epochs.insert(key.clone(), epoch);
        next.controllers.insert(key, rec.clone());
        self.commit(&mut g, next)?;
        Ok(lease_of(&rec, who))
    }

    /// Extend the lease the presented epoch names. A stale epoch, an expired
    /// lease or another session's lease is refused, and nothing is extended.
    pub fn renew_controller(
        &self,
        who: &ControllerIdentity,
        epoch: NonZeroU64,
    ) -> Result<ControllerLease, ReservationError> {
        let now = self.clock.now_ms();
        let key = controller_key(&who.principal, &who.deployment);
        self.check_policy_fence(&key, &who.deployment)?;
        let mut g = self.lock();
        let rec = g
            .controllers
            .get(&key)
            .cloned()
            .ok_or(ReservationError::NoController)?;
        if rec.epoch != epoch.get() {
            return Err(ReservationError::EpochStale {
                held: rec.epoch,
                presented: epoch.get(),
            });
        }
        if rec.expired_at_restart || now >= rec.expires_ms {
            return Err(ReservationError::LeaseExpired { epoch: rec.epoch });
        }
        if rec.session != who.session.as_str() {
            return Err(ReservationError::ControllerHeld {
                epoch: rec.epoch,
                expires_ms: rec.expires_ms,
            });
        }
        let mut renewed = rec.clone();
        renewed.expires_ms = now.saturating_add(self.settings.lease_ms);
        let mut next = g.clone();
        next.controllers.insert(key, renewed.clone());
        self.commit(&mut g, next)?;
        Ok(lease_of(&renewed, who))
    }

    fn check_policy_fence(
        &self,
        key: &str,
        deployment: &DeploymentId,
    ) -> Result<(), ReservationError> {
        if self
            .policy_fenced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(key)
        {
            return Err(ReservationError::PolicyFenced {
                deployment: deployment.to_string(),
            });
        }
        Ok(())
    }

    /// Fence a deployment's controller for a policy-tightening transaction: no acquire, renew or
    /// reservation mutation until `unfence_controller`. Idempotent.
    pub fn fence_controller(&self, principal: &str, deployment: &DeploymentId) {
        self.policy_fenced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(controller_key(principal, deployment));
    }

    pub fn unfence_controller(&self, principal: &str, deployment: &DeploymentId) {
        self.policy_fenced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&controller_key(principal, deployment));
    }

    /// End the controller lease now, durably, so the epoch it names can never act again. Returns the
    /// epoch that was ended, or `None` when no lease exists. A new controller must acquire a higher epoch.
    pub fn expire_controller(
        &self,
        principal: &str,
        deployment: &DeploymentId,
    ) -> Result<Option<u64>, ReservationError> {
        let key = controller_key(principal, deployment);
        let mut g = self.lock();
        let Some(rec) = g.controllers.get(&key).cloned() else {
            return Ok(None);
        };
        if rec.expires_ms == 0 {
            return Ok(Some(rec.epoch));
        }
        let mut ended = rec.clone();
        ended.expires_ms = 0;
        let mut next = g.clone();
        next.controllers.insert(key, ended);
        self.commit(&mut g, next)?;
        Ok(Some(rec.epoch))
    }

    /// True while the deployment's lease is unexpired, by the clock and by the record.
    pub fn controller_live(&self, principal: &str, deployment: &DeploymentId) -> bool {
        self.lock()
            .controllers
            .get(&controller_key(principal, deployment))
            .is_some_and(|r| !r.expired_at_restart && self.clock.now_ms() < r.expires_ms)
    }

    /// The epoch a deployment's record holds right now, whatever its state.
    pub fn held_epoch(&self, principal: &str, deployment: &DeploymentId) -> Option<u64> {
        self.lock()
            .controllers
            .get(&controller_key(principal, deployment))
            .map(|r| r.epoch)
    }

    /// Check one presented epoch against the record. This is the fence every
    /// reservation mutation passes.
    fn fence(
        &self,
        g: &State,
        who: &ControllerIdentity,
        epoch: NonZeroU64,
    ) -> Result<(), ReservationError> {
        #[cfg(debug_assertions)]
        if self.defeat() == Defeat::NoEpochFence {
            return Ok(());
        }
        self.check_policy_fence(
            &controller_key(&who.principal, &who.deployment),
            &who.deployment,
        )?;
        let rec = g
            .controllers
            .get(&controller_key(&who.principal, &who.deployment))
            .ok_or(ReservationError::NoController)?;
        if rec.epoch != epoch.get() {
            return Err(ReservationError::EpochStale {
                held: rec.epoch,
                presented: epoch.get(),
            });
        }
        if rec.expired_at_restart || self.clock.now_ms() >= rec.expires_ms {
            return Err(ReservationError::LeaseExpired { epoch: rec.epoch });
        }
        if rec.session != who.session.as_str() {
            return Err(ReservationError::ControllerHeld {
                epoch: rec.epoch,
                expires_ms: rec.expires_ms,
            });
        }
        Ok(())
    }

    // ---- replica reservations ----------------------------------------------

    /// The replicas of one worker type that still hold their capacity.
    pub fn counted(&self, principal: &str, scope: &Scope) -> u64 {
        let g = self.lock();
        self.counted_in(&g, principal, scope)
    }

    fn counted_in(&self, g: &State, principal: &str, scope: &Scope) -> u64 {
        g.replicas
            .values()
            .filter(|r| r.principal == principal && &r.scope == scope)
            .filter(|r| self.holds_capacity(r.state))
            .count() as u64
    }

    /// Whether a replica in `state` holds its reservation. Every state does:
    /// a reservation is released by reconciled cleanup, never by a phase.
    fn holds_capacity(&self, state: ReplicaState) -> bool {
        #[cfg(debug_assertions)]
        if self.defeat() == Defeat::CountRunningOnly {
            return state == ReplicaState::Running;
        }
        let _ = state;
        true
    }

    /// Every replica reservation of one deployment, oldest first. This is the
    /// scoped snapshot a successor adopts: it must account for all of them
    /// before it allocates another.
    pub fn replicas_of(&self, principal: &str, deployment: &DeploymentId) -> Vec<Replica> {
        let g = self.lock();
        let mut out: Vec<&ReplicaRec> = g
            .replicas
            .values()
            .filter(|r| r.principal == principal && r.scope.deployment_id == *deployment)
            .collect();
        out.sort_by_key(|r| (r.reserved_ms, r.id.clone()));
        out.into_iter().map(ReplicaRec::view).collect()
    }

    pub fn replica(&self, id: &str) -> Option<Replica> {
        self.lock().replicas.get(id).map(ReplicaRec::view)
    }

    /// Every replica ID that still holds a charge. It is the admission
    /// ledger's holder for that charge, so a restart's live inventory is not
    /// complete without it.
    pub fn holders(&self) -> BTreeSet<String> {
        self.lock().replicas.keys().cloned().collect()
    }

    /// Reserve one replica of `intent.scope`'s worker type. The epoch, the
    /// deployment generation, the worker-type ceiling and the ancestry-charged
    /// budget are all validated before anything is charged, and the charge and
    /// the record are both durable before this returns.
    pub fn reserve_replica(
        &self,
        who: &ControllerIdentity,
        intent: &ReservationIntent,
    ) -> Result<Replica, ReservationError> {
        if intent.scope.deployment_id != who.deployment {
            return Err(ReservationError::NoController);
        }
        let digest = intent_digest(intent);
        let mut g = self.lock();
        // A repeated request ID returns what it allocated; the same ID with
        // another body is refused rather than allocating a second replica, and
        // an ID whose reservation was released is spent for good.
        let rkey = request_key(&who.principal, &intent.request);
        if let Some(seen) = g.requests.get(&rkey) {
            if seen.digest != digest {
                return Err(ReservationError::RequestChanged {
                    request: intent.request.to_string(),
                });
            }
            let Some(id) = seen.replica.clone() else {
                return Err(ReservationError::RequestSpent {
                    request: intent.request.to_string(),
                });
            };
            return g
                .replicas
                .get(&id)
                .map(ReplicaRec::view)
                .ok_or(ReservationError::UnknownReplica { id });
        }
        self.fence(&g, who, intent.controller_epoch)?;
        // The generation is the journal's, never the request's word for it.
        let current = self
            .record
            .current_generation(&who.principal, &intent.scope);
        if current != Some(intent.generation) {
            return Err(ReservationError::GenerationStale {
                expected: Some(intent.generation.get()),
                current: current.map(Generation::get),
            });
        }
        let service = intent.scope.service_id.to_string();
        let Some(&configured) = self.settings.worker_max.get(&service) else {
            return Err(ReservationError::WorkerTypeUnconfigured { service });
        };
        // The caller's `max` cannot raise the operator's ceiling. The smaller
        // of the two binds, so a controller that asks for more is bounded and
        // a controller that asks for less is taken at its word.
        let max = configured.min(intent.max_replicas.get());
        let counted = self.counted_in(&g, &who.principal, &intent.scope);
        if counted >= max {
            return Err(ReservationError::WorkerTypeMax {
                service,
                max,
                counted,
            });
        }
        let seq = g.next_replica + 1;
        let id = format!(
            "replica/{}/{}/{seq}",
            intent.scope.deployment_id, intent.scope.service_id
        );
        let amount = Resources {
            memory_bytes: intent.requested_bytes.get(),
            pids: intent.requested_pids.get(),
            containers: 1,
            ..Resources::default()
        };
        // The ancestry charge: the grant and every ancestor up to the domain,
        // in one step. A child grant cannot create capacity by delegation.
        self.ledger
            .reserve(ReserveRequest {
                holder: id.clone(),
                node: self.settings.grant_node.clone(),
                kind: Kind::Workload,
                class: Class::Work,
                amount,
            })
            .map_err(ReservationError::BudgetExhausted)?;
        let rec = ReplicaRec {
            id: id.clone(),
            principal: who.principal.clone(),
            scope: intent.scope.clone(),
            generation: intent.generation.get(),
            epoch: intent.controller_epoch.get(),
            state: ReplicaState::Prepared,
            node: self.settings.grant_node.clone(),
            memory_bytes: amount.memory_bytes,
            pids: amount.pids,
            incarnation: None,
            reserved_ms: self.clock.now_ms(),
        };
        let mut next = g.clone();
        next.next_replica = seq;
        next.replicas.insert(id.clone(), rec.clone());
        next.requests.insert(
            rkey,
            RequestRec {
                digest,
                replica: Some(id.clone()),
            },
        );
        if let Err(e) = self.commit(&mut g, next) {
            // The record is not durable, so the reservation does not exist.
            // The charge goes back; if that write fails too the charge stays,
            // which is the conservative direction.
            // SCOUT(fastenv-every-release-confirms-cleanup) EDIT: a replica holder has no cgroup to confirm;
            // call the named non-incarnation entry point (e.g. `release_uncgrouped(&self, holder: &str)`, not the existing `release_replica`) or
            // list this caller as exempt in the grep-style test.
            let _ = self.ledger.release(&id);
            return Err(e);
        }
        Ok(rec.view())
    }

    /// Move a replica forward and, the first time it leaves `prepared`, bind it
    /// to the exact incarnation it became. The charge never changes.
    pub fn set_replica_state(
        &self,
        who: &ControllerIdentity,
        epoch: NonZeroU64,
        id: &str,
        to: ReplicaState,
        incarnation: Option<&IncarnationId>,
    ) -> Result<Replica, ReservationError> {
        let mut g = self.lock();
        self.fence(&g, who, epoch)?;
        let rec = g
            .replicas
            .get(id)
            .filter(|r| r.principal == who.principal && r.scope.deployment_id == who.deployment)
            .cloned()
            .ok_or_else(|| ReservationError::UnknownReplica { id: id.to_owned() })?;
        let bound = match (rec.incarnation.as_deref(), incarnation) {
            (Some(have), Some(want)) if have != want.as_str() => {
                return Err(ReservationError::AlreadyBound {
                    bound: have.to_owned(),
                })
            }
            (Some(have), _) => Some(have.to_owned()),
            (None, Some(want)) => {
                // A name is not a process: the durable record must already hold
                // this incarnation under the same principal and scope. One it
                // holds and cannot speak for (`uncertain`) still binds, and
                // keeps its capacity.
                if !self.record.holds(&who.principal, &rec.scope, want) {
                    return Err(ReservationError::UnknownIncarnation {
                        incarnation: want.to_string(),
                    });
                }
                Some(want.to_string())
            }
            (None, None) if to != ReplicaState::Prepared => {
                return Err(ReservationError::IncarnationRequired)
            }
            (None, None) => None,
        };
        if rec.state == to && bound == rec.incarnation {
            return Ok(rec.view());
        }
        if rec.state != to && !can_move(rec.state, to) {
            return Err(ReservationError::StateBackwards {
                from: rec.state,
                to,
            });
        }
        let mut moved = rec.clone();
        moved.state = to;
        moved.incarnation = bound;
        let mut next = g.clone();
        next.replicas.insert(id.to_owned(), moved.clone());
        self.commit(&mut g, next)?;
        Ok(moved.view())
    }

    /// Release one replica's capacity, and only after its cleanup is
    /// reconciled against the durable record. A bound incarnation that may
    /// still own a process, or that the record cannot speak for, keeps its
    /// reservation.
    pub fn release_replica(
        &self,
        who: &ControllerIdentity,
        epoch: NonZeroU64,
        id: &str,
    ) -> Result<CapacityState, ReservationError> {
        let mut g = self.lock();
        self.fence(&g, who, epoch)?;
        let rec = g
            .replicas
            .get(id)
            .filter(|r| r.principal == who.principal && r.scope.deployment_id == who.deployment)
            .cloned()
            .ok_or_else(|| ReservationError::UnknownReplica { id: id.to_owned() })?;
        if let Some(inc) = rec.incarnation.as_deref() {
            let Ok(parsed) = IncarnationId::parse(inc) else {
                return Err(ReservationError::CleanupUnknown {
                    incarnation: inc.to_owned(),
                });
            };
            match self.record.liveness(&who.principal, &rec.scope, &parsed) {
                Liveness::Gone => {}
                Liveness::Live => {
                    return Err(ReservationError::CleanupNotReconciled {
                        incarnation: inc.to_owned(),
                    })
                }
                Liveness::Unknown => {
                    return Err(ReservationError::CleanupUnknown {
                        incarnation: inc.to_owned(),
                    })
                }
            }
        } else if rec.state != ReplicaState::Prepared {
            // It started and no incarnation was ever bound, so nothing here
            // can prove what it left behind.
            return Err(ReservationError::CleanupUnknown {
                incarnation: "none bound".to_owned(),
            });
        }
        let mut next = g.clone();
        next.replicas.remove(id);
        // The request ID that allocated it stays, spent: a controller that
        // lost the reply to its `reserve` and retries after the release gets a
        // refusal, never a second replica.
        for rec in next.requests.values_mut() {
            if rec.replica.as_deref() == Some(id) {
                rec.replica = None;
            }
        }
        self.commit(&mut g, next)?;
        // The charge is freed only once the record of the reservation is gone.
        // A release that cannot be written leaves the capacity charged.
        // SCOUT(fastenv-every-release-confirms-cleanup) EDIT: a replica holder has no cgroup to confirm;
        // call the named non-incarnation entry point (e.g. `release_uncgrouped(&self, holder: &str)`, not the existing `release_replica`) or
        // list this caller as exempt in the grep-style test.
        if let Err(e) = self.ledger.release(id) {
            return Err(ReservationError::BudgetExhausted(e));
        }
        Ok(self.capacity_in(&g, &who.principal, &rec.scope))
    }

    /// What one worker type has room for right now.
    pub fn capacity(&self, principal: &str, scope: &Scope) -> CapacityState {
        let g = self.lock();
        self.capacity_in(&g, principal, scope)
    }

    fn capacity_in(&self, g: &State, principal: &str, scope: &Scope) -> CapacityState {
        let service = scope.service_id.to_string();
        let Some(&max) = self.settings.worker_max.get(&service) else {
            return CapacityState::Constrained {
                reason: format!("worker-type-unconfigured: {service:?} has no replica ceiling"),
            };
        };
        let counted = self.counted_in(g, principal, scope);
        if counted >= max {
            return CapacityState::Constrained {
                reason: format!("worker-type-max: {service:?} holds {counted} of {max} replicas"),
            };
        }
        // Absent evidence of what the grant has used is never free capacity.
        let Some(used) = self.ledger.usage(&self.settings.grant_node) else {
            return CapacityState::Unknown;
        };
        CapacityState::Available {
            free_bytes: self
                .settings
                .grant_limits
                .memory_bytes
                .saturating_sub(used.memory_bytes),
            free_pids: self.settings.grant_limits.pids.saturating_sub(used.pids),
            counted,
            max,
        }
    }

    /// After a restart or a sweep: for every replica whose bound incarnation
    /// the record reports gone, release the reservation. A replica the record
    /// cannot speak for, and an unbound one, keep their capacity. `live` is the
    /// daemon's complete inventory; an incomplete one releases nothing.
    pub fn reconcile(
        &self,
        live: &BTreeSet<String>,
        inventory_complete: bool,
    ) -> Result<Vec<String>, ReservationError> {
        if !inventory_complete {
            return Ok(vec![]);
        }
        let mut g = self.lock();
        let gone: Vec<(String, String)> = g
            .replicas
            .values()
            .filter_map(|r| r.incarnation.clone().map(|i| (r.id.clone(), i)))
            .filter(|(_, inc)| !live.contains(inc))
            .filter(|(id, inc)| {
                let Some(rec) = g.replicas.get(id) else {
                    return false;
                };
                IncarnationId::parse(inc).is_ok_and(|p| {
                    self.record.liveness(&rec.principal, &rec.scope, &p) == Liveness::Gone
                })
            })
            .collect();
        if gone.is_empty() {
            return Ok(vec![]);
        }
        let mut next = g.clone();
        for (id, _) in &gone {
            next.replicas.remove(id);
            for rec in next.requests.values_mut() {
                if rec.replica.as_deref() == Some(id.as_str()) {
                    rec.replica = None;
                }
            }
        }
        self.commit(&mut g, next)?;
        let mut released = Vec::new();
        for (id, _) in gone {
            // SCOUT(fastenv-every-release-confirms-cleanup) EDIT: a replica holder has no cgroup to confirm;
            // call the named non-incarnation entry point (e.g. `release_uncgrouped(&self, holder: &str)`, not the existing `release_replica`) or
            // list this caller as exempt in the grep-style test.
            if self.ledger.release(&id).is_ok() {
                released.push(id);
            }
        }
        Ok(released)
    }

    // ---- the served operations ---------------------------------------------

    /// Answer one admitted controller or replica line. `principal` comes from
    /// the gate, never from the line.
    pub fn serve(
        &self,
        principal: &str,
        env: &ControllerEnvelope,
    ) -> Result<Value, ReservationError> {
        let who = ControllerIdentity {
            principal: principal.to_owned(),
            deployment: env.scope.deployment_id.clone(),
            session: env.session.clone(),
        };
        match &env.body {
            ControllerOp::AcquireController => {
                let lease = self.acquire_controller(&who)?;
                Ok(json!({
                    "epoch": lease.epoch.get(),
                    "expires_ms": lease.expires_ms,
                    "lease_ms": self.settings.lease_ms,
                    "renew_ms": self.settings.renew_ms,
                    // The scoped snapshot a successor adopts.
                    "replicas": self.replicas_of(principal, &who.deployment),
                }))
            }
            ControllerOp::RenewController { epoch } => {
                let lease = self.renew_controller(&who, *epoch)?;
                Ok(json!({
                    "epoch": lease.epoch.get(),
                    "expires_ms": lease.expires_ms,
                    "renew_ms": self.settings.renew_ms,
                }))
            }
            ControllerOp::ReserveReplica {
                epoch,
                limits,
                max_replicas,
            } => {
                let generation = env.expected_generation.ok_or({
                    ReservationError::GenerationStale {
                        expected: None,
                        current: self
                            .record
                            .current_generation(principal, &env.scope)
                            .map(Generation::get),
                    }
                })?;
                let intent = ReservationIntent {
                    scope: env.scope.clone(),
                    generation,
                    controller_epoch: *epoch,
                    requested_bytes: limits.memory_bytes,
                    requested_pids: limits.pids,
                    max_replicas: *max_replicas,
                    request: env.request.clone(),
                };
                let replica = self.reserve_replica(&who, &intent)?;
                Ok(json!({
                    "replica": replica.id,
                    "state": replica.state,
                    "generation": replica.generation.get(),
                    "epoch": replica.epoch,
                    "counted": self.counted(principal, &env.scope),
                    "capacity": self.capacity(principal, &env.scope),
                }))
            }
            ControllerOp::ReplicaState {
                epoch,
                replica,
                state,
                incarnation,
            } => {
                let moved =
                    self.set_replica_state(&who, *epoch, replica, *state, incarnation.as_ref())?;
                Ok(json!({
                    "replica": moved.id,
                    "state": moved.state,
                    "incarnation": moved.incarnation,
                    "counted": self.counted(principal, &env.scope),
                }))
            }
            ControllerOp::ReleaseReplica { epoch, replica } => {
                let capacity = self.release_replica(&who, *epoch, replica)?;
                Ok(json!({
                    "replica": replica,
                    "released": true,
                    "capacity": capacity,
                    "counted": self.counted(principal, &env.scope),
                }))
            }
        }
    }
}

fn state_epoch_floor(epochs: &BTreeMap<String, u64>, key: &str) -> u64 {
    epochs.get(key).copied().unwrap_or(0)
}

fn lease_of(rec: &ControllerRec, who: &ControllerIdentity) -> ControllerLease {
    ControllerLease {
        principal: rec.principal.clone(),
        deployment: who.deployment.clone(),
        // A stored epoch is always at least 1.
        epoch: NonZeroU64::new(rec.epoch).unwrap_or(NonZeroU64::MIN),
        session: who.session.clone(),
        expires_ms: rec.expires_ms,
    }
}

impl ControllerReservations for Reservations {
    type ControllerLease = ControllerLease;
    type Reservation = Replica;
    type Error = ReservationError;

    fn acquire_or_renew(
        &self,
        who: &ControllerIdentity,
        held: Option<NonZeroU64>,
    ) -> Result<ControllerLease, ReservationError> {
        match held {
            Some(epoch) => self.renew_controller(who, epoch),
            None => self.acquire_controller(who),
        }
    }

    fn reserve(
        &self,
        lease: &ControllerLease,
        intent: &ReservationIntent,
    ) -> Result<Replica, ReservationError> {
        self.reserve_replica(&identity_of(lease), intent)
    }

    fn release_after_cleanup(
        &self,
        lease: &ControllerLease,
        reservation: Replica,
    ) -> Result<CapacityState, ReservationError> {
        self.release_replica(&identity_of(lease), lease.epoch, &reservation.id)
    }
}

fn identity_of(lease: &ControllerLease) -> ControllerIdentity {
    ControllerIdentity {
        principal: lease.principal.clone(),
        deployment: lease.deployment.clone(),
        session: lease.session.clone(),
    }
}

// ---- the wire shape ---------------------------------------------------------

/// The limits one replica reservation asks for. They sit at `body.limits`, so
/// the socket grant checks each against the token's per-request ceiling before
/// the daemon ever sees the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplicaLimits {
    pub memory_bytes: NonZeroU64,
    pub pids: NonZeroU64,
}

/// The five operations, as they travel. Unknown fields fail to parse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControllerOp {
    AcquireController,
    RenewController {
        epoch: NonZeroU64,
    },
    ReserveReplica {
        epoch: NonZeroU64,
        limits: ReplicaLimits,
        max_replicas: NonZeroU64,
    },
    ReplicaState {
        epoch: NonZeroU64,
        replica: String,
        state: ReplicaState,
        #[serde(default)]
        incarnation: Option<IncarnationId>,
    },
    ReleaseReplica {
        epoch: NonZeroU64,
        replica: String,
    },
}

impl ControllerOp {
    pub fn op(&self) -> &'static str {
        match self {
            ControllerOp::AcquireController => "acquire_controller",
            ControllerOp::RenewController { .. } => "renew_controller",
            ControllerOp::ReserveReplica { .. } => "reserve_replica",
            ControllerOp::ReplicaState { .. } => "replica_state",
            ControllerOp::ReleaseReplica { .. } => "release_replica",
        }
    }
}

/// One controller line. It carries the same identity fields as a lifecycle
/// envelope: the protocol, the durable session, the request ID and the scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerEnvelope {
    pub protocol: u32,
    pub session: SessionId,
    pub request: RequestId,
    /// The lease is per `(principal, deployment)`. `service_id` names the
    /// worker type a replica reservation is for, and the grant checks both.
    pub scope: Scope,
    #[serde(default)]
    pub expected_generation: Option<Generation>,
    pub body: ControllerOp,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::ServiceId;
    use crate::quota::admission::{DomainConfig, DOMAIN};
    use std::sync::atomic::{AtomicU64, Ordering};

    const P: &str = "caller";

    struct Manual(AtomicU64);
    impl Clock for Manual {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }
    impl Manual {
        fn new() -> Arc<Manual> {
            Arc::new(Manual(AtomicU64::new(1_000)))
        }
        fn advance(&self, ms: u64) {
            self.0.fetch_add(ms, Ordering::SeqCst);
        }
    }

    /// A record a test drives directly: the journal's two facts, nothing else.
    #[derive(Default)]
    struct Fake {
        generation: Mutex<Option<u64>>,
        live: Mutex<BTreeMap<String, Liveness>>,
    }

    impl Fake {
        fn at_generation(n: u64) -> Arc<Fake> {
            let f = Fake::default();
            *f.generation.lock().unwrap() = Some(n);
            Arc::new(f)
        }
        fn set(&self, inc: &str, l: Liveness) {
            self.live.lock().unwrap().insert(inc.to_owned(), l);
        }
    }

    impl DurableRecord for Fake {
        fn current_generation(&self, _p: &str, _s: &Scope) -> Option<Generation> {
            self.generation.lock().unwrap().and_then(Generation::new)
        }
        fn holds(&self, _p: &str, _s: &Scope, inc: &IncarnationId) -> bool {
            self.live.lock().unwrap().contains_key(inc.as_str())
        }
        fn liveness(&self, _p: &str, _s: &Scope, inc: &IncarnationId) -> Liveness {
            self.live
                .lock()
                .unwrap()
                .get(inc.as_str())
                .copied()
                .unwrap_or(Liveness::Unknown)
        }
    }

    fn capacity() -> Resources {
        Resources {
            memory_bytes: 8 << 30,
            cpu_millis: 8_000,
            pids: 4_096,
            containers: 32,
            pulls: 4,
            expanded_bytes: 1 << 34,
            writable_bytes: 1 << 34,
            log_bytes: 1 << 24,
            records: 1 << 16,
            streams: 16,
            connections: 64,
            network_buffer_bytes: 1 << 24,
        }
    }

    fn reserve() -> Resources {
        Resources {
            memory_bytes: 1 << 28,
            cpu_millis: 500,
            pids: 64,
            containers: 1,
            pulls: 1,
            expanded_bytes: 1 << 28,
            writable_bytes: 1 << 28,
            log_bytes: 1 << 16,
            records: 256,
            streams: 2,
            connections: 4,
            network_buffer_bytes: 1 << 16,
        }
    }

    fn ledger(dir: &Path) -> Arc<Ledger> {
        let config = DomainConfig {
            capacity: capacity(),
            control_plane: reserve(),
            headroom: reserve(),
        };
        let l = Ledger::open(&dir.join("admission"), config).expect("open the ledger");
        let limits = config.work_budget().expect("a work budget");
        l.add_grant(DOMAIN, "grant-root", limits)
            .expect("the grant");
        Arc::new(l)
    }

    fn scope(service: &str) -> Scope {
        Scope {
            deployment_id: DeploymentId::parse("shop").unwrap(),
            service_id: ServiceId::parse(service).unwrap(),
        }
    }

    fn settings(max: u64) -> Settings {
        Settings {
            grant_node: "grant-root".to_owned(),
            grant_limits: capacity(),
            lease_ms: 1_000,
            renew_ms: 300,
            worker_max: [("render".to_owned(), max)].into_iter().collect(),
        }
    }

    fn uuid(n: u64) -> String {
        format!("00000000-0000-4000-8000-{n:012x}")
    }

    fn who(session: u64) -> ControllerIdentity {
        ControllerIdentity {
            principal: P.to_owned(),
            deployment: DeploymentId::parse("shop").unwrap(),
            session: SessionId::parse(&uuid(session)).unwrap(),
        }
    }

    fn intent(request: u64, epoch: u64, max: u64) -> ReservationIntent {
        ReservationIntent {
            scope: scope("render"),
            generation: Generation::new(1).unwrap(),
            controller_epoch: NonZeroU64::new(epoch).unwrap(),
            requested_bytes: NonZeroU64::new(64 << 20).unwrap(),
            requested_pids: NonZeroU64::new(32).unwrap(),
            max_replicas: NonZeroU64::new(max).unwrap(),
            request: RequestId::parse(&uuid(request)).unwrap(),
        }
    }

    struct Fx {
        _tmp: tempfile::TempDir,
        dir: std::path::PathBuf,
        clock: Arc<Manual>,
        record: Arc<Fake>,
        ledger: Arc<Ledger>,
    }

    impl Fx {
        fn new() -> Fx {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().to_path_buf();
            let ledger = ledger(&dir);
            Fx {
                _tmp: tmp,
                dir,
                clock: Manual::new(),
                record: Fake::at_generation(1),
                ledger,
            }
        }

        fn open(&self, max: u64) -> (Reservations, Restart) {
            Reservations::open(
                &self.dir.join("controllers"),
                Arc::clone(&self.ledger),
                Arc::clone(&self.record) as Arc<dyn DurableRecord>,
                Arc::clone(&self.clock) as Arc<dyn Clock>,
                settings(max),
            )
            .expect("open the reservations")
        }
    }

    #[test]
    fn the_controller_plane_fences_expires_and_releases_a_policy_tightening() {
        use crate::ns::nest::tighten::{Narrowing, Plane};
        use crate::tighten_planes::ControllerPlane;
        let f = Fx::new();
        let (r, _) = f.open(4);
        let r = Arc::new(r);
        let lease = r.acquire_controller(&who(1)).unwrap();
        let plane = ControllerPlane {
            reservations: r.clone(),
            controllers: vec![(
                "c1".to_owned(),
                (P.to_owned(), DeploymentId::parse("shop").unwrap()),
            )],
        };
        let n = Narrowing {
            txn: "t1".into(),
            scope: "c1".into(),
            subtree: vec!["c1".into()],
            revoke_scopes: vec!["c1".into()],
        };
        plane.fence(&n).unwrap();
        // Fenced: the live controller can neither renew nor mutate, and no other session acquires.
        assert!(matches!(
            r.renew_controller(&who(1), lease.epoch),
            Err(ReservationError::PolicyFenced { .. })
        ));
        assert!(matches!(
            r.reserve_replica(&who(1), &intent(1, lease.epoch.get(), 4)),
            Err(ReservationError::PolicyFenced { .. })
        ));
        assert!(matches!(
            r.acquire_controller(&who(2)),
            Err(ReservationError::PolicyFenced { .. })
        ));
        // The lease itself is still live until the transaction enforces.
        assert_eq!(plane.residual(&n).unwrap().len(), 1);
        plane.enforce(&n).unwrap();
        assert!(plane.residual(&n).unwrap().is_empty());
        assert!(!r.controller_live(P, &DeploymentId::parse("shop").unwrap()));
        plane.release(&n).unwrap();
        // The ended epoch can never act again. A successor acquires a strictly greater one.
        assert!(matches!(
            r.renew_controller(&who(1), lease.epoch),
            Err(ReservationError::LeaseExpired { .. })
        ));
        assert_eq!(r.acquire_controller(&who(2)).unwrap().epoch.get(), 2);
        assert!(!plane.not_claimed(&n).is_empty());
    }

    #[test]
    fn one_live_lease_per_deployment_and_a_second_session_is_refused() {
        let f = Fx::new();
        let (r, _) = f.open(4);
        let a = r.acquire_controller(&who(1)).expect("the first acquires");
        assert_eq!(a.epoch.get(), 1);
        // The same session asking again gets its own lease, not a new epoch.
        assert_eq!(r.acquire_controller(&who(1)).unwrap().epoch.get(), 1);
        match r.acquire_controller(&who(2)) {
            Err(ReservationError::ControllerHeld { epoch, .. }) => assert_eq!(epoch, 1),
            other => panic!("expected controller-held, got {other:?}"),
        }
        // Once it expires the successor gets a strictly greater epoch, and the
        // predecessor's epoch is dead even though its process is alive.
        f.clock.advance(1_001);
        let b = r
            .acquire_controller(&who(2))
            .expect("the successor acquires");
        assert_eq!(b.epoch.get(), 2);
        match r.renew_controller(&who(1), NonZeroU64::new(1).unwrap()) {
            Err(ReservationError::EpochStale { held, presented }) => {
                assert_eq!((held, presented), (2, 1))
            }
            other => panic!("expected epoch-stale, got {other:?}"),
        }
    }

    #[test]
    fn a_renewal_extends_the_lease_and_a_stale_epoch_reserves_nothing() {
        let f = Fx::new();
        let (r, _) = f.open(4);
        let a = r.acquire_controller(&who(1)).unwrap();
        f.clock.advance(600);
        let renewed = r
            .renew_controller(&who(1), a.epoch)
            .expect("renewal under the held epoch");
        assert!(renewed.expires_ms > a.expires_ms);
        // A reservation under an epoch nobody holds is refused, and allocates
        // nothing: the worker type is still empty.
        match r.reserve_replica(&who(1), &intent(10, 9, 4)) {
            Err(ReservationError::EpochStale { held, presented }) => {
                assert_eq!((held, presented), (1, 9))
            }
            other => panic!("expected epoch-stale, got {other:?}"),
        }
        assert_eq!(r.counted(P, &scope("render")), 0);
        assert_eq!(r.ledger.holders().len(), 0);
    }

    #[test]
    fn every_held_state_counts_against_the_worker_type_ceiling() {
        let f = Fx::new();
        let (r, _) = f.open(4);
        let a = r.acquire_controller(&who(1)).unwrap();
        let mut ids = vec![];
        for i in 0..4 {
            ids.push(
                r.reserve_replica(&who(1), &intent(20 + i, 1, 4))
                    .expect("a reservation within the ceiling")
                    .id,
            );
        }
        // One prepared, one starting, one draining, one uncertain: no replica
        // is running, and the worker type is full.
        for (i, state) in [
            ReplicaState::Starting,
            ReplicaState::Running,
            ReplicaState::Draining,
            ReplicaState::Uncertain,
        ]
        .into_iter()
        .enumerate()
        {
            let inc = uuid(100 + i as u64);
            f.record.set(&inc, Liveness::Live);
            r.set_replica_state(
                &who(1),
                a.epoch,
                &ids[i],
                state,
                Some(&IncarnationId::parse(&inc).unwrap()),
            )
            .expect("a forward move");
        }
        assert_eq!(r.counted(P, &scope("render")), 4);
        match r.reserve_replica(&who(1), &intent(30, 1, 4)) {
            Err(ReservationError::WorkerTypeMax { max, counted, .. }) => {
                assert_eq!((max, counted), (4, 4))
            }
            other => panic!("expected worker-type-max, got {other:?}"),
        }
        // Nothing was charged by the refusal.
        assert_eq!(r.ledger.holders().len(), 4);
    }

    #[test]
    fn a_replica_keeps_its_capacity_until_cleanup_is_reconciled() {
        let f = Fx::new();
        let (r, _) = f.open(1);
        let a = r.acquire_controller(&who(1)).unwrap();
        let id = r.reserve_replica(&who(1), &intent(40, 1, 1)).unwrap().id;
        let inc = uuid(200);
        f.record.set(&inc, Liveness::Live);
        r.set_replica_state(
            &who(1),
            a.epoch,
            &id,
            ReplicaState::Running,
            Some(&IncarnationId::parse(&inc).unwrap()),
        )
        .unwrap();
        match r.release_replica(&who(1), a.epoch, &id) {
            Err(ReservationError::CleanupNotReconciled { .. }) => {}
            other => panic!("expected cleanup-not-reconciled, got {other:?}"),
        }
        // Absent evidence is not cleanup either.
        f.record.set(&inc, Liveness::Unknown);
        match r.release_replica(&who(1), a.epoch, &id) {
            Err(ReservationError::CleanupUnknown { .. }) => {}
            other => panic!("expected cleanup-unknown, got {other:?}"),
        }
        assert_eq!(r.counted(P, &scope("render")), 1);
        f.record.set(&inc, Liveness::Gone);
        let capacity = r
            .release_replica(&who(1), a.epoch, &id)
            .expect("a reconciled release");
        assert!(matches!(
            capacity,
            CapacityState::Available { counted: 0, .. }
        ));
        assert_eq!(r.ledger.holders().len(), 0);
        // The request ID that allocated it is spent: a controller that lost
        // the reply to its `reserve` and retries now gets a refusal, not a
        // second replica.
        match r.reserve_replica(&who(1), &intent(40, 1, 1)) {
            Err(ReservationError::RequestSpent { .. }) => {}
            other => panic!("expected request-spent, got {other:?}"),
        }
        assert_eq!(r.counted(P, &scope("render")), 0);
    }

    #[test]
    fn a_restart_expires_the_lease_preserves_the_reservations_and_never_reissues_an_epoch() {
        let f = Fx::new();
        let id = {
            let (r, restart) = f.open(2);
            assert_eq!(restart, Restart::default());
            let a = r.acquire_controller(&who(1)).unwrap();
            assert_eq!(a.epoch.get(), 1);
            r.reserve_replica(&who(1), &intent(50, 1, 2)).unwrap().id
        };
        // The daemon restarts. Its lease is gone; its reservation is not.
        let (r2, restart) = f.open(2);
        assert_eq!(restart.expired_controllers, vec![("shop".to_owned(), 1)]);
        assert_eq!(restart.preserved_replicas, vec![id.clone()]);
        assert_eq!(r2.counted(P, &scope("render")), 1);
        // The controller that was alive before the restart resumes. Its epoch
        // is refused even though no successor has acquired one yet.
        match r2.renew_controller(&who(1), NonZeroU64::new(1).unwrap()) {
            Err(ReservationError::LeaseExpired { epoch }) => assert_eq!(epoch, 1),
            other => panic!("expected lease-expired, got {other:?}"),
        }
        match r2.reserve_replica(&who(1), &intent(51, 1, 2)) {
            Err(ReservationError::LeaseExpired { .. }) => {}
            other => panic!("expected lease-expired, got {other:?}"),
        }
        // The successor's epoch is strictly greater, and it inherits the
        // outstanding reservation, so it cannot exceed the ceiling of 2.
        let b = r2.acquire_controller(&who(2)).expect("a new epoch");
        assert_eq!(b.epoch.get(), 2);
        assert_eq!(r2.replicas_of(P, &b.deployment).len(), 1);
        r2.reserve_replica(&who(2), &intent(52, 2, 2))
            .expect("the second of two");
        match r2.reserve_replica(&who(2), &intent(53, 2, 2)) {
            Err(ReservationError::WorkerTypeMax { counted, max, .. }) => {
                assert_eq!((counted, max), (2, 2))
            }
            other => panic!("expected worker-type-max, got {other:?}"),
        }
    }

    #[test]
    fn a_repeated_request_id_returns_its_reservation_and_a_changed_body_is_refused() {
        let f = Fx::new();
        let (r, _) = f.open(2);
        r.acquire_controller(&who(1)).unwrap();
        let first = r.reserve_replica(&who(1), &intent(60, 1, 2)).unwrap();
        let again = r.reserve_replica(&who(1), &intent(60, 1, 2)).unwrap();
        assert_eq!(first, again);
        assert_eq!(r.counted(P, &scope("render")), 1);
        let mut changed = intent(60, 1, 2);
        changed.requested_pids = NonZeroU64::new(64).unwrap();
        match r.reserve_replica(&who(1), &changed) {
            Err(ReservationError::RequestChanged { .. }) => {}
            other => panic!("expected request-changed, got {other:?}"),
        }
    }

    #[test]
    fn a_stale_generation_and_an_unconfigured_worker_type_are_refused_by_name() {
        let f = Fx::new();
        let (r, _) = f.open(2);
        r.acquire_controller(&who(1)).unwrap();
        let mut ahead = intent(70, 1, 2);
        ahead.generation = Generation::new(7).unwrap();
        match r.reserve_replica(&who(1), &ahead) {
            Err(ReservationError::GenerationStale { expected, current }) => {
                assert_eq!((expected, current), (Some(7), Some(1)))
            }
            other => panic!("expected generation-stale, got {other:?}"),
        }
        let mut other_type = intent(71, 1, 2);
        other_type.scope = scope("thumbnail");
        match r.reserve_replica(&who(1), &other_type) {
            Err(ReservationError::WorkerTypeUnconfigured { service }) => {
                assert_eq!(service, "thumbnail")
            }
            other => panic!("expected worker-type-unconfigured, got {other:?}"),
        }
        assert_eq!(r.ledger.holders().len(), 0);
    }

    #[test]
    fn a_reservation_that_cannot_be_stored_charges_nothing() {
        let f = Fx::new();
        let (r, _) = f.open(2);
        r.acquire_controller(&who(1)).unwrap();
        r.set_write_failure(true);
        match r.reserve_replica(&who(1), &intent(80, 1, 2)) {
            Err(ReservationError::PersistenceFailed(_)) => {}
            other => panic!("expected persistence-failed, got {other:?}"),
        }
        r.set_write_failure(false);
        assert_eq!(r.counted(P, &scope("render")), 0);
        assert_eq!(r.ledger.holders().len(), 0, "the charge went back");
    }

    #[test]
    fn the_ancestry_budget_refuses_a_reservation_the_ceiling_would_allow() {
        let f = Fx::new();
        // A ceiling of 8 replicas, and a grant that holds two of this size.
        let mut s = settings(8);
        s.grant_node = "narrow".to_owned();
        f.ledger
            .add_grant(
                "grant-root",
                "narrow",
                Resources {
                    memory_bytes: 160 << 20,
                    pids: 1_024,
                    containers: 8,
                    ..Resources::default()
                },
            )
            .unwrap();
        let (r, _) = Reservations::open(
            &f.dir.join("controllers"),
            Arc::clone(&f.ledger),
            Arc::clone(&f.record) as Arc<dyn DurableRecord>,
            Arc::clone(&f.clock) as Arc<dyn Clock>,
            s,
        )
        .unwrap();
        r.acquire_controller(&who(1)).unwrap();
        r.reserve_replica(&who(1), &intent(90, 1, 8)).unwrap();
        r.reserve_replica(&who(1), &intent(91, 1, 8)).unwrap();
        match r.reserve_replica(&who(1), &intent(92, 1, 8)) {
            Err(ReservationError::BudgetExhausted(e)) => {
                assert!(e.refusal().reason.contains("memory_bytes"), "{e:?}");
            }
            other => panic!("expected the ancestry budget to refuse, got {other:?}"),
        }
        assert_eq!(r.counted(P, &scope("render")), 2);
    }

    #[test]
    fn the_operator_ceiling_bounds_what_a_controller_asks_for() {
        let f = Fx::new();
        let (r, _) = f.open(1);
        r.acquire_controller(&who(1)).unwrap();
        r.reserve_replica(&who(1), &intent(100, 1, 9)).unwrap();
        match r.reserve_replica(&who(1), &intent(101, 1, 9)) {
            Err(ReservationError::WorkerTypeMax { max, .. }) => assert_eq!(max, 1),
            other => panic!("expected the operator's ceiling of 1, got {other:?}"),
        }
    }

    #[test]
    fn a_replica_state_never_moves_backwards_and_binds_one_incarnation() {
        let f = Fx::new();
        let (r, _) = f.open(2);
        let a = r.acquire_controller(&who(1)).unwrap();
        let id = r.reserve_replica(&who(1), &intent(110, 1, 2)).unwrap().id;
        // Leaving `prepared` names the exact incarnation.
        match r.set_replica_state(&who(1), a.epoch, &id, ReplicaState::Running, None) {
            Err(ReservationError::IncarnationRequired) => {}
            other => panic!("expected incarnation-required, got {other:?}"),
        }
        // An incarnation the record does not hold is not a process either.
        let unheld = IncarnationId::parse(&uuid(299)).unwrap();
        match r.set_replica_state(&who(1), a.epoch, &id, ReplicaState::Starting, Some(&unheld)) {
            Err(ReservationError::UnknownIncarnation { .. }) => {}
            other => panic!("expected unknown-incarnation, got {other:?}"),
        }
        let first = uuid(300);
        f.record.set(&first, Liveness::Live);
        r.set_replica_state(
            &who(1),
            a.epoch,
            &id,
            ReplicaState::Running,
            Some(&IncarnationId::parse(&first).unwrap()),
        )
        .unwrap();
        let second = uuid(301);
        f.record.set(&second, Liveness::Live);
        match r.set_replica_state(
            &who(1),
            a.epoch,
            &id,
            ReplicaState::Draining,
            Some(&IncarnationId::parse(&second).unwrap()),
        ) {
            Err(ReservationError::AlreadyBound { bound }) => assert_eq!(bound, first),
            other => panic!("expected replica-bound, got {other:?}"),
        }
        r.set_replica_state(&who(1), a.epoch, &id, ReplicaState::Draining, None)
            .unwrap();
        match r.set_replica_state(&who(1), a.epoch, &id, ReplicaState::Running, None) {
            Err(ReservationError::StateBackwards { from, to }) => {
                assert_eq!((from, to), (ReplicaState::Draining, ReplicaState::Running))
            }
            other => panic!("expected replica-state-backwards, got {other:?}"),
        }
    }

    #[test]
    fn reconcile_releases_only_what_the_record_reports_gone() {
        let f = Fx::new();
        let (r, _) = f.open(4);
        let a = r.acquire_controller(&who(1)).unwrap();
        let gone = r.reserve_replica(&who(1), &intent(120, 1, 4)).unwrap().id;
        let still = r.reserve_replica(&who(1), &intent(121, 1, 4)).unwrap().id;
        let unbound = r.reserve_replica(&who(1), &intent(122, 1, 4)).unwrap().id;
        let (a_inc, b_inc) = (uuid(400), uuid(401));
        for inc in [&a_inc, &b_inc] {
            f.record.set(inc, Liveness::Live);
        }
        for (id, inc) in [(&gone, &a_inc), (&still, &b_inc)] {
            r.set_replica_state(
                &who(1),
                a.epoch,
                id,
                ReplicaState::Running,
                Some(&IncarnationId::parse(inc).unwrap()),
            )
            .unwrap();
        }
        f.record.set(&a_inc, Liveness::Gone);
        let live: BTreeSet<String> = [b_inc.clone()].into_iter().collect();
        // An incomplete inventory releases nothing.
        assert!(r.reconcile(&live, false).unwrap().is_empty());
        assert_eq!(r.counted(P, &scope("render")), 3);
        assert_eq!(r.reconcile(&live, true).unwrap(), vec![gone]);
        assert_eq!(r.counted(P, &scope("render")), 2);
        assert!(r.replica(&still).is_some());
        assert!(
            r.replica(&unbound).is_some(),
            "an unbound start is not free"
        );
    }

    #[test]
    fn defeat_run_counting_only_running_replicas_exceeds_the_same_ceiling() {
        let f = Fx::new();
        let (r, _) = f.open(2);
        let a = r.acquire_controller(&who(1)).unwrap();
        // Two slow starts: reserved, launched, not accepting yet.
        let mut ids = vec![];
        for i in 0..2 {
            let id = r
                .reserve_replica(&who(1), &intent(130 + i, 1, 2))
                .unwrap()
                .id;
            let inc = uuid(500 + i);
            f.record.set(&inc, Liveness::Live);
            r.set_replica_state(
                &who(1),
                a.epoch,
                &id,
                ReplicaState::Starting,
                Some(&IncarnationId::parse(&inc).unwrap()),
            )
            .unwrap();
            ids.push(id);
        }
        // Undefeated: the ceiling of 2 is reached by two starting replicas.
        assert!(matches!(
            r.reserve_replica(&who(1), &intent(140, 1, 2)),
            Err(ReservationError::WorkerTypeMax { .. })
        ));
        assert_eq!(r.counted(P, &scope("render")), 2);

        r.set_defeat(Defeat::CountRunningOnly);
        // With only running replicas counted, the same two slow starts look
        // like free capacity and the ceiling is exceeded.
        r.reserve_replica(&who(1), &intent(141, 1, 2))
            .expect("the defeated count admits a third");
        r.reserve_replica(&who(1), &intent(142, 1, 2))
            .expect("and a fourth");
        r.set_defeat(Defeat::None);
        assert_eq!(
            r.counted(P, &scope("render")),
            4,
            "the ceiling of 2 is exceeded"
        );
        assert_eq!(ids.len(), 2);
    }

    /// The sequence the defeat run below removes one mechanism from: a
    /// controller reserves a slow start, the daemon restarts, the successor
    /// adopts the outstanding reservation and fills the worker type, and then
    /// the predecessor resumes and tries to free the slot it still believes it
    /// owns. `f.record` reports the slow start's incarnation as live
    /// throughout: the launch did come up, the controller simply died before
    /// it could bind it.
    fn stale_controller_sequence(f: &Fx, r: &Reservations, slow_start: &str) -> Vec<String> {
        let mut allocated = vec![];
        let stale = r.acquire_controller(&who(1)).expect("the first controller");
        assert_eq!(stale.epoch.get(), 1);
        allocated.push(r.reserve_replica(&who(1), &intent(150, 1, 2)).unwrap().id);
        f.record.set(slow_start, Liveness::Live);
        // The daemon restarts: the lease is expired, the reservation preserved.
        f.clock.advance(1_001);
        let fresh = r.acquire_controller(&who(2)).expect("the successor");
        assert_eq!(fresh.epoch.get(), 2);
        assert_eq!(r.replicas_of(P, &fresh.deployment).len(), 1);
        allocated.push(r.reserve_replica(&who(2), &intent(151, 2, 2)).unwrap().id);
        assert_eq!(r.counted(P, &scope("render")), 2);
        // The predecessor resumes, decides its own slow start timed out, and
        // releases the slot under the epoch it still holds.
        let first = allocated[0].clone();
        if r.release_replica(&who(1), stale.epoch, &first).is_ok() {
            // The slot it freed is handed out again.
            allocated.push(r.reserve_replica(&who(2), &intent(152, 2, 2)).unwrap().id);
        }
        allocated
    }

    #[test]
    fn a_stale_controller_cannot_free_a_slot_the_successor_owns() {
        let f = Fx::new();
        let (r, _) = f.open(2);
        let slow = uuid(600);
        let allocated = stale_controller_sequence(&f, &r, &slow);
        assert_eq!(
            allocated.len(),
            2,
            "the fenced stale controller freed nothing, so no third slot exists"
        );
        assert_eq!(r.counted(P, &scope("render")), 2);
        // The slow start is still live and still charged.
        assert_eq!(
            f.record
                .liveness(P, &scope("render"), &IncarnationId::parse(&slow).unwrap()),
            Liveness::Live
        );
        assert!(r.replica(&allocated[0]).is_some());
    }

    #[test]
    fn defeat_run_without_epoch_fencing_a_stale_controller_exceeds_the_same_ceiling() {
        let f = Fx::new();
        let (r, _) = f.open(2);
        r.set_defeat(Defeat::NoEpochFence);
        let slow = uuid(600);
        let allocated = stale_controller_sequence(&f, &r, &slow);
        r.set_defeat(Defeat::None);
        // Without the fence the resumed predecessor's release is admitted, the
        // freed slot is handed out again, and three replicas of a worker type
        // whose ceiling is two are in flight at once.
        assert_eq!(
            allocated.len(),
            3,
            "three slots were handed out for a ceiling of two"
        );
        assert_eq!(
            f.record
                .liveness(P, &scope("render"), &IncarnationId::parse(&slow).unwrap()),
            Liveness::Live,
            "the released slow start is still a live process"
        );
        // The daemon's own count no longer matches what is running: it holds
        // two reservations while three replicas exist.
        assert_eq!(r.counted(P, &scope("render")), 2);
        assert!(
            r.replica(&allocated[0]).is_none(),
            "the first replica was released with no reconciled cleanup"
        );
    }
}
