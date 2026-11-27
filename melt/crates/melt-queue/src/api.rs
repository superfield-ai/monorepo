//! Canonical internal authenticated worker API transport over mutual-TLS QUIC (`docs/design/scheduler.md`).
//!
//! Workers never receive database credentials or open Postgres connections (`WORKER-P-001`).
//! Every worker and scheduler controller call arrives over [`melt_quic`] with a mutually authenticated
//! client certificate. Before any [`crate::Queue`] call is made, [`WorkerApiHandler`] binds
//! [`melt_quic::Peer::fingerprint`] to the enrolled `(tenant, agent_type, worker_id, incarnation)`
//! (for worker operations) or enrolled `(tenant)` controller identity (for `drain` and `finish`).
//!
//! Wake delivery uses a per-worker Postgres `LISTEN` connection owned by the API server. When a wake
//! stream connects or reconnects (`reconnect_snapshot: true` or a fresh listener session), the API
//! server runs [`crate::Queue::has_runnable`] immediately after `LISTEN` is registered so notifications
//! fired at `min=0` or during a transport disconnect never leave runnable work stranded.
//!
//! `worker.payload` is the one streamed operation (`crate::payload`). Its body is never buffered: the handler binds
//! the caller, refuses a declared length over the bound with 413 before it reads a body byte, proves the claim token
//! with [`crate::Queue::payload_claim_live`], then copies chunks of at most [`melt_quic::STREAM_CHUNK`] bytes into
//! the app's [`PayloadSink`]. It proves the token again every [`PayloadLimits::recheck_bytes`] and after the last
//! byte, and checks the counted bytes against the bound on every chunk. Every refusal aborts the upload.
//!
//! `worker.payload_read` is the reverse direction: the API server streams a stored payload from the app's
//! [`PayloadSource`] to the worker. It runs the same caller binding and the same [`crate::Queue::payload_claim_live`]
//! proof (through one shared helper), and the same bound, before it sends a byte. Mid-stream it re-checks the claim,
//! counts the bytes against the declared length and hashes them. A lost claim, an overrun, or a length or SHA-256
//! mismatch at the end resets the stream, so the worker's read fails.
//!
//! `worker.telemetry` (`crate::telemetry`) is how a database-free worker exports spans and logs. The handler refuses
//! a body over the byte bound before it parses it, binds the caller as for every worker op, refuses a batch over the
//! row bound or the caller's rows per second by name, validates every row, stamps the enrolled identity into each
//! row's resource, and hands the rows to the app's [`TelemetrySink`].
//!
//! App ops ([`WorkerApiHandler::register_app_op`]) let an app serve its own buffered operations to a database-free
//! worker. Melt binds the caller with the same `authorize_worker_call` as every built-in worker op, refuses an agent
//! type the op does not allow, and runs the same live-claim proof as both payload directions, all before the app's
//! handler runs. The handler gets the bound [`WorkerBinding`], the proven task id and the JSON body, without any scope field the body named. A name can
//! never shadow a built-in op, and an unregistered name still answers `404 unsupported_op`.
//!
//! A worker op takes its tenant, agent type, worker id and incarnation from the caller's certificate binding, never from
//! the body or the payload header. Controller and enrollment ops (`pending`, `workers`, `idle`, `enroll`, `revoke`,
//! `drain`, `finish`) name a target in the body, which is not a copy of the caller.
//!
//! Every error answer of Melt's own is `{"error": code, "message": text, "request_id": id}` and nothing else. The code
//! and the text are constants of this crate, so no database, audit, storage or parser error text can reach a caller:
//! the builders take `&'static str`. An underlying error goes to the server log (standard error) only, on one line that
//! starts `melt-queue: request <id>:` with the answer's request id. An app op handler's own reply is the app's and
//! passes through unchanged.
//!
//! `worker.audit` records a worker's hash-only account of one task run in the durable audit log. It binds the caller
//! like every worker op, refuses a task another worker holds (`403 claim_owner_mismatch`), and refuses a token that is
//! not the live claim of the task (`409 invalid_token`) with [`crate::Queue::live_claim_task`]. A refused call writes
//! nothing. A record the durable audit log cannot store is `503 transient`. The handler keeps no copy of an audit,
//! except the bounded test list behind the `recorded-audits` feature ([`MAX_RECORDED_AUDITS`]).

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::AuditLog;
use melt_pg::{Connection, PgError};
use melt_quic::{
    BlockingServer, BodyStream, Error as QuicError, Identity, Peer, ReplyStream, RequestHead,
    Routes, TraceContext, Trust, STREAM_CHUNK,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::payload::{
    valid_payload_name, PayloadKey, PayloadLimits, PayloadSink, PayloadSource, PayloadUpload,
    SinkError, StoredPayload, MAX_HEADER,
};
use crate::registry::{ActivityReport, Registration, ReportedState, WorkerState};
use crate::telemetry::{RateLimiter, TelemetryLimits, TelemetrySink};
use crate::{listen, valid_agent_type, Queue, QueueError};

pub const OP_REGISTER: &str = "worker.register";
pub const OP_ACTIVITY: &str = "worker.activity";
pub const OP_CLAIM: &str = "worker.claim";
pub const OP_DRAIN: &str = "worker.drain";
pub const OP_FINISH: &str = "worker.finish";
pub const OP_WAKE: &str = "worker.wake";
/// Controller reads for the scheduler (`melt-scheduler-launcher-and-queue-adapters`). The scheduler holds no
/// database credentials, so it reads the queue and the registry through the API server.
pub const OP_PENDING: &str = "scheduler.pending";
pub const OP_WORKERS: &str = "scheduler.workers";
pub const OP_IDLE: &str = "scheduler.idle";
pub const OP_START: &str = "worker.start";
pub const OP_HEARTBEAT: &str = "worker.heartbeat";
pub const OP_SUBMITTING: &str = "worker.submitting";
pub const OP_COMPLETE: &str = "worker.complete";
pub const OP_FAIL: &str = "worker.fail";
/// End a live claim with a park ([`Queue::park`]): the task waits as `pending` until its wake time and keeps its
/// failure budget. Bound and authorized as `worker.fail` is.
pub const OP_PARK: &str = "worker.park";
pub const OP_AUDIT: &str = "worker.audit";
/// The streamed payload handoff (`crate::payload`). Never served by the buffered path.
pub const OP_PAYLOAD: &str = "worker.payload";
/// The streamed payload read, API server to worker (`crate::payload`). Its reply is streamed, never buffered.
pub const OP_PAYLOAD_READ: &str = "worker.payload_read";
/// Spans and logs from a worker into the app's telemetry sink (`crate::telemetry`). Buffered and bounded.
pub const OP_TELEMETRY: &str = "worker.telemetry";
/// Controller calls that bind and unbind a scaled replica's certificate (`melt-deploy-scaled-worker-credentials`).
/// The scheduler issues each replica incarnation a certificate and enrolls its fingerprint before the replica
/// starts, and revokes it once that incarnation is stopped. See `docs/design/scheduler.md`, "Replica credentials".
pub const OP_ENROLL: &str = "worker.enroll";
pub const OP_REVOKE: &str = "worker.revoke";
/// Controller call: pre-claim the oldest runnable task of the type for one named replica and return its launch
/// bundle (`melt-deploy-manifest-initial-task-key`). It is [`WorkerApiHandler::preclaim_for_launch`] over the wire,
/// for a scheduler process that holds no handler. See `docs/design/scheduler.md`, "Initial task payload at launch".
pub const OP_PRECLAIM: &str = "scheduler.preclaim";

/// The fixed text of a wake stream the API server cannot serve.
const WAKE_UNAVAILABLE: &str = "wake stream unavailable";

/// Every built-in op. An app op may not take one of these names.
pub const BUILT_IN_OPS: &[&str] = &[
    OP_REGISTER,
    OP_ACTIVITY,
    OP_CLAIM,
    OP_DRAIN,
    OP_FINISH,
    OP_WAKE,
    OP_PENDING,
    OP_WORKERS,
    OP_IDLE,
    OP_START,
    OP_HEARTBEAT,
    OP_SUBMITTING,
    OP_COMPLETE,
    OP_FAIL,
    OP_PARK,
    OP_AUDIT,
    OP_PAYLOAD,
    OP_PAYLOAD_READ,
    OP_TELEMETRY,
    OP_ENROLL,
    OP_REVOKE,
    OP_PRECLAIM,
];

/// Name prefixes kept for Melt's own ops, present and future. An app op may not start with one.
pub const RESERVED_OP_PREFIXES: &[&str] = &["worker.", "scheduler."];

/// What an app op handler receives once Melt has bound the caller and proven its claim.
#[derive(Debug, Clone, PartialEq)]
pub struct AppOpCall {
    /// The caller's enrolled binding, from its certificate, never from the request body.
    pub binding: WorkerBinding,
    /// The task whose live claim the caller proved with `task_id` and `token`.
    pub task_id: String,
    /// The proven task's `created_by`, read from its row in the same query as the claim proof
    /// ([`Queue::live_claim_created_by`]), never from the request body. A task the handler enqueues on this task's
    /// behalf passes it on with [`crate::NewTask::with_created_by`], so it names the same person (TQ-P-006).
    pub created_by: Option<String>,
    /// The proven task's `job_type`, read from its row in the claim-proof query ([`Queue::live_claim_task`]), never
    /// from the request body.
    pub job_type: String,
    /// The proven task's payload, read from its row in the same query, never from the request body. With
    /// `job_type` and `created_by` it means an app op needs no SQL against `task_queue`, whose columns are not a
    /// product interface.
    pub payload: Value,
    /// The caller's W3C trace context: the body's `traceparent` when it is a well-formed version 00 value, in
    /// canonical form ([`crate::valid_traceparent`]), and `None` when it is absent or malformed. A malformed value is
    /// dropped, never passed on. A worker's `QuicWorkerApi::raw_call` sends the span of the task its handler runs, so
    /// a task the handler enqueues with [`crate::NewTask::with_traceparent`] joins the worker's trace. It is a
    /// correlation hint the caller chose, never identity: authority comes only from `binding` and the claim proof.
    pub traceparent: Option<String>,
    /// The whole JSON request body, as the worker sent it.
    pub body: Value,
}

/// An app op handler. It returns the reply status and JSON body.
pub type AppOpFn = dyn Fn(&AppOpCall) -> (u16, Value) + Send + Sync;

/// Why [`WorkerApiHandler::register_app_op`] refused a registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppOpError {
    /// The name is a built-in op or starts with a reserved prefix.
    Reserved(String),
    /// The name is not `[a-z][a-z0-9_.-]{0,63}`.
    InvalidName(String),
    /// An app op with this name is already registered.
    Duplicate(String),
    /// No agent type, or one that is not a valid agent type.
    InvalidAgentTypes,
}

impl std::fmt::Display for AppOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppOpError::Reserved(n) => write!(f, "app op {n:?} would shadow a built-in op"),
            AppOpError::InvalidName(n) => write!(f, "app op name {n:?} is not valid"),
            AppOpError::Duplicate(n) => write!(f, "app op {n:?} is already registered"),
            AppOpError::InvalidAgentTypes => {
                write!(f, "an app op needs one or more valid agent types")
            }
        }
    }
}

impl std::error::Error for AppOpError {}

struct AppOp {
    agent_types: HashSet<String>,
    handler: Arc<AppOpFn>,
}

/// Enrolled identity bound to a worker replica's mTLS certificate fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerBinding {
    pub tenant: String,
    pub agent_type: String,
    pub worker_id: String,
    pub incarnation: String,
}

/// Enrolled identity bound to a scheduler controller's mTLS certificate fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerBinding {
    pub tenant: String,
}

