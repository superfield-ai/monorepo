// telemetry.rs — one OTLP span per job step: fork, exec, diff, discard.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 4, "Trace context"
//     row of the job contract
//   - melt/docs/design/telemetry-conventions.md (the attribute registry)
//
// The caller passes a W3C `traceparent`. Each step becomes a child span of
// it, carrying the run id, the boundary key (tenant plus repository, OD-1),
// and the exit code. The exec span also carries what the job cgroup counted.
// The job's own environment gets `TRACEPARENT` with the exec span as parent,
// so spans the job emits nest under it. Nothing else is inherited.
//
// Human logs stay on `tracing`. Rows go through anomaly's exporter and are
// scrubbed with anomaly's scrub, after every lease value is cut out by exact
// match. A telemetry failure never fails a job: the exporter drops rows it
// cannot deliver, and every function here returns the job's own result.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anomaly::conventions as conv;
use anomaly::exporter::{Exporter, ExporterConfig, Sink};
use anomaly::model::{Row, SpanRow};
use anomaly::otlp::{OtlpHttp, OtlpHttpConfig};
use anomaly::scrub::{scrub_row, scrub_str};
use anomaly::trace::{random_hex, TraceContext};
use anyhow::Result;
use serde_json::{json, Map, Value};

// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: library code importing `exec`; a delete or
// feature flag of that module (lib.rs marker) forces this import and its uses to change.
use crate::exec::{self, ExecOptions, Outcome};

/// The one variable a job inherits from fastenv. The caller passes it too.
pub const TRACEPARENT: &str = "TRACEPARENT";

/// Where a caller started from: fastenv's own environment, for the CLI.
pub const ENV_OTLP_ENDPOINT: &str = "FASTENV_OTLP_ENDPOINT";
pub const ENV_RUN_ID: &str = "FASTENV_RUN_ID";
pub const ENV_TENANT: &str = "FASTENV_TENANT";
pub const ENV_REPOSITORY: &str = "FASTENV_REPOSITORY";

/// Span attributes fastenv adds to the registry.
pub const RUN_ID: &str = "fastenv.run.id";
pub const BOUNDARY_KEY: &str = "fastenv.boundary.key";
pub const STEP: &str = "fastenv.step";
pub const EXIT_CODE: &str = "process.exit.code";

const PLACEHOLDER: &str = "[redacted]";

/// The four steps of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Fork,
    Exec,
    Diff,
    Discard,
}

impl Step {
    pub fn name(self) -> &'static str {
        match self {
            Step::Fork => "fork",
            Step::Exec => "exec",
            Step::Diff => "diff",
            Step::Discard => "discard",
        }
    }

    fn span_name(self) -> String {
        format!("fastenv.job.{}", self.name())
    }
}

/// The trace a job belongs to: the caller's context, the run, and the boundary.
#[derive(Debug, Clone)]
pub struct JobTrace {
    context: TraceContext,
    exec_span_id: String,
    pub run_id: String,
    pub tenant: String,
    pub repository: String,
    resource: Value,
}

impl JobTrace {
    /// `None` when `traceparent` is malformed or a name is empty. A job without
    /// a trace still runs, so the caller sees no error.
    pub fn new(traceparent: &str, run_id: &str, tenant: &str, repository: &str) -> Option<Self> {
        let context = TraceContext::parse(traceparent)?;
        if [run_id, tenant, repository].iter().any(|s| s.is_empty()) {
            return None;
        }
        let resource =
            conv::Resource::new("fastenv", env!("CARGO_PKG_VERSION"), tenant, repository)
                .with_container(run_id, &format!("fastenv-{run_id}"))
                .to_json();
        Some(JobTrace {
            context,
            exec_span_id: random_hex(8)?,
            run_id: run_id.to_owned(),
            tenant: tenant.to_owned(),
            repository: repository.to_owned(),
            resource,
        })
    }

    /// From fastenv's own environment: `TRACEPARENT`, `FASTENV_RUN_ID`,
    /// `FASTENV_TENANT`, `FASTENV_REPOSITORY`.
    pub fn from_env() -> Option<Self> {
        let get = |k: &str| std::env::var(k).unwrap_or_default();
        JobTrace::new(
            &get(TRACEPARENT),
            &get(ENV_RUN_ID),
            &get(ENV_TENANT),
            &get(ENV_REPOSITORY),
        )
    }

    pub fn trace_id(&self) -> &str {
        &self.context.trace_id
    }

