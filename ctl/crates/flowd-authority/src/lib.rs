//! flowd durable authority domain.
//!
//! Owns authenticated admission, sessions, request validation, recovery,
//! policy generation and the crash-boundary fault surface. Transport
//! adapters (`forge-flowd-proto-grpc`) decode wire messages, call into this
//! crate and map [`Status`] onto their carrier's error type. This crate never
//! depends on tonic, prost, hyper or any vendor/plan crate; see
//! `tests/boundary.rs`.

// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

pub mod budgets;
pub mod context_ops;
pub mod durable;
pub mod status;

pub use budgets::{ControlPlaneBudgets, LimitExceeded};
pub use durable::*;
pub use status::{Code, Status};
