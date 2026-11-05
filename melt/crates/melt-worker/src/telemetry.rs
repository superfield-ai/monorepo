//! Spans and logs a worker exports through the API server (`worker.telemetry`, `docs/design/telemetry.md`, "Workers").
//!
//! A worker links no database crate and no telemetry store (WORKER-P-001, TQ-X-006;
//! `scripts/check-melt-worker-deps.sh`). It builds plain rows here, in the field names of `anomaly::model::SpanRow`
//! and `LogRow`, and sends them in one bounded batch with [`crate::Api::export_telemetry`]. The API server stamps the
//! worker's enrolled tenant, worker id, incarnation and agent type into each row's resource. A worker cannot set them.

use serde_json::{json, Map, Value};

/// Most rows, spans and logs together, in one batch. The API server's default bound (melt-queue `TelemetryLimits`).
pub const MAX_BATCH_ROWS: usize = 1000;
/// Largest batch body, in bytes. The API server's default bound (melt-queue `TelemetryLimits`).
pub const MAX_BATCH_BYTES: usize = 1024 * 1024;

/// One finished span. Ids are lowercase hex: 32 characters for the trace, 16 for the span.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerSpan {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub name: String,
    /// OTLP SpanKind: 0 unspecified, 1 internal, 2 server, 3 client, 4 producer, 5 consumer.
    pub kind: i16,
    pub start_unix_nano: i64,
    pub end_unix_nano: i64,
    /// OTLP status code: 0 unset, 1 ok, 2 error.
    pub status_code: i16,
    pub status_message: Option<String>,
    /// A JSON object of attributes.
    pub attributes: Value,
    /// A JSON object of resource attributes. The identity keys are overwritten by the API server.
    pub resource: Value,
    /// A JSON array of span events.
    pub events: Value,
}

/// One log line.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerLog {
    pub time_unix_nano: i64,
    /// OTLP severity number 1 to 24.
    pub severity_number: i16,
    pub severity_text: String,
    pub body: String,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub attributes: Value,
    pub resource: Value,
}

/// One `worker.telemetry` call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TelemetryBatch {
    pub spans: Vec<WorkerSpan>,
    pub logs: Vec<WorkerLog>,
}

/// What the API server did with a batch: rows its sink took, and rows it dropped because its queue was full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryReceipt {
    pub accepted: u64,
    pub dropped: u64,
}

impl TelemetryBatch {
    pub fn rows(&self) -> usize {
        self.spans.len() + self.logs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows() == 0
    }

    /// The `spans` and `logs` arrays of the request body.
    pub fn to_json(&self) -> (Value, Value) {
        let spans = self
            .spans
            .iter()
            .map(|s| {
                json!({
                    "trace_id": s.trace_id,
                    "span_id": s.span_id,
                    "parent_span_id": s.parent_span_id,
                    "name": s.name,
                    "kind": s.kind,
                    "start_unix_nano": s.start_unix_nano,
                    "end_unix_nano": s.end_unix_nano,
                    "status_code": s.status_code,
                    "status_message": s.status_message,
                    "attributes": object_or_empty(&s.attributes),
                    "resource": object_or_empty(&s.resource),
                    "events": if s.events.is_array() { s.events.clone() } else { Value::Array(Vec::new()) },
                })
            })
            .collect();
        let logs = self
            .logs
            .iter()
            .map(|l| {
                json!({
                    "time_unix_nano": l.time_unix_nano,
                    "severity_number": l.severity_number,
                    "severity_text": l.severity_text,
                    "body": l.body,
                    "trace_id": l.trace_id,
                    "span_id": l.span_id,
                    "attributes": object_or_empty(&l.attributes),
                    "resource": object_or_empty(&l.resource),
                })
            })
            .collect();
        (Value::Array(spans), Value::Array(logs))
    }
}

fn object_or_empty(v: &Value) -> Value {
    if v.is_object() {
        v.clone()
    } else {
        Value::Object(Map::new())
    }
}