    /// The span id the exec span will carry.
    pub fn exec_span_id(&self) -> &str {
        &self.exec_span_id
    }

    /// The boundary key of OD-1: tenant plus repository.
    pub fn boundary_key(&self) -> String {
        format!("{}/{}", self.tenant, self.repository)
    }

    /// The value the job sees as `TRACEPARENT`: the same trace, the exec span
    /// as parent.
    pub fn job_traceparent(&self) -> String {
        TraceContext {
            span_id: self.exec_span_id.clone(),
            ..self.context.clone()
        }
        .to_header()
    }
}

/// What the job cgroup counted. `None` means the file was not readable and is
/// named in `missing`. It never means zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CgroupUsage {
    pub cpu_usec: Option<u64>,
    pub memory_peak_bytes: Option<u64>,
    pub oom_kills: Option<u64>,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
    pub pids_peak: Option<u64>,
    pub missing: Vec<&'static str>,
}

fn keyed(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        if it.next()? == key {
            it.next()?.parse().ok()
        } else {
            None
        }
    })
}

fn io_totals(text: &str) -> (u64, u64) {
    let (mut r, mut w) = (0u64, 0u64);
    for field in text.lines().flat_map(str::split_whitespace) {
        if let Some(v) = field.strip_prefix("rbytes=") {
            r = r.saturating_add(v.parse().unwrap_or(0));
        } else if let Some(v) = field.strip_prefix("wbytes=") {
            w = w.saturating_add(v.parse().unwrap_or(0));
        }
    }
    (r, w)
}

impl CgroupUsage {
    /// Read `cpu.stat`, `memory.peak`, `memory.events`, `io.stat` and
    /// `pids.peak` under the job cgroup `dir`.
    pub fn read(dir: &Path) -> CgroupUsage {
        let mut u = CgroupUsage::default();
        let file = |name: &'static str, missing: &mut Vec<&'static str>| {
            let text = std::fs::read_to_string(dir.join(name)).ok();
            if text.is_none() {
                missing.push(name);
            }
            text
        };
        u.cpu_usec = file("cpu.stat", &mut u.missing).and_then(|t| keyed(&t, "usage_usec"));
        u.memory_peak_bytes =
            file("memory.peak", &mut u.missing).and_then(|t| t.trim().parse().ok());
        u.oom_kills = file("memory.events", &mut u.missing).and_then(|t| keyed(&t, "oom_kill"));
        if let Some(t) = file("io.stat", &mut u.missing) {
            let (r, w) = io_totals(&t);
            u.io_read_bytes = Some(r);
            u.io_write_bytes = Some(w);
        }
        u.pids_peak = file("pids.peak", &mut u.missing).and_then(|t| t.trim().parse().ok());
        u
    }

    pub(crate) fn put(&self, attrs: &mut Map<String, Value>) {
        for (key, v) in [
            (conv::CONTAINER_CPU_USAGE_USEC, self.cpu_usec),
            (conv::CONTAINER_MEMORY_PEAK_BYTES, self.memory_peak_bytes),
            (conv::CONTAINER_MEMORY_OOM_KILLS, self.oom_kills),
            (conv::CONTAINER_IO_READ_BYTES, self.io_read_bytes),
            (conv::CONTAINER_IO_WRITE_BYTES, self.io_write_bytes),
            (conv::CONTAINER_PIDS_PEAK, self.pids_peak),
        ] {
            if let Some(n) = v {
                attrs.insert(key.into(), json!(n));
            }
        }
        if !self.missing.is_empty() {
            attrs.insert(conv::CONTAINER_USAGE_MISSING.into(), json!(self.missing));
        }
    }
}

/// How fastenv reaches a sink. Holds no job state.
pub struct Telemetry {
    exporter: Exporter,
}

impl Telemetry {
    /// Accepts and discards every span.
    pub fn disabled() -> Telemetry {
        Telemetry {
            exporter: Exporter::disabled(),
        }
    }

    pub fn with_sink(sink: impl Sink) -> Telemetry {
        Telemetry {
            exporter: Exporter::start_with(
                sink,
                ExporterConfig {
                    interval: Duration::from_secs(1),
                    ..ExporterConfig::default()
                },
            ),
        }
    }

    /// An OTLP/HTTP collector. A bad endpoint disables telemetry and logs once.
    pub fn otlp(endpoint: &str) -> Telemetry {
        match OtlpHttp::new(OtlpHttpConfig::new(endpoint)) {
            Ok(sink) => Telemetry::with_sink(sink),
            Err(e) => {
                tracing::warn!(error = %e, "telemetry disabled: the OTLP endpoint is unusable");
                Telemetry::disabled()
            }
        }
    }

