//! Application-owned graph runner for Melt.
//!
//! Melt owns the graph semantics. The flowd protocol is a harness integration seam, so this crate links no ctl
//! implementation crate and needs no development daemon at run time (a test reads `Cargo.toml` to hold that line).
//! Steps, credentials, approvals and telemetry are ports (`runner`). The fixture adapters in `fixture` are advisory
//! evidence only: no real container, credential host, flowd wire exchange or Postgres is behind them.

// Plan: melt-agent-flow-runtime
// Intent: first subset of application-owned graph semantics (see docs/prototypes/hero-pass/coverage.md).
// Status: runner, durable journal, fixture adapters and the melt-cred lease broker (`lease_broker`) built. The flowd wire adapter and the melt-runtime provider
// adapter are not built (see melt/docs/architecture.md, "melt-flow").
pub mod fixture;
pub mod flowd;
pub mod graph;
#[allow(clippy::all, unused_qualifications, missing_docs)]
#[rustfmt::skip]
pub mod pb {
    include!("pb/flowd.v2.rs");
}
pub mod journal;
pub mod lease_broker;
pub mod runner;
pub mod runtime;
