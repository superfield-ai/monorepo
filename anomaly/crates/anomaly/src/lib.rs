//! Standard OpenTelemetry telemetry and probes, shared by every product. Blueprint domains: OBS, DEPLOY.
//!
//! No collector, no sidecar, no hosted ingest (OBS-P-003). Spans and logs are written to the `episodes`
//! schema so they can be joined with code and data in one SQL query (OBS-P-002).
//!
//! `anomaly` links no other product. The episodes store speaks to the database through the [`store::Database`]
//! trait, and the caller supplies the driver.
//!
//! Built so far: `model` (OTLP-shaped rows and validation), `scrub` (PII removal at the sink),
//! `store` (the `episodes` schema and batch insert), and `exporter` (buffered, bounded, never blocks the app).
//! `bridge` turns `tracing` spans and events into rows, `trace` carries W3C trace context and the SQL query tag,
//! and `probe` runs external probes.
//! Not built yet: the cross-tier trace query, the analysis cursor, and the browser error endpoint.

pub mod bridge;
pub mod exporter;
pub mod model;
pub mod probe;
pub mod scrub;
pub mod store;
pub mod trace;