/// The most audits [`WorkerApiHandler::recorded_audits`] keeps. The oldest goes first, so a worker that loops
/// `worker.audit` cannot grow the list.
#[cfg(any(test, feature = "recorded-audits"))]
pub const MAX_RECORDED_AUDITS: usize = 1024;

/// Hash-only audit record received from an authenticated worker through `worker.audit`. Kept in memory only for
/// tests, behind the `recorded-audits` feature.
#[cfg(any(test, feature = "recorded-audits"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedWorkerAudit {
    pub tenant: String,
    pub worker_id: String,
    pub incarnation: String,
    pub task_id: String,
    pub agent_type: String,
    pub operation: String,
    pub input_hash: String,
    pub output_hash: String,
    pub status: String,
}

struct ListenerEntry {
    binding: WorkerBinding,
    conn: Arc<Mutex<Connection>>,
}

type ListenConnectFn = dyn Fn() -> Result<Connection, PgError> + Send + Sync;

/// The latest claim request one registered worker incarnation sent, by its `claim_request` number, and the reply.
/// The worker resends a claim whose reply it lost with the same number, and gets this reply: the task that claim
/// took, with its token. A late copy of an older request claims nothing, so a lost reply never orphans a task.
#[derive(Default)]
struct ClaimMemo {
    request: u64,
    reply: Option<(u16, Vec<u8>)>,
}

/// One [`ClaimMemo`] per `(worker_id, incarnation)`.
type ClaimMemos = HashMap<(String, String), Arc<Mutex<ClaimMemo>>>;

/// Stateful request handler for the internal authenticated worker API.
pub struct WorkerApiHandler {
    queue: Arc<Queue>,
    audit: Option<Arc<AuditLog>>,
    listen_connect: Option<Arc<ListenConnectFn>>,
    workers_by_peer: RwLock<HashMap<String, WorkerBinding>>,
    workers_by_id: RwLock<HashMap<String, WorkerBinding>>,
    controllers_by_peer: RwLock<HashMap<String, ControllerBinding>>,
    listeners: Mutex<HashMap<String, ListenerEntry>>,
    claim_memos: Mutex<ClaimMemos>,
    #[cfg(any(test, feature = "recorded-audits"))]
    audits: Mutex<std::collections::VecDeque<RecordedWorkerAudit>>,
    #[cfg(any(test, feature = "defeat"))]
    enforce_caller_binding: AtomicBool,
    #[cfg(any(test, feature = "defeat"))]
    wake_reconnect_query: AtomicBool,
    #[cfg(any(test, feature = "defeat"))]
    wake_outage: AtomicBool,
    max_wake_wait_ms: AtomicU64,
    rejected_calls: AtomicU64,
    reconnect_snapshots: AtomicU64,
    payload: PayloadState,
    app_ops: RwLock<HashMap<String, AppOp>>,
    telemetry: TelemetryState,
    /// Calls received per operation name, and `worker.claim` calls per bound worker id. A test reads them to show a
    /// worker ran its first task with no claim round trip ([`WorkerApiHandler::op_calls`]).
    op_calls: Mutex<HashMap<String, u64>>,
    claims_by_worker: Mutex<HashMap<String, u64>>,
}

/// The `worker.telemetry` side of the handler.
#[derive(Default)]
struct TelemetryState {
    sink: RwLock<Option<Arc<dyn TelemetrySink>>>,
    limits: RwLock<TelemetryLimits>,
    rate: RateLimiter,
}

/// The `worker.payload` side of the handler.
struct PayloadState {
    sink: RwLock<Option<Arc<dyn PayloadSink>>>,
    source: RwLock<Option<Arc<dyn PayloadSource>>>,
    limits: RwLock<PayloadLimits>,
    open_streams: AtomicUsize,
    open_keys: Mutex<HashSet<PayloadKey>>,
    #[cfg(any(test, feature = "defeat"))]
    bound_check: AtomicBool,
    #[cfg(any(test, feature = "defeat"))]
    claim_recheck: AtomicBool,
    #[cfg(any(test, feature = "defeat"))]
    read_claim_check: AtomicBool,
    claim_queries: AtomicU64,
}

impl PayloadState {
    // Defeat reads: a release build has no switch, so every check always runs.
    fn bound_check_on(&self) -> bool {
        #[cfg(any(test, feature = "defeat"))]
        return self.bound_check.load(Ordering::SeqCst);
        #[cfg(not(any(test, feature = "defeat")))]
        true
    }
    fn claim_recheck_on(&self) -> bool {
        #[cfg(any(test, feature = "defeat"))]
        return self.claim_recheck.load(Ordering::SeqCst);
        #[cfg(not(any(test, feature = "defeat")))]
        true
    }
    fn read_claim_check_on(&self) -> bool {
        #[cfg(any(test, feature = "defeat"))]
        return self.read_claim_check.load(Ordering::SeqCst);
        #[cfg(not(any(test, feature = "defeat")))]
        true
    }
}

impl Default for PayloadState {
    fn default() -> Self {
        PayloadState {
            sink: RwLock::new(None),
            source: RwLock::new(None),
            limits: RwLock::new(PayloadLimits::default()),
            open_streams: AtomicUsize::new(0),
            open_keys: Mutex::new(HashSet::new()),
            #[cfg(any(test, feature = "defeat"))]
            bound_check: AtomicBool::new(true),
            #[cfg(any(test, feature = "defeat"))]
            claim_recheck: AtomicBool::new(true),
            #[cfg(any(test, feature = "defeat"))]
            read_claim_check: AtomicBool::new(true),
            claim_queries: AtomicU64::new(0),
        }
    }
}

/// Releases one open payload stream slot, and its key, however the stream ends.
struct StreamSlot<'a> {
    state: &'a PayloadState,
    key: Option<PayloadKey>,
}

impl Drop for StreamSlot<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.state
                .open_keys
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
        }
        self.state.open_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A staged upload that aborts unless it was committed, so no path out of the stream leaves bytes behind.
struct Staged(Option<Box<dyn PayloadUpload>>);

impl Staged {
    fn write(&mut self, chunk: &[u8]) -> Result<(), SinkError> {
        match self.0.as_mut() {
            Some(up) => up.write(chunk),
            None => Err(SinkError::Io("upload already ended".into())),
        }
    }

    fn commit(mut self) -> Result<(), SinkError> {
        match self.0.take() {
            Some(up) => up.commit(),
            None => Err(SinkError::Io("upload already ended".into())),
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(up) = self.0.take() {
            up.abort();
        }
    }
}

impl WorkerApiHandler {
    pub fn new(queue: Arc<Queue>) -> Arc<WorkerApiHandler> {
        Arc::new(WorkerApiHandler::build(queue, None, None))
    }

    fn build(
        queue: Arc<Queue>,
        audit: Option<Arc<AuditLog>>,
        listen_connect: Option<Arc<ListenConnectFn>>,
    ) -> WorkerApiHandler {
        WorkerApiHandler {
            queue,
            audit,
            listen_connect,
            workers_by_peer: RwLock::new(HashMap::new()),
            workers_by_id: RwLock::new(HashMap::new()),
            controllers_by_peer: RwLock::new(HashMap::new()),
            listeners: Mutex::new(HashMap::new()),
            claim_memos: Mutex::new(HashMap::new()),
            #[cfg(any(test, feature = "recorded-audits"))]
            audits: Mutex::new(std::collections::VecDeque::new()),
            #[cfg(any(test, feature = "defeat"))]
            enforce_caller_binding: AtomicBool::new(true),
            #[cfg(any(test, feature = "defeat"))]
            wake_reconnect_query: AtomicBool::new(true),
            #[cfg(any(test, feature = "defeat"))]
            wake_outage: AtomicBool::new(false),
            max_wake_wait_ms: AtomicU64::new(250),
            rejected_calls: AtomicU64::new(0),
            reconnect_snapshots: AtomicU64::new(0),
            payload: PayloadState::default(),
            app_ops: RwLock::new(HashMap::new()),
            telemetry: TelemetryState::default(),
            op_calls: Mutex::new(HashMap::new()),
            claims_by_worker: Mutex::new(HashMap::new()),
        }
    }

    /// How many calls of operation `op` (such as [`OP_CLAIM`]) this handler has received, whatever their outcome.
    pub fn op_calls(&self, op: &str) -> u64 {
        self.op_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(op)
            .copied()
            .unwrap_or(0)
    }

    /// How many `worker.claim` calls the bound worker `worker_id` has made (after its caller binding passed).
    pub fn claim_calls_of(&self, worker_id: &str) -> u64 {
        self.claims_by_worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(worker_id)
            .copied()
            .unwrap_or(0)
    }

    /// Install the sink `worker.telemetry` writes into: normally `melt_telemetry::exporter::Exporter` over the
    /// `episodes` store. Without one `worker.telemetry` is refused with `501 telemetry_unavailable`.
    pub fn set_telemetry_sink(&self, sink: Arc<dyn TelemetrySink>) {
        *self
            .telemetry
            .sink
            .write()
            .unwrap_or_else(|p| p.into_inner()) = Some(sink);
    }

    /// Replace the `worker.telemetry` bounds. Call it before the server serves.
    pub fn set_telemetry_limits(&self, limits: TelemetryLimits) {
        *self
            .telemetry
            .limits
            .write()
            .unwrap_or_else(|p| p.into_inner()) = limits;
    }

