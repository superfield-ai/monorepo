//! flowd's library half — everything `src/main.rs` wires together, exposed
//! as a library so `tests/` (integration tests exercising a real installed
//! layout) and `crates/flowd/src/*`'s own unit tests can reach it without a
//! subprocess. See `docs/technical/daemon.md` and `docs/technical/flowd.md`
//! for what flowd is; this crate's module doc comments say what
//! `flowd-bound-scaffold` specifically ported/built/deferred.

// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

pub mod attempt_readers;
pub mod attempt_state;
pub mod bootstrap;
pub mod build_store_mounts;
pub mod capability;
#[cfg(test)]
mod capability_project_tests;
pub mod check_reuse;
pub mod check_reuse_inputs;
pub mod closed_account;
pub mod config;
pub mod context_executor;
pub mod context_host;
pub mod context_maintained;
pub mod context_maintenance;
pub mod context_publication;
pub mod context_purge;
pub mod context_service;
pub mod context_support;
pub mod control_plane;
pub mod docker_api;
pub mod egress_enforcement;
pub mod egress_policy;
pub mod egress_wiring;
pub mod execution;
pub mod flow_pin;
pub mod gate;
#[cfg(test)]
mod gate_batch_push_tests;
#[cfg(test)]
mod gate_gap_tests;
#[cfg(test)]
mod gate_pending_push_tests;
pub(crate) mod gate_trunk;
#[cfg(test)]
mod gate_trunk_tests;
#[cfg(test)]
mod gate_trust_tests;
pub mod git_apart;
pub mod grants_inventory;
pub mod hosted_projects;
pub mod ledger;
pub mod merge;
pub mod network;
pub mod oci_registry;
pub mod output;
pub mod peercred;
pub mod policy;
pub mod profile;
pub mod profile_limits;
pub mod proxy;
pub(crate) mod push_probe;
pub mod receipt;
pub mod reconcile;
pub mod reuse_enforce;
pub mod revocation;
pub mod run_cancel;
pub mod runtime_identity;
pub mod secret_delivery;
pub mod secrets;
pub mod selfcheck;
pub mod server;
pub mod sharp_selection;
pub mod spawn;
pub mod startup_timing;
pub mod step_custody;
pub mod step_fastenv;
#[cfg(test)]
mod test_containers;
pub mod triggers;
pub mod watchdog;
pub mod workflow_versions;

pub use forge_flowd_proto_grpc as proto_grpc;
pub use tonic;
