//! The worker loop (blueprint WORKER-D-001, WORKER-D-005, IMPL-TQ-RS-002, IMPL-TQ-RS-003, IMPL-TQ-RS-008, IMPL-TQ-RS-012).
//!
//! - Concurrency is bounded by a permit count. A permit is taken before a claim, so an idle worker never holds
//!   a task it has no room to run.
//! - A handler that panics does not take the worker down. The task is failed for retry and the loop carries on.
//! - A background heartbeat extends the claim while a handler runs. If the API says the claim is lost, the
//!   result is dropped and never submitted, because another worker may own the task now.
//! - On shutdown the worker stops claiming, waits up to the drain time for tasks in flight, and submits nothing
//!   partial. A task that outlives the drain is abandoned and left for the sweep: no outcome is reported for it,
//!   even one its handler returns after the drain, so its claim stays live until `finish_drain(forced)` or expiry.
//! - With an incarnation ID the worker registers first, reports its activity, and claims only as that
//!   incarnation. The API can close its claim gate (drain). The worker then claims nothing more and finishes
//!   what it holds (docs/design/scheduler.md).
//! - A wake is a hint to claim and never authority to execute. Polling runs on its own timer whether or not the
//!   wake stream is up, and a reconnect of the stream triggers one fresh claim attempt.
//! - A handler gets a [`Cancel`] it can poll. It is set when the claim is lost and when the drain grace expires.
//!   Cancellation does not undo effects, and the report names abandoned work without claiming otherwise.
//! - A handler that waits on outside work, such as a model batch, returns [`Outcome::Parked`]. The worker sends
//!   `worker.park` under the live token, frees its slot at once, and the queue wakes the task at `wake_after` on any
//!   worker of the type. A park does not use the task's failure budget. An API server without `worker.park` gets a
//!   retryable failure that names the missing op, never a silent weaker park (docs/design/scheduler.md, "Parked
//!   tasks").
//! - Audit records carry SHA-256 hashes of input and output, never the data (WORKER-D-005, WORKER-X-008).
//! - A handler that makes a large file hands it to the API server with [`PayloadOut::put_payload`]: one streamed
//!   call under the live claim token, never held whole, retried from byte zero after a transient failure. The
//!   task row stays small (docs/design/scheduler.md, "Worker payload handoff").
//! - A handler that needs a stored file, such as a document to evaluate, reads it from the API server with
//!   [`PayloadOut::read_payload`]: one streamed `worker.payload_read` under the task's live claim. The bytes are
//!   trustworthy only when the call returns `Ok`.
//! - Each task runs under one span, `worker.task`, exported through the API server (`worker.telemetry`) when the
//!   task is done. Its parent is the span that enqueued the task, from [`Task::traceparent`], so the worker joins
//!   the trace of the request or schedule that caused it. A task with no traceparent, or a malformed one, starts a
//!   new trace. An export failure never changes the task's outcome (docs/design/telemetry.md, "Workers").
//! - While a handler runs, its thread's [`current_trace`] is the task's span, so an app op the handler calls with
//!   [`crate::QuicWorkerApi::raw_call`] carries it and a task the app op enqueues stays in the same trace
//!   (docs/design/scheduler.md, "App ops"). A trace context is never identity.
//! - A handler also gets the task span explicitly, with [`PayloadOut::trace`], and a [`crate::TaskTelemetry`] with
//!   [`PayloadOut::telemetry`]. Both reach threads the handler spawns. Spans it opens there are children of the task
//!   span, and they and its logs go out in the task's `worker.telemetry` batch (feature
//!   melt-worker-handler-sees-task-span).

use crate::config::{PayloadRetry, WorkerConfig};
use crate::telemetry::{unix_nanos, TaskTelemetry, TelemetryBatch, WorkerSpan};
use melt_quic::TraceContext;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: String,
    pub job_type: String,
    pub payload: Value,
    /// Stable across every attempt of this task. Pass it to the destination of an external effect as the
    /// deduplication key. Execution is at least once, so the destination must dedupe on it.
    pub idempotency_key: String,
    /// Counts claims of this task and only rises. See [`Task::fence`].
    pub attempt: u32,
    pub max_attempts: u32,
    /// Proof of the claim. Sent back with every report. It fences queue state only. Never send it to a
    /// destination: it changes every claim and carries no order.
    pub token: String,
    /// The W3C `traceparent` of the span that enqueued the task, from the claim reply. The worker's task span is
    /// its child. None when the enqueuer gave none. A malformed value is never trusted: see [`Task::trace_parent`].
    pub traceparent: Option<String>,
}

impl Task {
    /// The fencing generation for a destination that can compare it: a later claim of the same task has a
    /// larger value. A destination that remembers the highest value seen refuses a writer from an older claim.
    /// This does not stop the old handler from running. It only lets the destination refuse its write.
    pub fn fence(&self) -> u64 {
        u64::from(self.attempt)
    }

    /// The enqueuer's span, parsed from [`Task::traceparent`]. None when there is none or it is malformed, and the
    /// task span then starts a new trace.
    pub fn trace_parent(&self) -> Option<TraceContext> {
        self.traceparent.as_deref().and_then(TraceContext::parse)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Trying again may work: the API was unreachable or busy.
    Transient(String),
    /// The API refused: wrong token, expired claim, or the task is no longer ours. Do not retry, do not submit.
    Rejected(String),
    /// This API does not offer the operation. The worker never falls back to a weaker behavior silently.
    Unsupported(String),
}

/// Who a registered worker is. The incarnation never changes for the life of the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerIdentity {
    pub worker_id: String,
    pub incarnation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Starting,
    Accepting,
    Draining,
}

/// An authenticated activity report. `seq` increases by one per report from this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityReport {
    pub agent_type: String,
    pub identity: WorkerIdentity,
    pub seq: u64,
    pub state: Lifecycle,
    pub claim_ids: Vec<String>,
    pub free_slots: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityAck {
    /// The API has closed this worker's claim gate. The worker stops claiming.
    pub draining: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// Work may be ready. Try a claim now.
    Hint,
    /// The wait ended with nothing to say.
    Quiet,
}

/// Asks a running handler to stop. It is a request. A handler that ignores it keeps running.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureDisposition {
    RetryScheduled,
    Dead,
}

/// One audit record sent to the API. Hashes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub task_id: String,
    /// The task's claim token. The API server takes the record only while this token is the live claim, and never
    /// stores it.
    pub token: String,
    pub agent_type: String,
    pub operation: String,
    pub input_hash: String,
    pub output_hash: String,
    pub status: String,
}

/// What a handler names when it hands over a payload. One payload per name per task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadMeta {
    /// The app's label, such as `document`: `[a-z0-9][a-z0-9_.-]{0,63}`.
    pub name: String,
}

/// The API server's answer to a payload it stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadReceipt {
    pub length: u64,
    pub sha256: String,
    /// The payload was already committed under this task and name, by an earlier send whose reply was lost or by
    /// an earlier attempt. The stored bytes are those of the first commit.
    pub already_committed: bool,
}

/// What the API server streamed for a `read_payload`: its declared length and SHA-256, both checked against the
/// bytes received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadRead {
    pub length: u64,
    pub sha256: String,
}

/// The worker's only view of the world: the API server.
pub trait Api: Send + Sync {
    fn claim(
        &self,
        agent_type: &str,
        worker_id: &str,
        claim_secs: u32,
    ) -> Result<Option<Task>, ApiError>;
    fn start(&self, task_id: &str, token: &str) -> Result<(), ApiError>;
    fn heartbeat(&self, task_id: &str, token: &str, extend_secs: u32) -> Result<(), ApiError>;
    fn submitting(&self, task_id: &str, token: &str) -> Result<(), ApiError>;
    fn complete(&self, task_id: &str, token: &str) -> Result<(), ApiError>;
    fn fail(
        &self,
        task_id: &str,
        token: &str,
        error: &str,
        terminal: bool,
    ) -> Result<FailureDisposition, ApiError>;
    fn audit(&self, record: &AuditRecord) -> Result<(), ApiError>;

