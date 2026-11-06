//! Spans and logs a worker exports through the API server (`worker.telemetry`, `docs/design/telemetry.md`, "Workers").
//!
//! A worker links no database crate and no telemetry store (WORKER-P-001, TQ-X-006;
//! `scripts/check-melt-worker-deps.sh`). It builds plain rows here, in the field names of `anomaly::model::SpanRow`
//! and `LogRow`, and sends them in one bounded batch with [`crate::Api::export_telemetry`]. The API server stamps the
//! worker's enrolled tenant, worker id, incarnation and agent type into each row's resource. A worker cannot set them.
//!
//! A handler adds its own spans and logs to its task's batch with [`TaskTelemetry`], which it gets from
//! [`crate::PayloadOut::telemetry`] (feature melt-worker-handler-sees-task-span). The worker sends them in the same
//! `worker.telemetry` call as the `worker.task` span, when the task is done.

use melt_quic::TraceContext;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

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
        let spans = self.spans.iter().map(span_json).collect();
        let logs = self.logs.iter().map(log_json).collect();
        (Value::Array(spans), Value::Array(logs))
    }
}

fn span_json(s: &WorkerSpan) -> Value {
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
}

fn log_json(l: &WorkerLog) -> Value {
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
}

fn object_or_empty(v: &Value) -> Value {
    if v.is_object() {
        v.clone()
    } else {
        Value::Object(Map::new())
    }
}

/// Bytes kept free in a task's batch for the `worker.task` span and the request envelope, so a handler that fills
/// its share never pushes the task span out.
pub const TASK_SPAN_RESERVE_BYTES: usize = 64 * 1024;
/// Most rows a handler can add to one task's batch: the batch bound less one row for the `worker.task` span.
pub const MAX_HANDLER_ROWS: usize = MAX_BATCH_ROWS - 1;
/// Most bytes a handler can add to one task's batch.
pub const MAX_HANDLER_BYTES: usize = MAX_BATCH_BYTES - TASK_SPAN_RESERVE_BYTES;

/// A running task's trace and telemetry buffer: the task span's [`TraceContext`], and the spans and logs the handler
/// adds to the task's `worker.telemetry` batch (docs/design/telemetry.md, "Workers").
///
/// It is cheap to clone, `Send` and `'static`, so a handler can hand it to threads it spawns: unlike
/// [`crate::current_trace`], it is not tied to the handler's thread. Rows are held in memory until the task is done,
/// then sent with the task span. A row added after that, or past the handler's share of the batch bound
/// ([`MAX_HANDLER_ROWS`], [`MAX_HANDLER_BYTES`]), is dropped and counted in the task span's
/// `melt.task.telemetry_dropped` attribute. A trace context is never identity.
#[derive(Debug, Clone)]
pub struct TaskTelemetry {
    trace: TraceContext,
    buffer: Arc<Mutex<Buffer>>,
}

#[derive(Debug, Default)]
struct Buffer {
    batch: TelemetryBatch,
    bytes: usize,
    dropped: u64,
    closed: bool,
}

/// What a task's handler added, taken by the worker when the task is done.
#[derive(Debug, Default)]
pub(crate) struct Collected {
    pub batch: TelemetryBatch,
    pub dropped: u64,
}

impl TaskTelemetry {
    /// A buffer for the task whose span is `trace`. The worker makes one per task. Anything else that makes one
    /// owns sending what it collects.
    pub fn new(trace: TraceContext) -> TaskTelemetry {
        TaskTelemetry {
            trace,
            buffer: Arc::default(),
        }
    }

    /// The task span's context. Pass it as the parent of a call made for the task, such as a model call
    /// (`melt_inference::ClientConfig::parent`, through its `traceparent`).
    pub fn trace(&self) -> &TraceContext {
        &self.trace
    }

    /// The task span as a W3C `traceparent`.
    pub fn traceparent(&self) -> String {
        self.trace.traceparent()
    }