    /// The `worker.telemetry` bounds in force.
    pub fn telemetry_limits(&self) -> TelemetryLimits {
        *self
            .telemetry
            .limits
            .read()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Install the app's payload sink. It first discards every uncommitted staged payload, such as one a crash
    /// left mid-stream, and returns how many. Call it before the server serves. Without a sink `worker.payload` is
    /// refused with 501.
    pub fn set_payload_sink(&self, sink: Arc<dyn PayloadSink>) -> Result<u64, SinkError> {
        let discarded = sink.discard_uncommitted()?;
        *self.payload.sink.write().unwrap_or_else(|p| p.into_inner()) = Some(sink);
        Ok(discarded)
    }

    /// Install the app's payload source for `worker.payload_read`. Without one the read is refused with 501.
    pub fn set_payload_source(&self, source: Arc<dyn PayloadSource>) {
        *self
            .payload
            .source
            .write()
            .unwrap_or_else(|p| p.into_inner()) = Some(source);
    }

    pub fn set_payload_limits(&self, limits: PayloadLimits) {
        *self
            .payload
            .limits
            .write()
            .unwrap_or_else(|p| p.into_inner()) = limits;
    }

    pub fn payload_limits(&self) -> PayloadLimits {
        *self
            .payload
            .limits
            .read()
            .unwrap_or_else(|p| p.into_inner())
    }

    // Defeat switches: compiled only under cfg(test) or the `defeat` feature, so no release build exports them.
    #[cfg(any(test, feature = "defeat"))]
    pub fn set_payload_bound_check(&self, enabled: bool) {
        self.payload.bound_check.store(enabled, Ordering::SeqCst);
    }

    /// Enable or disable the claim re-check during and after a payload stream (default `true`; `false` for defeat
    /// testing only). The check at open always runs.
    #[cfg(any(test, feature = "defeat"))]
    pub fn set_payload_claim_recheck(&self, enabled: bool) {
        self.payload.claim_recheck.store(enabled, Ordering::SeqCst);
    }

    /// Enable or disable every claim check of `worker.payload_read`, at open, mid-stream and after the last byte
    /// (default `true`; `false` for defeat testing only). The caller binding still runs.
    #[cfg(any(test, feature = "defeat"))]
    pub fn set_payload_read_claim_check(&self, enabled: bool) {
        self.payload
            .read_claim_check
            .store(enabled, Ordering::SeqCst);
    }

    /// How many claim queries `worker.payload` and `worker.payload_read` have run.
    pub fn payload_claim_queries(&self) -> u64 {
        self.payload.claim_queries.load(Ordering::SeqCst)
    }

    /// Start the recurring-schedule sweep for the queue this API server serves (TQ-D-010): one
    /// [`crate::schedules::run_sweep_loop`] thread that ticks every `interval` until `stop` is set. It is the
    /// only executor of `cron_schedules`. The sweep needs no credential of its own: every task it inserts
    /// carries the `created_by` of its schedule row (TQ-P-006). A zero or unbounded interval is refused and no
    /// thread starts. A failed tick is reported on stderr and retried on the next tick.
    pub fn spawn_schedule_sweep(
        &self,
        interval: Duration,
        stop: Arc<AtomicBool>,
    ) -> Result<std::thread::JoinHandle<()>, QueueError> {
        self.spawn_schedule_sweep_with_clock(interval, stop, Arc::new(crate::schedules::wall_clock))
    }

    /// [`WorkerApiHandler::spawn_schedule_sweep`] with the clock as an argument. Every real caller passes
    /// [`crate::schedules::wall_clock`]. A test passes a fixed clock it advances past a window.
    pub fn spawn_schedule_sweep_with_clock(
        &self,
        interval: Duration,
        stop: Arc<AtomicBool>,
        clock: crate::schedules::SweepClock,
    ) -> Result<std::thread::JoinHandle<()>, QueueError> {
        self.spawn_schedule_sweep_skipping_with_clock(
            interval,
            stop,
            clock,
            Arc::new(|_: &str| false),
        )
    }

    /// [`WorkerApiHandler::spawn_schedule_sweep`] that skips the schedules of disabled people (TQ-P-006). Every
    /// tick asks `is_disabled` about each due row's `created_by`; a disabled person's row makes no task, stays
    /// due, and fires once on the first tick after the app reports them enabled again. See
    /// [`crate::Queue::sweep_schedules_skipping`].
    pub fn spawn_schedule_sweep_skipping(
        &self,
        interval: Duration,
        stop: Arc<AtomicBool>,
        is_disabled: crate::schedules::DisabledCheck,
    ) -> Result<std::thread::JoinHandle<()>, QueueError> {
        self.spawn_schedule_sweep_skipping_with_clock(
            interval,
            stop,
            Arc::new(crate::schedules::wall_clock),
            is_disabled,
        )
    }

    /// [`WorkerApiHandler::spawn_schedule_sweep_skipping`] with the clock as an argument.
    pub fn spawn_schedule_sweep_skipping_with_clock(
        &self,
        interval: Duration,
        stop: Arc<AtomicBool>,
        clock: crate::schedules::SweepClock,
        is_disabled: crate::schedules::DisabledCheck,
    ) -> Result<std::thread::JoinHandle<()>, QueueError> {
        crate::schedules::check_interval(interval)?;
        let queue = Arc::clone(&self.queue);
        Ok(std::thread::spawn(move || {
            let _ = crate::schedules::run_sweep_loop_skipping_with_clock(
                &queue,
                interval,
                &stop,
                &*clock,
                &*is_disabled,
                |tick| {
                    if let Err(e) = tick {
                        eprintln!(
                            "melt-queue: schedule sweep tick failed, retrying next tick: {e}"
                        );
                    }
                },
            );
        }))
    }

    pub fn with_listen_connector<F>(
        queue: Arc<Queue>,
        audit: Option<Arc<AuditLog>>,
        connect: F,
    ) -> Arc<WorkerApiHandler>
    where
        F: Fn() -> Result<Connection, PgError> + Send + Sync + 'static,
    {
        Arc::new(WorkerApiHandler::build(
            queue,
            audit,
            Some(Arc::new(connect)),
        ))
    }

    /// Bind a worker's leaf certificate fingerprint to `(tenant, agent_type, worker_id, incarnation)`.
    pub fn enroll_worker(&self, peer_fingerprint: impl Into<String>, binding: WorkerBinding) {
        let fp = peer_fingerprint.into();
        self.workers_by_id
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert(binding.worker_id.clone(), binding.clone());
        self.workers_by_peer
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert(fp, binding);
    }

    /// Whether a certificate with `fingerprint` is enrolled as a worker or a scheduler controller. Every operation
    /// needs one of the two, so the server runs this before it reads any of a call's body. A revoked fingerprint
    /// fails it from its next call on, even on a connection it already holds.
    pub fn admits(&self, fingerprint: &str) -> bool {
        // The defeat switch also opens the transport admit check; it exists only under cfg(test) or the `defeat` feature.
        #[cfg(any(test, feature = "defeat"))]
        if !self.enforce_caller_binding_on() {
            return true;
        }
        self.workers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(fingerprint)
            || self
                .controllers_by_peer
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(fingerprint)
    }

    /// The transport admit check: `Ok` for an enrolled peer, else the refusal the handler itself would give an
    /// unenrolled caller of `op` (`403 forbidden_caller` for a controller operation, `401 unauthenticated_peer`
    /// for every other), sent before any of the call's body is read.
    pub fn admit_call(&self, peer: &Peer, op: &str) -> Result<(), (u16, Vec<u8>)> {
        if self.admits(&peer.fingerprint) {
            return Ok(());
        }
        let controller_op = matches!(
            op,
            OP_PENDING
                | OP_WORKERS
                | OP_IDLE
                | OP_ENROLL
                | OP_REVOKE
                | OP_DRAIN
                | OP_FINISH
                | OP_PRECLAIM
        );
        Err(if controller_op {
            self.reject(
                403,
                "forbidden_caller",
                "peer certificate is not enrolled as a scheduler controller",
            )
        } else {
            self.reject(
                401,
                "unauthenticated_peer",
                "peer certificate is not enrolled as a worker",
            )
        })
    }

    /// Remove a worker peer fingerprint binding and drop any open wake listener for that worker.
    pub fn revoke_worker_peer(&self, peer_fingerprint: &str) {
        let removed = self
            .workers_by_peer
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .remove(peer_fingerprint);
        if let Some(binding) = removed {
            self.drop_listener(&binding.worker_id);
            self.claim_memos
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&(binding.worker_id, binding.incarnation));
        }
    }

    /// Bind a scheduler controller's leaf certificate fingerprint to `tenant`.
    pub fn enroll_controller(
        &self,
        peer_fingerprint: impl Into<String>,
        binding: ControllerBinding,
    ) {
        self.controllers_by_peer
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert(peer_fingerprint.into(), binding);
    }

    // Defeat switches: compiled only under cfg(test) or the `defeat` feature, so no release build exports them.
    #[cfg(any(test, feature = "defeat"))]
    pub fn set_enforce_caller_binding(&self, enabled: bool) {
        self.enforce_caller_binding.store(enabled, Ordering::SeqCst);
    }

    /// Enable or disable the post-`LISTEN` wake reconnection snapshot query (default `true`; `false` for defeat testing only).
    #[cfg(any(test, feature = "defeat"))]
    pub fn set_wake_reconnect_query(&self, enabled: bool) {
        self.wake_reconnect_query.store(enabled, Ordering::SeqCst);
    }

