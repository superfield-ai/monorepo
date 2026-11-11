//! One span row per operation, held to `anomaly::conventions`, and one ERROR log row per failed operation.
//!
//! Attributes are counts, names and micro-units. No prompt, document text, quote, response text, header or key is
//! ever an attribute: a failed span's `exception.message` is the error's `Display`, which carries none of them
//! (`crate::error`), and it is scrubbed besides.
//!
//! A span joins the caller's trace when the client has a parent (`ClientConfig::parent`, or
//! `InferenceClient::with_parent`): it takes the parent's trace id and sampled flag, and its `parent_span_id` is the
//! parent's span id. With no parent it starts a new trace, as before.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anomaly::conventions as conv;
use anomaly::model::{LogRow, SpanRow};
use melt_http::TraceContext;
use serde_json::{json, Map, Value};

use crate::error::InferenceError;

/// Receives every span row the client emits.
pub type SpanSink = Arc<dyn Fn(SpanRow) + Send + Sync>;
/// Receives every log row the client emits.
pub type LogSink = Arc<dyn Fn(LogRow) + Send + Sync>;

pub const OPERATION: &str = "superfield.inference.operation";
pub const PROVIDER: &str = "gen_ai.provider.name";
pub const MODEL: &str = "gen_ai.request.model";
pub const MODE: &str = "superfield.inference.mode";
pub const INPUT_TOKENS: &str = "gen_ai.usage.input_tokens";
pub const OUTPUT_TOKENS: &str = "gen_ai.usage.output_tokens";
pub const RESERVED_MICROS: &str = "superfield.inference.reserved_micros";
pub const SETTLED_MICROS: &str = "superfield.inference.settled_micros";
pub const RELEASED_MICROS: &str = "superfield.inference.released_micros";
pub const ATTEMPTS: &str = "superfield.inference.attempts";
pub const ITEMS: &str = "superfield.inference.items";
pub const OVER_CAP: &str = "superfield.inference.over_cap";

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64)
}

fn hex(bytes: usize) -> String {
    anomaly::trace::random_hex(bytes).unwrap_or_else(|| "1".repeat(bytes * 2))
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// SCOUT(melt-protocol-dead-surface-removal) EDIT: a third traceparent parser (trims, rejects a fifth segment). Have it
// call `melt_quic::TraceContext::parse` (or one shared helper) and keep the conversion to the melt-inference
// `TraceContext`, or record in the handoff why it stays.
/// The parent a worker hands the client, from a W3C version 00 `traceparent` such as a queue task's. Anything else,
/// including an all-zero trace or span id, is `None`, and the client then starts a new trace.
pub fn parent_from_traceparent(traceparent: &str) -> Option<TraceContext> {
    let mut it = traceparent.trim().split('-');
    let (ver, trace, span, flags) = (it.next()?, it.next()?, it.next()?, it.next()?);
    if it.next().is_some() || ver != "00" {
        return None;
    }
    let (trace, span, flags) = (
        trace.to_ascii_lowercase(),
        span.to_ascii_lowercase(),
        flags.to_ascii_lowercase(),
    );
    if !lower_hex(&trace, 32) || !lower_hex(&span, 16) || !lower_hex(&flags, 2) {
        return None;
    }
    if trace.bytes().all(|b| b == b'0') || span.bytes().all(|b| b == b'0') {
        return None;
    }
    let sampled = u8::from_str_radix(&flags, 16).ok()? & 1 == 1;
    Some(TraceContext {
        trace_id: trace,
        span_id: span,
        parent_span_id: None,
        sampled,
    })
}

/// The `gen_ai.request.model` value for a batch: its distinct models, sorted, joined by commas. A batch record
/// stored before records named their models adopts as `unknown`.
pub(crate) fn batch_model<'a>(models: impl IntoIterator<Item = &'a String>) -> String {
    let set: std::collections::BTreeSet<&str> = models.into_iter().map(String::as_str).collect();
    if set.is_empty() {
        "unknown".to_string()
    } else {
        set.into_iter().collect::<Vec<_>>().join(",")
    }
}

/// An open span. Fill in attributes, then `finish` it once.
pub(crate) struct OpenSpan {
    pub name: &'static str,
    pub trace_id: String,
    pub span_id: String,
    /// The caller's span when the client has a parent.
    pub parent_span_id: Option<String>,
    pub sampled: bool,
    start: i64,
    pub attrs: Map<String, Value>,
}

impl OpenSpan {
    /// A span in `parent`'s trace, as its child, or the root of a new trace when `parent` is `None`.
    pub fn start(
        name: &'static str,
        operation: &str,
        provider: &str,
        parent: Option<&TraceContext>,
    ) -> OpenSpan {
        let mut attrs = Map::new();
        attrs.insert(OPERATION.into(), json!(operation));
        attrs.insert(PROVIDER.into(), json!(provider));
        let (trace_id, parent_span_id, sampled) = match parent {
            Some(p) => (p.trace_id.clone(), Some(p.span_id.clone()), p.sampled),
            None => (hex(16), None, true),
        };
        OpenSpan {
            name,
            trace_id,
            span_id: hex(8),
            parent_span_id,
            sampled,
            start: now_nanos(),
            attrs,
        }
    }

    pub fn set(&mut self, key: &str, v: impl Into<Value>) {
        self.attrs.insert(key.into(), v.into());
    }

    /// The row, and an ERROR log row when the operation failed.
    #[track_caller]
    pub fn finish(
        mut self,
        resource: &conv::Resource,
        err: Option<&InferenceError>,
    ) -> (SpanRow, Option<LogRow>) {
        let end = now_nanos().max(self.start);
        let mut log = None;
        if let Some(e) = err {
            let message = e.to_string();
            let mut failure = conv::exception(anomaly::code_function!(), e.kind(), &message);
            failure.extend(resource.error_dimensions(None));
            self.attrs.extend(failure.clone());
            let mut log_attrs = failure;
            log_attrs.insert(conv::EVENT.into(), json!("inference.failed"));
            log_attrs.insert(OPERATION.into(), self.attrs[OPERATION].clone());
            log = Some(LogRow {
                time_unix_nano: end,
                severity_number: 17,
                severity_text: "ERROR".into(),
                body: format!("{} failed: {}", self.name, e.kind()),
                trace_id: Some(self.trace_id.clone()),
                span_id: Some(self.span_id.clone()),
                attributes: Value::Object(log_attrs),
                resource: resource.to_json(),
            });
        }
        let row = SpanRow {
            trace_id: self.trace_id,
            span_id: self.span_id,
            parent_span_id: self.parent_span_id,
            name: self.name.to_string(),
            kind: 3,
            start_unix_nano: self.start,
            end_unix_nano: end,
            status_code: if err.is_some() { 2 } else { 1 },
            status_message: err.map(|e| e.kind().to_string()),
            attributes: Value::Object(self.attrs),
            resource: resource.to_json(),
            events: json!([]),
        };
        (row, log)
    }
}
