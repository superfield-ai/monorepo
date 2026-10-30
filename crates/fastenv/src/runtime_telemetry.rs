// runtime_telemetry.rs — attributed, bounded runtime signals for one incarnation
// (feature `fastenv-runtime-telemetry`).
//
// Canonical docs:
//   - docs/technical/runtime-architecture/08-telemetry-anomaly.md ("Attribution
//     and transport", "Collector egress decision", "Signals and budgets")
//   - crates/fastenv/docs/service-seam.md ("Runtime telemetry, as implemented")
//   - melt/docs/design/telemetry-conventions.md (the registry)
//
// What this is. A library that turns one enrolled incarnation's lifecycle,
// launch timing, cgroup usage and admission refusals into anomaly rows, and
// carries them to one operator-resolved collector through a bounded queue.
//
// Authority. Every attribute that names who emitted a row (tenant, project,
// deployment, service, principal, incarnation, tier) comes from `Attribution`,
// which the service builds from authenticated enrollment. A caller supplies
// only bounded nonreserved attributes and a syntactically valid W3C parent.
// A caller never supplies a destination: `create` names an enrolled
// `collector_id`, `CollectorPolicy` resolves it to the one operator-configured
// URL, and only when the deployment's network grant lists `collector`.
//
// Bounds. `submit` never blocks: a full queue drops the oldest row and counts
// it. The writer thread is the only code that touches the network. `stop`
// waits at most its deadline, then abandons a writer stuck in a network write
// and counts every row it gave up.
//
// Not here. Nothing in this file is wired into the wire server or the
// launcher: callers build a `RuntimeTelemetry` and call it. The native clone to
// exec timer lives in the launcher and is not implemented by this file; this
// file only refuses to let any other source use its name.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anomaly::conventions as conv;
use anomaly::exporter::Sink;
use anomaly::model::{filter_labels, LogRow, MetricKind, MetricRow, Row, SpanRow};
use anomaly::otlp::{OtlpHttp, OtlpHttpConfig};
use anomaly::scrub::{scrub_row, scrub_str};
use anomaly::trace::{random_hex, TraceContext};
use serde_json::{json, Map, Value};

use crate::launcher::sampler::SpanSink;
use crate::telemetry::{CgroupUsage, TRACEPARENT};

/// The egress endpoint name a deployment must list to enable telemetry.
pub const COLLECTOR_EGRESS: &str = "collector";
/// The variable the program reads its exporter endpoint from.
pub const OTEL_ENDPOINT_VAR: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";

/// Attributes fastenv sets from enrollment on every signal.
pub const PRINCIPAL: &str = "fastenv.principal";
pub const INCARNATION: &str = "fastenv.incarnation";
pub const TIER: &str = "fastenv.tier";
pub const SERVICE: &str = "fastenv.service";
pub const REFUSAL_FIELD: &str = "fastenv.refusal.field";
pub const REFUSAL_CAPABILITY: &str = "fastenv.refusal.capability";
pub const STOP_CAUSE: &str = "fastenv.stop.cause";

pub const MAX_CALLER_ATTRIBUTES: usize = 16;
pub const MAX_KEY_BYTES: usize = 64;
pub const MAX_VALUE_BYTES: usize = 256;

// ---- refusals ---------------------------------------------------------------

/// Why a request was refused. Each names the request field it concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The network grant does not list `collector`. Collector egress is never automatic.
    CollectorNotGranted,
    /// The `collector_id` is not enrolled with the operator.
    UnknownCollector(String),
    /// The `collector_id` is a URL or address. A caller names an id, never an endpoint.
    CollectorIsAnEndpoint,
    /// The collector URL the operator enrolled is unusable.
    UnusableDestination(String),
    /// A caller attribute key belongs to fastenv, to enrollment, or to the registry.
    ReservedAttribute(String),
    /// A caller attribute would name an exporter destination.
    EndpointAttribute(String),
    TooManyAttributes,
    AttributeTooLong(String),
    /// An enrollment value is empty, over-long, a control string, or the rejected `trusted` tier.
    BadAttribution(&'static str),
    BadTraceparent,
    /// The caller's environment sets a variable the runtime injects.
    EnvConflict(String),
    /// The relay address is not a loopback socket address.
    RelayNotLoopback,
    /// A Docker statistic that is not on the list, which includes any start duration.
    DockerStatNotAllowed(String),
    /// A program span that does not pass `check_span` once attributed.
    NonConforming(String),
}