    /// Simulate a wake stream outage on the API server, dropping active Postgres `LISTEN` sessions.
    #[cfg(any(test, feature = "defeat"))]
    pub fn set_wake_outage(&self, outage: bool) {
        self.wake_outage.store(outage, Ordering::SeqCst);
        if outage {
            self.listeners
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
    }

    pub fn set_max_wake_wait(&self, d: Duration) {
        let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(10);
        self.max_wake_wait_ms.store(ms, Ordering::SeqCst);
    }

    pub fn rejected_calls(&self) -> u64 {
        self.rejected_calls.load(Ordering::SeqCst)
    }

    pub fn reconnect_snapshots(&self) -> u64 {
        self.reconnect_snapshots.load(Ordering::SeqCst)
    }

    /// The accepted `worker.audit` records, oldest first: at most the last [`MAX_RECORDED_AUDITS`].
    #[cfg(any(test, feature = "recorded-audits"))]
    pub fn recorded_audits(&self) -> Vec<RecordedWorkerAudit> {
        self.audits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Whether `worker_id` has an open wake listener. It is true only once `LISTEN` is active on that session, so
    /// a notification sent after it turns true reaches the worker's wake stream.
    pub fn has_listener(&self, worker_id: &str) -> bool {
        self.listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(worker_id)
    }

    // Defeat reads: a release build has no switch, so the certificate checks and the wake paths always run.
    fn enforce_caller_binding_on(&self) -> bool {
        #[cfg(any(test, feature = "defeat"))]
        return self.enforce_caller_binding.load(Ordering::SeqCst);
        #[cfg(not(any(test, feature = "defeat")))]
        true
    }

    fn wake_reconnect_query_on(&self) -> bool {
        #[cfg(any(test, feature = "defeat"))]
        return self.wake_reconnect_query.load(Ordering::SeqCst);
        #[cfg(not(any(test, feature = "defeat")))]
        true
    }

    fn wake_outage_on(&self) -> bool {
        #[cfg(any(test, feature = "defeat"))]
        return self.wake_outage.load(Ordering::SeqCst);
        #[cfg(not(any(test, feature = "defeat")))]
        false
    }

    fn drop_listener(&self, worker_id: &str) {
        self.listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(worker_id);
    }

    fn reject(&self, status: u16, code: &'static str, message: &'static str) -> (u16, Vec<u8>) {
        self.rejected_calls.fetch_add(1, Ordering::SeqCst);
        error_response(status, code, message)
    }

    /// [`Self::reject`] for a telemetry refusal. Its detail names rows and fields and can quote a validator, so it
    /// goes to the log and the answer holds the fixed text of its code.
    fn reject_telemetry(&self, r: &crate::telemetry::Refusal) -> (u16, Vec<u8>) {
        self.rejected_calls.fetch_add(1, Ordering::SeqCst);
        let message = match r.code {
            crate::telemetry::TOO_LARGE => "the telemetry batch is over its bound",
            crate::telemetry::RATE_LIMITED => "the caller is over its telemetry rows per second",
            _ => "a telemetry row is malformed or invalid",
        };
        failure_response(r.status, r.code, message, &r.message)
    }

    /// The caller's worker scope, taken from its enrolled certificate and never from the request. A body that
    /// names a tenant, agent type, worker id or incarnation is not read for them on a release build: the call runs
    /// as the bound worker or, when no worker is bound to the certificate, is refused (`401`). `require_incarnation`
    /// refuses a binding that carries no incarnation (`400 invalid_incarnation`).
    #[cfg_attr(
        not(any(test, feature = "defeat")),
        allow(
            unused_variables,
            reason = "the body is read only by the defeat switch"
        )
    )]
    fn authorize_worker_call(
        &self,
        peer: &Peer,
        req: &Value,
        require_incarnation: bool,
    ) -> Result<WorkerBinding, (u16, Vec<u8>)> {
        // The defeat bypass exists only under cfg(test) or the `defeat` feature: no release build has an unauthenticated
        // path, or a path that takes its scope from the body. It reads the scope from the body again.
        #[cfg(any(test, feature = "defeat"))]
        if !self.enforce_caller_binding_on() {
            return Ok(body_scope(req));
        }
        let Some(bound) = self
            .workers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&peer.fingerprint)
            .cloned()
        else {
            return Err(self.reject(
                401,
                "unauthenticated_peer",
                "peer certificate is not enrolled as a worker",
            ));
        };
        if require_incarnation && bound.incarnation.is_empty() {
            return Err(self.reject(
                400,
                "invalid_incarnation",
                "the caller certificate is bound to no incarnation",
            ));
        }
        let current = self
            .workers_by_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&bound.worker_id)
            .cloned();
        if current.as_ref() != Some(&bound) {
            return Err(self.reject(
                403,
                "stale_incarnation",
                "worker binding has been superseded",
            ));
        }
        Ok(bound)
    }

    fn authorize_controller_call(
        &self,
        peer: &Peer,
        target: &WorkerBinding,
    ) -> Result<(), (u16, Vec<u8>)> {
        if !valid_tenant(&target.tenant) {
            return Err(self.reject(400, "invalid_tenant", "bad tenant identifier"));
        }
        if !valid_agent_type(&target.agent_type) {
            return Err(self.reject(400, "invalid_agent_type", "bad agent type"));
        }
        if target.worker_id.is_empty() || target.incarnation.is_empty() {
            return Err(self.reject(
                400,
                "invalid_worker_scope",
                "worker_id and incarnation are required",
            ));
        }
        // The defeat bypass exists only under cfg(test) or the `defeat` feature.
        #[cfg(any(test, feature = "defeat"))]
        if !self.enforce_caller_binding_on() {
            return Ok(());
        }
        let Some(ctrl) = self
            .controllers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&peer.fingerprint)
            .cloned()
        else {
            return Err(self.reject(
                403,
                "forbidden_caller",
                "peer certificate is not enrolled as a scheduler controller",
            ));
        };
        if ctrl.tenant != target.tenant {
            return Err(self.reject(
                403,
                "tenant_mismatch",
                "controller certificate is not bound to this tenant",
            ));
        }
        let enrolled = self
            .workers_by_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&target.worker_id)
            .cloned();
        match enrolled {
            Some(bound) if &bound == target => Ok(()),
            _ => Err(self.reject(
                403,
                "worker_binding_mismatch",
                "target worker is not enrolled under this tenant, agent type, and incarnation",
            )),
        }
    }

    pub fn handle(&self, peer: Peer, head: RequestHead, body: Vec<u8>) -> (u16, Vec<u8>) {
        if head.op == OP_TELEMETRY {
            if let Err(r) = crate::telemetry::check_body_bytes(body.len(), &self.telemetry_limits())
            {
                return self.reject_telemetry(&r);
            }
        }
        let req: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return failure_response(400, "bad_json", "request body must be JSON", &e),
        };
        // The target of a controller or enrollment op. A worker op never reads it: its scope is the certificate's.
        let scope = body_scope(&req);
        *self
            .op_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(head.op.clone())
            .or_insert(0) += 1;

        match head.op.as_str() {
            OP_REGISTER => self.handle_register(&peer, &req),
            OP_ACTIVITY => self.handle_activity(&peer, &req),
            OP_CLAIM => self.handle_claim(&peer, &req),
            OP_PENDING => self.handle_pending(&peer, &scope),
            OP_WORKERS => self.handle_workers(&peer, &scope),
            OP_IDLE => self.handle_idle(&peer, &scope, &req),
            OP_DRAIN => self.handle_drain(&peer, &scope),
            OP_FINISH => self.handle_finish(&peer, &scope, &req),
            OP_WAKE => self.handle_wake(&peer, &req),
            OP_START => self.handle_start(&peer, &req),
            OP_HEARTBEAT => self.handle_heartbeat(&peer, &req),
            OP_SUBMITTING => self.handle_submitting(&peer, &req),
            OP_COMPLETE => self.handle_complete(&peer, &req),
            OP_FAIL => self.handle_fail(&peer, &req),
            OP_PARK => self.handle_park(&peer, &req),
            OP_AUDIT => self.handle_audit(&peer, &req),
            OP_TELEMETRY => self.handle_telemetry(&peer, &req),
            OP_ENROLL => self.handle_enroll(&peer, &scope, &req),
            OP_REVOKE => self.handle_revoke(&peer, &scope, &req),
            OP_PRECLAIM => self.handle_preclaim(&peer, &scope, &req),
            OP_PAYLOAD | OP_PAYLOAD_READ => {
                error_response(400, "streamed_op", "payload operations are streamed")
            }
            op => self.handle_app_op(&peer, op, req),
        }
    }

    /// Register an app op: a buffered worker op that Melt dispatches to `handler` after it binds the caller, checks
    /// the bound agent type is one of `agent_types`, and proves the caller holds the live claim of the request's
    /// `task_id` with its `token`. The name may not be a built-in op or start with a reserved prefix
    /// ([`BUILT_IN_OPS`], [`RESERVED_OP_PREFIXES`]). Call it before the server serves.
    pub fn register_app_op(
        &self,
        name: &str,
        agent_types: &[&str],
        handler: Arc<AppOpFn>,
    ) -> Result<(), AppOpError> {
        if BUILT_IN_OPS.contains(&name) || RESERVED_OP_PREFIXES.iter().any(|p| name.starts_with(p))
        {
            return Err(AppOpError::Reserved(name.to_string()));
        }
        if !valid_app_op_name(name) {
            return Err(AppOpError::InvalidName(name.to_string()));
        }
        if agent_types.is_empty() || !agent_types.iter().all(|t| valid_agent_type(t)) {
            return Err(AppOpError::InvalidAgentTypes);
        }
        let mut ops = self.app_ops.write().unwrap_or_else(|p| p.into_inner());
        if ops.contains_key(name) {
            return Err(AppOpError::Duplicate(name.to_string()));
        }
        ops.insert(
            name.to_string(),
            AppOp {
                agent_types: agent_types.iter().map(|t| t.to_string()).collect(),
                handler,
            },
        );
        Ok(())
    }

    /// Serve one app op. Every refusal comes before the app's handler runs, in this order: an unregistered name
    /// (`404 unsupported_op`), the caller binding (`401`/`403`, as for every built-in worker op), an agent type the
    /// op does not allow (`403 agent_type_not_allowed`), and the live-claim proof (`409 invalid_token`).
    fn handle_app_op(&self, peer: &Peer, op: &str, mut req: Value) -> (u16, Vec<u8>) {
        let Some((agent_types, handler)) = self
            .app_ops
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(op)
            .map(|o| (o.agent_types.clone(), Arc::clone(&o.handler)))
        else {
            return error_response(404, "unsupported_op", "unknown worker API operation");
        };
        let bound = match self.authorize_worker_call(peer, &req, false) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        if !agent_types.contains(&bound.agent_type) {
            return self.reject(
                403,
                "agent_type_not_allowed",
                "this operation is not offered to the caller's agent type",
            );
        }
        // The handler sees the bound scope in `binding`. A scope the body names is not passed on.
        if let Some(map) = req.as_object_mut() {
            for key in ["tenant", "agent_type", "worker_id", "incarnation"] {
                map.remove(key);
            }
        }
        let task_id = str_field(&req, "task_id");
        let token = str_field(&req, "token");
        let task = match self.prove_claim_task(&bound, &task_id, &token) {
            Ok(t) => t,
            Err(resp) => return resp,
        };
        let traceparent = req
            .get("traceparent")
            .and_then(Value::as_str)
            .and_then(crate::valid_traceparent);
        let (status, body) = handler(&AppOpCall {
            binding: bound,
            task_id,
            created_by: task.created_by,
            job_type: task.job_type,
            payload: task.payload,
            traceparent,
            body: req,
        });
        json_response(status, body)
    }

    fn handle_register(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let bound = match self.authorize_worker_call(peer, req, true) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        let Some(slots) = req
            .get("slots")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return error_response(400, "invalid", "slots must be u32");
        };
        match self.queue.register_worker(&Registration {
            agent_type: &bound.agent_type,
            worker_id: &bound.worker_id,
            incarnation: &bound.incarnation,
            slots,
        }) {
            Ok(()) => json_response(200, json!({ "ok": true })),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_activity(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let bound = match self.authorize_worker_call(peer, req, true) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        let Some(seq) = req.get("seq").and_then(Value::as_u64) else {
            return error_response(400, "invalid", "seq must be u64");
        };
        let Some(free_slots) = req
            .get("free_slots")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return error_response(400, "invalid", "free_slots must be u32");
        };
        let state = match req.get("state").and_then(Value::as_str) {
            Some("starting") => ReportedState::Starting,
            Some("accepting") => ReportedState::Accepting,
            Some("draining") => ReportedState::Draining,
            _ => return error_response(400, "invalid", "unknown reported state"),
        };
        let Some(claim_ids) = req
            .get("claim_ids")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<String>>>()
            })
        else {
            return error_response(400, "invalid", "claim_ids must be string array");
        };
        match self.queue.report_activity(&ActivityReport {
            worker_id: &bound.worker_id,
            incarnation: &bound.incarnation,
            seq,
            state,
            claim_ids: &claim_ids,
            free_slots,
        }) {
            Ok(ack) => {
                if ack.state == WorkerState::Draining || ack.state == WorkerState::Stopped {
                    self.drop_listener(&bound.worker_id);
                }
                json_response(
                    200,
                    json!({
                        "state": ack.state.as_str(),
                        "draining": ack.state == WorkerState::Draining,
                        "unknown_to_queue": ack.unknown_to_queue,
                        "missing_from_report": ack.missing_from_report,
                    }),
                )
            }
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_claim(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let bound = match self.authorize_worker_call(peer, req, false) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        *self
            .claims_by_worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(bound.worker_id.clone())
            .or_insert(0) += 1;
        let Some(claim_secs) = req
            .get("claim_secs")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return error_response(400, "invalid", "claim_secs must be u32");
        };
        let inc = if bound.incarnation.is_empty() {
            None
        } else {
            Some(bound.incarnation.as_str())
        };
        // A numbered claim from a registered incarnation is answered at most once. Requests of one incarnation
        // run one at a time, so a resend waits for the copy in flight and gets its reply.
        let request = req.get("claim_request").and_then(Value::as_u64);
        let memo = match (request, inc) {
            (Some(_), Some(inc)) => Some(self.claim_memo(&bound.worker_id, inc)),
            _ => None,
        };
        let mut memo = memo
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|p| p.into_inner()));
        if let (Some(request), Some(memo)) = (request, memo.as_deref()) {
            if request == memo.request {
                if let Some(reply) = &memo.reply {
                    return reply.clone();
                }
            }
            if request < memo.request {
                return error_response(
                    409,
                    "stale_claim",
                    "a newer claim request was already answered",
                );
            }
        }
        let reply = self.claim(&bound, inc, claim_secs);
        if let (Some(request), Some(memo)) = (request, memo.as_deref_mut()) {
            memo.request = request;
            memo.reply = Some(reply.clone());
        }
        reply
    }

    fn claim_memo(&self, worker_id: &str, incarnation: &str) -> Arc<Mutex<ClaimMemo>> {
        let mut memos = self.claim_memos.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            memos
                .entry((worker_id.to_string(), incarnation.to_string()))
                .or_default(),
        )
    }

    fn claim(&self, bound: &WorkerBinding, inc: Option<&str>, claim_secs: u32) -> (u16, Vec<u8>) {
        match self
            .queue
            .claim_as(&bound.agent_type, &bound.worker_id, inc, claim_secs)
        {
            Ok(Some(task)) => json_response(
                200,
                json!({
                    "task": {
                        "id": task.id,
                        "job_type": task.job_type,
                        "payload": task.payload,
                        "idempotency_key": task.idempotency_key,
                        "attempt": task.attempt,
                        "max_attempts": task.max_attempts,
                        "token": task.token,
                        "traceparent": task.traceparent,
                    }
                }),
            ),
            Ok(None) => json_response(200, json!({ "task": null })),
            Err(e) => map_queue_error(e),
        }
    }

    /// A controller read names a tenant and an agent type and no worker. The certificate must be an enrolled
    /// controller of that tenant.
    fn authorize_controller_scope(
        &self,
        peer: &Peer,
        scope: &WorkerBinding,
    ) -> Result<(), (u16, Vec<u8>)> {
        if !valid_tenant(&scope.tenant) {
            return Err(self.reject(400, "invalid_tenant", "bad tenant identifier"));
        }
        if !valid_agent_type(&scope.agent_type) {
            return Err(self.reject(400, "invalid_agent_type", "bad agent type"));
        }
        // The defeat bypass exists only under cfg(test) or the `defeat` feature.
        #[cfg(any(test, feature = "defeat"))]
        if !self.enforce_caller_binding_on() {
            return Ok(());
        }
        let ctrl = self
            .controllers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&peer.fingerprint)
            .cloned();
        match ctrl {
            None => Err(self.reject(
                403,
                "forbidden_caller",
                "peer certificate is not enrolled as a scheduler controller",
            )),
            Some(c) if c.tenant != scope.tenant => Err(self.reject(
                403,
                "tenant_mismatch",
                "controller certificate is not bound to this tenant",
            )),
            Some(_) => Ok(()),
        }
    }

    fn handle_pending(&self, peer: &Peer, scope: &WorkerBinding) -> (u16, Vec<u8>) {
        if let Err(resp) = self.authorize_controller_scope(peer, scope) {
            return resp;
        }
        match self.queue.pending_count(&scope.agent_type) {
            Ok(n) => json_response(200, json!({ "pending": n })),
            Err(e) => map_queue_error(e),
        }
    }

    /// `scheduler.preclaim`: a controller of the tenant asks for the first task of a replica it is about to launch.
    /// A refusal of the launch ([`LaunchRefusal`]) is a `200` with `{"refused": <name>}`, because the launch goes on
    /// as register-then-claim and the scheduler records the name. A malformed request is a `400` before any read.
    fn handle_preclaim(&self, peer: &Peer, scope: &WorkerBinding, req: &Value) -> (u16, Vec<u8>) {
        if let Err(resp) = self.authorize_controller_scope(peer, scope) {
            return resp;
        }
        if scope.worker_id.is_empty() || scope.worker_id.len() > 256 {
            return self.reject(400, "invalid_worker_id", "bad worker id");
        }
        let Some(lease) = req
            .get("lease_secs")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| (5..=3600).contains(v))
        else {
            return self.reject(400, "invalid", "lease_secs must be 5 to 3600");
        };
        let name = str_field(req, "payload");
        match self.preclaim_for_launch(
            &scope.tenant,
            &scope.agent_type,
            &scope.worker_id,
            &name,
            lease,
        ) {
            Ok(b) => json_response(
                200,
                json!({ "task_id": b.task_id, "value": b.value, "sha256": b.sha256, "inline": b.inline }),
            ),
            Err(why) => json_response(200, json!({ "refused": why.name() })),
        }
    }

    fn handle_workers(&self, peer: &Peer, scope: &WorkerBinding) -> (u16, Vec<u8>) {
        if let Err(resp) = self.authorize_controller_scope(peer, scope) {
            return resp;
        }
        match self.queue.list_workers(&scope.agent_type) {
            Ok(rows) => json_response(
                200,
                json!({ "workers": rows.iter().map(|w| json!({
                    "worker_id": w.worker_id,
                    "incarnation": w.incarnation,
                    "state": w.state.as_str(),
                    "slots": w.slots,
                    "free_slots": w.free_slots,
                    "report_age_secs": w.report_age_secs,
                    "reported_claims": w.reported_claims,
                })).collect::<Vec<_>>() }),
            ),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_idle(&self, peer: &Peer, scope: &WorkerBinding, req: &Value) -> (u16, Vec<u8>) {
        if let Err(resp) = self.authorize_controller_scope(peer, scope) {
            return resp;
        }
        let secs = |k: &str| {
            req.get(k)
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        };
        let (Some(idle), Some(stale)) = (secs("idle_after_secs"), secs("stale_after_secs")) else {
            return error_response(
                400,
                "invalid",
                "idle_after_secs and stale_after_secs must be u32",
            );
        };
        match self.queue.idle_workers(&scope.agent_type, idle, stale) {
            Ok(ids) => json_response(200, json!({ "workers": ids })),
            Err(e) => map_queue_error(e),
        }
    }

    /// The certificate fingerprint a controller names in `worker.enroll` or `worker.revoke`: 64 lowercase hex,
    /// the shape `melt_quic::Identity::fingerprint` gives.
    fn named_fingerprint(&self, req: &Value) -> Result<String, (u16, Vec<u8>)> {
        let fp = str_field(req, "fingerprint");
        if fp.len() == 64
            && fp
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(fp)
        } else {
            Err(self.reject(
                400,
                "invalid_fingerprint",
                "fingerprint must be 64 lowercase hex characters",
            ))
        }
    }

    /// `worker.enroll`: an enrolled controller of the target's tenant binds a fresh replica certificate to
    /// `(tenant, agent_type, worker_id, incarnation)`. It is refused for a fingerprint already bound to a
    /// controller or to another worker binding, and for a worker ID currently bound under another tenant or agent
    /// type. Repeating the same enrollment is a no-op. A new incarnation under a worker ID supersedes the old one,
    /// whose certificate is then refused as `stale_incarnation`.
    fn handle_enroll(&self, peer: &Peer, scope: &WorkerBinding, req: &Value) -> (u16, Vec<u8>) {
        if scope.worker_id.is_empty()
            || scope.worker_id.len() > 128
            || scope.incarnation.is_empty()
            || scope.incarnation.len() > 128
        {
            return self.reject(
                400,
                "invalid_worker_scope",
                "worker_id and incarnation are required",
            );
        }
        if let Err(resp) = self.authorize_controller_scope(peer, scope) {
            return resp;
        }
        let fp = match self.named_fingerprint(req) {
            Ok(fp) => fp,
            Err(resp) => return resp,
        };
        if self
            .controllers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&fp)
        {
            return self.reject(
                409,
                "fingerprint_in_use",
                "the certificate is enrolled as a controller",
            );
        }
        if let Some(bound) = self
            .workers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&fp)
        {
            if bound != scope {
                return self.reject(
                    409,
                    "fingerprint_in_use",
                    "the certificate is enrolled for another worker binding",
                );
            }
        }
        if let Some(current) = self
            .workers_by_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&scope.worker_id)
        {
            if current.tenant != scope.tenant || current.agent_type != scope.agent_type {
                return self.reject(
                    403,
                    "worker_binding_mismatch",
                    "the worker id is bound under another tenant or agent type",
                );
            }
        }
        self.enroll_worker(fp, scope.clone());
        json_response(200, json!({ "enrolled": true }))
    }

    /// `worker.revoke`: an enrolled controller of the target's tenant removes a replica certificate's binding.
    /// The fingerprint must be bound to exactly the named target, so a controller cannot revoke another tenant's
    /// worker. A fingerprint bound to nothing is answered `revoked: false`, so a retry after a lost reply is safe.
    fn handle_revoke(&self, peer: &Peer, scope: &WorkerBinding, req: &Value) -> (u16, Vec<u8>) {
        if let Err(resp) = self.authorize_controller_scope(peer, scope) {
            return resp;
        }
        let fp = match self.named_fingerprint(req) {
            Ok(fp) => fp,
            Err(resp) => return resp,
        };
        let bound = self
            .workers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&fp)
            .cloned();
        match bound {
            None => json_response(200, json!({ "revoked": false })),
            Some(b) if &b != scope => self.reject(
                403,
                "worker_binding_mismatch",
                "the certificate is not enrolled for this worker binding",
            ),
            Some(_) => {
                // The transport admit check runs on every call, so the revoked peer's open connection is refused
                // from its next call on, before any body is read.
                self.revoke_worker_peer(&fp);
                json_response(200, json!({ "revoked": true }))
            }
        }
    }

    fn handle_drain(&self, peer: &Peer, scope: &WorkerBinding) -> (u16, Vec<u8>) {
        if let Err(resp) = self.authorize_controller_call(peer, scope) {
            return resp;
        }
        self.drop_listener(&scope.worker_id);
        match self.queue.begin_drain(&scope.worker_id, &scope.incarnation) {
            Ok(ack) => json_response(
                200,
                json!({
                    "state": ack.state.as_str(),
                    "owned_claims": ack.owned_claims,
                }),
            ),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_finish(&self, peer: &Peer, scope: &WorkerBinding, req: &Value) -> (u16, Vec<u8>) {
        if let Err(resp) = self.authorize_controller_call(peer, scope) {
            return resp;
        }
        let forced = req.get("forced").and_then(Value::as_bool).unwrap_or(false);
        self.drop_listener(&scope.worker_id);
        match self
            .queue
            .finish_drain(&scope.worker_id, &scope.incarnation, forced)
        {
            Ok(outcome) => json_response(
                200,
                json!({
                    "abandoned": outcome.abandoned,
                }),
            ),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_wake(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let bound = match self.authorize_worker_call(peer, req, true) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        if self.wake_outage_on() {
            self.drop_listener(&bound.worker_id);
            return error_response(503, "transient", WAKE_UNAVAILABLE);
        }
        if let Err(e) =
            self.queue
                .authorize_wake(&bound.agent_type, &bound.worker_id, &bound.incarnation)
        {
            self.drop_listener(&bound.worker_id);
            return map_queue_error(e);
        }

        let requested_ms = req.get("timeout_ms").and_then(Value::as_u64).unwrap_or(200);
        let reconnect_snapshot = req
            .get("reconnect_snapshot")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_wait = self.max_wake_wait_ms.load(Ordering::SeqCst).max(10);
        let wait_budget = Duration::from_millis(requested_ms.clamp(10, max_wait));

        let Some(connect_fn) = &self.listen_connect else {
            return error_response(
                501,
                "unsupported",
                "wake listener connection not configured",
            );
        };

        let (conn_arc, newly_opened) = {
            let mut map = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = map.get(&bound.worker_id) {
                if existing.binding == bound {
                    (Arc::clone(&existing.conn), false)
                } else {
                    map.remove(&bound.worker_id);
                    match open_listener(connect_fn.as_ref(), &bound.agent_type) {
                        Ok(c) => {
                            let arc = Arc::new(Mutex::new(c));
                            map.insert(
                                bound.worker_id.clone(),
                                ListenerEntry {
                                    binding: bound.clone(),
                                    conn: Arc::clone(&arc),
                                },
                            );
                            (arc, true)
                        }
                        Err(resp) => return resp,
                    }
                }
            } else {
                match open_listener(connect_fn.as_ref(), &bound.agent_type) {
                    Ok(c) => {
                        let arc = Arc::new(Mutex::new(c));
                        map.insert(
                            bound.worker_id.clone(),
                            ListenerEntry {
                                binding: bound.clone(),
                                conn: Arc::clone(&arc),
                            },
                        );
                        (arc, true)
                    }
                    Err(resp) => return resp,
                }
            }
        };

        // Reconnect state query: after LISTEN is active on the connection, check for runnable
        // pending tasks so work enqueued at min=0 or during a wake disconnect is never stranded.
        if (reconnect_snapshot || newly_opened) && self.wake_reconnect_query_on() {
            self.reconnect_snapshots.fetch_add(1, Ordering::SeqCst);
            match self.queue.has_runnable(&bound.agent_type) {
                Ok(true) => {
                    if let Ok(mut c) = conn_arc.lock() {
                        while let Ok(Some(_)) = c.wait_notification(Duration::ZERO) {}
                    }
                    return json_response(
                        200,
                        json!({ "wake": "hint", "source": "reconnect_snapshot" }),
                    );
                }
                Ok(false) => {}
                Err(e) => return map_queue_error(e),
            }
        }

        let deadline = Instant::now() + wait_budget;
        let mut conn = conn_arc.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if self.wake_outage_on() {
                drop(conn);
                self.drop_listener(&bound.worker_id);
                return error_response(503, "transient", WAKE_UNAVAILABLE);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return json_response(200, json!({ "wake": "quiet" }));
            }
            let step = remaining.min(Duration::from_millis(50));
            match conn.wait_notification(step) {
                Ok(Some(_)) => {
                    while let Ok(Some(_)) = conn.wait_notification(Duration::ZERO) {}
                    return json_response(200, json!({ "wake": "hint", "source": "notify" }));
                }
                Ok(None) => {
                    if let Err(e) = self.queue.authorize_wake(
                        &bound.agent_type,
                        &bound.worker_id,
                        &bound.incarnation,
                    ) {
                        drop(conn);
                        self.drop_listener(&bound.worker_id);
                        return map_queue_error(e);
                    }
                }
                Err(e) => {
                    drop(conn);
                    self.drop_listener(&bound.worker_id);
                    return failure_response(503, "transient", WAKE_UNAVAILABLE, &e);
                }
            }
        }
    }

    fn authorize_task_call(
        &self,
        peer: &Peer,
        req: &Value,
        task_id: &str,
    ) -> Result<WorkerBinding, (u16, Vec<u8>)> {
        let bound = self.authorize_worker_call(peer, req, false)?;
        if self.enforce_caller_binding_on() {
            match self.queue.verify_claim_owner(
                task_id,
                &bound.agent_type,
                &bound.worker_id,
                &bound.incarnation,
            ) {
                Ok(()) => {}
                Err(QueueError::NotAccepting(m)) => {
                    return Err(self.reject(403, "claim_owner_mismatch", m));
                }
                Err(e) => return Err(map_queue_error(e)),
            }
        }
        Ok(bound)
    }

    fn handle_start(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let task_id = str_field(req, "task_id");
        let token = str_field(req, "token");
        if let Err(resp) = self.authorize_task_call(peer, req, &task_id) {
            return resp;
        }
        match self.queue.start(&task_id, &token) {
            Ok(()) => json_response(200, json!({ "ok": true })),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_heartbeat(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let task_id = str_field(req, "task_id");
        let token = str_field(req, "token");
        let Some(extend_secs) = req
            .get("extend_secs")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return error_response(400, "invalid", "extend_secs must be u32");
        };
        if let Err(resp) = self.authorize_task_call(peer, req, &task_id) {
            return resp;
        }
        match self.queue.heartbeat(&task_id, &token, extend_secs) {
            Ok(()) => json_response(200, json!({ "ok": true })),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_submitting(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let task_id = str_field(req, "task_id");
        let token = str_field(req, "token");
        if let Err(resp) = self.authorize_task_call(peer, req, &task_id) {
            return resp;
        }
        match self.queue.submitting(&task_id, &token) {
            Ok(()) => json_response(200, json!({ "ok": true })),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_complete(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let task_id = str_field(req, "task_id");
        let token = str_field(req, "token");
        if let Err(resp) = self.authorize_task_call(peer, req, &task_id) {
            return resp;
        }
        match self.queue.complete(&task_id, &token) {
            Ok(()) => json_response(200, json!({ "ok": true })),
            Err(e) => map_queue_error(e),
        }
    }

    fn handle_fail(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let task_id = str_field(req, "task_id");
        let token = str_field(req, "token");
        let error = str_field(req, "error");
        let terminal = req
            .get("terminal")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Err(resp) = self.authorize_task_call(peer, req, &task_id) {
            return resp;
        }
        match self.queue.fail(&task_id, &token, &error, terminal) {
            Ok(dead) => json_response(200, json!({ "dead": dead })),
            Err(e) => map_queue_error(e),
        }
    }

    /// Serve one `worker.park`: the same caller binding and claim owner check as `worker.fail`, then the token
    /// guard of [`Queue::park`]. `wake_after_secs` must be a whole number of seconds, 0 to
    /// [`crate::MAX_PARK_SECS`].
    fn handle_park(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let task_id = str_field(req, "task_id");
        let token = str_field(req, "token");
        let Some(wake_after_secs) = req
            .get("wake_after_secs")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return error_response(400, "invalid", "wake_after_secs must be u32");
        };
        if let Err(resp) = self.authorize_task_call(peer, req, &task_id) {
            return resp;
        }
        match self.queue.park(&task_id, &token, wake_after_secs) {
            Ok(()) => json_response(200, json!({ "parked": true })),
            Err(e) => map_queue_error(e),
        }
    }

    /// Serve one `worker.telemetry` batch. The body bound was checked in [`Self::handle`] before parsing. Then, in
    /// order: the caller binding (`401`/`403`), no sink (`501 telemetry_unavailable`), the row bound
    /// (`413 telemetry_batch_too_large`), a malformed or invalid row (`422 invalid_telemetry_row`), and the caller's
    /// rows per second (`429 telemetry_rate_limited`). Only a batch that passes all of them reaches the sink, stamped
    /// with the enrolled identity. The reply counts the rows the sink accepted and the rows it dropped (its queue full).
    fn handle_telemetry(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let bound = match self.authorize_worker_call(peer, req, false) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        let Some(sink) = self
            .telemetry
            .sink
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        else {
            return error_response(
                501,
                "telemetry_unavailable",
                "this API server has no telemetry sink",
            );
        };
        let limits = self.telemetry_limits();
        let mut rows = match crate::telemetry::parse_batch(req, &limits) {
            Ok(rows) => rows,
            Err(r) => return self.reject_telemetry(&r),
        };
        if let Err(r) = self
            .telemetry
            .rate
            .take(&bound, rows.len(), &limits, Instant::now())
        {
            return self.reject_telemetry(&r);
        }
        crate::telemetry::stamp(&mut rows, &bound);
        let (mut accepted, mut dropped) = (0u64, 0u64);
        for row in rows {
            if sink.submit(row) {
                accepted += 1;
            } else {
                dropped += 1;
            }
        }
        json_response(200, json!({ "accepted": accepted, "dropped": dropped }))
    }

    /// Serve one `worker.audit`. Every refusal comes before anything is written, in this order: the caller binding
    /// and the claim owner (`401`/`403`, as for `worker.complete`), the live-claim proof of `task_id` with `token`
    /// (`409 invalid_token`, [`crate::Queue::live_claim_task`]), a record agent type other than the bound one
    /// (`403 type_mismatch`), and a malformed hash (`400 invalid_hash`).
    fn handle_audit(&self, peer: &Peer, req: &Value) -> (u16, Vec<u8>) {
        let task_id = str_field(req, "task_id");
        let token = str_field(req, "token");
        let bound = match self.authorize_task_call(peer, req, &task_id) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        match self.queue.live_claim_task(
            &task_id,
            &token,
            &bound.agent_type,
            &bound.worker_id,
            &bound.incarnation,
        ) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return self.reject(
                    409,
                    "invalid_token",
                    "the claim token is not the live claim of this task",
                )
            }
            Err(e) => return map_queue_error(e),
        }
        let agent_type = str_field(req, "record_agent_type");
        let operation = str_field(req, "operation");
        let input_hash = str_field(req, "input_hash");
        let output_hash = str_field(req, "output_hash");
        let status = str_field(req, "status");
        if !agent_type.is_empty() && agent_type != bound.agent_type {
            return self.reject(
                403,
                "type_mismatch",
                "audit record agent_type does not match bound worker type",
            );
        }
        if !is_sha256_hex(&input_hash) || !is_sha256_hex(&output_hash) {
            return error_response(
                400,
                "invalid_hash",
                "audit hashes must be 64 lowercase hex characters",
            );
        }
        let durable = self.audit.as_ref().map(|audit| {
            audit.record(&AuditEntry {
                action: format!("worker.{operation}.{status}"),
                actor_id: bound.worker_id.clone(),
                actor_kind: ActorKind::Agent,
                resource_type: "task".into(),
                resource_id: task_id.clone(),
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            })
        });
        if let Some(Err(e)) = durable {
            return failure_response(503, "transient", "the audit record could not be stored", &e);
        }
        #[cfg(any(test, feature = "recorded-audits"))]
        {
            let mut audits = self.audits.lock().unwrap_or_else(|p| p.into_inner());
            if audits.len() >= MAX_RECORDED_AUDITS {
                audits.pop_front();
            }
            audits.push_back(RecordedWorkerAudit {
                tenant: bound.tenant.clone(),
                worker_id: bound.worker_id.clone(),
                incarnation: bound.incarnation.clone(),
                task_id: task_id.clone(),
                agent_type: bound.agent_type.clone(),
                operation: operation.clone(),
                input_hash,
                output_hash,
                status: status.clone(),
            });
        }
        json_response(200, json!({ "ok": true }))
    }
}

impl WorkerApiHandler {
    /// Serve one streamed `worker.payload` call. See the module documentation and `crate::payload`.
    pub fn handle_payload(&self, peer: Peer, body: &mut BodyStream) -> (u16, Vec<u8>) {
        let Some(sink) = self
            .payload
            .sink
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        else {
            return error_response(501, "unsupported", "this API server has no payload sink");
        };
        let header = match read_payload_header(body) {
            Ok(h) => h,
            Err(m) => {
                return failure_response(
                    400,
                    "bad_payload_header",
                    "the payload header could not be read",
                    &m,
                )
            }
        };
        // The caller is bound to its enrolled worker before any claim query runs. The header names no scope.
        let bound = match self.authorize_worker_call(&peer, &header, false) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        let limits = self.payload_limits();
        let state = &self.payload;
        if state.open_streams.fetch_add(1, Ordering::SeqCst) >= limits.max_streams {
            state.open_streams.fetch_sub(1, Ordering::SeqCst);
            return self.reject(
                503,
                "payload_streams_busy",
                "too many payload streams are open",
            );
        }
        let mut slot = StreamSlot { state, key: None };
        let task_id = str_field(&header, "task_id");
        let token = str_field(&header, "token");
        let name = str_field(&header, "name");
        let sha256 = str_field(&header, "sha256");
        let Some(length) = header.get("length").and_then(Value::as_u64) else {
            return error_response(400, "invalid", "length must be u64");
        };
        if !valid_payload_name(&name) {
            return error_response(
                400,
                "invalid_payload_name",
                "name must be [a-z0-9][a-z0-9_.-]{0,63}",
            );
        }
        if !is_sha256_hex(&sha256) {
            return error_response(
                400,
                "invalid_hash",
                "sha256 must be 64 lowercase hex characters",
            );
        }
        let bound_check = state.bound_check_on();
        if bound_check && length > limits.max_bytes {
            return self.reject(
                413,
                "payload_too_large",
                "declared length is over the payload bound",
            );
        }
        let live = || self.prove_payload_claim(&bound, &task_id, &token);
        if let Err(resp) = live() {
            return resp;
        }
        let key = PayloadKey {
            tenant: bound.tenant.clone(),
            agent_type: bound.agent_type.clone(),
            task_id: task_id.clone(),
            name,
        };
        if !state
            .open_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.clone())
        {
            return self.reject(
                409,
                "payload_in_progress",
                "another stream is sending this payload",
            );
        }
        slot.key = Some(key.clone());
        match sink.is_committed(&key) {
            Ok(false) => {}
            Ok(true) => return already_committed(),
            Err(e) => return sink_error(e),
        }
        let mut staged = match sink.begin(&key) {
            Ok(up) => Staged(Some(up)),
            Err(e) => return sink_error(e),
        };
        let claim_recheck = state.claim_recheck_on();
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_CHUNK];
        let (mut counted, mut since_check) = (0u64, 0u64);
        loop {
            let n = match body.read_chunk(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    // The client reset the stream or the connection was lost: `staged` aborts on drop.
                    return failure_response(
                        400,
                        "payload_incomplete",
                        "the payload ended before it was complete",
                        &e,
                    );
                }
            };
            counted += n as u64;
            if bound_check && (counted > length || counted > limits.max_bytes) {
                body.stop();
                return self.reject(
                    413,
                    "payload_too_large",
                    "the body is longer than its declared length or the payload bound",
                );
            }
            hasher.update(&buf[..n]);
            if let Err(e) = staged.write(&buf[..n]) {
                body.stop();
                return sink_error(e);
            }
            since_check += n as u64;
            if claim_recheck && since_check >= limits.recheck_bytes.max(1) {
                since_check = 0;
                if let Err(resp) = live() {
                    body.stop();
                    return resp;
                }
            }
        }
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if counted != length || digest != sha256 {
            return self.reject(
                422,
                "payload_length_mismatch",
                "the body does not match its declared length and sha256",
            );
        }
        if claim_recheck {
            if let Err(resp) = live() {
                return resp;
            }
        }
        match staged.commit() {
            Ok(()) => json_response(
                200,
                json!({ "ok": true, "length": counted, "sha256": digest }),
            ),
            Err(SinkError::AlreadyCommitted) => already_committed(),
            Err(e) => sink_error(e),
        }
    }
}

/// A `worker.payload_read` that passed every check before its first byte.
struct OpenRead<'a> {
    _slot: StreamSlot<'a>,
    bound: WorkerBinding,
    task_id: String,
    token: String,
    name: String,
    stored: StoredPayload,
}

