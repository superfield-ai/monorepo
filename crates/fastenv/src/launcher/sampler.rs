//! What a container used, read back from its cgroup v2 files: `cpu.stat`, `memory.current`, `memory.peak`,
//! `memory.events`, `io.stat`, `pids.current` and `pids.peak`. The runtime owns the cgroup, so its own uid reads
//! them with no extra privilege. Design: `docs/design/telemetry.md`, section The runtime.
//!
//! A file that is missing or unreadable (an older kernel has no `memory.peak`, a cgroup without the io controller has
//! no `io.stat`) is named in [`Usage::missing`] and leaves the other values as they were read. One pass reads seven
//! small files and allocates a few strings, so the cost per container is bounded.
//!
//! [`Sampler`] runs one pass every interval for a running container and emits OTLP metrics through the sink. It
//! ends when it is dropped. The runtime drops it before it stops the container, so no point arrives after stop.
//!
//! Moved from `melt-runtime` (`usage.rs`, and the sink seam of `telemetry.rs`) by feature
//! `fastenv-launcher-from-melt`, with its tests. melt-runtime's legacy launcher samples through this module,
//! unchanged, and keeps its lifecycle spans (`telemetry.rs`), which carry a [`Usage`] summary on `stop`.
//! Reading a cgroup needs no privilege: the runtime's own uid owns it (RL-5).

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anomaly::conventions::{self as conv, Resource};
use anomaly::exporter::Exporter;
use anomaly::model::{filter_labels, Exemplar, MetricKind, MetricRow, Row, SpanRow};
use anomaly::trace::TraceContext;
use serde_json::{json, Value};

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

/// Who the spans and samples belong to, and where they go.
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
    /// The resource service name stays `melt-runtime`: this constructor is the legacy launcher's, and its
    /// consumers' dashboards and anomaly baselines key on that name. fastenv's own job spans are `crate::telemetry`.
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

/// Hand one metric point to the sink. A sink that panics is caught. Never fails.
pub fn emit_metric(cfg: &TelemetryConfig, metric: MetricRow) {
    let sink = cfg.sink.clone();
    let _ = catch_unwind(AssertUnwindSafe(move || sink.emit_metric(metric)));
}

/// One reading of a container's cgroup. `None` means the file or the field was not readable, and it is named in
/// `missing`. It never means zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub cpu_usec: Option<u64>,
    pub throttled_usec: Option<u64>,
    pub memory_current: Option<u64>,
    pub memory_peak: Option<u64>,
    pub oom_kills: Option<u64>,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
    pub pids_current: Option<u64>,
    pub pids_peak: Option<u64>,
    pub missing: Vec<&'static str>,
}

/// The value of `key` in a flat keyed file (`cpu.stat`, `memory.events`).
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

/// The sum of `rbytes` and `wbytes` over every device line of `io.stat`.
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