    /// End the claim with a park (`worker.park`): the queue keeps the task as pending, wakes it after
    /// `wake_after_secs` (0 to [`MAX_PARK_SECS`]), and does not count the claim against its failure budget. The
    /// default is `Unsupported`, and the worker then reports a retryable failure that names the op.
    fn park(&self, _task_id: &str, _token: &str, _wake_after_secs: u32) -> Result<(), ApiError> {
        Err(ApiError::Unsupported("worker.park".into()))
    }

    /// Register this incarnation before the first claim. A second incarnation under the same worker ID is rejected.
    fn register(
        &self,
        _agent_type: &str,
        _identity: &WorkerIdentity,
        _slots: u32,
    ) -> Result<(), ApiError> {
        Err(ApiError::Unsupported("worker registration".into()))
    }

    /// Claim as a registered incarnation. `Rejected` means the gate is closed: draining, stopped, or not ours.
    fn claim_registered(
        &self,
        _agent_type: &str,
        _identity: &WorkerIdentity,
        _claim_secs: u32,
    ) -> Result<Option<Task>, ApiError> {
        Err(ApiError::Unsupported("registered claim".into()))
    }

    /// Send one activity report. Never resend the same report after a transport failure: the API may have applied
    /// it, and it refuses a replayed sequence number. Return `Transient` and the worker resends with a new number.
    fn report_activity(&self, _report: &ActivityReport) -> Result<ActivityAck, ApiError> {
        Err(ApiError::Unsupported("activity report".into()))
    }

    /// Wait up to `timeout` on the scoped wake stream. A transport error is `Transient`. The worker reconnects by
    /// calling again, and it polls on its own timer meanwhile.
    fn wait_wake(
        &self,
        _agent_type: &str,
        _identity: &WorkerIdentity,
        _timeout: Duration,
    ) -> Result<Wake, ApiError> {
        Err(ApiError::Unsupported("wake stream".into()))
    }

    /// Whether a wake stream reconnect after a transport error triggers an immediate claim check.
    /// Always `true` in normal operation; may be disabled in defeat tests.
    fn reconnect_recovery(&self) -> bool {
        true
    }

    /// Send one payload of `length` bytes with SHA-256 `sha256` under the claim `token`, streaming `body` once.
    /// `Transient` means it may be sent again from byte zero. Called through [`PayloadOut::put_payload`].
    fn put_payload(
        &self,
        _task_id: &str,
        _token: &str,
        _meta: &PayloadMeta,
        _length: u64,
        _sha256: &str,
        _body: &mut dyn Read,
    ) -> Result<PayloadReceipt, ApiError> {
        Err(ApiError::Unsupported("payload handoff".into()))
    }

    /// Read the payload `name` the app serves to this task, under the claim `token`, into `out`. With
    /// `expected_sha256` the API server refuses a stored payload with another hash before it sends a byte. The
    /// bytes in `out` are the payload only when this returns `Ok`: on any error, discard them. Never resent here.
    /// Called through [`PayloadOut::read_payload`].
    fn read_payload(
        &self,
        _task_id: &str,
        _token: &str,
        _name: &str,
        _expected_sha256: Option<&str>,
        _out: &mut dyn Write,
    ) -> Result<PayloadRead, ApiError> {
        Err(ApiError::Unsupported("payload read".into()))
    }

    /// Export one batch of spans and logs to the API server (`worker.telemetry`), which stamps this worker's
    /// enrolled identity into each row and writes them to the app's telemetry store. Never resent here: a resend
    /// after a lost reply could store the rows twice. Over the bound is `Rejected`
    /// (`telemetry_batch_too_large`), and over the rate is `Transient` (`telemetry_rate_limited`).
    fn export_telemetry(
        &self,
        _batch: &crate::telemetry::TelemetryBatch,
    ) -> Result<crate::telemetry::TelemetryReceipt, ApiError> {
        Err(ApiError::Unsupported("telemetry export".into()))
    }
}

/// A running handler's view of its task run: a way to hand a large result to the API server, the task span, and
/// the task's telemetry batch. It holds the task's claim token, so the handler never sees it.
pub struct PayloadOut<'a> {
    api: &'a dyn Api,
    task: &'a Task,
    cancel: &'a Cancel,
    retry: PayloadRetry,
    telemetry: TaskTelemetry,
    initial: Option<&'a crate::initial::InitialPayload>,
}

impl<'a> PayloadOut<'a> {
    pub fn new(
        api: &'a dyn Api,
        task: &'a Task,
        cancel: &'a Cancel,
        retry: PayloadRetry,
    ) -> PayloadOut<'a> {
        // Outside the worker's run there is no task batch: the trace is the thread's current one, or a new root,
        // and nothing exports what the buffer collects unless the caller sets one with `with_telemetry`.
        let trace = current_trace().unwrap_or_else(TraceContext::new_root);
        PayloadOut {
            api,
            task,
            cancel,
            retry,
            telemetry: TaskTelemetry::new(trace),
            initial: None,
        }
    }

    /// The same view for a task the launch pre-claimed, with its initial payload.
    pub fn with_initial(
        mut self,
        initial: Option<&'a crate::initial::InitialPayload>,
    ) -> PayloadOut<'a> {
        self.initial = initial;
        self
    }

    /// The payload the launch named for this task, when this task is the launch's initial task: its name, the
    /// length and SHA-256 the API server declared, and the bytes when they rode inline
    /// ([`crate::InitialPayload::inline`]). `None` for every task that came through a claim.
    pub fn initial_payload(&self) -> Option<&crate::initial::InitialPayload> {
        self.initial
    }

    /// The same view with `telemetry` as the task's batch. The worker sets the one it exports.
    pub fn with_telemetry(mut self, telemetry: TaskTelemetry) -> PayloadOut<'a> {
        self.telemetry = telemetry;
        self
    }

    /// The task span's context: the `worker.task` span this handler runs under. Unlike [`current_trace`] it can be
    /// handed to any thread. Use it as the parent of a call made for the task, such as a model call.
    pub fn trace(&self) -> &TraceContext {
        self.telemetry.trace()
    }

    /// The task's telemetry batch. Spans opened on it are children of the task span. They and its logs are sent
    /// with the task span when the task is done. Clone it to use it from another thread.
    pub fn telemetry(&self) -> &TaskTelemetry {
        &self.telemetry
    }

    /// Stream everything `reader` holds to the API server as this task's payload `meta.name`. The reader is read
    /// once to hash it and once per attempt, from the start, in chunks: it is never held whole. A transient failure
    /// is retried from byte zero up to `retry.attempts` in all. A refusal (lost claim, over the bound, already
    /// stored with other bytes) is returned at once. A cancel stops the stream and the API server stores nothing.
    pub fn put_payload<R: Read + Seek>(
        &self,
        meta: &PayloadMeta,
        reader: &mut R,
    ) -> Result<PayloadReceipt, ApiError> {
        let (length, sha256) =
            hash_reader(reader).map_err(|e| ApiError::Rejected(format!("payload reader: {e}")))?;
        let mut backoff = Duration::from_millis(self.retry.first_backoff_ms);
        let mut attempt = 1;
        loop {
            if self.cancel.is_requested() {
                return Err(ApiError::Rejected("payload cancelled".into()));
            }
            reader
                .seek(SeekFrom::Start(0))
                .map_err(|e| ApiError::Rejected(format!("payload reader: {e}")))?;
            let mut body = CancelRead {
                inner: &mut *reader,
                cancel: self.cancel,
            };
            match self.api.put_payload(
                &self.task.id,
                &self.task.token,
                meta,
                length,
                &sha256,
                &mut body,
            ) {
                Err(ApiError::Transient(_)) if attempt < self.retry.attempts => {
                    attempt += 1;
                    let end = Instant::now() + backoff;
                    while Instant::now() < end && !self.cancel.is_requested() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
                other => return other,
            }
        }
    }
}

