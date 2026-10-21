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
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anomaly::conventions::{self as conv, Resource};
use anomaly::exporter::Exporter;
use anomaly::model::{MetricRow, Row, SpanRow};
use anomaly::scrub::{scrub_row, REDACTED};
use anomaly::trace::TraceContext;
use serde_json::json;

use crate::usage::{Sampler, Usage};

/// How often a running container's cgroup is sampled unless [`TelemetryConfig::with_sample_interval`] says.
pub const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);

/// Where finished spans go. `emit` must return quickly and must not fail the caller.
pub trait SpanSink: Send + Sync {
    fn emit(&self, span: SpanRow);

    /// Where the usage samples of a running container go. A sink that keeps no metrics ignores them.
    fn emit_metric(&self, _metric: MetricRow) {}
}

impl SpanSink for Exporter {
    fn emit(&self, span: SpanRow) {
        self.submit(Row::Span(span));
    }

    fn emit_metric(&self, metric: MetricRow) {
        self.submit(Row::Metric(metric));
    }
}

/// Who the spans belong to, and where they go.
#[derive(Clone)]
pub struct TelemetryConfig {
    pub sink: Arc<dyn SpanSink>,
    pub tenant: String,
    pub project: String,
    /// The resource attributes of every span: service, version, instance, commit, deployment and host.
    pub resource: Resource,
    /// When set, every span of this runtime joins this trace as a child of this span, so a caller that already
    /// traces a deploy sees the runtime's steps inside it. When unset, each operation starts its own trace.
    pub parent: Option<TraceContext>,
    /// How often the cgroup of each running container is read into metrics. Zero turns sampling off.
    pub sample_interval: Duration,
}

impl TelemetryConfig {
    pub fn new(sink: Arc<dyn SpanSink>, tenant: &str, project: &str) -> TelemetryConfig {
        TelemetryConfig {
            sink,
            tenant: tenant.to_string(),
            project: project.to_string(),
            resource: Resource::new("melt-runtime", env!("CARGO_PKG_VERSION"), tenant, project)
                .with_tier("infra"),
            parent: None,
            sample_interval: DEFAULT_SAMPLE_INTERVAL,
        }
    }

    /// Sample each running container every `interval`. Zero turns the metrics off. The spans stay.
    pub fn with_sample_interval(mut self, interval: Duration) -> TelemetryConfig {
        self.sample_interval = interval;
        self
    }

