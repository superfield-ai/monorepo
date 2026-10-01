//! The worker: claims tasks through the API, runs them with bounded concurrency, and reports back.
//! Blueprint domain: WORKER, with the worker half of TASK-QUEUE.
//!
//! A worker has no database, and no crate here depends on one (checked by a test that reads `Cargo.toml`).
//! It talks to the API server through the [`Api`] trait. Its startup refuses any database setting.

pub mod config;
pub mod spawn;
pub mod worker;

pub use config::WorkerConfig;
pub use worker::{
    Api, ApiError, AuditRecord, FailureDisposition, Handler, Outcome, Shutdown, Task, Worker,
};