impl PayloadOut<'_> {
    /// Write the launch's initial payload into `out`, whichever way it arrived: inline bytes are written as they
    /// are, a payload over [`crate::INITIAL_PAYLOAD_INLINE_MAX`] is streamed with `worker.payload_read` under this
    /// task's claim. Either way the SHA-256 the API server declared is checked. `None` when this task has no
    /// initial payload. On any error what `out` holds is not the payload.
    pub fn read_initial_payload<W: Write>(
        &self,
        out: &mut W,
    ) -> Option<Result<PayloadRead, ApiError>> {
        let initial = self.initial?;
        Some(match initial.inline() {
            Some(bytes) => out
                .write_all(bytes)
                .map(|()| PayloadRead {
                    length: initial.length,
                    sha256: initial.sha256.clone(),
                })
                .map_err(|e| ApiError::Rejected(format!("initial payload write: {e}"))),
            None => self.read_payload(
                &PayloadMeta {
                    name: initial.name.clone(),
                },
                Some(&initial.sha256),
                out,
            ),
        })
    }

    /// Stream this task's stored payload `meta.name` from the API server into `out`, in chunks: it is never held
    /// whole. The length and SHA-256 the server declares are checked against the bytes, and against
    /// `expected_sha256` when given. On any error what `out` holds is not the payload. A cancel stops the read.
    /// One attempt: the caller decides whether to read again into a fresh `out`.
    pub fn read_payload<W: Write>(
        &self,
        meta: &PayloadMeta,
        expected_sha256: Option<&str>,
        out: &mut W,
    ) -> Result<PayloadRead, ApiError> {
        if self.cancel.is_requested() {
            return Err(ApiError::Rejected("payload read cancelled".into()));
        }
        let mut sink = CancelWrite {
            inner: out,
            cancel: self.cancel,
        };
        self.api.read_payload(
            &self.task.id,
            &self.task.token,
            &meta.name,
            expected_sha256,
            &mut sink,
        )
    }
}

/// Fails the next write once the handler is cancelled, so a read in progress stops.
struct CancelWrite<'a, W: Write> {
    inner: &'a mut W,
    cancel: &'a Cancel,
}

impl<W: Write> Write for CancelWrite<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.cancel.is_requested() {
            return Err(std::io::Error::other("cancelled"));
        }
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Ends the body with an error once the handler is cancelled, so the API server sees an incomplete stream.
struct CancelRead<'a, R: Read> {
    inner: &'a mut R,
    cancel: &'a Cancel,
}

impl<R: Read> Read for CancelRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.is_requested() {
            return Err(std::io::Error::other("cancelled"));
        }
        self.inner.read(buf)
    }
}

fn hash_reader<R: Read + Seek>(reader: &mut R) -> std::io::Result<(u64, String)> {
    reader.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut length = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        length += n as u64;
    }
    let sha = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((length, sha))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Finished. The bytes are the result to hash into the audit record. They are not stored by the worker.
    Done(Vec<u8>),
    /// Failed in a way that retrying might fix.
    Retry(String),
    /// Failed in a way retrying cannot fix, such as bad input.
    Terminal(String),
    /// Waiting on outside work. The claim ends now and the task is claimed again, on any worker of the type, once
    /// `wake_after` has passed. It keeps its id, payload and idempotency key, and the park does not count against
    /// `max_attempts`. `wake_after` is rounded up to whole seconds and may be at most [`MAX_PARK_SECS`] seconds: a
    /// longer wait parks again when it wakes.
    Parked { wake_after: Duration },
}

/// The longest wait one park may ask for, in seconds: one day. The queue refuses a longer one.
pub const MAX_PARK_SECS: u32 = 86_400;

/// The audit status and error text of a park the API server does not offer.
pub const PARK_UNSUPPORTED: &str = "park_unsupported";

pub trait Handler: Send + Sync {
    fn handle(&self, task: &Task) -> Outcome;

    /// Run with a cancellation context. The default ignores it, so existing handlers keep working. A handler
    /// that can stop early checks `cancel.is_requested()`. Stopping does not undo an effect it already caused.
    fn handle_cancellable(&self, task: &Task, _cancel: &Cancel) -> Outcome {
        self.handle(task)
    }

    /// Run with a cancellation context and a way to hand large results to the API server. `out` also carries the
    /// task span ([`PayloadOut::trace`]) and the task's telemetry batch ([`PayloadOut::telemetry`]). The default
    /// ignores `out`, so existing handlers keep working. A handler that wants the task span overrides this method.
    fn handle_with_output(&self, task: &Task, cancel: &Cancel, _out: &PayloadOut<'_>) -> Outcome {
        self.handle_cancellable(task, cancel)
    }
}

impl<F: Fn(&Task) -> Outcome + Send + Sync> Handler for F {
    fn handle(&self, task: &Task) -> Outcome {
        self(task)
    }
}

/// A shared stop signal that also wakes a sleeping poll loop.
#[derive(Clone, Default)]
pub struct Shutdown(Arc<(AtomicBool, Mutex<()>, Condvar)>);

impl Shutdown {
    pub fn new() -> Shutdown {
        Shutdown::default()
    }

    pub fn trigger(&self) {
        self.0 .0.store(true, Ordering::SeqCst);
        let _g = self.0 .1.lock().unwrap_or_else(|p| p.into_inner());
        self.0 .2.notify_all();
    }

    pub fn is_triggered(&self) -> bool {
        self.0 .0.load(Ordering::SeqCst)
    }

    /// Sleep up to `d`, or until triggered. Returns true if triggered.
    fn sleep(&self, d: Duration) -> bool {
        let g = self.0 .1.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_triggered() {
            return true;
        }
        let _ = self
            .0
             .2
            .wait_timeout(g, d)
            .unwrap_or_else(|p| p.into_inner());
        self.is_triggered()
    }
}

/// A counting semaphore. `acquire` blocks until a permit is free or the shutdown fires.
struct Permits {
    free: Mutex<usize>,
    cv: Condvar,
    total: usize,
}

struct Permit(Arc<Permits>);

impl Permits {
    fn new(n: usize) -> Arc<Permits> {
        Arc::new(Permits {
            free: Mutex::new(n),
            cv: Condvar::new(),
            total: n,
        })
    }

    fn acquire(self: &Arc<Self>, stop: &dyn Fn() -> bool) -> Option<Permit> {
        let mut free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if stop() {
                return None;
            }
            if *free > 0 {
                *free -= 1;
                return Some(Permit(self.clone()));
            }
            free = self
                .cv
                .wait_timeout(free, Duration::from_millis(50))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    fn in_flight(&self) -> usize {
        self.total - *self.free.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // Runs even if the handler thread panicked, so a crash cannot leak a permit.
        *self.0.free.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        self.0.cv.notify_all();
    }
}

pub fn hash_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub completed: u64,
    pub retried: u64,
    /// Tasks whose handler returned [`Outcome::Parked`] and whose park the API applied. Their slots were freed.
    pub parked: u64,
    pub dead_by_worker: u64,
    pub panicked: u64,
    /// Results dropped because the claim was lost.
    pub lost_claims: u64,
    /// Tasks still running when the drain time ran out.
    pub abandoned: u64,
    /// The claims behind `abandoned`. They stay live until the queue recovers them. Their effects may have happened.
    pub abandoned_claims: Vec<String>,
    /// Registration succeeded.
    pub registered: bool,
    /// The API refused or does not offer registration, so the worker claimed nothing.
    pub registration_refused: bool,
    /// The API closed the claim gate or told the worker to drain, so it stopped claiming.
    pub stopped_by_api: bool,
    /// Handlers asked to cancel because their claim was lost or the drain grace expired.
    pub cancelled: u64,
    /// Wake hints heard.
    pub wakes: u64,
    /// The wake stream was refused or is not offered. The worker kept polling.
    pub wake_unavailable: bool,
}

pub struct Worker<A: Api + 'static, H: Handler + 'static> {
    cfg: WorkerConfig,
    api: Arc<A>,
    handler: Arc<H>,
    payload_retry: PayloadRetry,
    defeat_handler_trace: bool,
    initial: Option<crate::initial::InitialTask>,
    /// Defeat runs only: drop the launch's initial task, so the worker claims instead of running it.
    defeat_drop_initial: bool,
}

