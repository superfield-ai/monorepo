//! `flowd-watchdog` — the authority-owned execution watchdog
//! (`execution-watchdog`; spec:
//! `docs/code-reivew/20260917-134455-astra/02-durability-lifecycle-and-evidence.md`,
//! "Disconnect, cancellation and watchdog"; operator view:
//! `docs/technical/daemon.md` §4.2).
//!
//! Nothing inside flowd can bound an attempt when flowd itself is stuck
//! or dead. This crate is a separate process with its own unix socket,
//! its own durable registry and no dependency on flowd being alive:
//!
//! * flowd **arms** an attempt before it creates any runtime for it
//!   (attempt id, deterministic runtime name, immutable maximum deadline)
//!   and only proceeds once it holds the `Armed` acknowledgment;
//! * flowd **renews** the lease within the admitted horizon with the
//!   authorization token only flowd can read — the workload has none;
//! * on lease expiry the watchdog, by itself, stops the runtime with a
//!   5 s grace, force-kills it, confirms its absence with `docker
//!   inspect`, and records the outcome; it never renews on its own;
//! * when absence cannot be confirmed it marks the executor `degraded`
//!   and keeps the attempt listed so flowd's reconciliation retains the
//!   slot (`Reconciling`/`Unknown`, never a pass);
//! * on its own startup it reconciles the registry against docker
//!   without waiting for flowd.
//!
//! [`core::Core`] is the pure state machine (registry + runtime + clock),
//! [`server`] exposes it over the socket, [`client`] is what flowd links.

// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

pub mod client;
pub mod config;
pub mod core;
pub mod protocol;
pub mod registry;
pub mod runtime;
pub mod server;

pub use client::WatchdogClient;
pub use config::WatchdogConfig;
pub use core::{Core, Timings};
pub use protocol::{Request, Response};
pub use registry::{Entry, EntryStatus, Registry, StatusReport};
pub use runtime::{DockerRuntime, FakeRuntime, Presence, Runtime};

/// Wall-clock seconds since the epoch.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Wall-clock milliseconds since the epoch (timings in the registry).
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
