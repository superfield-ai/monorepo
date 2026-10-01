//! Bridge from the `tracing` crate into telemetry rows. App code uses `tracing::info_span!` and `tracing::error!`.
//! Each closed span becomes a [`SpanRow`] and each event a [`LogRow`], handed to a [`RowSink`] (normally the
//! [`Exporter`]), which never blocks. The rows are OTLP-shaped already, so no OpenTelemetry crate is needed.
//!
//! Span fields with special meaning: `traceparent` (adopted as the remote parent on a root span, when valid) and
//! `otel.kind` (`server`, `client`, `internal`, `producer`, `consumer`). A local parent always wins over a header.
//! A span that logs an error-level event ends with status error.

use crate::exporter::Exporter;
use crate::model::{LogRow, Row, SpanRow};
use crate::trace::{random_hex, TraceContext};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::{LookupSpan, Registry};
use tracing_subscriber::Layer;

/// Where finished rows go.
pub trait RowSink: Send + Sync + 'static {
    fn submit(&self, row: Row) -> bool;
}

impl RowSink for Exporter {
    fn submit(&self, row: Row) -> bool {
        Exporter::submit(self, row)
    }
}

impl<T: RowSink> RowSink for Arc<T> {
    fn submit(&self, row: Row) -> bool {
        (**self).submit(row)
    }
}

struct SpanData {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    sampled: bool,
    name: String,
    kind: i16,
    start: i64,
    attrs: Map<String, Value>,
    error: Option<String>,
}

#[derive(Default)]
struct Fields {
    message: Option<String>,
    map: Map<String, Value>,
}

impl Visit for Fields {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        let text = format!("{v:?}");
        if f.name() == "message" {
            self.message = Some(text);
        } else {
            self.map.insert(f.name().into(), Value::String(text));
        }
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        if f.name() == "message" {
            self.message = Some(v.into());
        } else {
            self.map.insert(f.name().into(), v.into());
        }
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.map.insert(f.name().into(), v.into());
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.map.insert(f.name().into(), v.into());
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.map.insert(f.name().into(), v.into());
    }
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.map.insert(
            f.name().into(),
            if v.is_finite() {
                json!(v)
            } else {
                Value::String(v.to_string())
            },
        );
    }
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The wall clock can step backward. A span never ends before it starts.
fn span_end(start: i64, now: i64) -> i64 {
    now.max(start)
}

fn kind_number(name: &str) -> i16 {
    match name {
        "internal" => 1,
        "server" => 2,
        "client" => 3,
        "producer" => 4,
        "consumer" => 5,
        _ => 1,
    }
}

fn field_text(value: Value) -> Option<String> {
    let text = value.as_str()?;
    Some(serde_json::from_str::<String>(text).unwrap_or_else(|_| text.to_string()))
}

/// OTLP severity numbers for the five `tracing` levels.
fn severity(level: &Level) -> (i16, &'static str) {
    match *level {
        Level::TRACE => (1, "TRACE"),
        Level::DEBUG => (5, "DEBUG"),
        Level::INFO => (9, "INFO"),
        Level::WARN => (13, "WARN"),
        Level::ERROR => (17, "ERROR"),
    }
}

pub struct TelemetryLayer<S: RowSink> {
    sink: S,
    resource: Value,
}

impl<S: RowSink> TelemetryLayer<S> {
    /// `tier` is `infra`, `app`, `client`, or `probe`. It becomes the `melt.tier` resource attribute on every row.
    pub fn new(sink: S, tier: &str, service: &str) -> Self {
        TelemetryLayer {
            sink,
            resource: json!({"melt.tier": tier, "service.name": service}),
        }
    }
}

/// The trace context of a span, for the response header and the database query tag.
/// `None` if the span is disabled, or no `TelemetryLayer` is installed on a `Registry`.
pub fn context_of(span: &tracing::Span) -> Option<TraceContext> {
    span.with_subscriber(|(id, dispatch)| {
        let registry = dispatch.downcast_ref::<Registry>()?;
        let data = registry.span(id)?;
        let ext = data.extensions();
        ext.get::<SpanData>().map(|d| TraceContext {
            trace_id: d.trace_id.clone(),
            span_id: d.span_id.clone(),
            sampled: d.sampled,
        })
    })
    .flatten()
}