    /// Start a span that is a child of the task span. It is added to the batch when it ends, or when dropped.
    pub fn span(&self, name: impl Into<String>) -> HandlerSpan {
        HandlerSpan::start(self.clone(), &self.trace, name.into())
    }

    /// Add a log line tied to the task span. `severity_number` is the OTLP number, 1 to 24.
    pub fn log(&self, severity_number: i16, body: impl Into<String>) -> bool {
        self.log_under(
            &self.trace,
            severity_number,
            body.into(),
            Value::Object(Map::new()),
        )
    }

    pub fn info(&self, body: impl Into<String>) -> bool {
        self.log(9, body)
    }

    pub fn warn(&self, body: impl Into<String>) -> bool {
        self.log(13, body)
    }

    pub fn error(&self, body: impl Into<String>) -> bool {
        self.log(17, body)
    }

    /// Add a finished span the handler built itself, such as one a library returned. Its trace is the caller's to
    /// set. Returns false when it was dropped.
    pub fn record_span(&self, span: WorkerSpan) -> bool {
        let bytes = row_bytes(&span_json(&span));
        self.push(bytes, |b| b.spans.push(span))
    }

    /// Add a log line the handler built itself. Returns false when it was dropped.
    pub fn record_log(&self, log: WorkerLog) -> bool {
        let bytes = row_bytes(&log_json(&log));
        self.push(bytes, |b| b.logs.push(log))
    }