impl Usage {
    /// Read the cgroup at `dir`. Never fails: a file or field it cannot read is named in `missing`.
    pub fn read(dir: &Path) -> Usage {
        let mut u = Usage::default();
        let mut missing = Vec::new();
        let mut file = |name: &'static str| -> Option<String> {
            let t = fs::read_to_string(dir.join(name)).ok();
            if t.is_none() {
                missing.push(name);
            }
            t
        };
        let cpu = file("cpu.stat");
        let current = file("memory.current");
        let peak = file("memory.peak");
        let events = file("memory.events");
        let io = file("io.stat");
        let pids = file("pids.current");
        let pids_peak = file("pids.peak");
        let mut field = |text: &Option<String>, name: &'static str, key: &str| -> Option<u64> {
            let v = keyed(text.as_ref()?, key);
            if v.is_none() {
                missing.push(name);
            }
            v
        };
        u.cpu_usec = field(&cpu, "cpu.stat:usage_usec", "usage_usec");
        u.throttled_usec = field(&cpu, "cpu.stat:throttled_usec", "throttled_usec");
        u.oom_kills = field(&events, "memory.events:oom_kill", "oom_kill");
        let single = |t: &Option<String>| t.as_ref()?.trim().parse::<u64>().ok();
        u.memory_current = single(&current);
        u.memory_peak = single(&peak);
        u.pids_current = single(&pids);
        u.pids_peak = single(&pids_peak);
        if let Some(t) = &io {
            let (r, w) = io_totals(t);
            u.io_read_bytes = Some(r);
            u.io_write_bytes = Some(w);
        }
        u.missing = missing;
        u
    }

    /// Add the usage summary to a lifecycle span's attributes, under the names of the registry
    /// (`anomaly::conventions::CONTAINER_*`). A value that could not be read is left out and named in
    /// `container.usage.missing`.
    pub fn add_to(&self, attributes: &mut Value) {
        let Some(map) = attributes.as_object_mut() else {
            return;
        };
        let values = [
            (conv::CONTAINER_CPU_USAGE_USEC, self.cpu_usec),
            (conv::CONTAINER_CPU_THROTTLED_USEC, self.throttled_usec),
            (conv::CONTAINER_MEMORY_PEAK_BYTES, self.memory_peak),
            (conv::CONTAINER_MEMORY_OOM_KILLS, self.oom_kills),
            (conv::CONTAINER_IO_READ_BYTES, self.io_read_bytes),
            (conv::CONTAINER_IO_WRITE_BYTES, self.io_write_bytes),
            (conv::CONTAINER_PIDS_PEAK, self.pids_peak),
        ];
        for (key, v) in values {
            if let Some(v) = v {
                map.insert(key.to_string(), json!(v));
            }
        }
        if !self.missing.is_empty() {
            map.insert(
                conv::CONTAINER_USAGE_MISSING.to_string(),
                json!(self.missing),
            );
        }
    }
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Samples one container's cgroup every interval until dropped.
pub struct Sampler {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

struct Series {
    cfg: TelemetryConfig,
    labels: Value,
    exemplar: Option<(String, String)>,
    start: i64,
}

impl Series {
    fn point(&self, name: &str, unit: &str, kind: MetricKind, value: u64, now: i64) -> MetricRow {
        let sum = kind == MetricKind::Sum;
        let value = value as f64;
        MetricRow {
            name: name.to_string(),
            unit: unit.to_string(),
            kind,
            monotonic: sum,
            temporality: if sum { 2 } else { 0 },
            start_unix_nano: if sum { self.start } else { now },
            time_unix_nano: now,
            value,
            histogram: Value::Null,
            labels: self.labels.clone(),
            exemplars: self
                .exemplar
                .iter()
                .map(|(t, s)| Exemplar {
                    trace_id: t.clone(),
                    span_id: s.clone(),
                    time_unix_nano: now,
                    value,
                })
                .collect(),
        }
    }

