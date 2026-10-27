//! FastEnv: isolated execution environment (design in progress).
//!
//! This crate provides the backend traits and types for FastEnv, including
//! service specs, scopes, incarnations, and execution backends. The
//! implementation is modular, with backend implementations behind feature flags.
//!
//! See `docs/fastenv/architecture.md` for details.

pub mod backend;
pub mod docker;
pub mod log;
#[cfg(feature = "machine")]
pub mod machine;
#[cfg(feature = "process")]
pub mod process;
pub mod schema;

pub mod activation_barrier;
pub mod containment;
pub mod lifecycle;
pub mod log_pipeline;
pub mod network;
pub mod placement;
pub mod reservations;
pub mod sender_binding;