    /// `FASTENV_OTLP_ENDPOINT`, or disabled when unset.
    pub fn from_env() -> Telemetry {
        match std::env::var(ENV_OTLP_ENDPOINT) {
            Ok(e) if !e.is_empty() => Telemetry::otlp(&e),
            _ => Telemetry::disabled(),
        }
    }

    /// Wait up to `wait` for queued spans to leave. A short process calls this
    /// before it exits. The answer is advisory.
    pub fn flush(&self, wait: Duration) -> bool {
        self.exporter.flush(wait)
    }

    fn emit(&self, job: &JobTrace, rec: StepRecord<'_>) {
        if !job.context.sampled {
            return;
        }
        if let Some(row) = build_span(job, &rec) {
            self.exporter.submit(Row::Span(row));
        }
    }
}

struct StepRecord<'a> {
    step: Step,
    start: i64,
    end: i64,
    exit_code: i32,
    error: Option<String>,
    usage: Option<&'a CgroupUsage>,
    secrets: &'a [String],
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Every lease value, cut out by exact match, before the pattern scrub runs.
fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        out = out.replace(s.as_str(), PLACEHOLDER);
    }
    scrub_str(&out)
}

fn build_span(job: &JobTrace, rec: &StepRecord<'_>) -> Option<SpanRow> {
    let mut attrs = Map::new();
    attrs.insert(RUN_ID.into(), json!(job.run_id));
    attrs.insert(BOUNDARY_KEY.into(), json!(job.boundary_key()));
    attrs.insert(STEP.into(), json!(rec.step.name()));
    attrs.insert(EXIT_CODE.into(), json!(rec.exit_code));
    if let Some(u) = rec.usage {
        u.put(&mut attrs);
    }
    let failed = rec.exit_code != 0 || rec.error.is_some();
    let mut status_message = None;
    if failed {
        let message = redact(
            rec.error
                .as_deref()
                .unwrap_or(&format!("exit code {}", rec.exit_code)),
            rec.secrets,
        );
        let kind = if rec.error.is_some() {
            "JobStepError"
        } else {
            "NonZeroExit"
        };
        attrs.extend(conv::exception(anomaly::code_function!(), kind, &message));
        attrs.insert(conv::ENDUSER_PSEUDO_ID.into(), json!(conv::SYSTEM));
        status_message = Some(message);
    }
    let span_id = match rec.step {
        Step::Exec => job.exec_span_id.clone(),
        _ => random_hex(8)?,
    };
    let row = SpanRow {
        trace_id: job.context.trace_id.clone(),
        span_id,
        parent_span_id: Some(job.context.span_id.clone()),
        name: rec.step.span_name(),
        kind: 1,
        start_unix_nano: rec.start,
        end_unix_nano: rec.end.max(rec.start),
        status_code: if failed { 2 } else { 1 },
        status_message,
        attributes: Value::Object(attrs),
        resource: job.resource.clone(),
        events: json!([]),
    };
    match scrub_row(&Row::Span(row)) {
        Row::Span(s) => Some(s),
        _ => None,
    }
}

/// Run `f` as `step`, emit its span, and return `f`'s own result.
pub fn traced<T>(
    tel: &Telemetry,
    job: Option<&JobTrace>,
    step: Step,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let Some(job) = job else { return f() };
    let start = now_nanos();
    let result = f();
    let (exit_code, error) = match &result {
        Ok(_) => (0, None),
        Err(e) => (1, Some(format!("{e:#}"))),
    };
    tel.emit(
        job,
        StepRecord {
            step,
            start,
            end: now_nanos(),
            exit_code,
            error,
            usage: None,
            secrets: &[],
        },
    );
    result
}

/// Run an exec and emit its span. `opts.trace` supplies the trace. Without it
/// this is `exec::run_exec_outcome`.
pub fn exec_traced(
    tel: &Telemetry,
    fork_id: &str,
    command: &[String],
    root: &Path,
    opts: &ExecOptions,
) -> Result<Outcome> {
    let Some(job) = opts.trace.as_ref() else {
        return exec::run_exec_outcome(fork_id, command, root, opts);
    };
    let start = now_nanos();
    let result = exec::run_exec_outcome(fork_id, command, root, opts);
    let secrets: Vec<String> = opts
        .secret_leases
        .iter()
        .map(|l| l.secret_value.clone())
        .collect();
    record_exec(tel, job, start, &result, &secrets);
    result
}