    /// Name the deployment these spans belong to, as `deployment.id`.
    pub fn with_deployment(mut self, id: &str) -> TelemetryConfig {
        self.resource = self.resource.with_deployment(id);
        self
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

/// Hand one metric point to the sink. A sink that panics is caught. Never fails.
pub(crate) fn emit_metric(cfg: &TelemetryConfig, metric: MetricRow) {
    let sink = cfg.sink.clone();
    let _ = catch_unwind(AssertUnwindSafe(move || sink.emit_metric(metric)));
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

    /// Sample the cgroup of a running container until the returned sampler is dropped. `None` when telemetry is
    /// off, sampling is off, or the container has no cgroup.
    pub(crate) fn sampler(
        &self,
        cgroup: &Path,
        service: &str,
        container: &str,
        start: Option<&TraceContext>,
    ) -> Option<Sampler> {
        let cfg = self.cfg.as_ref()?;
        if cfg.sample_interval.is_zero() || cgroup.as_os_str().is_empty() {
            return None;
        }
        Some(Sampler::start(
            cfg,
            cgroup.to_path_buf(),
            service,
            container,
            start,
        ))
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
            container: None,
            digest: None,
            usage: None,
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
    container: Option<String>,
    digest: Option<String>,
    usage: Option<Usage>,
    secrets: Vec<String>,
}

impl Span<'_> {
    pub(crate) fn service(mut self, name: &str) -> Self {
        self.service = Some(name.to_string());
        self
    }

    /// The id of the container this span acts on, when it is known.
    pub(crate) fn container(mut self, id: &str) -> Self {
        self.container = Some(id.to_string());
        self
    }

    pub(crate) fn digest(mut self, digest: &impl ToString) -> Self {
        self.digest = Some(digest.to_string());
        self
    }

    /// The usage of the container this span stopped, read from its cgroup just before the cgroup went away.
    pub(crate) fn set_usage(&mut self, usage: Option<Usage>) {
        self.usage = usage;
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

    /// End the span. `error` is the failure as its type name and text, or `None` for success. `function` is
    /// `anomaly::code_function!()` at the call site. The file and line are the caller's. Never fails, never panics.
    #[track_caller]
    pub(crate) fn finish(self, error: Option<(&str, &str)>, function: &str) {
        let (Some(cfg), Some(ctx)) = (&self.tel.cfg, &self.ctx) else {
            return;
        };
        let error = error.map(|(kind, text)| {
            let mut m = text.to_string();
            for secret in &self.secrets {
                m = m.replace(secret.as_str(), REDACTED);
            }
            (kind, m)
        });
        let message = error.as_ref().map(|(_, m)| m.clone());
        let failed = error.is_some();
        let mut attributes = json!({
            "melt.tenant": cfg.tenant,
            "melt.project": cfg.project,
            "melt.step": self.name,
            "melt.result": if failed { "error" } else { "ok" },
        });
        if let Some(s) = &self.service {
            attributes["melt.service"] = json!(s);
            attributes[conv::CONTAINER_NAME] = json!(s);
        }
        if let Some(c) = &self.container {
            attributes[conv::CONTAINER_ID] = json!(c);
        }
        if let Some((kind, text)) = &error {
            if let Some(map) = attributes.as_object_mut() {
                // The runtime acts for the system, never for an end user.
                map.extend(cfg.resource.error_dimensions(None));
                map.extend(conv::exception(function, kind, text));
            }
        }
        if let Some(u) = &self.usage {
            u.add_to(&mut attributes);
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
            status_code: if failed { 2 } else { 1 },
            status_message: message,
            attributes,
            resource: cfg.resource.to_json(),
            events: json!([]),
        };
        let Row::Span(row) = scrub_row(&Row::Span(row)) else {
            return;
        };
        let sink = cfg.sink.clone();
        let _ = catch_unwind(AssertUnwindSafe(move || sink.emit(row)));
    }

    /// End the span with the outcome of `r`, and hand `r` back. `function` is `anomaly::code_function!()`.
    #[track_caller]
    pub(crate) fn end<T, E: ToString>(self, r: Result<T, E>, function: &str) -> Result<T, E> {
        let text = r.as_ref().err().map(ToString::to_string);
        self.finish(
            text.as_deref().map(|t| (std::any::type_name::<E>(), t)),
            function,
        );
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anomaly::conventions::{check_span, report};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<SpanRow>>);

    impl SpanSink for Collect {
        fn emit(&self, span: SpanRow) {
            self.0.lock().unwrap().push(span);
        }
    }

    fn rows(f: impl FnOnce(&Telemetry)) -> Vec<SpanRow> {
        let sink = Arc::new(Collect::default());
        let tel = Telemetry::new(
            TelemetryConfig::new(sink.clone(), "acme", "shop").with_deployment("d-1"),
        );
        f(&tel);
        let rows = std::mem::take(&mut *sink.0.lock().unwrap());
        rows
    }

    #[test]
    fn an_ok_span_and_a_failing_span_follow_the_conventions() {
        let rows = rows(|t| {
            let _ = t
                .span("start", None)
                .service("web")
                .digest(&"sha256:abc")
                .end(Ok::<_, String>(()), anomaly::code_function!());
            let _ = t
                .span("stop", None)
                .service("web")
                .container("web-1")
                .redact(&[("TOKEN".into(), "hunter2hunter2".into())])
                .end(
                    Err::<(), _>("stop failed, TOKEN=hunter2hunter2".to_string()),
                    anomaly::code_function!(),
                );
        });
        assert_eq!(rows.len(), 2);
        for r in &rows {
            assert!(check_span(r).is_empty(), "{}", report(&check_span(r)));
        }
        let failed = &rows[1];
        assert_eq!(failed.status_code, 2);
        assert_eq!(failed.attributes["exception.type"], "alloc::string::String");
        assert_eq!(failed.attributes["container.id"], "web-1");
        assert_eq!(failed.attributes["enduser.pseudo.id"], "system");
        assert_eq!(failed.resource["deployment.id"], "d-1");
        assert!(failed.attributes["code.file.path"]
            .as_str()
            .unwrap()
            .ends_with("telemetry.rs"));
        assert!(!failed.attributes["exception.message"]
            .as_str()
            .unwrap()
            .contains("hunter2"));
    }

    #[test]
    fn a_failing_span_without_its_code_line_fails_the_check() {
        // The defeat run: take the line out of the error path and the conformance check names it.
        let mut rows = rows(|t| {
            let _ = t
                .span("pull", None)
                .end(Err::<(), _>("boom".to_string()), anomaly::code_function!());
        });
        let row = &mut rows[0];
        assert!(check_span(row).is_empty());
        row.attributes
            .as_object_mut()
            .unwrap()
            .remove(conv::CODE_LINE_NUMBER);
        let problems = check_span(row);
        assert_eq!(problems.len(), 1, "{}", report(&problems));
        assert_eq!(problems[0].key, conv::CODE_LINE_NUMBER);
    }
}
