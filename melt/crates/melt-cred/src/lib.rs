//! Melt credential management.
//!
//! This crate provides credential storage, rotation, and management
//! functionality for the Melt platform.

//! Review-only access to CCSD-owned proposal types, never a credential adapter.
// Plan: melt-runtime-credential-orchestration, ccsd-bind-session-to-container,
//       ccsd-container-log-adapter
// Intent: keep activation and monitor authority in CCSD while Melt composes starts.
// Approach: re-export protocol proposals through the existing allowed dependency.
// Status: no new wire request, signing operation, credential or session is issued.
// Breadcrumb: melt/crates/melt-cred/src/lib.rs
pub use ccsd_protocol::binding;
pub use ccsd_protocol::log_monitor;

pub mod store;