impl WorkerApiHandler {
    /// The one claim proof both payload directions and every app op run: `token` is the live claim of `task_id`,
    /// held by the bound worker (and incarnation). Refused with `409 invalid_token`, or `503` when the database is unavailable.
    fn prove_payload_claim(
        &self,
        bound: &WorkerBinding,
        task_id: &str,
        token: &str,
    ) -> Result<(), (u16, Vec<u8>)> {
        self.prove_claim_task(bound, task_id, token).map(|_| ())
    }

    /// [`Self::prove_payload_claim`], returning the proven task's `created_by`, `job_type` and payload from the same
    /// query.
    fn prove_claim_task(
        &self,
        bound: &WorkerBinding,
        task_id: &str,
        token: &str,
    ) -> Result<crate::LiveTask, (u16, Vec<u8>)> {
        self.payload.claim_queries.fetch_add(1, Ordering::SeqCst);
        match self.queue.live_claim_task(
            task_id,
            token,
            &bound.agent_type,
            &bound.worker_id,
            &bound.incarnation,
        ) {
            Ok(Some(task)) => Ok(task),
            Ok(None) => Err(self.reject(
                409,
                "invalid_token",
                "the claim token is not the live claim of this task",
            )),
            Err(e) => Err(map_queue_error(e)),
        }
    }