impl Refusal {
    /// The request field this refusal is about.
    pub fn field(&self) -> &'static str {
        match self {
            Refusal::CollectorNotGranted => "network.egress",
            Refusal::UnknownCollector(_)
            | Refusal::CollectorIsAnEndpoint
            | Refusal::UnusableDestination(_) => "collector_id",
            Refusal::ReservedAttribute(_)
            | Refusal::EndpointAttribute(_)
            | Refusal::TooManyAttributes
            | Refusal::AttributeTooLong(_) => "telemetry.attributes",
            Refusal::BadAttribution(_) => "attribution",
            Refusal::BadTraceparent => "trace",
            Refusal::EnvConflict(_) | Refusal::RelayNotLoopback => "env",
            Refusal::DockerStatNotAllowed(_) => "docker.stat",
            Refusal::NonConforming(_) => "span",
        }
    }

    /// The missing capability the refusal names, when it has one.
    pub fn capability(&self) -> Option<String> {
        match self {
            Refusal::CollectorNotGranted => Some(format!("egress:{COLLECTOR_EGRESS}")),
            _ => None,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::CollectorNotGranted => write!(
                f,
                "telemetry needs the explicit `{COLLECTOR_EGRESS}` egress grant; it is never automatic"
            ),
            Refusal::UnknownCollector(id) => write!(f, "collector {id:?} is not enrolled"),
            Refusal::CollectorIsAnEndpoint => {
                write!(f, "collector_id names an enrolled collector, never an endpoint")
            }
            Refusal::UnusableDestination(why) => write!(f, "the collector is unusable: {why}"),
            Refusal::ReservedAttribute(k) => write!(f, "attribute {k:?} is reserved"),
            Refusal::EndpointAttribute(k) => {
                write!(f, "attribute {k:?} would select a destination")
            }
            Refusal::TooManyAttributes => {
                write!(f, "at most {MAX_CALLER_ATTRIBUTES} caller attributes")
            }
            Refusal::AttributeTooLong(k) => write!(f, "attribute {k:?} is over its bound"),
            Refusal::BadAttribution(field) => write!(f, "enrollment value {field} is unusable"),
            Refusal::BadTraceparent => write!(f, "traceparent is not a valid W3C header"),
            Refusal::EnvConflict(n) => write!(f, "the runtime sets {n}; a caller cannot"),
            Refusal::RelayNotLoopback => write!(f, "the relay address must be loopback"),
            Refusal::DockerStatNotAllowed(s) => write!(
                f,
                "docker statistic {s:?} is not allowed; a Docker measurement is never a native start duration"
            ),
            Refusal::NonConforming(p) => write!(f, "span does not conform: {p}"),
        }
    }
}

impl std::error::Error for Refusal {}

// ---- attribution ------------------------------------------------------------

/// Who a signal is about, from authenticated enrollment and the service's records. Never from a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    pub principal: String,
    pub incarnation: String,
    pub tier: String,
    pub tenant: String,
    pub project: String,
    pub deployment: String,
    pub service: String,
}

fn identity_ok(v: &str) -> bool {
    !v.is_empty() && v.len() <= 128 && !v.chars().any(|c| c.is_control() || c.is_whitespace())
}

impl Attribution {
    pub fn new(
        principal: &str,
        incarnation: &str,
        tier: &str,
        tenant: &str,
        project: &str,
        deployment: &str,
        service: &str,
    ) -> Result<Attribution, Refusal> {
        for (name, v) in [
            ("principal", principal),
            ("incarnation", incarnation),
            ("tier", tier),
            ("tenant", tenant),
            ("project", project),
            ("deployment", deployment),
            ("service", service),
        ] {
            if !identity_ok(v) {
                return Err(Refusal::BadAttribution(name));
            }
        }
        if tier == "trusted" {
            return Err(Refusal::BadAttribution("tier"));
        }
        Ok(Attribution {
            principal: principal.into(),
            incarnation: incarnation.into(),
            tier: tier.into(),
            tenant: tenant.into(),
            project: project.into(),
            deployment: deployment.into(),
            service: service.into(),
        })
    }

    fn resource(&self) -> Value {
        conv::Resource::new(
            "fastenv",
            env!("CARGO_PKG_VERSION"),
            &self.tenant,
            &self.project,
        )
        .with_deployment(&self.deployment)
        .with_container(
            &self.incarnation,
            &format!("{}-{}", self.service, self.incarnation),
        )
        .to_json()
    }

    fn attributes(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(PRINCIPAL.into(), json!(self.principal));
        m.insert(INCARNATION.into(), json!(self.incarnation));
        m.insert(TIER.into(), json!(self.tier));
        m.insert(SERVICE.into(), json!(self.service));
        m
    }
}

// ---- caller attributes ------------------------------------------------------

const RESERVED_EXACT: [&str; 12] = [
    conv::SERVICE_NAME,
    conv::SERVICE_VERSION,
    conv::SERVICE_INSTANCE_ID,
    conv::VCS_REF_HEAD_REVISION,
    conv::DEPLOYMENT_ID,
    conv::TENANT_ID,
    conv::PROJECT,
    conv::HOST_NAME,
    conv::CONTAINER_ID,
    conv::CONTAINER_NAME,
    conv::MELT_TIER,
    conv::ENDUSER_PSEUDO_ID,
];
const RESERVED_PREFIXES: [&str; 4] = [
    "fastenv.",
    "container.",
    "superfield.principal",
    "exception.",
];
const ENDPOINT_WORDS: [&str; 8] = [
    "endpoint",
    "collector",
    "otlp",
    "destination",
    "otel.",
    "url.",
    "server.",
    "net.peer",
];

/// Refuse a caller attribute map that is too big, reserved, or names a destination.
pub fn check_caller_attributes(attrs: &Map<String, Value>) -> Result<(), Refusal> {
    if attrs.len() > MAX_CALLER_ATTRIBUTES {
        return Err(Refusal::TooManyAttributes);
    }
    for (k, v) in attrs {
        let lower = k.to_ascii_lowercase();
        if RESERVED_EXACT.contains(&lower.as_str())
            || RESERVED_PREFIXES.iter().any(|p| lower.starts_with(p))
        {
            return Err(Refusal::ReservedAttribute(k.clone()));
        }
        if ENDPOINT_WORDS.iter().any(|w| lower.contains(w)) || lower.starts_with("http.url") {
            return Err(Refusal::EndpointAttribute(k.clone()));
        }
        let value_len = match v {
            Value::String(s) => s.len(),
            Value::Number(_) | Value::Bool(_) => 0,
            _ => return Err(Refusal::AttributeTooLong(k.clone())),
        };
        if k.len() > MAX_KEY_BYTES || value_len > MAX_VALUE_BYTES {
            return Err(Refusal::AttributeTooLong(k.clone()));
        }
    }
    Ok(())
}

