//! The pure flow model shared by `forge-core` and `forge-flow`.
//!
//! * [`types`]: steps, outcomes, conclusions and the persisted execution record.
//! * [`expr`]: the typed `${{ }}` AST and strict evaluator.
//! * [`versioned`]: that grammar applied to a versioned flow's steps.
//! * [`conditions`]: the one branch/`if:` condition evaluator.
//! * [`jobs`] and [`job_sched`]: opt-in job DAG scheduling (matrix, readiness, artifacts).
//! * [`reduce`], [`strategy`] and [`spend`]: the one pure transition function, its closed
//!   strategies and the budget check inside it.
//! * [`fan_out`]: the `fan-out` strategy's pure half, job flows and the replay of a job log.
//! * [`event_log`]: the log as a value, one JSON line per record, state as a fold.
//! * [`transitions`]: the pure step-to-step transition functions.
//! * [`bindings`]: `{{steps.<id>.output}}`, a later prompt reading an earlier step's output.
//! * [`capability_names`] and [`cache`]: the capability vocabulary and the `cache:` shape check.
//! * [`json_reply`]: the one JSON object an `expect: json` reply carries.
//!
//! No process, vendor or persistence dependency may enter this crate. See
//! `tests/boundary.rs`, which proves it from `cargo tree`.

pub mod bindings;
pub mod cache;
pub mod capability_names;
pub mod conditions;
pub mod event_log;
#[cfg(test)]
mod event_log_tests;
pub mod expr;
pub mod fan_out;
#[cfg(test)]
mod fan_out_tests;
pub mod job_sched;
#[cfg(test)]
mod job_sched_tests;
pub mod jobs;
#[cfg(test)]
mod jobs_tests;
pub mod json_reply;
pub mod reduce;
#[cfg(test)]
mod reduce_tests;
pub mod spend;
pub mod strategy;
pub mod transitions;
pub mod types;
pub mod versioned;