    /// Serve one `worker.payload_read` call. See the module documentation and `crate::payload`. Every refusal is a
    /// JSON reply sent before any payload byte. A failure after the first byte resets the stream.
    pub fn handle_payload_read(&self, peer: Peer, body: &[u8], reply: &mut ReplyStream) {
        *self
            .op_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(OP_PAYLOAD_READ.to_owned())
            .or_insert(0) += 1;
        match self.open_payload_read(peer, body) {
            Err((status, resp)) => {
                let _ = reply.respond(status, &resp);
            }
            Ok(open) => self.stream_payload_read(open, reply),
        }
    }

    fn open_payload_read(&self, peer: Peer, body: &[u8]) -> Result<OpenRead<'_>, (u16, Vec<u8>)> {
        let Some(source) = self
            .payload
            .source
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        else {
            return Err(error_response(
                501,
                "unsupported",
                "this API server has no payload source",
            ));
        };
        let bad_body = |cause: &dyn Display| {
            failure_response(400, "bad_json", "request body must be a JSON object", cause)
        };
        let req: Value = match serde_json::from_slice(body) {
            Ok(v @ Value::Object(_)) => v,
            Ok(_) => return Err(bad_body(&"the body is not a JSON object")),
            Err(e) => return Err(bad_body(&e)),
        };
        // The caller is bound to its enrolled worker before any claim query runs. The body names no scope.
        let bound = self.authorize_worker_call(&peer, &req, false)?;
        let limits = self.payload_limits();
        let state = &self.payload;
        if state.open_streams.fetch_add(1, Ordering::SeqCst) >= limits.max_streams {
            state.open_streams.fetch_sub(1, Ordering::SeqCst);
            return Err(self.reject(
                503,
                "payload_streams_busy",
                "too many payload streams are open",
            ));
        }
        let slot = StreamSlot { state, key: None };
        let task_id = str_field(&req, "task_id");
        let token = str_field(&req, "token");
        let name = str_field(&req, "name");
        let expected = str_field(&req, "sha256");
        if !valid_payload_name(&name) {
            return Err(error_response(
                400,
                "invalid_payload_name",
                "name must be [a-z0-9][a-z0-9_.-]{0,63}",
            ));
        }
        if !expected.is_empty() && !is_sha256_hex(&expected) {
            return Err(error_response(
                400,
                "invalid_hash",
                "sha256 must be 64 lowercase hex characters",
            ));
        }
        if state.read_claim_check_on() {
            self.prove_payload_claim(&bound, &task_id, &token)?;
        }
        let key = PayloadKey {
            tenant: bound.tenant.clone(),
            agent_type: bound.agent_type.clone(),
            task_id: task_id.clone(),
            name: name.clone(),
        };
        let stored = match source.open(&key) {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                return Err(self.reject(
                    404,
                    "payload_not_found",
                    "no payload under this name for this task",
                ))
            }
            Err(e) => return Err(sink_error(e)),
        };
        if !is_sha256_hex(&stored.sha256) {
            return Err(sink_error(SinkError::Io(
                "the payload source declared no valid sha256".into(),
            )));
        }
        if !expected.is_empty() && expected != stored.sha256 {
            return Err(self.reject(
                422,
                "payload_hash_mismatch",
                "the stored payload does not have the sha256 the caller expects",
            ));
        }
        if state.bound_check_on() && stored.length > limits.max_bytes {
            return Err(self.reject(
                413,
                "payload_too_large",
                "the stored payload is over the payload bound",
            ));
        }
        Ok(OpenRead {
            _slot: slot,
            bound,
            task_id,
            token,
            name,
            stored,
        })
    }

    fn stream_payload_read(&self, open: OpenRead<'_>, reply: &mut ReplyStream) {
        let OpenRead {
            _slot,
            bound,
            task_id,
            token,
            name,
            mut stored,
        } = open;
        let limits = self.payload_limits();
        let state = &self.payload;
        let claim_check = state.read_claim_check_on();
        let claim_recheck = claim_check && state.claim_recheck_on();
        let bound_check = state.bound_check_on();
        let fail = |reply: &mut ReplyStream| {
            self.rejected_calls.fetch_add(1, Ordering::SeqCst);
            reply.reset();
        };
        let header = json!({ "name": name, "length": stored.length, "sha256": stored.sha256 });
        if reply.start(200).is_err()
            || reply
                .write(&crate::payload::encode_header(&header))
                .is_err()
        {
            return;
        }
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_CHUNK];
        let (mut counted, mut since_check) = (0u64, 0u64);
        loop {
            let n = match stored.body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return fail(reply),
            };
            counted += n as u64;
            // A source that yields more than it declared, or more than the bound, is stopped before the extra bytes.
            if counted > stored.length || (bound_check && counted > limits.max_bytes) {
                return fail(reply);
            }
            hasher.update(&buf[..n]);
            if reply.write(&buf[..n]).is_err() {
                return;
            }
            since_check += n as u64;
            if claim_recheck && since_check >= limits.recheck_bytes.max(1) {
                since_check = 0;
                if self.prove_payload_claim(&bound, &task_id, &token).is_err() {
                    return fail(reply);
                }
            }
        }
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if counted != stored.length || digest != stored.sha256 {
            return fail(reply);
        }
        if claim_check && self.prove_payload_claim(&bound, &task_id, &token).is_err() {
            return fail(reply);
        }
        let _ = reply.finish();
    }
}

