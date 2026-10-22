//! Matched-corpus evaluation tooling (`matched-corpus-evaluation`).
//!
//! The product thesis needs a measured comparison: the same tasks, snapshots,
//! models, budgets and hardware run through each arm at least five times, then
//! compared on coordination, duplicate work, spin, time to merge, parked
//! causes and correctness (`docs/code-reivew/20260917-134455-astra/
//! 06-harness-context-and-delivery.md`). This crate is the tooling only.
//! Running it on a real corpus, spending model budget and publishing results
//! are operator-run steps outside this crate.
//!
//! Pipeline: [`manifest`] (validated, versioned corpus) -> [`runner`] (every
//! task x arm x run through an [`executor::ArmExecutor`], appended to a JSONL
//! file, resumable) -> [`metrics`] (raw record to typed metrics, unknown is
//! never zero) -> [`report`] (deterministic markdown plus a raw-data copy).
//!
//! Hard boundaries, enforced by `tests/boundary.rs`: no network crate, no
//! model client, no workspace crate that owns either. Nothing here spawns a
//! process. That is why the real-workload arms read what a real run recorded
//! rather than driving it: the operator-run step spends the model budget over
//! the real repository and writes one [`capture::Capture`] per finished run,
//! and [`executor::ExternalFixtureExecutor`] and
//! [`executor::ForgectlArmExecutor`] read those captures back. The expensive
//! half is resumable and the scoring half replays anywhere for nothing.
//!
//! The profile gates are [`support`] (the decision-level gate every profile
//! reuses), [`company`] and [`coding`] (`ctx-continuation-evaluation`: the
//! with-and-without-contextctl coding comparison, including a plain
//! maintained-handoff arm). `ctx-continuation-evaluation-real-run` ran that
//! coding comparison's maintained-handoff baseline through the real-workload
//! arms on a real harness, model and repository; the report it published is
//! `docs/contextctl/continuation-coding-evaluation-real-run.md`.

pub mod capture;
pub mod coding;
pub mod company;
pub mod executor;
pub mod manifest;
pub mod metrics;
pub mod record;
pub mod report;
pub mod runner;
pub mod support;

pub use capture::{Capture, CaptureSet, CAPTURE_SCHEMA_VERSION};
pub use executor::{
    ArmExecutor, ExecError, ExternalFixtureConfig, ExternalFixtureExecutor, FakeExecutor,
    ForgectlArmExecutor, KindRouter, Refusal,
};
pub use manifest::{Arm, ArmKind, Budget, Manifest, ManifestIssue, Task, MIN_RUNS_PER_ARM};
pub use metrics::{extract, Distribution, Measured, Metrics};
pub use record::{Attempt, Outcome, RawRecord, RunObservation};
pub use runner::{run_all, RunOptions, RunSummary, RunnerError};