    fn sample(&self, dir: &Path) {
        let u = Usage::read(dir);
        let now = now_nanos();
        let (gauge, sum) = (MetricKind::Gauge, MetricKind::Sum);
        let points = [
            ("container.memory.usage", "By", gauge, u.memory_current),
            ("container.memory.peak", "By", gauge, u.memory_peak),
            ("container.pids.count", "{pid}", gauge, u.pids_current),
            ("container.cpu.time", "us", sum, u.cpu_usec),
            ("container.cpu.throttled_time", "us", sum, u.throttled_usec),
            ("container.memory.oom_kills", "{kill}", sum, u.oom_kills),
            ("container.disk.io.read", "By", sum, u.io_read_bytes),
            ("container.disk.io.write", "By", sum, u.io_write_bytes),
        ];
        for (name, unit, kind, v) in points {
            if let Some(v) = v {
                emit_metric(&self.cfg, self.point(name, unit, kind, v, now));
            }
        }
    }
}

impl Sampler {
    /// Begin sampling `cgroup`. The points carry the tenant, project, service, container and host as labels, and
    /// the start span of the workload as the exemplar.
    pub fn start(
        cfg: &TelemetryConfig,
        cgroup: PathBuf,
        service: &str,
        container: &str,
        start: Option<&TraceContext>,
    ) -> Sampler {
        let host = cfg.resource.to_json()[conv::HOST_NAME].clone();
        let (labels, _) = filter_labels([
            (conv::TENANT_ID, &json!(cfg.tenant)),
            (conv::PROJECT, &json!(cfg.project)),
            (conv::SERVICE_NAME, &json!(service)),
            (conv::CONTAINER_ID, &json!(container)),
            (conv::HOST_NAME, &host),
        ]);
        let series = Series {
            cfg: cfg.clone(),
            labels,
            exemplar: start.map(|c| (c.trace_id.clone(), c.span_id.clone())),
            start: now_nanos(),
        };
        let interval = cfg.sample_interval;
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("melt-usage-sampler".into())
            .spawn(move || {
                let (lock, cv) = &*flag;
                let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    let (guard, _) = cv
                        .wait_timeout_while(stopped, interval, |s| !*s)
                        .unwrap_or_else(|p| p.into_inner());
                    stopped = guard;
                    if *stopped {
                        return;
                    }
                    // The sample runs with the lock held, so a stop that arrives waits for it. No point is
                    // emitted after `drop` returns.
                    series.sample(&cgroup);
                }
            })
            .ok();
        Sampler { stop, thread }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        let (lock, cv) = &*self.stop;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Collect {
        spans: Mutex<Vec<SpanRow>>,
        metrics: Mutex<Vec<MetricRow>>,
    }

    impl SpanSink for Collect {
        fn emit(&self, span: SpanRow) {
            self.spans.lock().unwrap().push(span);
        }
        fn emit_metric(&self, metric: MetricRow) {
            self.metrics.lock().unwrap().push(metric);
        }
    }