fn read_payload_header(body: &mut BodyStream) -> Result<Value, String> {
    let mut len = [0u8; 4];
    body.read_exact(&mut len).map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_HEADER {
        return Err(format!("header must be 1 to {MAX_HEADER} bytes"));
    }
    let mut raw = vec![0u8; len];
    body.read_exact(&mut raw).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_slice(&raw).map_err(|_| "header is not JSON".to_string())?;
    if !v.is_object() {
        return Err("header must be a JSON object".into());
    }
    Ok(v)
}

fn already_committed() -> (u16, Vec<u8>) {
    error_response(
        409,
        "payload_already_committed",
        "this task's payload was already stored",
    )
}

fn sink_error(e: SinkError) -> (u16, Vec<u8>) {
    match &e {
        SinkError::AlreadyCommitted => already_committed(),
        SinkError::Io(_) => failure_response(
            503,
            "transient",
            "payload storage is unavailable, retry later",
            &e,
        ),
    }
}

/// Mutual-TLS QUIC server for the authenticated worker API.
pub struct WorkerApiServer {
    handler: Arc<WorkerApiHandler>,
    quic: BlockingServer,
    /// The schedule sweep this server hosts, when it was bound with one: its stop flag and thread.
    sweep: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
}

impl Drop for WorkerApiServer {
    fn drop(&mut self) {
        self.stop_schedule_sweep();
    }
}

impl WorkerApiServer {
    pub fn bind(
        addr: SocketAddr,
        identity: &Identity,
        trust: &Trust,
        handler: Arc<WorkerApiHandler>,
    ) -> Result<WorkerApiServer, QuicError> {
        let (h, streamed, read, admitted) = (
            Arc::clone(&handler),
            Arc::clone(&handler),
            Arc::clone(&handler),
            Arc::clone(&handler),
        );
        // An unenrolled or revoked fingerprint is refused before any of its body is read.
        let routes = Routes::new(move |peer, head, body| h.handle(peer, head, body))
            .streamed_request(
                |op: &str| op == OP_PAYLOAD,
                move |peer: Peer, _head: RequestHead, body: &mut BodyStream| {
                    streamed.handle_payload(peer, body)
                },
            )
            .streamed_reply(
                |op: &str| op == OP_PAYLOAD_READ,
                move |peer: Peer, _head: RequestHead, body: Vec<u8>, reply: &mut ReplyStream| {
                    read.handle_payload_read(peer, &body, reply)
                },
            )
            .admit(move |peer: &Peer, head: &RequestHead| admitted.admit_call(peer, &head.op));
        let quic = BlockingServer::bind_routes(addr, identity, trust, routes)?;
        Ok(WorkerApiServer {
            handler,
            quic,
            sweep: None,
        })
    }

    /// Bind, and host the recurring-schedule sweep (TQ-D-010) for as long as the server lives: one tick every
    /// `interval` at `clock()`. This is the call an API server process makes, so a `cron_schedules` row fires
    /// with no other code in the path (feature melt-scheduled-backup-hosting-and-native). Every real caller
    /// passes [`crate::schedules::wall_clock`]. A zero or unbounded interval is refused and nothing is bound.
    /// Dropping the server, or [`WorkerApiServer::stop_schedule_sweep`], stops the sweep and waits for it.
    pub fn bind_with_schedule_sweep(
        addr: SocketAddr,
        identity: &Identity,
        trust: &Trust,
        handler: Arc<WorkerApiHandler>,
        interval: Duration,
        clock: crate::schedules::SweepClock,
    ) -> Result<WorkerApiServer, QuicError> {
        crate::schedules::check_interval(interval).map_err(|e| QuicError::Config(e.to_string()))?;
        let mut server = WorkerApiServer::bind(addr, identity, trust, Arc::clone(&handler))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = handler
            .spawn_schedule_sweep_with_clock(interval, Arc::clone(&stop), clock)
            .map_err(|e| QuicError::Config(e.to_string()))?;
        server.sweep = Some((stop, thread));
        Ok(server)
    }

    /// Whether this server hosts a running schedule sweep.
    pub fn hosts_schedule_sweep(&self) -> bool {
        self.sweep.is_some()
    }

