//! The worker: claims tasks through the API, runs them with bounded concurrency, and reports back.
//! Blueprint domain: WORKER, with the worker half of TASK-QUEUE.
//!
//! A worker has no database, and no crate here depends on one (checked by a test that reads `Cargo.toml`).
//! It talks to the API server through the [`Api`] trait. Its startup refuses any database setting.

pub mod config;
pub mod initial;
pub mod replica_lease;
pub mod spawn;
pub mod telemetry;
pub mod transport;
pub mod worker;

pub use config::{PayloadRetry, WorkerConfig};
pub use initial::{
    InitialPayload, InitialTask, InitialTaskError, ENV_INITIAL_TASK, INITIAL_PAYLOAD_INLINE_MAX,
};
pub use replica_lease::{identity_from_lease, read_scope, ReplicaLease};
pub use telemetry::{
    HandlerSpan, TaskTelemetry, TelemetryBatch, TelemetryReceipt, WorkerLog, WorkerSpan,
};
pub use transport::{
    DrainReply, FinishDrainReply, LaunchPreclaim, QuicControllerClient, QuicWorkerApi, WorkerRow,
    WorkerScope,
};
pub use worker::{
    current_trace, ActivityAck, ActivityReport, Api, ApiError, AuditRecord, Cancel,
    FailureDisposition, Handler, Lifecycle, Outcome, PayloadMeta, PayloadOut, PayloadRead,
    PayloadReceipt, Report, Shutdown, Task, Wake, Worker, WorkerIdentity, MAX_PARK_SECS,
    PARK_UNSUPPORTED, TASK_SPAN_NAME,
};
