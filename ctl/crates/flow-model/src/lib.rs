//! The pure flow model shared by `forge-core` and `forge-flow`.
//!
//! * [`types`]: steps, outcomes, conclusions and the persisted execution record.
//! * [`expr`]: the typed `${{ }}` AST and strict evaluator.
//! * [`versioned`]: that grammar applied to a versioned flow's steps.
//! * [`conditions`]: the one branch/`if:` condition evaluator.
//! * [`jobs`] and [`job_sched`]: opt-in job DAG scheduling (matrix, readiness, artifacts).
//! * [`transitions`]: the pure step-to-step transition functions.
//! * [`bindings`]: `{{steps.<id>.output}}`, a later prompt reading an earlier step's output.
//! * [`json_reply`]: the one JSON object an `expect: json` reply carries.
//!
//! No process, vendor or persistence dependency may enter this crate. See
//! `tests/boundary.rs`, which proves it from `cargo tree`.

pub mod bindings;
pub mod conditions;
pub mod expr;
pub mod job_sched;
#[cfg(test)]
mod job_sched_tests;
pub mod jobs;
#[cfg(test)]
mod jobs_tests;
pub mod json_reply;
pub mod transitions;
pub mod types;
pub mod versioned;