    /// Stop the hosted schedule sweep and wait for its thread. A server without one does nothing.
    pub fn stop_schedule_sweep(&mut self) {
        if let Some((stop, thread)) = self.sweep.take() {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.quic.local_addr()
    }

    pub fn handler(&self) -> &Arc<WorkerApiHandler> {
        &self.handler
    }

    /// Close active QUIC connections for `peer_fingerprint` and drop any cached wake listener for that worker.
    pub fn disconnect_peer(&self, peer_fingerprint: &str) -> usize {
        if let Some(bound) = self
            .handler
            .workers_by_peer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(peer_fingerprint)
            .cloned()
        {
            self.handler.drop_listener(&bound.worker_id);
        }
        self.quic.close_peer_connections(peer_fingerprint)
    }

    pub fn shutdown(&mut self) {
        self.quic.shutdown();
    }
}

fn open_listener(
    connect_fn: &ListenConnectFn,
    agent_type: &str,
) -> Result<Connection, (u16, Vec<u8>)> {
    let mut conn =
        connect_fn().map_err(|e| failure_response(503, "transient", WAKE_UNAVAILABLE, &e))?;
    listen(&mut conn, agent_type).map_err(map_queue_error)?;
    Ok(conn)
}

fn valid_tenant(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// An app op name: a lowercase letter, then at most 63 of `[a-z0-9_.-]`.
fn valid_app_op_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'.' | b'-')
        })
}

/// The most bytes of payload a launch carries inline in `MELT_INITIAL_TASK`: 64 KiB. Linux caps one environment
/// string at 128 KiB (`MAX_ARG_STRLEN`), and 64 KiB of payload is about 87 KiB after base64, which leaves room for
/// the task id, the token, the name and the task's row payload. A larger payload is not inlined: the bundle names it
/// and the worker reads it with `worker.payload_read`.
pub const INITIAL_PAYLOAD_INLINE_MAX: usize = 65_536;

/// The most bytes the whole `MELT_INITIAL_TASK` value may hold. It equals `fastenv::backend::LAUNCH_ENV_VALUE_MAX`
/// (a test in melt-runtime pins the two together), so a bundle this server builds is one the provider admits.
pub const LAUNCH_BUNDLE_MAX: usize = 120 * 1024;

/// Why a launch carries no initial task. The task is never silently dropped or replaced: the launch continues as
/// the default register-then-claim path, and the refusal is named in the launch outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchRefusal {
    /// The bytes the source gave do not have the SHA-256 (or the length) it declared.
    HashMismatch,
    /// The payload (or the whole bundle) is over a bound: the server's payload bound, or the environment string.
    OverBound,
    /// This API server has no payload source, or the source holds no payload under the configured name.
    NoSource,
    /// No pending task was runnable, the one seen was taken first, or the worker id is registered already.
    NoTask,
}

impl LaunchRefusal {
    pub fn name(self) -> &'static str {
        match self {
            LaunchRefusal::HashMismatch => "hash_mismatch",
            LaunchRefusal::OverBound => "over_bound",
            LaunchRefusal::NoSource => "no_source",
            LaunchRefusal::NoTask => "no_task",
        }
    }
}

/// What a launch carries to a worker: the pre-claimed task, its claim token and its payload, as the one string the
/// worker reads from `MELT_INITIAL_TASK`. `value` holds the claim token and the inline bytes, so it is never
/// printed ([`Debug`] redacts it) and never stored in the task row or a journal.
#[derive(Clone, PartialEq, Eq)]
pub struct LaunchBundle {
    pub task_id: String,
    /// The `MELT_INITIAL_TASK` value: a JSON object, `{"v":1,"task":{...},"payload":{...}}`.
    pub value: String,
    /// SHA-256 of the payload the source declared, hex.
    pub sha256: String,
    /// True when the payload bytes ride in `value`. False when the worker must read them with `worker.payload_read`.
    pub inline: bool,
}

impl std::fmt::Debug for LaunchBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchBundle")
            .field("task_id", &self.task_id)
            .field("value", &"<redacted>")
            .field("sha256", &self.sha256)
            .field("inline", &self.inline)
            .finish()
    }
}

impl WorkerApiHandler {
    /// Pre-claim the oldest runnable task of `agent_type` for the replica `worker_id`, resolve its payload `name`
    /// through the [`PayloadSource`], and return the bundle a launch hands the worker
    /// (`melt-initial-task-payload-at-launch`). It runs in process: the launcher asks the API server, and no wire op
    /// is added.
    ///
    /// The order keeps a refusal from costing a task. The oldest task is only read first, its payload is opened and
    /// checked (declared SHA-256 against the bytes, declared length against the bound), and only then does the
    /// guarded claim of [`Queue::preclaim`] run, so a refused payload leaves the task pending. The pre-claim is the
    /// same update a claim runs: the token, lease and attempt count are a claimed task's, and `worker.heartbeat`,
    /// `complete`, `fail` and every claim proof keep their codes. A launch that is retried finds the pre-claim
    /// the replica already holds and returns the same bundle, never a second task. A worker that dies before its
    /// first heartbeat lets the lease expire and the sweep return the task once (one failure).
    pub fn preclaim_for_launch(
        &self,
        tenant: &str,
        agent_type: &str,
        worker_id: &str,
        name: &str,
        lease_secs: u32,
    ) -> Result<LaunchBundle, LaunchRefusal> {
        if !valid_payload_name(name) {
            return Err(LaunchRefusal::NoSource);
        }
        let source = self
            .payload
            .source
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or(LaunchRefusal::NoSource)?;
        let peeked = self
            .queue
            .peek_runnable(agent_type, worker_id)
            .map_err(|_| LaunchRefusal::NoTask)?
            .ok_or(LaunchRefusal::NoTask)?;
        let (task_id, row_payload_bytes) = (peeked.id.clone(), peeked.payload_bytes);
        let key = PayloadKey {
            tenant: tenant.to_owned(),
            agent_type: agent_type.to_owned(),
            task_id: task_id.clone(),
            name: name.to_owned(),
        };
        let stored = match source.open(&key) {
            Ok(Some(stored)) => stored,
            Ok(None) | Err(_) => return Err(LaunchRefusal::NoSource),
        };
        if !is_sha256_hex(&stored.sha256) {
            return Err(LaunchRefusal::HashMismatch);
        }
        let limits = self.payload_limits();
        if self.payload.bound_check_on() && stored.length > limits.max_bytes {
            return Err(LaunchRefusal::OverBound);
        }
        let inline = usize::try_from(stored.length).is_ok_and(|n| n <= INITIAL_PAYLOAD_INLINE_MAX);
        let bytes = if inline {
            use std::io::Read as _;
            let mut got = Vec::new();
            let mut body = stored.body.take(INITIAL_PAYLOAD_INLINE_MAX as u64 + 1);
            if body.read_to_end(&mut got).is_err()
                || got.len() as u64 != stored.length
                || hex_sha256(&got) != stored.sha256
            {
                return Err(LaunchRefusal::HashMismatch);
            }
            Some(got)
        } else {
            None
        };
        // The bundle must fit the environment string before anything is claimed. The token is a 36 character uuid.
        let overhead = 1024 + row_payload_bytes;
        let carried = bytes.as_ref().map_or(0, |b| b.len().div_ceil(3) * 4);
        if overhead + carried > LAUNCH_BUNDLE_MAX {
            return Err(LaunchRefusal::OverBound);
        }
        let claimed = if peeked.held {
            // A retried launch: the replica's live pre-claim, with the token it already has.
            match self.queue.held_preclaim(agent_type, worker_id) {
                Ok(Some(c)) if c.id == task_id => c,
                _ => return Err(LaunchRefusal::NoTask),
            }
        } else {
            match self
                .queue
                .preclaim(agent_type, worker_id, &task_id, lease_secs)
            {
                Ok(Some(c)) => c,
                Ok(None) | Err(_) => return Err(LaunchRefusal::NoTask),
            }
        };
        let mut payload = json!({ "name": name, "length": stored.length, "sha256": stored.sha256 });
        if let Some(b) = &bytes {
            use base64::Engine as _;
            payload["inline"] = Value::String(base64::engine::general_purpose::STANDARD.encode(b));
        }
        let value = json!({
            "v": 1,
            "task": {
                "id": claimed.id,
                "job_type": claimed.job_type,
                "payload": claimed.payload,
                "idempotency_key": claimed.idempotency_key,
                "attempt": claimed.attempt,
                "max_attempts": claimed.max_attempts,
                "token": claimed.token,
                "traceparent": claimed.traceparent,
            },
            "payload": payload,
        })
        .to_string();
        if value.len() > LAUNCH_BUNDLE_MAX {
            // Only reachable when the estimate above was wrong. The pre-claim stands: the lease returns the task.
            return Err(LaunchRefusal::OverBound);
        }
        Ok(LaunchBundle {
            task_id: claimed.id,
            value,
            sha256: stored.sha256,
            inline,
        })
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The scope a body names: the target of a controller or enrollment op, and under the defeat switch the claimed scope
/// of a worker op.
fn body_scope(v: &Value) -> WorkerBinding {
    WorkerBinding {
        tenant: str_field(v, "tenant"),
        agent_type: str_field(v, "agent_type"),
        worker_id: str_field(v, "worker_id"),
        incarnation: str_field(v, "incarnation"),
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn json_response(status: u16, body: Value) -> (u16, Vec<u8>) {
    (status, body.to_string().into_bytes())
}

/// The one shape of an error answer: a constant code and text, and the id this answer is logged under.
fn error_response(status: u16, code: &'static str, message: &'static str) -> (u16, Vec<u8>) {
    error_answer(&new_request_id(), status, code, message)
}

/// [`error_response`] for an underlying error: `cause` goes to the server log with the request id, never to the caller.
fn failure_response(
    status: u16,
    code: &'static str,
    message: &'static str,
    cause: &dyn Display,
) -> (u16, Vec<u8>) {
    let request_id = new_request_id();
    // The cause is escaped, so text it quotes from a caller cannot start a second log line.
    eprintln!(
        "melt-queue: request {request_id}: {status} {code}: {:?}",
        cause.to_string()
    );
    error_answer(&request_id, status, code, message)
}

fn error_answer(
    request_id: &str,
    status: u16,
    code: &'static str,
    message: &'static str,
) -> (u16, Vec<u8>) {
    json_response(
        status,
        json!({ "error": code, "message": message, "request_id": request_id }),
    )
}

/// 32 random hex characters, chosen by the server. A caller's trace id is not used: it is not unique.
fn new_request_id() -> String {
    TraceContext::new_root().trace_id
}

fn map_queue_error(err: QueueError) -> (u16, Vec<u8>) {
    match err {
        QueueError::Invalid(m) => {
            // The scheduler shows an operator this one refusal, so it has a fixed text of its own.
            let message = if m.ends_with(crate::views::NOT_REGISTERED) {
                "the agent type has no view, so it is not a registered type"
            } else {
                "the request is invalid"
            };
            failure_response(400, "invalid", message, &m)
        }
        // These two carry constants of this crate, which a caller reads: the scheduler matches "unknown worker".
        QueueError::InvalidTransition(m) => error_response(409, "invalid_token", m),
        QueueError::NotAccepting(m) => error_response(409, "not_accepting", m),
        QueueError::Pg(_) | QueueError::AuditUnavailable(_) => failure_response(
            503,
            "transient",
            "the queue is unavailable, retry later",
            &err,
        ),
    }
}

#[cfg(test)]
mod error_answer_tests {
    use super::*;
    use melt_data::audit::AuditError;

    /// No worker API op runs a sweep, so no call reaches this variant today. Its answer is fixed all the same.
    #[test]
    fn an_audit_unavailable_error_answers_with_no_text_of_the_audit_error() {
        let marker = "MARKER-sweep-audit";
        let (status, body) = map_queue_error(QueueError::AuditUnavailable(AuditError::Pg(
            PgError::Protocol(marker.into()),
        )));
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, 503);
        assert!(!body.to_string().contains(marker), "{body}");
        assert_eq!(body["message"], "the queue is unavailable, retry later");
        assert_eq!(body.as_object().unwrap().len(), 3, "{body}");
    }
}