impl<A: Api + 'static, H: Handler + 'static> Worker<A, H> {
    pub fn new(cfg: WorkerConfig, api: Arc<A>, handler: Arc<H>) -> Worker<A, H> {
        Worker {
            cfg,
            api,
            handler,
            payload_retry: PayloadRetry::default(),
            defeat_handler_trace: false,
            initial: None,
            defeat_drop_initial: false,
        }
    }

    /// Run `initial` first, with no `worker.claim` call: the task a launch pre-claimed for this replica
    /// ([`crate::InitialTask::from_config`], `MELT_INITIAL_TASK`). It takes one slot, is proven and reported under
    /// its own claim token like any claimed task, and every later task comes through the normal claim path in this
    /// process. Without it the worker registers and claims as it always has.
    pub fn with_initial_task(
        mut self,
        initial: Option<crate::initial::InitialTask>,
    ) -> Worker<A, H> {
        self.initial = initial;
        self
    }

    /// Defeat runs only: ignore the initial task, which then waits out its lease, instead of running it. The
    /// zero-claim test fails because the worker has to claim.
    pub fn defeat_drop_initial_task_for_test(mut self) -> Worker<A, H> {
        self.defeat_drop_initial = true;
        self
    }

    /// Defeat runs only: hand the handler the enqueuer's context instead of the task span, as a handler had before
    /// feature melt-worker-handler-sees-task-span, so a test can show its parent assertion fails without the change.
    pub fn defeat_handler_trace_for_test(mut self) -> Worker<A, H> {
        self.defeat_handler_trace = true;
        self
    }

    /// How handlers' `put_payload` retries a transient failure (default [`PayloadRetry::default`]).
    pub fn with_payload_retry(mut self, retry: PayloadRetry) -> Worker<A, H> {
        self.payload_retry = retry;
        self
    }

    /// Claim and run tasks until `stop` fires or the API closes the claim gate, then drain. Returns what happened.
    pub fn run(&self, stop: &Shutdown) -> Report {
        let permits = Permits::new(self.cfg.max_concurrent);
        let report = Arc::new(Mutex::new(Report::default()));
        let poll = Duration::from_millis(self.cfg.poll_ms);
        let active: Active = Arc::default();
        let pulse = Pulse::default();
        let halted = Arc::new(AtomicBool::new(false));
        let identity = self
            .cfg
            .incarnation
            .as_ref()
            .map(|incarnation| WorkerIdentity {
                worker_id: self.cfg.worker_id.clone(),
                incarnation: incarnation.clone(),
            });
        let reporter = identity.as_ref().map(|identity| {
            Arc::new(Reporter {
                api: self.api.clone(),
                agent_type: self.cfg.agent_type.clone(),
                identity: identity.clone(),
                seq: Mutex::new(0),
                active: active.clone(),
                permits: permits.clone(),
            })
        });
        let mut helpers = Vec::new();
        let (rep_stop, wake_stop) = (Shutdown::new(), Shutdown::new());
        if let (Some(identity), Some(reporter)) = (&identity, &reporter) {
            if !self.register(identity, reporter, stop, poll, &report) {
                return take(&report);
            }
            let every = Duration::from_millis(self.cfg.report_ms);
            let reporting = {
                let (reporter, halted, pulse, stop, rep_stop, report) = (
                    reporter.clone(),
                    halted.clone(),
                    pulse.clone(),
                    stop.clone(),
                    rep_stop.clone(),
                    report.clone(),
                );
                std::thread::spawn(move || {
                    while !rep_stop.is_triggered() {
                        let state = if stop.is_triggered() || halted.load(Ordering::SeqCst) {
                            Lifecycle::Draining
                        } else {
                            Lifecycle::Accepting
                        };
                        match reporter.send(state) {
                            Ok(ack) if ack.draining => {
                                halted.store(true, Ordering::SeqCst);
                                report
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .stopped_by_api = true;
                                pulse.notify();
                            }
                            Ok(_) | Err(ApiError::Transient(_)) => {}
                            Err(_) => {
                                // Lost authorization: the API no longer knows this incarnation.
                                halted.store(true, Ordering::SeqCst);
                                report
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .stopped_by_api = true;
                                pulse.notify();
                            }
                        }
                        rep_stop.sleep(every);
                    }
                })
            };
            helpers.push(reporting);
            let (api, agent_type, identity, pulse, wake_stop, report) = (
                self.api.clone(),
                self.cfg.agent_type.clone(),
                identity.clone(),
                pulse.clone(),
                wake_stop.clone(),
                report.clone(),
            );
            helpers.push(std::thread::spawn(move || {
                wake_loop(
                    &*api,
                    &agent_type,
                    &identity,
                    poll,
                    &pulse,
                    &wake_stop,
                    &report,
                )
            }));
        }
        let should_stop = || stop.is_triggered() || halted.load(Ordering::SeqCst);
        // The launch's pre-claimed task runs first, once, with no claim round trip. A defeat run drops it.
        let mut initial = if self.defeat_drop_initial {
            None
        } else {
            self.initial.clone()
        };
        while !should_stop() {
            let Some(permit) = permits.acquire(&should_stop) else {
                break;
            };
            if should_stop() {
                break;
            }
            let first = initial.take();
            let claimed = match (&first, &identity) {
                (Some(i), _) => Ok(Some(i.task.clone())),
                (None, Some(identity)) => {
                    self.api
                        .claim_registered(&self.cfg.agent_type, identity, self.cfg.claim_secs)
                }
                (None, None) => self.api.claim(
                    &self.cfg.agent_type,
                    &self.cfg.worker_id,
                    self.cfg.claim_secs,
                ),
            };
            let first_payload = first.map(|i| i.payload);
            match claimed {
                Ok(Some(task)) => {
                    let held = Held::default();
                    active
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(task.id.clone(), held.clone());
                    let (api, handler, cfg, report, active, retry) = (
                        self.api.clone(),
                        self.handler.clone(),
                        self.cfg.clone(),
                        report.clone(),
                        active.clone(),
                        self.payload_retry,
                    );
                    let defeat = self.defeat_handler_trace;
                    let first_payload = first_payload;
                    std::thread::spawn(move || {
                        // Dropped last: the claim stays in the activity report until the permit is back.
                        let _permit = permit;
                        let _tracked = Tracked(active, task.id.clone());
                        let result = process_with(
                            &*api,
                            &*handler,
                            &cfg,
                            retry,
                            &task,
                            &held,
                            defeat,
                            first_payload.as_ref(),
                        );
                        let mut r = report.lock().unwrap_or_else(|p| p.into_inner());
                        if held.cancel.is_requested() {
                            r.cancelled += 1;
                        }
                        match result {
                            Processed::Completed => r.completed += 1,
                            Processed::Retried => r.retried += 1,
                            Processed::Parked => r.parked += 1,
                            Processed::Dead => r.dead_by_worker += 1,
                            Processed::Panicked(disposition) => {
                                r.panicked += 1;
                                match disposition {
                                    Some(FailureDisposition::RetryScheduled) => r.retried += 1,
                                    Some(FailureDisposition::Dead) => r.dead_by_worker += 1,
                                    None => r.lost_claims += 1,
                                }
                            }
                            Processed::LostClaim => r.lost_claims += 1,
                            // Counted once, in `abandoned`, when the drain gave up on it.
                            Processed::Abandoned => {}
                        }
                    });
                }
                Err(ApiError::Rejected(_)) | Err(ApiError::Unsupported(_))
                    if identity.is_some() =>
                {
                    // The gate is closed or the incarnation is not ours: stop accepting at once.
                    drop(permit);
                    halted.store(true, Ordering::SeqCst);
                    report
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .stopped_by_api = true;
                }
                Ok(None) | Err(_) => {
                    drop(permit);
                    pulse.wait(poll, &should_stop);
                }
            }
        }
        // Drain: no new claims. Tell the API first so it closes the gate, then wait for what is running.
        if let Some(reporter) = &reporter {
            let _ = reporter.send(Lifecycle::Draining);
        }
        let deadline = Instant::now() + Duration::from_secs(u64::from(self.cfg.drain_secs));
        while permits.in_flight() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // What is still live when the grace ends is abandoned: its outcome is never reported, so the claim stays
        // live for `finish_drain(forced)` or lease expiry. A task already reporting its outcome is not abandoned.
        let mut left: Vec<String> = active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(_, held)| held.abandon())
            .map(|(id, _)| id.clone())
            .collect();
        left.sort();
        if let Some(reporter) = &reporter {
            let _ = reporter.send(Lifecycle::Draining);
        }
        rep_stop.trigger();
        wake_stop.trigger();
        for h in helpers {
            let _ = h.join();
        }
        let mut r = take(&report);
        r.abandoned = left.len() as u64;
        r.abandoned_claims = left;
        r
    }

    /// Register until it succeeds, is refused, or the worker is told to stop. No claim happens before it succeeds.
    fn register(
        &self,
        identity: &WorkerIdentity,
        reporter: &Reporter<A>,
        stop: &Shutdown,
        poll: Duration,
        report: &Arc<Mutex<Report>>,
    ) -> bool {
        loop {
            if stop.is_triggered() {
                return false;
            }
            match self.api.register(
                &self.cfg.agent_type,
                identity,
                self.cfg.max_concurrent as u32,
            ) {
                Ok(()) => {
                    report.lock().unwrap_or_else(|p| p.into_inner()).registered = true;
                    break;
                }
                Err(ApiError::Transient(_)) => {
                    stop.sleep(poll);
                }
                Err(_) => {
                    report
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .registration_refused = true;
                    return false;
                }
            }
        }
        // The API opens the claim gate on the first accepting report, so send it before any claim.
        loop {
            if stop.is_triggered() {
                return false;
            }
            match reporter.send(Lifecycle::Accepting) {
                Ok(_) => return true,
                Err(ApiError::Transient(_)) => {
                    stop.sleep(poll);
                }
                Err(_) => {
                    report
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .registration_refused = true;
                    return false;
                }
            }
        }
    }
}

