//! Standard OpenTelemetry telemetry and probes, shared by every product. Blueprint domains: OBS, DEPLOY.
//!
//! No collector, no sidecar, no hosted ingest is required (OBS-P-003). Spans and logs are written to the `episodes`
//! schema so they can be joined with code and data in one SQL query (OBS-P-002). When a collector elsewhere
//! should receive them too, the same buffered exporter posts OTLP/HTTP instead (`otlp`).
//!
//! `anomaly` links no other product. The episodes store speaks to the database through the [`store::Database`]
//! trait, and the caller supplies the driver.
//!
//! Built so far: `model` (OTLP-shaped rows and validation), `scrub` (PII removal at the sink),
//! `store` (the `episodes` schema and batch insert), `exporter` (buffered, bounded, never blocks the app), and
//! `otlp` (the OTLP/HTTP sink for the exporter), and `receiver` (the OTLP/HTTP receiver that writes to the store).
//! `bridge` turns `tracing` spans and events into rows, `trace` carries W3C trace context and the SQL query tag,
//! and `probe` runs external probes. `analysis` is the cursor that turns stored spans into error clusters,
//! latency outliers, orphan calls, and a deduplicated `uniques` summary. `query` is the cross-tier trace query:
//! one trace's spans and logs joined by trace id, refused to a caller without the read role.
//! `conventions` is the attribute registry as code and the `check_span` and `check_log` every emitter's tests run.
//! `rollup` is the one-minute error rollup the store updates with each error span and log, and `query` ranks it.
//! `metrics` is the metric series query: a series by name, labels and time range, with its exemplar trace ids.
//! `agent` is the reading surface for an AI agent (`top`, `findings`, `search`, `trace`, `explain`, `changes`,
//! `metrics`) built on those queries, and `proto` holds the OTLP wire types generated from the pinned `.proto`
//! files under `proto/`.
//!
//! This crate is a library. It has no binary, no configuration file and no retention job: the receiver's
//! deployment, its bearer tokens and its retention window belong to the caller (Melt's `melt-collector`,
//! `docs/loop-collector.md`).
//! Not built yet: the browser error endpoint.

pub mod agent;
pub mod analysis;
pub mod bridge;
pub mod conventions;
pub mod exporter;
pub mod metrics;
pub mod model;
pub mod otlp;
pub mod probe;
pub mod proto;
pub mod query;
pub mod receiver;
pub mod rollup;
pub mod scrub;
pub mod store;
pub mod trace;