// ---- the collector policy ---------------------------------------------------

/// The one destination a `collector_id` resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub collector_id: String,
    url: String,
}

impl Destination {
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// The operator's table of enrolled collectors. A caller reaches a row only by id, and only with the grant.
#[derive(Debug, Clone, Default)]
pub struct CollectorPolicy {
    by_id: BTreeMap<String, String>,
}

impl CollectorPolicy {
    pub fn new() -> CollectorPolicy {
        CollectorPolicy::default()
    }

    /// Enroll `id` at `url`. The operator calls this at configuration time, never a request.
    pub fn enroll(mut self, id: &str, url: &str) -> Result<CollectorPolicy, Refusal> {
        let id_ok = !id.is_empty()
            && id.len() <= 64
            && id.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')
            });
        if !id_ok {
            return Err(Refusal::CollectorIsAnEndpoint);
        }
        let problems = OtlpHttpConfig::new(url).problems();
        if !problems.is_empty() {
            return Err(Refusal::UnusableDestination(problems.join("; ")));
        }
        self.by_id.insert(id.into(), url.into());
        Ok(self)
    }

    /// The destination for `collector_id`, only when `egress` lists `collector`.
    pub fn resolve(&self, collector_id: &str, egress: &[String]) -> Result<Destination, Refusal> {
        if collector_id
            .contains(|c: char| matches!(c, ':' | '/' | '@' | '?' | '#') || c.is_whitespace())
        {
            return Err(Refusal::CollectorIsAnEndpoint);
        }
        if !egress.iter().any(|e| e == COLLECTOR_EGRESS) {
            return Err(Refusal::CollectorNotGranted);
        }
        let url = self
            .by_id
            .get(collector_id)
            .ok_or_else(|| Refusal::UnknownCollector(collector_id.into()))?;
        Ok(Destination {
            collector_id: collector_id.into(),
            url: url.clone(),
        })
    }
}

// ---- the bounded exporter ---------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub capacity: usize,
    pub batch: usize,
    pub interval: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            capacity: 4096,
            batch: 256,
            interval: Duration::from_secs(1),
        }
    }
}

/// Counters a report must show. Every drop has a reason.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportStats {
    pub submitted: u64,
    pub written: u64,
    /// Dropped because the queue was full.
    pub dropped_full: u64,
    /// Dropped because the sink failed the batch.
    pub dropped_failed: u64,
    /// Dropped because the exporter was stopping or stopped.
    pub dropped_on_stop: u64,
    pub failed_batches: u64,
}

impl ExportStats {
    pub fn dropped(&self) -> u64 {
        self.dropped_full + self.dropped_failed + self.dropped_on_stop
    }
}

/// What `stop` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopReport {
    /// The writer finished inside the deadline and the queue was written or failed.
    pub drained: bool,
    /// Rows given up because the writer was stuck. Zero when `drained`.
    pub abandoned: u64,
}

#[derive(Default)]
struct Queue {
    rows: VecDeque<Row>,
    in_flight: usize,
    closing: bool,
    abandon: bool,
    flush: bool,
    writer_done: bool,
}

#[derive(Default)]
struct Counters {
    submitted: AtomicU64,
    written: AtomicU64,
    dropped_full: AtomicU64,
    dropped_failed: AtomicU64,
    dropped_on_stop: AtomicU64,
    failed_batches: AtomicU64,
}

struct Shared {
    q: Mutex<Queue>,
    wake: Condvar,
    idle: Condvar,
    n: Counters,
    limits: Limits,
}

