//! Thin adapter over the `anomaly` crate. Blueprint domains: OBS, DEPLOY.
//!
//! The OTLP model, scrubber, tracing bridge, and trace context live in `anomaly` and are re-exported here
//! unchanged. This crate adds only what needs Melt: the Postgres driver behind the `episodes` store,
//! and the `MELT_TELEMETRY_DISABLED` guard read from Melt's `Config`.

pub use anomaly::{bridge, model, scrub, trace};

pub mod exporter;
pub mod store;