impl<S, L> Layer<S> for TelemetryLayer<L>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    L: RowSink,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        let local_parent = span.parent().and_then(|p| {
            p.extensions()
                .get::<SpanData>()
                .map(|d| (d.trace_id.clone(), d.span_id.clone(), d.sampled))
        });
        let remote = fields
            .map
            .remove("traceparent")
            .and_then(field_text)
            .and_then(|v| TraceContext::parse(&v));
        let (trace_id, parent_span_id, sampled) = match (local_parent, remote) {
            (Some((t, s, sampled)), _) => (t, Some(s), sampled),
            (None, Some(r)) => (r.trace_id, Some(r.span_id), r.sampled),
            (None, None) => match random_hex(16) {
                Some(t) => (t, None, true),
                None => return,
            },
        };
        let Some(span_id) = random_hex(8) else { return };
        let kind = fields
            .map
            .remove("otel.kind")
            .and_then(field_text)
            .map(|v| kind_number(&v))
            .unwrap_or(1);
        span.extensions_mut().insert(SpanData {
            trace_id,
            span_id,
            parent_span_id,
            sampled,
            name: attrs.metadata().name().to_string(),
            kind,
            start: now_nanos(),
            attrs: fields.map,
            error: None,
        });
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = Fields::default();
        values.record(&mut fields);
        let remote = fields
            .map
            .remove("traceparent")
            .and_then(field_text)
            .and_then(|v| TraceContext::parse(&v));
        let kind = fields.map.remove("otel.kind").and_then(field_text);
        let is_root = span.parent().is_none();
        let mut ext = span.extensions_mut();
        if let Some(d) = ext.get_mut::<SpanData>() {
            if is_root && d.parent_span_id.is_none() {
                if let Some(remote) = remote {
                    d.trace_id = remote.trace_id;
                    d.parent_span_id = Some(remote.span_id);
                    d.sampled = remote.sampled;
                }
            }
            if let Some(kind) = kind {
                d.kind = kind_number(&kind);
            }
            d.attrs.extend(fields.map);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let level = event.metadata().level();
        let (number, text) = severity(level);
        let body = fields
            .message
            .unwrap_or_else(|| event.metadata().name().to_string());
        let (mut trace_id, mut span_id) = (None, None);
        if let Some(span) = ctx.event_span(event) {
            let mut ext = span.extensions_mut();
            if let Some(d) = ext.get_mut::<SpanData>() {
                trace_id = Some(d.trace_id.clone());
                span_id = Some(d.span_id.clone());
                if *level == Level::ERROR && d.error.is_none() {
                    d.error = Some(body.clone());
                }
            }
        }
        fields
            .map
            .insert("code.namespace".into(), event.metadata().target().into());
        self.sink.submit(Row::Log(LogRow {
            time_unix_nano: now_nanos(),
            severity_number: number,
            severity_text: text.into(),
            body,
            trace_id,
            span_id,
            attributes: Value::Object(fields.map),
            resource: self.resource.clone(),
        }));
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let Some(d) = span.extensions_mut().remove::<SpanData>() else {
            return;
        };
        let end = span_end(d.start, now_nanos());
        self.sink.submit(Row::Span(SpanRow {
            trace_id: d.trace_id,
            span_id: d.span_id,
            parent_span_id: d.parent_span_id,
            name: d.name,
            kind: d.kind,
            start_unix_nano: d.start,
            end_unix_nano: end,
            status_code: if d.error.is_some() { 2 } else { 0 },
            status_message: d.error,
            attributes: Value::Object(d.attrs),
            resource: self.resource.clone(),
            events: json!([]),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tracing::{error, info, info_span, warn};
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct Collect(Arc<Mutex<Vec<Row>>>);

    impl RowSink for Collect {
        fn submit(&self, row: Row) -> bool {
            self.0.lock().unwrap().push(row);
            true
        }
    }

    impl Collect {
        fn rows(&self) -> Vec<Row> {
            self.0.lock().unwrap().clone()
        }
        fn spans(&self) -> Vec<SpanRow> {
            self.rows()
                .into_iter()
                .filter_map(|r| if let Row::Span(s) = r { Some(s) } else { None })
                .collect()
        }
        fn logs(&self) -> Vec<LogRow> {
            self.rows()
                .into_iter()
                .filter_map(|r| if let Row::Log(l) = r { Some(l) } else { None })
                .collect()
        }
    }

    fn with_layer<T>(f: impl FnOnce() -> T) -> (T, Collect) {
        let sink = Collect::default();
        let sub = Registry::default().with(TelemetryLayer::new(sink.clone(), "app", "orders"));
        let out = tracing::subscriber::with_default(sub, f);
        (out, sink)
    }

    #[test]
    fn a_span_never_ends_before_it_starts() {
        assert_eq!(span_end(100, 50), 100);
        assert_eq!(span_end(100, 150), 150);
    }

    #[test]
    fn non_finite_float_fields_keep_their_meaning() {
        let (_, sink) = with_layer(|| {
            let span = info_span!(
                "measure",
                nan = f64::NAN,
                positive = f64::INFINITY,
                negative = f64::NEG_INFINITY,
                finite = 1.5f64
            );
            drop(span.enter());
        });
        let attrs = &sink.spans()[0].attributes;
        assert_eq!(attrs["nan"], "NaN");
        assert_eq!(attrs["positive"], "inf");
        assert_eq!(attrs["negative"], "-inf");
        assert_eq!(attrs["finite"], 1.5);
    }

    const REMOTE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn a_closed_span_becomes_one_valid_row_with_its_fields() {
        let (_, sink) = with_layer(|| {
            let s = info_span!("handle", route = "/orders", status = tracing::field::Empty);
            s.record("status", 200u64);
            let _g = s.enter();
        });
        let spans = sink.spans();
        assert_eq!(spans.len(), 1);
        let s = &spans[0];
        assert_eq!(s.name, "handle");
        assert_eq!(s.attributes["route"], "/orders");
        assert_eq!(s.attributes["status"], 200);
        assert_eq!(s.resource["melt.tier"], "app");
        assert_eq!(s.resource["service.name"], "orders");
        assert_eq!(s.status_code, 0);
        assert_eq!(s.parent_span_id, None);
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn a_child_span_joins_its_parents_trace() {
        let (_, sink) = with_layer(|| {
            let parent = info_span!("request");
            let _p = parent.enter();
            let child = info_span!("query");
            drop(child.enter());
        });
        let spans = sink.spans();
        let child = spans.iter().find(|s| s.name == "query").unwrap();
        let parent = spans.iter().find(|s| s.name == "request").unwrap();
        assert_eq!(child.trace_id, parent.trace_id);
        assert_eq!(
            child.parent_span_id.as_deref(),
            Some(parent.span_id.as_str())
        );
        assert_ne!(child.span_id, parent.span_id);
    }

    #[test]
    fn a_root_span_adopts_a_valid_traceparent_and_drops_an_invalid_one() {
        let (_, sink) = with_layer(|| {
            drop(info_span!("in", traceparent = REMOTE).enter());
            drop(info_span!("bad", traceparent = "garbage").enter());
        });
        let spans = sink.spans();
        let adopted = spans.iter().find(|s| s.name == "in").unwrap();
        assert_eq!(adopted.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(adopted.parent_span_id.as_deref(), Some("00f067aa0ba902b7"));
        assert!(adopted.attributes.get("traceparent").is_none());
        let bad = spans.iter().find(|s| s.name == "bad").unwrap();
        assert_ne!(bad.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(bad.parent_span_id, None);
    }

    #[test]
    fn a_local_parent_beats_a_header_on_a_child_span() {
        let (_, sink) = with_layer(|| {
            let parent = info_span!("request");
            let _p = parent.enter();
            drop(info_span!("inner", traceparent = REMOTE).enter());
        });
        let spans = sink.spans();
        let inner = spans.iter().find(|s| s.name == "inner").unwrap();
        let parent = spans.iter().find(|s| s.name == "request").unwrap();
        assert_eq!(inner.trace_id, parent.trace_id);
        assert_ne!(inner.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
    }

    #[test]
    fn events_become_logs_with_severity_and_the_span_ids() {
        let (_, sink) = with_layer(|| {
            let s = info_span!("work");
            let _g = s.enter();
            info!(user = "u1", "started");
            warn!("slow");
        });
        let logs = sink.logs();
        assert_eq!(logs.len(), 2);
        assert_eq!(
            (logs[0].severity_number, logs[0].severity_text.as_str()),
            (9, "INFO")
        );
        assert_eq!(logs[0].body, "started");
        assert_eq!(logs[0].attributes["user"], "u1");
        assert_eq!(logs[1].severity_number, 13);
        let span = &sink.spans()[0];
        assert_eq!(logs[0].trace_id.as_deref(), Some(span.trace_id.as_str()));
        assert_eq!(logs[0].span_id.as_deref(), Some(span.span_id.as_str()));
        for l in &logs {
            assert_eq!(l.validate(), Ok(()));
        }
    }

    #[test]
    fn an_event_outside_any_span_is_a_log_without_ids() {
        let (_, sink) = with_layer(|| info!("boot"));
        let l = &sink.logs()[0];
        assert_eq!((l.trace_id.clone(), l.span_id.clone()), (None, None));
        assert_eq!(l.validate(), Ok(()));
    }

    #[test]
    fn an_error_event_marks_its_span_failed_and_a_warning_does_not() {
        let (_, sink) = with_layer(|| {
            {
                let s = info_span!("ok");
                let _g = s.enter();
                warn!("careful");
            }
            {
                let s = info_span!("bad");
                let _g = s.enter();
                error!("disk full");
                error!("second");
            }
        });
        let spans = sink.spans();
        let ok = spans.iter().find(|s| s.name == "ok").unwrap();
        let bad = spans.iter().find(|s| s.name == "bad").unwrap();
        assert_eq!(ok.status_code, 0);
        assert_eq!(bad.status_code, 2);
        assert_eq!(bad.status_message.as_deref(), Some("disk full"));
    }

    #[test]
    fn otel_kind_sets_the_span_kind() {
        let (_, sink) = with_layer(|| {
            drop(info_span!("srv", otel.kind = "server").enter());
            drop(info_span!("cli", otel.kind = "client").enter());
            drop(info_span!("plain").enter());
        });
        let kind = |n: &str| sink.spans().iter().find(|s| s.name == n).unwrap().kind;
        assert_eq!((kind("srv"), kind("cli"), kind("plain")), (2, 3, 1));
    }

    #[test]
    fn the_context_of_a_span_gives_the_header_and_query_tag() {
        let ((header, tagged), sink) = with_layer(|| {
            let s = info_span!("request", traceparent = REMOTE);
            let ctx = context_of(&s).unwrap();
            (ctx.to_header(), ctx.tag_query("SELECT 1"))
        });
        let span = &sink.spans()[0];
        assert_eq!(header, format!("00-{}-{}-01", span.trace_id, span.span_id));
        assert!(tagged.contains(&header));
        assert!(header.contains("4bf92f3577b34da6a3ce929d0e0e4736"));
        // Without a layer there is no context.
        assert_eq!(context_of(&tracing::Span::none()), None);
    }

    #[test]
    fn an_unsampled_remote_parent_stays_unsampled_in_child_context() {
        const UNSAMPLED: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00";
        let ((root, child), _) = with_layer(|| {
            let root = info_span!("root", traceparent = UNSAMPLED);
            let _entered = root.enter();
            let child = info_span!("child");
            (
                context_of(&root).unwrap().to_header(),
                context_of(&child).unwrap().to_header(),
            )
        });
        assert!(root.ends_with("-00"));
        assert!(child.ends_with("-00"));
    }

    #[test]
    fn late_traceparent_and_debug_kind_update_span_context() {
        let ((header, kind), sink) = with_layer(|| {
            let span = info_span!(
                "late",
                traceparent = tracing::field::Empty,
                otel.kind = tracing::field::Empty
            );
            span.record("traceparent", REMOTE);
            span.record("otel.kind", tracing::field::debug("client"));
            let header = context_of(&span).unwrap().to_header();
            drop(span);
            (header, 3)
        });
        assert!(header.contains("4bf92f3577b34da6a3ce929d0e0e4736"));
        assert_eq!(sink.spans()[0].kind, kind);
    }

    #[test]
    fn a_span_that_never_closes_writes_nothing_and_ids_are_never_reused() {
        let (_, sink) = with_layer(|| {
            for _ in 0..50 {
                drop(info_span!("x").enter());
            }
            std::mem::forget(info_span!("leaked"));
        });
        let spans = sink.spans();
        assert_eq!(spans.len(), 50);
        let ids: std::collections::HashSet<_> = spans.iter().map(|s| s.span_id.clone()).collect();
        assert_eq!(ids.len(), 50);
    }
}