fn lock(m: &Mutex<Queue>) -> std::sync::MutexGuard<'_, Queue> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A queue and one writer thread. `submit` takes a short lock and never touches the network.
pub struct BoundedExporter {
    shared: Arc<Shared>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BoundedExporter {
    pub fn start(sink: impl Sink, limits: Limits) -> BoundedExporter {
        let capacity = limits.capacity.max(1);
        let limits = Limits {
            capacity,
            batch: limits.batch.clamp(1, capacity),
            ..limits
        };
        let shared = Arc::new(Shared {
            q: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            idle: Condvar::new(),
            n: Counters::default(),
            limits,
        });
        let worker = shared.clone();
        let handle = std::thread::Builder::new()
            .name("fastenv-telemetry".into())
            .spawn(move || writer(&worker, &sink))
            .expect("spawn telemetry writer");
        BoundedExporter {
            shared,
            handle: Mutex::new(Some(handle)),
        }
    }

    /// Queue a row. False when the row, or an older one, was dropped.
    pub fn submit(&self, row: Row) -> bool {
        let sh = &self.shared;
        sh.n.submitted.fetch_add(1, Ordering::Relaxed);
        let mut q = lock(&sh.q);
        if q.closing || q.abandon {
            sh.n.dropped_on_stop.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let mut kept_all = true;
        if q.rows.len() >= sh.limits.capacity {
            q.rows.pop_front();
            sh.n.dropped_full.fetch_add(1, Ordering::Relaxed);
            kept_all = false;
        }
        q.rows.push_back(row);
        if q.rows.len() >= sh.limits.batch {
            sh.wake.notify_one();
        }
        kept_all
    }

    /// Wait up to `wait` for the queue to be written or failed. Advisory.
    pub fn flush(&self, wait: Duration) -> bool {
        let sh = &self.shared;
        let deadline = Instant::now() + wait;
        let mut q = lock(&sh.q);
        q.flush = true;
        sh.wake.notify_one();
        while !(q.rows.is_empty() && q.in_flight == 0) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            q = sh
                .idle
                .wait_timeout(q, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        true
    }

    pub fn stats(&self) -> ExportStats {
        let n = &self.shared.n;
        ExportStats {
            submitted: n.submitted.load(Ordering::Relaxed),
            written: n.written.load(Ordering::Relaxed),
            dropped_full: n.dropped_full.load(Ordering::Relaxed),
            dropped_failed: n.dropped_failed.load(Ordering::Relaxed),
            dropped_on_stop: n.dropped_on_stop.load(Ordering::Relaxed),
            failed_batches: n.failed_batches.load(Ordering::Relaxed),
        }
    }

    /// Stop accepting rows, give the writer `wait` to finish, then abandon it. Returns within about `wait`
    /// whatever the sink is doing. A writer stuck in a network write is detached and its rows are counted.
    pub fn stop(&self, wait: Duration) -> StopReport {
        let sh = &self.shared;
        let deadline = Instant::now() + wait;
        let mut q = lock(&sh.q);
        q.closing = true;
        sh.wake.notify_all();
        while !q.writer_done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            q = sh
                .idle
                .wait_timeout(q, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        let handle = self.handle.lock().unwrap_or_else(|p| p.into_inner()).take();
        if q.writer_done {
            drop(q);
            if let Some(h) = handle {
                let _ = h.join();
            }
            return StopReport {
                drained: true,
                abandoned: 0,
            };
        }
        q.abandon = true;
        let abandoned = (q.rows.len() + q.in_flight) as u64;
        q.rows.clear();
        sh.n.dropped_on_stop.fetch_add(abandoned, Ordering::Relaxed);
        sh.wake.notify_all();
        drop(q);
        // The writer is detached on purpose: joining it would wait on the network.
        drop(handle);
        StopReport {
            drained: false,
            abandoned,
        }
    }
}

impl Drop for BoundedExporter {
    fn drop(&mut self) {
        let _ = self.stop(Duration::from_millis(250));
    }
}

fn writer(sh: &Shared, sink: &dyn Sink) {
    loop {
        let batch: Vec<Row> = {
            let mut q = lock(&sh.q);
            loop {
                if q.abandon {
                    q.writer_done = true;
                    sh.idle.notify_all();
                    return;
                }
                let due = q.rows.len() >= sh.limits.batch || q.flush || q.closing;
                if due && !q.rows.is_empty() {
                    break;
                }
                if q.rows.is_empty() {
                    q.flush = false;
                    sh.idle.notify_all();
                    if q.closing {
                        q.writer_done = true;
                        return;
                    }
                }
                let (g, t) = sh
                    .wake
                    .wait_timeout(q, sh.limits.interval)
                    .unwrap_or_else(|p| p.into_inner());
                q = g;
                if t.timed_out() && !q.rows.is_empty() {
                    break;
                }
            }
            let n = q.rows.len().min(sh.limits.batch);
            let batch: Vec<Row> = q.rows.drain(..n).collect();
            q.in_flight = batch.len();
            batch
        };
        let taken = batch.len() as u64;
        let delivery = sink.write(batch);
        let mut q = lock(&sh.q);
        q.in_flight = 0;
        let w = (delivery.written.spans + delivery.written.logs + delivery.written.metrics) as u64;
        sh.n.written.fetch_add(w, Ordering::Relaxed);
        if delivery.error.is_some() || !delivery.retry.is_empty() {
            sh.n.failed_batches.fetch_add(1, Ordering::Relaxed);
            // A failed batch is dropped, not retried: a down collector must not grow memory or hold stop.
            let lost = taken.saturating_sub(w);
            sh.n.dropped_failed.fetch_add(lost, Ordering::Relaxed);
        }
        sh.idle.notify_all();
        if q.abandon {
            q.writer_done = true;
            return;
        }
    }
}

impl SpanSink for BoundedExporter {
    fn emit(&self, span: SpanRow) {
        self.submit(Row::Span(span));
    }

    fn emit_metric(&self, metric: MetricRow) {
        self.submit(Row::Metric(metric));
    }
}

// ---- the signals ------------------------------------------------------------

/// Why an incarnation stopped. `Unknown` is never guessed into another cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    Requested,
    Deadline,
    OomKill,
    Exited(i32),
    Unknown,
}

impl StopCause {
    fn text(self) -> String {
        match self {
            StopCause::Requested => "requested".into(),
            StopCause::Deadline => "deadline".into(),
            StopCause::OomKill => "oom_kill".into(),
            StopCause::Exited(c) => format!("exit_{c}"),
            StopCause::Unknown => "unknown".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Started,
    Stopped(StopCause),
}

/// The Docker statistics that may be reported, each under `fastenv.docker.`. None is a start duration.
pub const DOCKER_STATS: [&str; 5] = [
    "cpu_usage_usec",
    "memory_current_bytes",
    "pids_current",
    "io_read_bytes",
    "io_write_bytes",
];

/// What the caller asks for, besides the collector id and the grant.
pub struct Request<'a> {
    pub collector_id: &'a str,
    /// The deployment's granted egress endpoint names.
    pub egress: &'a [String],
    pub traceparent: Option<&'a str>,
    pub attributes: &'a Map<String, Value>,
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// One incarnation's telemetry. Holds no job state beyond its attribution.
pub struct RuntimeTelemetry {
    attribution: Attribution,
    resource: Value,
    parent: Option<TraceContext>,
    extra: Map<String, Value>,
    destination: Destination,
    exporter: BoundedExporter,
}

impl RuntimeTelemetry {
    /// Enable telemetry over OTLP/HTTP to the policy's destination for `req.collector_id`.
    pub fn enable(
        policy: &CollectorPolicy,
        attribution: Attribution,
        req: &Request<'_>,
        limits: Limits,
    ) -> Result<RuntimeTelemetry, Refusal> {
        RuntimeTelemetry::enable_with(policy, attribution, req, limits, |d| {
            OtlpHttp::new(OtlpHttpConfig::new(d.url()))
        })
    }

    /// As `enable`, with the sink built from the resolved destination. The refusals run first.
    pub fn enable_with<S: Sink>(
        policy: &CollectorPolicy,
        attribution: Attribution,
        req: &Request<'_>,
        limits: Limits,
        make_sink: impl FnOnce(&Destination) -> Result<S, String>,
    ) -> Result<RuntimeTelemetry, Refusal> {
        let destination = policy.resolve(req.collector_id, req.egress)?;
        check_caller_attributes(req.attributes)?;
        let parent = match req.traceparent {
            None => None,
            Some(h) => Some(TraceContext::parse(h).ok_or(Refusal::BadTraceparent)?),
        };
        let sink = make_sink(&destination).map_err(Refusal::UnusableDestination)?;
        Ok(RuntimeTelemetry {
            resource: attribution.resource(),
            attribution,
            parent,
            extra: req.attributes.clone(),
            destination,
            exporter: BoundedExporter::start(sink, limits),
        })
    }

    pub fn destination(&self) -> &Destination {
        &self.destination
    }

    pub fn attribution(&self) -> &Attribution {
        &self.attribution
    }

    pub fn stats(&self) -> ExportStats {
        self.exporter.stats()
    }

    pub fn flush(&self, wait: Duration) -> bool {
        self.exporter.flush(wait)
    }

    /// Stop within `wait`. Reports the dropped-sample counter first, so a collector that returns sees the loss.
    pub fn shutdown(&self, wait: Duration) -> StopReport {
        self.report_drops();
        self.exporter.stop(wait)
    }

    /// The sink the cgroup sampler writes to. It never blocks, so a stuck collector cannot hold a sampler join.
    pub fn span_sink(&self) -> &dyn SpanSink {
        &self.exporter
    }

    fn attrs(&self) -> Map<String, Value> {
        let mut m = self.extra.clone();
        m.extend(self.attribution.attributes());
        m
    }

    fn labels(&self) -> Value {
        let a = &self.attribution;
        let host = self.resource[conv::HOST_NAME].clone();
        filter_labels([
            (conv::TENANT_ID, &json!(a.tenant)),
            (conv::PROJECT, &json!(a.project)),
            (conv::SERVICE_NAME, &json!(a.service)),
            (conv::CONTAINER_ID, &json!(a.incarnation)),
            (conv::HOST_NAME, &host),
        ])
        .0
    }

    fn gauge(&self, name: &str, unit: &str, value: f64) {
        let now = now_nanos();
        let exemplars = self
            .parent
            .iter()
            .map(|p| anomaly::model::Exemplar {
                trace_id: p.trace_id.clone(),
                span_id: p.span_id.clone(),
                time_unix_nano: now,
                value,
            })
            .collect();
        self.exporter.submit(Row::Metric(MetricRow {
            name: name.into(),
            unit: unit.into(),
            kind: MetricKind::Gauge,
            monotonic: false,
            temporality: 0,
            start_unix_nano: now,
            time_unix_nano: now,
            value,
            histogram: Value::Null,
            labels: self.labels(),
            exemplars,
        }));
    }

    fn log(&self, severity: (i16, &str), event: &str, body: &str, mut attrs: Map<String, Value>) {
        attrs.insert(conv::EVENT.into(), json!(event));
        if severity.0 >= 17 {
            attrs.extend(conv::exception(
                anomaly::code_function!(),
                "RuntimeError",
                body,
            ));
            attrs.insert(conv::ENDUSER_PSEUDO_ID.into(), json!(conv::SYSTEM));
        }
        let row = LogRow {
            time_unix_nano: now_nanos(),
            severity_number: severity.0,
            severity_text: severity.1.into(),
            body: scrub_str(body),
            trace_id: self.parent.as_ref().map(|p| p.trace_id.clone()),
            span_id: self.parent.as_ref().map(|p| p.span_id.clone()),
            attributes: Value::Object(attrs),
            resource: self.resource.clone(),
        };
        if let Row::Log(l) = scrub_row(&Row::Log(row)) {
            self.exporter.submit(Row::Log(l));
        }
    }

    /// Start or stop of this incarnation.
    pub fn lifecycle(&self, event: Lifecycle) {
        let mut attrs = self.attrs();
        let (name, body) = match event {
            Lifecycle::Started => ("runtime.started", "incarnation started".to_string()),
            Lifecycle::Stopped(cause) => {
                attrs.insert(STOP_CAUSE.into(), json!(cause.text()));
                (
                    "runtime.stopped",
                    format!("incarnation stopped: {}", cause.text()),
                )
            }
        };
        self.log((9, "INFO"), name, &body, attrs);
    }

    /// The native launcher's clone to entrypoint exec time, and nothing else. This is the only way to emit
    /// `fastenv.start.duration`.
    pub fn launch_native(&self, clone_to_exec: Duration) {
        self.gauge(
            conv::FASTENV_START_DURATION,
            "s",
            clone_to_exec.as_secs_f64(),
        );
    }

    /// A Docker engine statistic, under `fastenv.docker.`. The list is closed, so a Docker start time cannot be
    /// passed off as the native one.
    pub fn docker_stat(&self, stat: &str, value: u64) -> Result<(), Refusal> {
        if !DOCKER_STATS.contains(&stat) {
            return Err(Refusal::DockerStatNotAllowed(stat.into()));
        }
        self.gauge(
            &format!("{}{stat}", conv::FASTENV_DOCKER_PREFIX),
            "1",
            value as f64,
        );
        Ok(())
    }

    /// What the cgroup counted: one span with the usage attributes and a gauge for each file that was readable.
    /// A file that was not readable is named in `container.usage.missing` and is not a zero gauge.
    pub fn usage(&self, usage: &CgroupUsage) {
        let mut attrs = self.attrs();
        usage.put(&mut attrs);
        let now = now_nanos();
        if let Some(span) = self.span("fastenv.runtime.usage", now, now, attrs, None) {
            self.exporter.submit(Row::Span(span));
        }
        for (name, unit, v) in [
            (conv::CONTAINER_CPU_USAGE_USEC, "us", usage.cpu_usec),
            (
                conv::CONTAINER_MEMORY_PEAK_BYTES,
                "By",
                usage.memory_peak_bytes,
            ),
            (conv::CONTAINER_MEMORY_OOM_KILLS, "{kill}", usage.oom_kills),
            (conv::CONTAINER_IO_READ_BYTES, "By", usage.io_read_bytes),
            (conv::CONTAINER_IO_WRITE_BYTES, "By", usage.io_write_bytes),
            (conv::CONTAINER_PIDS_PEAK, "{pid}", usage.pids_peak),
        ] {
            if let Some(v) = v {
                self.gauge(name, unit, v as f64);
            }
        }
    }

    /// An admission refusal, named by field and missing capability.
    pub fn admission_refused(&self, field: &str, capability: Option<&str>) {
        let mut attrs = self.attrs();
        let cut = |s: &str| scrub_str(&s.chars().take(MAX_VALUE_BYTES / 2).collect::<String>());
        attrs.insert(REFUSAL_FIELD.into(), json!(cut(field)));
        attrs.insert(
            REFUSAL_CAPABILITY.into(),
            json!(capability.map_or_else(|| conv::NONE.to_string(), cut)),
        );
        self.log(
            (13, "WARN"),
            "admission.refused",
            &format!("admission refused: {}", cut(field)),
            attrs,
        );
    }

    fn span(
        &self,
        name: &str,
        start: i64,
        end: i64,
        mut attrs: Map<String, Value>,
        failure: Option<&str>,
    ) -> Option<SpanRow> {
        if let Some(msg) = failure {
            attrs.extend(conv::exception(
                anomaly::code_function!(),
                "RuntimeError",
                msg,
            ));
            attrs.insert(conv::ENDUSER_PSEUDO_ID.into(), json!(conv::SYSTEM));
        }
        let (trace_id, parent_span_id) = match &self.parent {
            Some(p) => (p.trace_id.clone(), Some(p.span_id.clone())),
            None => (random_hex(16)?, None),
        };
        let row = SpanRow {
            trace_id,
            span_id: random_hex(8)?,
            parent_span_id,
            name: name.into(),
            kind: 1,
            start_unix_nano: start,
            end_unix_nano: end.max(start),
            status_code: if failure.is_some() { 2 } else { 1 },
            status_message: failure.map(scrub_str),
            attributes: Value::Object(attrs),
            resource: self.resource.clone(),
            events: json!([]),
        };
        match scrub_row(&Row::Span(row)) {
            Row::Span(s) => Some(s),
            _ => None,
        }
    }

    /// A span a program emitted, now attributed to this incarnation. The program's own resource is replaced by
    /// the enrolled one and any reserved or endpoint-naming attribute is refused, so a program cannot file
    /// telemetry under another tenant or point the exporter elsewhere. Its trace id is kept: correlation.
    pub fn attribute_program_span(&self, mut span: SpanRow) -> Result<(), Refusal> {
        let given = match &span.attributes {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        check_caller_attributes(&given)?;
        let mut attrs = given;
        attrs.extend(self.attribution.attributes());
        span.attributes = Value::Object(attrs);
        span.resource = self.resource.clone();
        let problems = conv::check_span(&span);
        if !problems.is_empty() {
            return Err(Refusal::NonConforming(conv::report(&problems)));
        }
        if let Row::Span(s) = scrub_row(&Row::Span(span)) {
            self.exporter.submit(Row::Span(s));
        }
        Ok(())
    }

    /// The program's environment: the caller's, plus `TRACEPARENT` and the namespace-local relay endpoint from
    /// verified state. A caller that sets either is refused.
    pub fn program_env(
        &self,
        caller_env: &[(String, String)],
        relay_addr: &str,
    ) -> Result<Vec<(String, String)>, Refusal> {
        for (k, _) in caller_env {
            let up = k.to_ascii_uppercase();
            if up == TRACEPARENT || up == "TRACESTATE" || up.starts_with("OTEL_") {
                return Err(Refusal::EnvConflict(k.clone()));
            }
        }
        let addr: SocketAddr = relay_addr.parse().map_err(|_| Refusal::RelayNotLoopback)?;
        if !addr.ip().is_loopback() {
            return Err(Refusal::RelayNotLoopback);
        }
        let mut env = caller_env.to_vec();
        if let Some(p) = &self.parent {
            env.push((TRACEPARENT.into(), p.to_header()));
        }
        env.push((OTEL_ENDPOINT_VAR.into(), format!("http://{addr}")));
        Ok(env)
    }

    /// Report the dropped-sample counter as a gauge, so the loss is visible if a later batch gets through.
    pub fn report_drops(&self) {
        let dropped = self.exporter.stats().dropped();
        self.gauge(conv::FASTENV_TELEMETRY_DROPPED, "{row}", dropped as f64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anomaly::exporter::Delivery;

    const TP: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    fn who() -> Attribution {
        Attribution::new("p-1", "inc-9", "app", "acme", "shop", "dep-1", "worker").unwrap()
    }

    #[derive(Clone, Default)]
    struct Keep(Arc<Mutex<Vec<Row>>>);

    impl Sink for Keep {
        fn write(&self, rows: Vec<Row>) -> Delivery {
            let mut w = anomaly::store::Written::default();
            for r in &rows {
                match r {
                    Row::Span(_) => w.spans += 1,
                    Row::Log(_) => w.logs += 1,
                    Row::Metric(_) => w.metrics += 1,
                }
            }
            self.0.lock().unwrap().extend(rows);
            Delivery {
                written: w,
                ..Delivery::default()
            }
        }
    }

    fn policy() -> CollectorPolicy {
        CollectorPolicy::new()
            .enroll("main", "http://127.0.0.1:4318")
            .unwrap()
    }

    fn on(keep: &Keep) -> RuntimeTelemetry {
        let egress = vec!["queue-api".to_string(), COLLECTOR_EGRESS.to_string()];
        let attrs = Map::new();
        RuntimeTelemetry::enable_with(
            &policy(),
            who(),
            &Request {
                collector_id: "main",
                egress: &egress,
                traceparent: Some(TP),
                attributes: &attrs,
            },
            Limits::default(),
            |_| Ok(keep.clone()),
        )
        .unwrap()
    }

    #[test]
    fn collector_needs_the_grant_and_an_enrolled_id() {
        let p = policy();
        let none: Vec<String> = vec!["queue-api".into()];
        let all: Vec<String> = vec![COLLECTOR_EGRESS.into()];
        assert_eq!(p.resolve("main", &none), Err(Refusal::CollectorNotGranted));
        assert_eq!(
            p.resolve("nope", &all),
            Err(Refusal::UnknownCollector("nope".into()))
        );
        assert_eq!(
            p.resolve("http://evil.example:4318", &all),
            Err(Refusal::CollectorIsAnEndpoint)
        );
        assert_eq!(
            p.resolve("main", &all).unwrap().url(),
            "http://127.0.0.1:4318"
        );
    }

    #[test]
    fn reserved_and_endpoint_attributes_are_refused() {
        for k in [
            "tenant.id",
            "fastenv.principal",
            "service.name",
            "container.id",
            "exception.type",
        ] {
            let mut m = Map::new();
            m.insert(k.into(), json!("x"));
            assert!(
                matches!(
                    check_caller_attributes(&m),
                    Err(Refusal::ReservedAttribute(_))
                ),
                "{k}"
            );
        }
        for k in [
            "otel.exporter.endpoint",
            "collector.url",
            "url.full",
            "server.address",
        ] {
            let mut m = Map::new();
            m.insert(k.into(), json!("http://evil"));
            assert!(
                matches!(
                    check_caller_attributes(&m),
                    Err(Refusal::EndpointAttribute(_))
                ),
                "{k}"
            );
        }
        let mut ok = Map::new();
        ok.insert("app.feature".into(), json!("blue"));
        assert!(check_caller_attributes(&ok).is_ok());
    }

    #[test]
    fn the_trusted_tier_is_not_an_attribution() {
        assert_eq!(
            Attribution::new("p", "i", "trusted", "t", "p", "d", "s"),
            Err(Refusal::BadAttribution("tier"))
        );
    }

    #[test]
    fn every_signal_conforms_and_carries_enrolled_attribution() {
        let keep = Keep::default();
        let t = on(&keep);
        t.lifecycle(Lifecycle::Started);
        t.lifecycle(Lifecycle::Stopped(StopCause::Unknown));
        t.admission_refused("tier", Some("tier:trusted"));
        t.launch_native(Duration::from_millis(7));
        t.usage(&CgroupUsage {
            cpu_usec: Some(5),
            missing: vec!["pids.peak"],
            ..CgroupUsage::default()
        });
        assert!(t.flush(Duration::from_secs(5)));
        let rows = keep.0.lock().unwrap().clone();
        let mut logs = 0;
        let mut names = vec![];
        for r in &rows {
            match r {
                Row::Log(l) => {
                    logs += 1;
                    let p = conv::check_log(l);
                    assert!(p.is_empty(), "{}", conv::report(&p));
                    assert_eq!(l.attributes[PRINCIPAL], "p-1");
                    assert_eq!(l.attributes[INCARNATION], "inc-9");
                    assert_eq!(l.attributes[TIER], "app");
                    assert_eq!(
                        l.trace_id.as_deref(),
                        Some("4bf92f3577b34da6a3ce929d0e0e4736")
                    );
                }
                Row::Span(s) => {
                    let p = conv::check_span(s);
                    assert!(p.is_empty(), "{}", conv::report(&p));
                    assert_eq!(
                        s.attributes[conv::CONTAINER_USAGE_MISSING],
                        json!(["pids.peak"])
                    );
                }
                Row::Metric(m) => names.push(m.name.clone()),
            }
        }
        assert_eq!(logs, 3);
        assert!(names.contains(&conv::FASTENV_START_DURATION.to_string()));
        assert!(names.contains(&conv::CONTAINER_CPU_USAGE_USEC.to_string()));
        assert!(
            !names.contains(&conv::CONTAINER_PIDS_PEAK.to_string()),
            "missing is never zero"
        );
        let stopped = rows
            .iter()
            .find_map(|r| match r {
                Row::Log(l) if l.attributes[conv::EVENT] == "runtime.stopped" => Some(l),
                _ => None,
            })
            .unwrap();
        assert_eq!(stopped.attributes[STOP_CAUSE], "unknown");
    }

    #[test]
    fn docker_stats_never_use_the_native_start_name() {
        let keep = Keep::default();
        let t = on(&keep);
        for bad in [
            "start.duration",
            "start_duration",
            "fastenv.start.duration",
            "start",
        ] {
            assert!(
                matches!(t.docker_stat(bad, 1), Err(Refusal::DockerStatNotAllowed(_))),
                "{bad}"
            );
        }
        t.docker_stat("pids_current", 3).unwrap();
        assert!(t.flush(Duration::from_secs(5)));
        let rows = keep.0.lock().unwrap();
        let names: Vec<_> = rows
            .iter()
            .filter_map(|r| {
                if let Row::Metric(m) = r {
                    Some(m.name.clone())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(names, vec!["fastenv.docker.pids_current"]);
    }

    #[test]
    fn program_env_is_injected_and_never_caller_chosen() {
        let t = on(&Keep::default());
        let env = t
            .program_env(&[("A".into(), "1".into())], "127.0.0.1:9000")
            .unwrap();
        assert!(env.contains(&(
            "OTEL_EXPORTER_OTLP_ENDPOINT".into(),
            "http://127.0.0.1:9000".into()
        )));
        assert!(env.iter().any(|(k, v)| k == TRACEPARENT && v == TP));
        for k in [
            "TRACEPARENT",
            "otel_exporter_otlp_endpoint",
            "OTEL_EXPORTER_OTLP_HEADERS",
        ] {
            assert!(matches!(
                t.program_env(&[(k.into(), "x".into())], "127.0.0.1:9000"),
                Err(Refusal::EnvConflict(_))
            ));
        }
        assert_eq!(
            t.program_env(&[], "10.0.0.5:4318"),
            Err(Refusal::RelayNotLoopback)
        );
    }

    struct Hang(Arc<(Mutex<bool>, Condvar)>);

    impl Sink for Hang {
        fn write(&self, rows: Vec<Row>) -> Delivery {
            let (m, cv) = &*self.0;
            let mut go = m.lock().unwrap();
            while !*go {
                go = cv.wait_timeout(go, Duration::from_secs(30)).unwrap().0;
            }
            Delivery::failed(rows, "released")
        }
    }

    #[test]
    fn a_full_queue_drops_and_counts_and_a_stuck_write_does_not_hold_stop() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let ex = BoundedExporter::start(
            Hang(gate.clone()),
            Limits {
                capacity: 8,
                batch: 4,
                interval: Duration::from_millis(10),
            },
        );
        let t0 = Instant::now();
        for i in 0..1000 {
            ex.submit(Row::Metric(metric(i)));
        }
        assert!(t0.elapsed() < Duration::from_secs(1), "submit blocked");
        let s = ex.stats();
        assert!(s.dropped_full >= 900, "{s:?}");
        let t1 = Instant::now();
        let r = ex.stop(Duration::from_millis(200));
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "stop was not bounded"
        );
        assert!(!r.drained);
        assert!(ex.stats().dropped_on_stop > 0);
        let (m, cv) = &*gate;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }

    fn metric(i: u64) -> MetricRow {
        MetricRow {
            name: "fastenv.test".into(),
            unit: "1".into(),
            kind: MetricKind::Gauge,
            monotonic: false,
            temporality: 0,
            start_unix_nano: 1,
            time_unix_nano: 1 + i as i64,
            value: i as f64,
            histogram: Value::Null,
            labels: json!({}),
            exemplars: vec![],
        }
    }
}
