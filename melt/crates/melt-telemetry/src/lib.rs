//! Thin adapter over the `anomaly` crate. Blueprint domains: OBS, DEPLOY.
//!
//! The OTLP model, scrubber, tracing bridge, and trace context live in `anomaly` and are re-exported here
//! unchanged. This crate adds only what needs Melt: the Postgres driver behind the `episodes` store,
//! the `MELT_TELEMETRY_DISABLED` guard read from Melt's `Config`, and the dev loop collector
//! (`collector`, served by the `melt-collector` binary) that puts the `anomaly` OTLP/HTTP receiver on that driver.
//! `store::trace_query` puts the `anomaly` cross-tier trace query on the same driver for `melt telemetry trace --raw`,
//! and `store::agent` does the same for the agent commands (`top`, `findings`, `search`, `trace`, `explain`, `changes`, `metrics`).
//! `client` is the browser tier: the same-origin endpoint and the browser module (`assets/melt-telemetry.js`).

pub use anomaly::{
    agent, bridge, conventions, metrics, model, otlp, query, receiver, rollup, scrub, trace,
};

pub mod client;
pub mod collector;
pub mod exporter;
pub mod hostmetrics;
pub mod logline;
pub mod store;