fn record_exec(
    tel: &Telemetry,
    job: &JobTrace,
    start: i64,
    result: &Result<Outcome>,
    secrets: &[String],
) {
    let (exit_code, error, usage) = match result {
        Ok(o) => (
            o.exit_code,
            o.stopped.as_ref().map(|r| r.to_string()),
            o.usage.as_ref(),
        ),
        Err(e) => (1, Some(format!("{e:#}")), None),
    };
    tel.emit(
        job,
        StepRecord {
            step: Step::Exec,
            start,
            end: now_nanos(),
            exit_code,
            error,
            usage,
            secrets,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use anomaly::exporter::Delivery;
    use std::sync::{Arc, Mutex};

    const TP: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    const SECRET: &str = "zq9-not-a-pattern-secret";

    #[derive(Clone, Default)]
    struct Keep(Arc<Mutex<Vec<SpanRow>>>);

    impl Sink for Keep {
        fn write(&self, rows: Vec<Row>) -> Delivery {
            for r in rows {
                if let Row::Span(s) = r {
                    self.0.lock().unwrap().push(s);
                }
            }
            Delivery::default()
        }
    }

    struct Broken;

    impl Sink for Broken {
        fn write(&self, rows: Vec<Row>) -> Delivery {
            Delivery::failed(rows, "collector is down")
        }
    }

    fn job() -> JobTrace {
        JobTrace::new(TP, "run-7", "acme", "widgets").unwrap()
    }

    fn collect(keep: &Keep, tel: &Telemetry) -> Vec<SpanRow> {
        assert!(tel.flush(Duration::from_secs(5)));
        keep.0.lock().unwrap().clone()
    }

    fn usage_dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let w = |n: &str, t: &str| std::fs::write(d.path().join(n), t).unwrap();
        w("cpu.stat", "usage_usec 1234\nuser_usec 1000\n");
        w("memory.peak", "4096\n");
        w("memory.events", "low 0\noom 1\noom_kill 2\n");
        w(
            "io.stat",
            "8:0 rbytes=100 wbytes=50\n8:16 rbytes=1 wbytes=2\n",
        );
        w("pids.peak", "7\n");
        d
    }

    #[test]
    fn usage_is_read_from_the_cgroup_files() {
        let d = usage_dir();
        let u = CgroupUsage::read(d.path());
        assert_eq!(u.cpu_usec, Some(1234));
        assert_eq!(u.memory_peak_bytes, Some(4096));
        assert_eq!(u.oom_kills, Some(2));
        assert_eq!((u.io_read_bytes, u.io_write_bytes), (Some(101), Some(52)));
        assert_eq!(u.pids_peak, Some(7));
        assert!(u.missing.is_empty());
    }

    #[test]
    fn an_unreadable_file_is_named_and_never_zero() {
        let d = usage_dir();
        std::fs::remove_file(d.path().join("pids.peak")).unwrap();
        let u = CgroupUsage::read(d.path());
        assert_eq!(u.pids_peak, None);
        assert_eq!(u.missing, vec!["pids.peak"]);
    }

    #[test]
    fn a_bad_traceparent_or_empty_name_gives_no_trace() {
        assert!(JobTrace::new("nope", "r", "t", "x").is_none());
        assert!(JobTrace::new(TP, "r", "", "x").is_none());
    }

    #[test]
    fn the_job_traceparent_names_the_exec_span() {
        let j = job();
        let ctx = TraceContext::parse(&j.job_traceparent()).unwrap();
        assert_eq!(ctx.trace_id, j.trace_id());
        assert_eq!(ctx.span_id, j.exec_span_id());
        assert_eq!(j.boundary_key(), "acme/widgets");
    }

    #[test]
    fn each_step_emits_one_conforming_span() {
        let keep = Keep::default();
        let tel = Telemetry::with_sink(keep.clone());
        let j = job();
        traced(&tel, Some(&j), Step::Fork, || Ok(())).unwrap();
        traced(&tel, Some(&j), Step::Diff, || Ok(())).unwrap();
        traced(&tel, Some(&j), Step::Discard, || -> Result<()> {
            anyhow::bail!("no such fork")
        })
        .unwrap_err();
        let d = usage_dir();
        let out = Outcome {
            exit_code: 0,
            stopped: None,
            usage: Some(CgroupUsage::read(d.path())),
        };
        record_exec(&tel, &j, now_nanos(), &Ok(out), &[]);
        let spans = collect(&keep, &tel);
        let mut names: Vec<_> = spans.iter().map(|s| s.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "fastenv.job.diff",
                "fastenv.job.discard",
                "fastenv.job.exec",
                "fastenv.job.fork"
            ]
        );
        for s in &spans {
            let problems = conv::check_span(s);
            assert!(
                problems.is_empty(),
                "{}: {}",
                s.name,
                conv::report(&problems)
            );
            assert_eq!(s.trace_id, j.trace_id());
            assert_eq!(s.parent_span_id.as_deref(), Some("00f067aa0ba902b7"));
            assert_eq!(s.attributes[RUN_ID], "run-7");
            assert_eq!(s.attributes[BOUNDARY_KEY], "acme/widgets");
        }
        let get = |n: &str| spans.iter().find(|s| s.name == n).unwrap();
        assert_eq!(get("fastenv.job.discard").attributes[EXIT_CODE], 1);
        assert_eq!(get("fastenv.job.discard").status_code, 2);
        assert_eq!(get("fastenv.job.fork").attributes[EXIT_CODE], 0);
        let exec = get("fastenv.job.exec");
        assert_eq!(exec.span_id, j.exec_span_id());
        for (k, v) in [
            (conv::CONTAINER_CPU_USAGE_USEC, 1234),
            (conv::CONTAINER_MEMORY_PEAK_BYTES, 4096),
            (conv::CONTAINER_MEMORY_OOM_KILLS, 2),
            (conv::CONTAINER_IO_READ_BYTES, 101),
            (conv::CONTAINER_IO_WRITE_BYTES, 52),
            (conv::CONTAINER_PIDS_PEAK, 7),
        ] {
            assert_eq!(exec.attributes[k], v, "{k}");
        }
    }

    #[test]
    fn a_nonzero_exit_is_a_failing_span_that_passes_the_check() {
        let keep = Keep::default();
        let tel = Telemetry::with_sink(keep.clone());
        let out = Outcome {
            exit_code: 3,
            stopped: None,
            usage: None,
        };
        record_exec(&tel, &job(), now_nanos(), &Ok(out), &[]);
        let spans = collect(&keep, &tel);
        assert_eq!(spans[0].status_code, 2);
        assert_eq!(spans[0].attributes[EXIT_CODE], 3);
        assert!(conv::check_span(&spans[0]).is_empty());
    }

    #[test]
    fn a_secret_never_lands_in_a_span() {
        let keep = Keep::default();
        let tel = Telemetry::with_sink(keep.clone());
        let j = job();
        let secrets = vec![SECRET.to_owned()];
        let failed: Result<Outcome> = Err(anyhow::anyhow!("launch failed with {SECRET} in argv"));
        record_exec(&tel, &j, now_nanos(), &failed, &secrets);
        let spans = collect(&keep, &tel);
        assert_eq!(spans.len(), 1);
        let text = format!("{:?}", spans);
        assert!(!text.contains(SECRET), "secret leaked: {text}");
        assert!(text.contains(PLACEHOLDER));
    }

    #[test]
    fn a_failing_sink_does_not_fail_the_job() {
        let tel = Telemetry::with_sink(Broken);
        let j = job();
        let r = traced(&tel, Some(&j), Step::Fork, || Ok(42)).unwrap();
        assert_eq!(r, 42);
        let _ = tel.flush(Duration::from_millis(200));
        let e = traced(&tel, Some(&j), Step::Diff, || -> Result<()> {
            anyhow::bail!("real error")
        })
        .unwrap_err();
        assert_eq!(format!("{e}"), "real error");
    }

    #[test]
    fn no_trace_means_no_span_and_the_same_result() {
        let keep = Keep::default();
        let tel = Telemetry::with_sink(keep.clone());
        assert_eq!(traced(&tel, None, Step::Fork, || Ok(1)).unwrap(), 1);
        assert!(collect(&keep, &tel).is_empty());
    }

    #[test]
    fn an_unsampled_trace_emits_nothing() {
        let keep = Keep::default();
        let tel = Telemetry::with_sink(keep.clone());
        let j = JobTrace::new(&TP.replace("-01", "-00"), "r", "t", "x").unwrap();
        traced(&tel, Some(&j), Step::Fork, || Ok(())).unwrap();
        assert!(collect(&keep, &tel).is_empty());
    }
}