fn take(report: &Arc<Mutex<Report>>) -> Report {
    report.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

type Active = Arc<Mutex<HashMap<String, Held>>>;

/// One claim the worker holds. At the end of the drain grace, the drain and the task thread race to settle it, and
/// exactly one wins: the drain abandons it, or the task thread reports the handler's outcome to the API.
#[derive(Clone, Default)]
struct Held {
    cancel: Cancel,
    fate: Arc<AtomicU8>,
}

const RUNNING: u8 = 0;
const REPORTING: u8 = 1;
const ABANDONED: u8 = 2;

impl Held {
    /// The task thread takes the claim to report its outcome. False once the drain has abandoned it.
    fn report(&self) -> bool {
        self.fate
            .compare_exchange(RUNNING, REPORTING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The drain gives the claim up and asks the handler to stop. False once the task thread is reporting.
    fn abandon(&self) -> bool {
        let won = self
            .fate
            .compare_exchange(RUNNING, ABANDONED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if won {
            self.cancel.request();
        }
        won
    }
}

/// Removes a task from the active set when its thread ends, however it ends.
struct Tracked(Active, String);

impl Drop for Tracked {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.1);
    }
}

/// A wake-up for the poll loop that is separate from shutdown. A notify before the wait is not lost.
#[derive(Clone, Default)]
struct Pulse(Arc<(Mutex<bool>, Condvar)>);

impl Pulse {
    fn notify(&self) {
        *self.0 .0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.0 .1.notify_all();
    }

    /// Sleep up to `d`, or until notified or `stop` holds.
    fn wait(&self, d: Duration, stop: &dyn Fn() -> bool) {
        let end = Instant::now() + d;
        let mut flag = self.0 .0.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if *flag {
                *flag = false;
                return;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || stop() {
                return;
            }
            flag = self
                .0
                 .1
                .wait_timeout(flag, left.min(Duration::from_millis(25)))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

/// Sends activity reports one at a time, so sequence numbers reach the API in order.
struct Reporter<A: Api> {
    api: Arc<A>,
    agent_type: String,
    identity: WorkerIdentity,
    seq: Mutex<u64>,
    active: Active,
    permits: Arc<Permits>,
}

impl<A: Api> Reporter<A> {
    /// Send one report. A transient failure may still have reached the API, which refuses a replayed sequence
    /// number, so the single resend carries the next number instead of repeating the lost one.
    fn send(&self, state: Lifecycle) -> Result<ActivityAck, ApiError> {
        let mut seq = self.seq.lock().unwrap_or_else(|p| p.into_inner());
        match self.send_next(&mut seq, state) {
            Err(ApiError::Transient(_)) => self.send_next(&mut seq, state),
            other => other,
        }
    }

    fn send_next(&self, seq: &mut u64, state: Lifecycle) -> Result<ActivityAck, ApiError> {
        *seq += 1;
        let mut claim_ids: Vec<String> = self
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect();
        claim_ids.sort();
        let free_slots = (self.permits.total - self.permits.in_flight()) as u32;
        self.api.report_activity(&ActivityReport {
            agent_type: self.agent_type.clone(),
            identity: self.identity.clone(),
            seq: *seq,
            state,
            claim_ids,
            free_slots,
        })
    }
}

/// Listen for wake hints. This is a hint channel only: the poll loop runs on its own timer, and a reconnect after
/// an error triggers one fresh claim attempt before any later hint is relied on.
fn wake_loop<A: Api>(
    api: &A,
    agent_type: &str,
    identity: &WorkerIdentity,
    wait: Duration,
    pulse: &Pulse,
    stop: &Shutdown,
    report: &Arc<Mutex<Report>>,
) {
    let mut lost = false;
    while !stop.is_triggered() {
        match api.wait_wake(agent_type, identity, wait) {
            Ok(w) => {
                if lost {
                    lost = false;
                    if api.reconnect_recovery() {
                        pulse.notify();
                    }
                }
                if w == Wake::Hint {
                    report.lock().unwrap_or_else(|p| p.into_inner()).wakes += 1;
                    pulse.notify();
                }
            }
            Err(ApiError::Transient(_)) => {
                lost = true;
                stop.sleep(wait.clamp(Duration::from_millis(50), Duration::from_millis(500)));
            }
            Err(_) => {
                report
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .wake_unavailable = true;
                return;
            }
        }
    }
}

enum Processed {
    Completed,
    Retried,
    /// The API applied the park. The task waits as pending for its wake time.
    Parked,
    Dead,
    Panicked(Option<FailureDisposition>),
    LostClaim,
    /// The drain gave up on the task before the handler returned. Nothing was reported for it.
    Abandoned,
}

impl Processed {
    /// The `melt.task.outcome` attribute of the task span.
    fn label(&self) -> &'static str {
        match self {
            Processed::Completed => "completed",
            Processed::Retried => "retried",
            Processed::Parked => "parked",
            Processed::Dead => "dead",
            Processed::Panicked(_) => "panicked",
            Processed::LostClaim => "lost_claim",
            Processed::Abandoned => "abandoned",
        }
    }
}

thread_local! {
    static CURRENT_TRACE: std::cell::RefCell<Option<TraceContext>> = const { std::cell::RefCell::new(None) };
}

/// The span of the task this thread is running a handler for, or `None` outside a handler. It is set on the
/// handler's own thread only: a thread the handler spawns does not inherit it.
pub fn current_trace() -> Option<TraceContext> {
    CURRENT_TRACE.with(|c| c.borrow().clone())
}

/// Sets [`current_trace`] for its lifetime and puts the previous value back when dropped.
struct TraceScope(Option<TraceContext>);

impl TraceScope {
    fn enter(trace: TraceContext) -> TraceScope {
        TraceScope(CURRENT_TRACE.with(|c| c.borrow_mut().replace(trace)))
    }
}

impl Drop for TraceScope {
    fn drop(&mut self) {
        let prev = self.0.take();
        CURRENT_TRACE.with(|c| *c.borrow_mut() = prev);
    }
}

/// The span name of one task run. Its job type is an attribute, so the name stays low in cardinality.
pub const TASK_SPAN_NAME: &str = "worker.task";

/// Run one task under its span, then export the span through the API server. The span is a child of the
/// enqueuer's span when the task carries a well-formed traceparent, and a new trace otherwise. The handler's own
/// spans and logs go in the same batch, after the task span. `defeat` hands the handler the enqueuer's context
/// instead of the task span (defeat runs only).
#[cfg(test)]
fn process<A: Api, H: Handler>(
    api: &A,
    handler: &H,
    cfg: &WorkerConfig,
    retry: PayloadRetry,
    task: &Task,
    held: &Held,
    defeat: bool,
) -> Processed {
    process_with(api, handler, cfg, retry, task, held, defeat, None)
}

/// [`process`] for a task that carries the launch's initial payload. Its first heartbeat is sent at once, so the
/// short lease the launch took is extended before the worker's own claim length is the only bound.
#[allow(clippy::too_many_arguments)]
fn process_with<A: Api, H: Handler>(
    api: &A,
    handler: &H,
    cfg: &WorkerConfig,
    retry: PayloadRetry,
    task: &Task,
    held: &Held,
    defeat: bool,
    initial: Option<&crate::initial::InitialPayload>,
) -> Processed {
    let parent = task.trace_parent();
    let span = parent
        .as_ref()
        .map(TraceContext::child)
        .unwrap_or_else(TraceContext::new_root);
    let handed = match (&parent, defeat) {
        (Some(p), true) => p.clone(),
        _ => span.clone(),
    };
    let telemetry = TaskTelemetry::new(handed);
    let start = unix_nanos();
    let result = {
        let _scope = TraceScope::enter(span.clone());
        run_task(api, handler, cfg, retry, task, held, &telemetry, initial)
    };
    let end = unix_nanos().max(start);
    // A park is not an error: the task span ends well and names the outcome.
    let ok = matches!(result, Processed::Completed | Processed::Parked);
    let added = telemetry.close();
    let mut attributes = serde_json::json!({
        "melt.task.id": task.id,
        "melt.task.job_type": task.job_type,
        "melt.task.attempt": task.attempt,
        "melt.task.outcome": result.label(),
    });
    if added.dropped > 0 {
        attributes["melt.task.telemetry_dropped"] = added.dropped.into();
    }
    let task_span = WorkerSpan {
        trace_id: span.trace_id,
        span_id: span.span_id,
        parent_span_id: parent.map(|p| p.span_id),
        name: TASK_SPAN_NAME.into(),
        // Consumer: the task came off a queue.
        kind: 5,
        start_unix_nano: start,
        end_unix_nano: end,
        status_code: if ok { 1 } else { 2 },
        status_message: (!ok).then(|| result.label().to_string()),
        attributes,
        resource: serde_json::json!({ "service.name": "melt-worker" }),
        events: Value::Array(Vec::new()),
    };
    let mut spans = Vec::with_capacity(1 + added.batch.spans.len());
    spans.push(task_span.clone());
    spans.extend(added.batch.spans);
    let batch = TelemetryBatch {
        spans,
        logs: added.batch.logs,
    };
    // Telemetry is best effort: an API server with no sink, a refusal or a lost connection drops the span and
    // leaves the task's outcome as it is. When a batch with handler rows is refused, the task span is sent once on
    // its own, so the handler's rows never cost the trace its task span.
    if api.export_telemetry(&batch).is_err() && batch.rows() > 1 {
        let _ = api.export_telemetry(&TelemetryBatch {
            spans: vec![task_span],
            logs: Vec::new(),
        });
    }
    result
}

fn run_task<A: Api, H: Handler>(
    api: &A,
    handler: &H,
    cfg: &WorkerConfig,
    retry: PayloadRetry,
    task: &Task,
    held: &Held,
    telemetry: &TaskTelemetry,
    initial: Option<&crate::initial::InitialPayload>,
) -> Processed {
    let cancel = &held.cancel;
    if api.start(&task.id, &task.token).is_err() {
        return Processed::LostClaim;
    }
    let lost = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let beat_every = Duration::from_millis((u64::from(cfg.claim_secs) * 1000 / 3).max(50));
    let outcome = std::thread::scope(|s| {
        s.spawn(|| {
            // A pre-claimed task holds the lease the launch took, so its first heartbeat is immediate.
            let mut next_beat = if initial.is_some() {
                Instant::now()
            } else {
                Instant::now() + beat_every
            };
            while !finished.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
                if Instant::now() >= next_beat {
                    let delay = match api.heartbeat(&task.id, &task.token, cfg.claim_secs) {
                        Ok(()) => beat_every,
                        Err(ApiError::Transient(_)) => heartbeat_retry_delay(beat_every),
                        Err(ApiError::Rejected(_)) | Err(ApiError::Unsupported(_)) => {
                            lost.store(true, Ordering::SeqCst);
                            // Someone else may own the task now. Ask the handler to stop.
                            cancel.request();
                            return;
                        }
                    };
                    next_beat = Instant::now() + delay;
                }
            }
        });
        let out = PayloadOut::new(api, task, cancel, retry)
            .with_telemetry(telemetry.clone())
            .with_initial(initial);
        let r = catch_unwind(AssertUnwindSafe(|| {
            handler.handle_with_output(task, cancel, &out)
        }));
        finished.store(true, Ordering::SeqCst);
        r
    });
    let input_hash = hash_hex(task.payload.to_string().as_bytes());
    // The API server takes an audit only while this worker holds the task's live claim, proven by its token. So
    // each audit goes before the call that ends the claim (complete, fail or park) and names the outcome that call
    // reports. The task row says whether the report landed. An audit sent after the claim ended is refused.
    let audit = |operation: &str, output: &[u8], status: &str| {
        let _ = api.audit(&AuditRecord {
            task_id: task.id.clone(),
            token: task.token.clone(),
            agent_type: cfg.agent_type.clone(),
            operation: operation.into(),
            input_hash: input_hash.clone(),
            output_hash: hash_hex(output),
            status: status.into(),
        });
    };
    if !held.report() {
        // The drain abandoned this task and the report names it. Its claim stays live for `finish_drain(forced)`
        // or lease expiry, so the late outcome is dropped, whatever it is.
        audit("run", b"", "abandoned");
        return Processed::Abandoned;
    }
    if lost.load(Ordering::SeqCst) {
        // Someone else owns this task now. Reporting would be wrong, and the result is dropped. The API server
        // refuses this audit unless the claim is still ours after all.
        audit("run", b"", "claim_lost");
        return Processed::LostClaim;
    }
    match outcome {
        Err(_) => {
            audit("run", b"", "panicked");
            let disposition = api
                .fail(&task.id, &task.token, "handler panicked", false)
                .ok();
            Processed::Panicked(disposition)
        }
        Ok(Outcome::Done(output)) => {
            if api.submitting(&task.id, &task.token).is_err() {
                audit("run", b"", "submit_failed");
                return Processed::LostClaim;
            }
            audit("run", &output, "completed");
            match api.complete(&task.id, &task.token) {
                Ok(()) => Processed::Completed,
                Err(_) => {
                    audit("run", b"", "complete_failed");
                    Processed::LostClaim
                }
            }
        }
        Ok(Outcome::Retry(why)) => report_fail(api, task, &why, false, "retry", &audit),
        Ok(Outcome::Parked { wake_after }) => park(api, task, wake_after, &audit),
        Ok(Outcome::Terminal(why)) => report_fail(api, task, &why, true, "terminal", &audit),
    }
}

/// Audit `status` while the claim is still live, then report a failure. A report that does not land is audited as
/// `fail_report_failed`, which the API server takes only if the claim is somehow still live.
fn report_fail<A: Api>(
    api: &A,
    task: &Task,
    why: &str,
    terminal: bool,
    status: &str,
    audit: &dyn Fn(&str, &[u8], &str),
) -> Processed {
    audit("run", b"", status);
    match api.fail(&task.id, &task.token, why, terminal) {
        Ok(FailureDisposition::RetryScheduled) => Processed::Retried,
        Ok(FailureDisposition::Dead) => Processed::Dead,
        Err(_) => {
            audit("run", b"", "fail_report_failed");
            Processed::LostClaim
        }
    }
}

/// Report a parked outcome. Reached only once the claim is still ours: the late and lost cases return before it.
fn park<A: Api>(
    api: &A,
    task: &Task,
    wake_after: Duration,
    audit: &dyn Fn(&str, &[u8], &str),
) -> Processed {
    // Whole seconds, rounded up, so the task never wakes before the handler asked.
    let secs = wake_after
        .as_secs()
        .saturating_add(u64::from(wake_after.subsec_nanos() > 0));
    let Some(secs) = u32::try_from(secs).ok().filter(|s| *s <= MAX_PARK_SECS) else {
        // Never clamped: a shorter park than asked would wake the handler early without saying so.
        let why = format!(
            "parked outcome asked for {secs} seconds, above the {MAX_PARK_SECS} a park allows"
        );
        return report_fail(api, task, &why, false, "park_invalid", audit);
    };
    audit("run", b"", "parked");
    match api.park(&task.id, &task.token, secs) {
        Ok(()) => Processed::Parked,
        // The server did not park, so the claim is still ours: it is reported as a retry.
        Err(ApiError::Unsupported(m)) => {
            let why =
                format!("handler parked, but the API server does not offer worker.park ({m})");
            report_fail(api, task, &why, false, PARK_UNSUPPORTED, audit)
        }
        Err(_) => {
            audit("run", b"", "park_report_failed");
            Processed::LostClaim
        }
    }
}

fn heartbeat_retry_delay(interval: Duration) -> Duration {
    (interval / 4).clamp(Duration::from_millis(50), Duration::from_millis(250))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_sha256() {
        assert_eq!(
            hash_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(hash_hex(b"").len(), 64);
    }

    #[test]
    fn transient_heartbeat_errors_retry_quickly() {
        let interval = Duration::from_secs(5) / 3;
        assert_eq!(heartbeat_retry_delay(interval), Duration::from_millis(250));
        assert!(heartbeat_retry_delay(interval) < interval);
    }

    #[test]
    fn a_transient_heartbeat_failure_gets_another_attempt_while_handler_runs() {
        use std::sync::atomic::AtomicUsize;
        struct TransientOnce(AtomicUsize);
        impl Api for TransientOnce {
            fn claim(&self, _: &str, _: &str, _: u32) -> Result<Option<Task>, ApiError> {
                Ok(None)
            }
            fn start(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn heartbeat(&self, _: &str, _: &str, _: u32) -> Result<(), ApiError> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(ApiError::Transient("brief outage".into()))
                } else {
                    Ok(())
                }
            }
            fn submitting(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn complete(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn fail(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<FailureDisposition, ApiError> {
                Ok(FailureDisposition::RetryScheduled)
            }
            fn audit(&self, _: &AuditRecord) -> Result<(), ApiError> {
                Ok(())
            }
        }
        let api = TransientOnce(AtomicUsize::new(0));
        let cfg = WorkerConfig {
            agent_type: "test".into(),
            worker_id: "w".into(),
            max_concurrent: 1,
            claim_secs: 5,
            drain_secs: 1,
            poll_ms: 50,
            incarnation: None,
            report_ms: 5000,
        };
        let task = Task {
            id: "id".into(),
            job_type: "work".into(),
            payload: Value::Null,
            idempotency_key: "key".into(),
            attempt: 1,
            max_attempts: 2,
            token: "token".into(),
            traceparent: None,
        };
        let handler = |_: &Task| {
            std::thread::sleep(Duration::from_millis(2300));
            Outcome::Done(vec![])
        };
        assert!(matches!(
            process(
                &api,
                &handler,
                &cfg,
                PayloadRetry::default(),
                &task,
                &Held::default(),
                false
            ),
            Processed::Completed
        ));
        assert!(api.0.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn a_report_resent_after_a_transient_failure_carries_a_new_sequence_number() {
        // The first report reaches the API, which applies it, but the reply is lost. The API refuses any sequence
        // number it has already applied, as a replay.
        struct LostReply(Mutex<Vec<u64>>);
        impl Api for LostReply {
            fn claim(&self, _: &str, _: &str, _: u32) -> Result<Option<Task>, ApiError> {
                Ok(None)
            }
            fn start(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn heartbeat(&self, _: &str, _: &str, _: u32) -> Result<(), ApiError> {
                Ok(())
            }
            fn submitting(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn complete(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn fail(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<FailureDisposition, ApiError> {
                Ok(FailureDisposition::RetryScheduled)
            }
            fn audit(&self, _: &AuditRecord) -> Result<(), ApiError> {
                Ok(())
            }
            fn report_activity(&self, r: &ActivityReport) -> Result<ActivityAck, ApiError> {
                let mut applied = self.0.lock().unwrap();
                if applied.last().is_some_and(|&last| r.seq <= last) {
                    return Err(ApiError::Rejected("stale sequence".into()));
                }
                applied.push(r.seq);
                if applied.len() == 1 {
                    return Err(ApiError::Transient("reply lost".into()));
                }
                Ok(ActivityAck { draining: false })
            }
        }
        let api = Arc::new(LostReply(Mutex::new(Vec::new())));
        let reporter = Reporter {
            api: api.clone(),
            agent_type: "test".into(),
            identity: WorkerIdentity {
                worker_id: "w".into(),
                incarnation: "i".into(),
            },
            seq: Mutex::new(0),
            active: Active::default(),
            permits: Permits::new(1),
        };
        assert_eq!(
            reporter.send(Lifecycle::Accepting),
            Ok(ActivityAck { draining: false })
        );
        assert_eq!(*api.0.lock().unwrap(), vec![1, 2]);
    }

    /// A fake API that records the calls a task run makes. `park` answers as `park_answer` says.
    struct Recording {
        calls: Mutex<Vec<String>>,
        audits: Mutex<Vec<String>>,
        park_answer: Option<ApiError>,
        reject_heartbeat: bool,
    }

    impl Recording {
        fn new(park_answer: Option<ApiError>) -> Recording {
            Recording {
                calls: Mutex::new(Vec::new()),
                audits: Mutex::new(Vec::new()),
                park_answer,
                reject_heartbeat: false,
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn audits(&self) -> Vec<String> {
            self.audits.lock().unwrap().clone()
        }

        fn note(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl Api for Recording {
        fn claim(&self, _: &str, _: &str, _: u32) -> Result<Option<Task>, ApiError> {
            Ok(None)
        }
        fn start(&self, _: &str, _: &str) -> Result<(), ApiError> {
            self.note("start".into());
            Ok(())
        }
        fn heartbeat(&self, _: &str, _: &str, _: u32) -> Result<(), ApiError> {
            if self.reject_heartbeat {
                Err(ApiError::Rejected("claim lost".into()))
            } else {
                Ok(())
            }
        }
        fn submitting(&self, _: &str, _: &str) -> Result<(), ApiError> {
            self.note("submitting".into());
            Ok(())
        }
        fn complete(&self, _: &str, _: &str) -> Result<(), ApiError> {
            self.note("complete".into());
            Ok(())
        }
        fn fail(
            &self,
            _: &str,
            _: &str,
            error: &str,
            terminal: bool,
        ) -> Result<FailureDisposition, ApiError> {
            self.note(format!("fail terminal={terminal} error={error}"));
            Ok(FailureDisposition::RetryScheduled)
        }
        fn audit(&self, r: &AuditRecord) -> Result<(), ApiError> {
            self.audits.lock().unwrap().push(r.status.clone());
            Ok(())
        }
        fn park(&self, _: &str, _: &str, secs: u32) -> Result<(), ApiError> {
            self.note(format!("park {secs}"));
            match &self.park_answer {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        }
    }

    fn unit_cfg(claim_secs: u32) -> WorkerConfig {
        WorkerConfig {
            agent_type: "test".into(),
            worker_id: "w".into(),
            max_concurrent: 1,
            claim_secs,
            drain_secs: 1,
            poll_ms: 50,
            incarnation: None,
            report_ms: 5000,
        }
    }

    fn unit_task() -> Task {
        Task {
            id: "id".into(),
            job_type: "work".into(),
            payload: Value::Null,
            idempotency_key: "key".into(),
            attempt: 1,
            max_attempts: 3,
            token: "token".into(),
            traceparent: None,
        }
    }

    fn parks(_: &Task) -> Outcome {
        Outcome::Parked {
            wake_after: Duration::from_millis(1500),
        }
    }

    #[test]
    fn a_park_is_sent_under_the_token_with_the_delay_rounded_up() {
        let api = Recording::new(None);
        let result = process(
            &api,
            &parks,
            &unit_cfg(30),
            PayloadRetry::default(),
            &unit_task(),
            &Held::default(),
            false,
        );
        assert!(matches!(result, Processed::Parked));
        assert_eq!(api.calls(), ["start", "park 2"]);
        assert_eq!(api.audits(), ["parked"]);
    }

    #[test]
    fn an_unsupported_park_is_reported_as_a_named_retry() {
        let api = Arc::new(Recording::new(Some(ApiError::Unsupported(
            "unsupported_op: unknown worker API operation".into(),
        ))));
        let result = process(
            &*api,
            &parks,
            &unit_cfg(30),
            PayloadRetry::default(),
            &unit_task(),
            &Held::default(),
            false,
        );
        assert!(matches!(result, Processed::Retried));
        let calls = api.calls();
        let fails: Vec<&String> = calls.iter().filter(|c| c.starts_with("fail")).collect();
        assert_eq!(fails.len(), 1, "exactly one fail call: {calls:?}");
        assert!(
            fails[0].starts_with("fail terminal=false ") && fails[0].contains("worker.park"),
            "a retryable failure that names the missing op: {}",
            fails[0]
        );
        assert!(!calls.iter().any(|c| c == "complete" || c == "submitting"));
        assert_eq!(api.audits(), ["parked", PARK_UNSUPPORTED]);

        // Through the worker loop, the report counts a retry and no park.
        struct OneTask(Recording, AtomicBool);
        impl Api for OneTask {
            fn claim(&self, _: &str, _: &str, _: u32) -> Result<Option<Task>, ApiError> {
                if self.1.swap(true, Ordering::SeqCst) {
                    Ok(None)
                } else {
                    Ok(Some(unit_task()))
                }
            }
            fn start(&self, a: &str, b: &str) -> Result<(), ApiError> {
                self.0.start(a, b)
            }
            fn heartbeat(&self, a: &str, b: &str, c: u32) -> Result<(), ApiError> {
                self.0.heartbeat(a, b, c)
            }
            fn submitting(&self, a: &str, b: &str) -> Result<(), ApiError> {
                self.0.submitting(a, b)
            }
            fn complete(&self, a: &str, b: &str) -> Result<(), ApiError> {
                self.0.complete(a, b)
            }
            fn fail(
                &self,
                a: &str,
                b: &str,
                c: &str,
                d: bool,
            ) -> Result<FailureDisposition, ApiError> {
                self.0.fail(a, b, c, d)
            }
            fn audit(&self, r: &AuditRecord) -> Result<(), ApiError> {
                self.0.audit(r)
            }
            // `park` is left at the trait's default: an API that does not offer it.
        }
        let api = Arc::new(OneTask(Recording::new(None), AtomicBool::new(false)));
        let stop = Shutdown::new();
        let worker = Worker::new(unit_cfg(30), api.clone(), Arc::new(parks));
        let watcher = {
            let (api, stop) = (api.clone(), stop.clone());
            std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(30);
                while !api.0.audits().iter().any(|a| a == PARK_UNSUPPORTED) && Instant::now() < end
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                stop.trigger();
            })
        };
        let report = worker.run(&stop);
        watcher.join().unwrap();
        assert_eq!((report.parked, report.retried), (0, 1), "{report:?}");
        let calls = api.0.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.starts_with("fail terminal=false"))
                .count(),
            1,
            "{calls:?}"
        );
        assert!(calls.iter().any(|c| c.contains("worker.park")), "{calls:?}");
        assert_eq!(api.0.audits(), ["parked", PARK_UNSUPPORTED]);
    }

    #[test]
    fn a_late_parked_outcome_is_dropped_like_any_other() {
        // The drain abandoned the task before the handler returned.
        let api = Recording::new(None);
        let held = Held::default();
        let abandon_first = |_: &Task| {
            assert!(held.abandon(), "the drain wins the race in this test");
            Outcome::Parked {
                wake_after: Duration::from_secs(60),
            }
        };
        let result = process(
            &api,
            &abandon_first,
            &unit_cfg(30),
            PayloadRetry::default(),
            &unit_task(),
            &held,
            false,
        );
        assert!(matches!(result, Processed::Abandoned));
        assert!(
            !api.calls()
                .iter()
                .any(|c| c.starts_with("park") || c.starts_with("fail")),
            "{:?}",
            api.calls()
        );
        assert_eq!(api.audits(), ["abandoned"]);

        // The heartbeat learned the claim was lost while the handler ran.
        let mut api = Recording::new(None);
        api.reject_heartbeat = true;
        let slow_park = |_: &Task| {
            std::thread::sleep(Duration::from_millis(600));
            Outcome::Parked {
                wake_after: Duration::from_secs(60),
            }
        };
        // A one-second claim beats every 333 ms, so the rejected heartbeat lands before the handler returns.
        let result = process(
            &api,
            &slow_park,
            &unit_cfg(1),
            PayloadRetry::default(),
            &unit_task(),
            &Held::default(),
            false,
        );
        assert!(matches!(result, Processed::LostClaim));
        assert!(
            !api.calls()
                .iter()
                .any(|c| c.starts_with("park") || c.starts_with("fail")),
            "{:?}",
            api.calls()
        );
        assert_eq!(api.audits(), ["claim_lost"]);
    }

    #[test]
    fn a_park_longer_than_a_day_is_a_named_retry_never_a_shorter_park() {
        let api = Recording::new(None);
        let too_long = |_: &Task| Outcome::Parked {
            wake_after: Duration::from_secs(u64::from(MAX_PARK_SECS) + 1),
        };
        let result = process(
            &api,
            &too_long,
            &unit_cfg(30),
            PayloadRetry::default(),
            &unit_task(),
            &Held::default(),
            false,
        );
        assert!(matches!(result, Processed::Retried));
        let calls = api.calls();
        assert!(!calls.iter().any(|c| c.starts_with("park")), "{calls:?}");
        assert_eq!(api.audits(), ["park_invalid"]);
    }

    #[test]
    fn permits_bound_concurrency_and_return_on_drop() {
        let p = Permits::new(2);
        let stop = Shutdown::new();
        let a = p.acquire(&|| stop.is_triggered()).unwrap();
        let _b = p.acquire(&|| stop.is_triggered()).unwrap();
        assert_eq!(p.in_flight(), 2);
        drop(a);
        assert_eq!(p.in_flight(), 1);
        let _c = p.acquire(&|| stop.is_triggered()).unwrap();
        assert_eq!(p.in_flight(), 2);
    }

    #[test]
    fn a_blocked_acquire_gives_up_on_shutdown() {
        let p = Permits::new(1);
        let stop = Shutdown::new();
        let _held = p.acquire(&|| stop.is_triggered()).unwrap();
        let (p2, s2) = (p.clone(), stop.clone());
        let h = std::thread::spawn(move || p2.acquire(&|| s2.is_triggered()).is_none());
        std::thread::sleep(Duration::from_millis(100));
        stop.trigger();
        assert!(h.join().unwrap());
    }

    #[test]
    fn shutdown_wakes_a_sleeper() {
        let stop = Shutdown::new();
        let s2 = stop.clone();
        let started = Instant::now();
        let h = std::thread::spawn(move || s2.sleep(Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(100));
        stop.trigger();
        assert!(h.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_panic_does_not_leak_a_permit() {
        let p = Permits::new(1);
        let stop = Shutdown::new();
        let permit = p.acquire(&|| stop.is_triggered()).unwrap();
        let h = std::thread::spawn(move || {
            let _permit = permit;
            panic!("handler blew up");
        });
        assert!(h.join().is_err());
        assert_eq!(p.in_flight(), 0);
    }
}
