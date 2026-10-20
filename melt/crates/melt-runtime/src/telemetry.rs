//! One span per lifecycle step of a workload: pull, unpack, start, healthy, stop, restart, rollback (and the
//! `deploy` that parents the steps of a plain deploy). Design: `docs/design/telemetry.md`, section The runtime.
//!
//! `melt-telemetry` links this crate, so this crate cannot link `melt-telemetry`. It links `anomaly` for the span
//! row, the W3C trace context, and the scrubber, and owns the seam [`SpanSink`]. The caller wires an anomaly
//! [`anomaly::exporter::Exporter`] (which implements it) or any other sink.
//!
//! Telemetry never fails or slows a deploy. A sink that panics is caught. A sink that blocks is the sink's fault:
//! the anomaly exporter only queues. A runtime with no telemetry configured emits nothing and adds no variable.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anomaly::exporter::Exporter;
use anomaly::model::{Row, SpanRow, TENANT_KEY};
use anomaly::scrub::{scrub_row, REDACTED};
use anomaly::trace::TraceContext;
use serde_json::json;

/// Where finished spans go. `emit` must return quickly and must not fail the caller.
pub trait SpanSink: Send + Sync {
    fn emit(&self, span: SpanRow);
}

impl SpanSink for Exporter {
    fn emit(&self, span: SpanRow) {
        self.submit(Row::Span(span));
    }
}

/// Who the spans belong to, and where they go.
#[derive(Clone)]
pub struct TelemetryConfig {
    pub sink: Arc<dyn SpanSink>,
    pub tenant: String,
    pub project: String,
    /// When set, every span of this runtime joins this trace as a child of this span, so a caller that already
    /// traces a deploy sees the runtime's steps inside it. When unset, each operation starts its own trace.
    pub parent: Option<TraceContext>,
}

impl TelemetryConfig {
    pub fn new(sink: Arc<dyn SpanSink>, tenant: &str, project: &str) -> TelemetryConfig {
        TelemetryConfig {
            sink,
            tenant: tenant.to_string(),
            project: project.to_string(),
            parent: None,
        }
    }

    pub fn with_parent(mut self, parent: TraceContext) -> TelemetryConfig {
        self.parent = Some(parent);
        self
    }
}

#[derive(Default)]
pub(crate) struct Telemetry {
    cfg: Option<TelemetryConfig>,
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

impl Telemetry {
    pub(crate) fn new(cfg: TelemetryConfig) -> Telemetry {
        Telemetry { cfg: Some(cfg) }
    }

    /// Begin a span. Its parent is `parent`, else the configured one, else it is the root of a new trace.
    pub(crate) fn span(&self, name: &'static str, parent: Option<&TraceContext>) -> Span<'_> {
        let mut span = Span {
            tel: self,
            name,
            ctx: None,
            parent: None,
            start: now_nanos(),
            service: None,
            digest: None,
            secrets: Vec::new(),
        };
        let Some(cfg) = &self.cfg else { return span };
        match parent.or(cfg.parent.as_ref()) {
            Some(p) => {
                span.parent = Some(p.span_id.clone());
                span.ctx = p.child();
            }
            None => span.ctx = TraceContext::fresh(),
        }
        span
    }
}

pub(crate) struct Span<'a> {
    tel: &'a Telemetry,
    name: &'static str,
    ctx: Option<TraceContext>,
    parent: Option<String>,
    start: i64,
    service: Option<String>,
    digest: Option<String>,
    secrets: Vec<String>,
}

impl Span<'_> {
    pub(crate) fn service(mut self, name: &str) -> Self {
        self.service = Some(name.to_string());
        self
    }

    pub(crate) fn digest(mut self, digest: &impl ToString) -> Self {
        self.digest = Some(digest.to_string());
        self
    }

    pub(crate) fn set_digest(&mut self, digest: &impl ToString) {
        self.digest = Some(digest.to_string());
    }

    /// Environment values to remove from any text this span carries. A value shorter than four characters, or all
    /// digits, is not a secret worth the damage it would do to the text around it.
    pub(crate) fn redact(mut self, env: &[(String, String)]) -> Self {
        self.set_redact(env);
        self
    }

    pub(crate) fn set_redact(&mut self, env: &[(String, String)]) {
        self.secrets = env
            .iter()
            .map(|(_, v)| v.clone())
            .filter(|v| v.len() >= 4 && !v.bytes().all(|b| b.is_ascii_digit()))
            .collect();
    }

    /// This span's context, or `None` when telemetry is off. Its span id is what a child names as its parent.
    pub(crate) fn ctx(&self) -> Option<&TraceContext> {
        self.ctx.as_ref()
    }

    /// The `TRACEPARENT` value a workload started by this span gets.
    pub(crate) fn traceparent(&self) -> Option<String> {
        self.ctx.as_ref().map(TraceContext::to_header)
    }

    /// End the span. `error` is the failure text, or `None` for success. Never fails, never panics.
    pub(crate) fn finish(self, error: Option<&str>) {
        let (Some(cfg), Some(ctx)) = (&self.tel.cfg, &self.ctx) else {
            return;
        };
        let mut message = error.map(str::to_string);
        if let Some(m) = &mut message {
            for secret in &self.secrets {
                *m = m.replace(secret.as_str(), REDACTED);
            }
        }
        let mut attributes = json!({
            "melt.tenant": cfg.tenant,
            "melt.project": cfg.project,
            "melt.step": self.name,
            "melt.result": if error.is_none() { "ok" } else { "error" },
        });
        if let Some(s) = &self.service {
            attributes["melt.service"] = json!(s);
        }
        if let Some(d) = &self.digest {
            attributes["melt.image.digest"] = json!(d);
        }
        let row = SpanRow {
            trace_id: ctx.trace_id.clone(),
            span_id: ctx.span_id.clone(),
            parent_span_id: self.parent.clone(),
            name: format!("melt.runtime.{}", self.name),
            kind: 1,
            start_unix_nano: self.start,
            end_unix_nano: now_nanos().max(self.start),
            status_code: if error.is_none() { 1 } else { 2 },
            status_message: message,
            attributes,
            resource: json!({
                TENANT_KEY: cfg.tenant,
                "service.name": "melt-runtime",
                "melt.tier": "infra",
            }),
            events: json!([]),
        };
        let Row::Span(row) = scrub_row(&Row::Span(row)) else {
            return;
        };
        let sink = cfg.sink.clone();
        let _ = catch_unwind(AssertUnwindSafe(move || sink.emit(row)));
    }

    /// End the span with the outcome of `r`, and hand `r` back.
    pub(crate) fn end<T, E: ToString>(self, r: Result<T, E>) -> Result<T, E> {
        self.finish(r.as_ref().err().map(ToString::to_string).as_deref());
        r
    }
}
