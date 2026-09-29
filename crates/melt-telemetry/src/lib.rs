//! OpenTelemetry-shaped telemetry stored in the app's own Postgres. Blueprint domains: OBS, DEPLOY.
//!
//! No collector, no sidecar, no hosted ingest (OBS-P-003). Spans and logs are written to the `episodes`
//! schema so they can be joined with code and data in one SQL query (OBS-P-002).
//!
//! Built so far: `model` (OTLP-shaped rows and validation), `scrub` (PII removal at the sink),
//! `store` (the `episodes` schema and batch insert), and `exporter` (buffered, bounded, never blocks the app).
//! `bridge` turns `tracing` spans and events into rows, and `trace` carries W3C trace context and the SQL query tag.
//! Not built yet: the cross-tier trace query, the analysis cursor, and the browser error endpoint.

pub mod bridge;
pub mod exporter;
pub mod model;
pub mod scrub;
pub mod store;
pub mod trace;