    /// A fake cgroup directory under `~/tmp`, with the files a kernel gives a container.
    fn fake_cgroup(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        let d = PathBuf::from(home)
            .join("tmp")
            .join(format!("usage-unit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let w = |f: &str, t: &str| fs::write(d.join(f), t).unwrap();
        w(
            "cpu.stat",
            "usage_usec 1500000\nuser_usec 1000000\nsystem_usec 500000\nnr_periods 40\nnr_throttled 12\nthrottled_usec 250000\n",
        );
        w("memory.current", "52428800\n");
        w("memory.peak", "73400320\n");
        w("memory.events", "low 0\nhigh 0\nmax 3\noom 1\noom_kill 1\n");
        w(
            "io.stat",
            "8:0 rbytes=4096 wbytes=8192 rios=1 wios=2 dbytes=0 dios=0\n8:16 rbytes=1000 wbytes=2000 rios=1 wios=1 dbytes=0 dios=0\n",
        );
        w("pids.current", "4\n");
        w("pids.peak", "9\n");
        d
    }

    fn config(sink: &Arc<Collect>, interval: Duration) -> TelemetryConfig {
        TelemetryConfig::new(sink.clone(), "acme", "shop").with_sample_interval(interval)
    }

    #[test]
    fn a_reading_has_every_value_and_names_nothing_missing() {
        let dir = fake_cgroup("summary");
        let u = Usage::read(&dir);
        assert!(u.missing.is_empty(), "{:?}", u.missing);
        assert_eq!(u.cpu_usec, Some(1_500_000));
        assert_eq!(u.throttled_usec, Some(250_000));
        assert_eq!(u.memory_current, Some(52_428_800));
        assert_eq!(u.memory_peak, Some(73_400_320));
        assert_eq!(u.oom_kills, Some(1));
        assert_eq!(u.io_read_bytes, Some(5096));
        assert_eq!(u.io_write_bytes, Some(10192));
        assert_eq!(u.pids_current, Some(4));
        assert_eq!(u.pids_peak, Some(9));
        let mut attrs = json!({});
        u.add_to(&mut attrs);
        assert_eq!(attrs[conv::CONTAINER_IO_READ_BYTES], 5096);
        assert!(attrs.get(conv::CONTAINER_USAGE_MISSING).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_file_is_named_and_never_read_as_zero() {
        let dir = fake_cgroup("missing");
        fs::remove_file(dir.join("memory.peak")).unwrap();
        let u = Usage::read(&dir);
        assert_eq!(u.missing, vec!["memory.peak"]);
        assert_eq!(u.memory_peak, None);
        assert_eq!(u.cpu_usec, Some(1_500_000));
        let mut attrs = json!({});
        u.add_to(&mut attrs);
        assert_eq!(attrs[conv::CONTAINER_USAGE_MISSING], json!(["memory.peak"]));
        assert!(attrs.get(conv::CONTAINER_MEMORY_PEAK_BYTES).is_none());
        let gone = Usage::read(&dir.join("gone"));
        assert_eq!(gone.missing.len(), 7);
        let _ = fs::remove_dir_all(dir);
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ok() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_sampler_emits_labeled_points_with_the_start_span_as_exemplar_and_skips_a_missing_file() {
        let dir = fake_cgroup("sampler");
        fs::remove_file(dir.join("memory.peak")).unwrap();
        let sink = Arc::new(Collect::default());
        let start = TraceContext::fresh().unwrap();
        let s = Sampler::start(
            &config(&sink, Duration::from_millis(10)),
            dir.clone(),
            "web",
            "web-1",
            Some(&start),
        );
        wait_for("points", || sink.metrics.lock().unwrap().len() >= 14);
        drop(s);
        let metrics = sink.metrics.lock().unwrap();
        let names: std::collections::BTreeSet<_> =
            metrics.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains("container.cpu.time"));
        assert!(names.contains("container.memory.usage"));
        assert!(!names.contains("container.memory.peak"), "{names:?}");
        for m in metrics.iter() {
            m.validate().unwrap();
            let labels = m.labels.as_object().unwrap();
            for key in [
                conv::TENANT_ID,
                conv::PROJECT,
                conv::SERVICE_NAME,
                conv::CONTAINER_ID,
            ] {
                assert!(labels.contains_key(key), "{} lacks {key}", m.name);
            }
            assert!(labels
                .keys()
                .all(|k| conv::METRIC_LABELS.contains(&k.as_str())));
            assert_eq!(labels[conv::CONTAINER_ID], "web-1");
            assert_eq!(m.exemplars.len(), 1);
            assert_eq!(m.exemplars[0].trace_id, start.trace_id);
            assert_eq!(m.exemplars[0].span_id, start.span_id);
        }
        let cpu = metrics
            .iter()
            .find(|m| m.name == "container.cpu.time")
            .unwrap();
        assert!(cpu.monotonic && cpu.kind == MetricKind::Sum && cpu.value == 1_500_000.0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn no_point_arrives_after_the_sampler_is_stopped() {
        // The files stay readable, so only the stop can explain a silent sink.
        let dir = fake_cgroup("stopped");
        let sink = Arc::new(Collect::default());
        let s = Sampler::start(
            &config(&sink, Duration::from_millis(5)),
            dir.clone(),
            "web",
            "web-1",
            None,
        );
        wait_for("first points", || !sink.metrics.lock().unwrap().is_empty());
        drop(s);
        let at_stop = sink.metrics.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(sink.metrics.lock().unwrap().len(), at_stop);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_panicking_sink_and_an_unreadable_cgroup_stop_nothing() {
        struct Panicking;
        impl SpanSink for Panicking {
            fn emit(&self, _: SpanRow) {}
            fn emit_metric(&self, _: MetricRow) {
                panic!("sink exploded");
            }
        }
        let dir = fake_cgroup("panic");
        let cfg = TelemetryConfig::new(Arc::new(Panicking), "acme", "shop")
            .with_sample_interval(Duration::from_millis(5));
        let s = Sampler::start(&cfg, dir.clone(), "web", "web-1", None);
        std::thread::sleep(Duration::from_millis(50));
        let _ = fs::remove_dir_all(&dir);
        std::thread::sleep(Duration::from_millis(30));
        drop(s);
    }
}
