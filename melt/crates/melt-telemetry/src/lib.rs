//! Thin adapter over the `anomaly` crate. Blueprint domains: OBS, DEPLOY.
//!
//! The OTLP model, scrubber, tracing bridge, and trace context live in `anomaly` and are re-exported here
//! unchanged. This crate adds only what needs Melt: the Postgres driver behind the `episodes` store,
//! the `MELT_TELEMETRY_DISABLED` guard read from Melt's `Config`, and the dev loop collector
//! (`collector`, served by the `melt-collector` binary) that puts the `anomaly` OTLP/HTTP receiver on that driver.
//! `store::trace_query` puts the `anomaly` cross-tier trace query on the same driver for `melt telemetry trace`.

pub use anomaly::{bridge, conventions, model, query, scrub, trace};

pub mod collector;
pub mod exporter;
pub mod logline;
pub mod store;