    /// Rows dropped so far: past the handler's share of the batch bound, or added after the task was done.
    pub fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    fn log_under(
        &self,
        at: &TraceContext,
        severity_number: i16,
        body: String,
        attributes: Value,
    ) -> bool {
        let severity_number = severity_number.clamp(1, 24);
        self.record_log(WorkerLog {
            time_unix_nano: unix_nanos(),
            severity_number,
            severity_text: severity_text(severity_number).into(),
            body,
            trace_id: Some(at.trace_id.clone()),
            span_id: Some(at.span_id.clone()),
            attributes,
            resource: json!({ "service.name": "melt-worker" }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn push(&self, bytes: usize, add: impl FnOnce(&mut TelemetryBatch)) -> bool {
        let mut b = self.lock();
        if b.closed || b.batch.rows() >= MAX_HANDLER_ROWS || b.bytes + bytes > MAX_HANDLER_BYTES {
            b.dropped += 1;
            return false;
        }
        b.bytes += bytes;
        add(&mut b.batch);
        true
    }

    /// Take what the handler added and refuse anything later.
    pub(crate) fn close(&self) -> Collected {
        let mut b = self.lock();
        b.closed = true;
        Collected {
            batch: std::mem::take(&mut b.batch),
            dropped: b.dropped,
        }
    }
}

/// A span a handler opened with [`TaskTelemetry::span`] or [`HandlerSpan::child`]. It is added to the task's batch
/// when it ends with [`HandlerSpan::end_ok`] or [`HandlerSpan::end_error`], or with status unset when dropped.
#[derive(Debug)]
pub struct HandlerSpan {
    sink: TaskTelemetry,
    context: TraceContext,
    parent_span_id: String,
    name: String,
    start: i64,
    attributes: Map<String, Value>,
    ended: bool,
}

impl HandlerSpan {
    fn start(sink: TaskTelemetry, parent: &TraceContext, name: String) -> HandlerSpan {
        HandlerSpan {
            sink,
            context: parent.child(),
            parent_span_id: parent.span_id.clone(),
            name,
            start: unix_nanos(),
            attributes: Map::new(),
            ended: false,
        }
    }

    /// This span's context. Pass it as the parent of a call made inside it.
    pub fn context(&self) -> &TraceContext {
        &self.context
    }

    /// The span id of its parent: the task span, or the span it was opened under.
    pub fn parent_span_id(&self) -> &str {
        &self.parent_span_id
    }

    /// A span that is a child of this one, in the same task batch.
    pub fn child(&self, name: impl Into<String>) -> HandlerSpan {
        HandlerSpan::start(self.sink.clone(), &self.context, name.into())
    }

    pub fn set_attribute(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.attributes.insert(key.into(), value.into());
    }

    /// Add a log line tied to this span.
    pub fn log(&self, severity_number: i16, body: impl Into<String>) -> bool {
        self.sink.log_under(
            &self.context,
            severity_number,
            body.into(),
            Value::Object(Map::new()),
        )
    }

    pub fn end_ok(mut self) -> bool {
        self.finish(1, None)
    }

    pub fn end_error(mut self, message: impl Into<String>) -> bool {
        self.finish(2, Some(message.into()))
    }

    fn finish(&mut self, status_code: i16, status_message: Option<String>) -> bool {
        if self.ended {
            return false;
        }
        self.ended = true;
        let end = unix_nanos().max(self.start);
        self.sink.record_span(WorkerSpan {
            trace_id: self.context.trace_id.clone(),
            span_id: self.context.span_id.clone(),
            parent_span_id: Some(self.parent_span_id.clone()),
            name: std::mem::take(&mut self.name),
            // Internal: work inside the task.
            kind: 1,
            start_unix_nano: self.start,
            end_unix_nano: end,
            status_code,
            status_message,
            attributes: Value::Object(std::mem::take(&mut self.attributes)),
            resource: json!({ "service.name": "melt-worker" }),
            events: Value::Array(Vec::new()),
        })
    }
}

impl Drop for HandlerSpan {
    fn drop(&mut self) {
        self.finish(0, None);
    }
}

fn row_bytes(v: &Value) -> usize {
    // One comma between rows.
    serde_json::to_vec(v)
        .map(|b| b.len() + 1)
        .unwrap_or(usize::MAX)
}

fn severity_text(n: i16) -> &'static str {
    match n {
        1..=4 => "TRACE",
        5..=8 => "DEBUG",
        9..=12 => "INFO",
        13..=16 => "WARN",
        17..=20 => "ERROR",
        _ => "FATAL",
    }
}

pub(crate) fn unix_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handler_span_is_a_child_of_the_task_span_and_lands_in_the_batch() {
        let task = TraceContext::new_root();
        let t = TaskTelemetry::new(task.clone());
        let mut outer = t.span("step");
        outer.set_attribute("n", 1);
        let inner = outer.child("sub");
        assert_eq!(inner.parent_span_id(), outer.context().span_id);
        assert!(inner.end_ok());
        assert_eq!(outer.parent_span_id(), task.span_id);
        drop(outer);
        assert!(t.info("hello"));
        let c = t.close();
        assert_eq!(c.batch.spans.len(), 2);
        let outer = &c.batch.spans[1];
        assert_eq!(outer.trace_id, task.trace_id);
        assert_eq!(outer.parent_span_id.as_deref(), Some(task.span_id.as_str()));
        assert_eq!(
            outer.status_code, 0,
            "dropped without an end leaves status unset"
        );
        assert_eq!(outer.attributes["n"], 1);
        assert_eq!(
            c.batch.logs[0].span_id.as_deref(),
            Some(task.span_id.as_str())
        );
        assert_eq!(c.batch.logs[0].severity_text, "INFO");
        assert!(!t.info("late"), "a row after the task is done is dropped");
        assert_eq!(t.dropped(), 1);
    }

    #[test]
    fn a_handler_cannot_push_the_task_span_out_of_the_batch() {
        let t = TaskTelemetry::new(TraceContext::new_root());
        for _ in 0..MAX_HANDLER_ROWS {
            assert!(t.info("x"));
        }
        assert!(!t.info("one too many"));
        let big = TaskTelemetry::new(TraceContext::new_root());
        let body = "y".repeat(MAX_HANDLER_BYTES / 2);
        assert!(big.info(body.clone()));
        assert!(!big.info(body), "over the byte share");
        assert_eq!((t.dropped(), big.dropped()), (1, 1));
    }
}
