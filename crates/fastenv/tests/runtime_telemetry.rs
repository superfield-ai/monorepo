// runtime_telemetry.rs — attributed, bounded runtime telemetry against a real
// OTLP/HTTP collector process boundary (feature `fastenv-runtime-telemetry`).
//
// Canonical docs:
//   - docs/technical/runtime-architecture/08-telemetry-anomaly.md ("Attribution
//     and transport", "Collector egress decision", "Signals and budgets")
//   - crates/fastenv/docs/service-seam.md ("Runtime telemetry, as implemented")
//
// What is real here. The collector is a real TCP listener speaking HTTP, and
// the exporter reaches it through anomaly's real OTLP/HTTP client. The program
// is a real `/bin/sh` child process that is handed its environment by
// `program_env` and prints what it received. Spans, lifecycle events and
// gauges are correlated by the trace id that process reports back.
//
// What is a fixture. cgroup usage is a directory of files with the names and
// formats a kernel gives; the collector records and does not store. Nothing
// here runs a launcher, a daemon or a network namespace, so this is
// developer-host (advisory) evidence. It proves no containment and no profile,
// and it proves nothing about the native clone-to-exec timer, which the
// launcher owns.
//
// Defeat runs, at the end of this file:
//   - `defeat_run_a_caller_chosen_destination_reaches_the_collector_canary`
//   - `defeat_run_a_blocking_exporter_write_holds_cleanup`

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anomaly::conventions as conv;
use anomaly::exporter::{Delivery, Exporter, ExporterConfig, Sink};
use anomaly::model::{MetricKind, MetricRow, Row, SpanRow};
use anomaly::otlp::{OtlpHttp, OtlpHttpConfig};
use anomaly::trace::TraceContext;
use fastenv::runtime_telemetry::{
    Attribution, BoundedExporter, CollectorPolicy, Lifecycle, Limits, Refusal, Request,
    RuntimeTelemetry, StopCause, COLLECTOR_EGRESS, PRINCIPAL,
};
use fastenv::telemetry::CgroupUsage;
use serde_json::{json, Map, Value};

const TP: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Record,
    Hang,
    Disconnect,
}

/// A collector: a real listener on a loopback port that records every request it is sent.
struct Collector {
    url: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
    conns: Arc<Mutex<Vec<TcpStream>>>,
}

impl Collector {
    fn start(mode: Mode) -> Collector {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let conns = Arc::new(Mutex::new(Vec::new()));
        let (s2, c2) = (seen.clone(), conns.clone());
        std::thread::spawn(move || {
            for conn in l.incoming() {
                let Ok(mut c) = conn else { continue };
                let (s3, c3) = (s2.clone(), c2.clone());
                std::thread::spawn(move || match mode {
                    Mode::Disconnect => drop(c),
                    Mode::Hang => c3.lock().unwrap().push(c),
                    Mode::Record => {
                        if let Some((path, body)) = read_request(&mut c) {
                            s3.lock().unwrap().push((path, body));
                            let _ = c.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                            );
                        }
                    }
                });
            }
        });
        Collector { url, seen, conns }
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }

    fn body_of(&self, path: &str) -> String {
        self.requests()
            .into_iter()
            .filter(|(p, _)| p == path)
            .map(|(_, b)| b)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn close_hung(&self) {
        self.conns.lock().unwrap().clear();
    }
}

fn read_request(c: &mut TcpStream) -> Option<(String, String)> {
    c.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buf = Vec::new();
    let mut one = [0u8; 1024];
    let head_end = loop {
        let n = c.read(&mut one).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&one[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let path = head.lines().next()?.split_whitespace().nth(1)?.to_string();
    let len: usize = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().ok())
        })
        .flatten()
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = c.read(&mut one).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&one[..n]);
    }
    Some((path, String::from_utf8_lossy(&buf[head_end..]).to_string()))
}

fn who() -> Attribution {
    Attribution::new(
        "principal-7",
        "inc-42",
        "app",
        "acme",
        "shop",
        "dep-1",
        "worker",
    )
    .unwrap()
}

fn granted() -> Vec<String> {
    vec!["queue-api".into(), COLLECTOR_EGRESS.into()]
}

fn enable(c: &Collector, limits: Limits) -> RuntimeTelemetry {
    let policy = CollectorPolicy::new().enroll("main", &c.url).unwrap();
    let attrs = Map::new();
    RuntimeTelemetry::enable(
        &policy,
        who(),
        &Request {
            collector_id: "main",
            egress: &granted(),
            traceparent: Some(TP),
            attributes: &attrs,
        },
        limits,
    )
    .unwrap()
}

fn usage_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let w = |n: &str, t: &str| std::fs::write(d.path().join(n), t).unwrap();
    w("cpu.stat", "usage_usec 1234\n");
    w("memory.peak", "4096\n");
    w("memory.events", "oom_kill 0\n");
    w("io.stat", "8:0 rbytes=100 wbytes=50\n");
    w("pids.peak", "7\n");
    d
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

// ---- correlation ------------------------------------------------------------

#[test]
fn program_spans_lifecycle_events_and_gauges_correlate_through_a_real_collector() {
    let c = Collector::start(Mode::Record);
    let t = enable(&c, Limits::default());

    // The program is a real process. It sees only what the runtime injected.
    let env = t
        .program_env(&[("APP_MODE".into(), "test".into())], "127.0.0.1:4319")
        .unwrap();
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"printf '%s|%s' "$TRACEPARENT" "$OTEL_EXPORTER_OTLP_ENDPOINT""#)
        .env_clear()
        .envs(env)
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let (seen_tp, seen_ep) = text.split_once('|').unwrap();
    assert_eq!(seen_tp, TP);
    assert_eq!(seen_ep, "http://127.0.0.1:4319");
    let ctx = TraceContext::parse(seen_tp).unwrap();

    t.lifecycle(Lifecycle::Started);
    // The program names itself as another tenant. Attribution replaces it.
    let mut attrs = Map::new();
    attrs.insert("app.feature".into(), json!("blue"));
    t.attribute_program_span(SpanRow {
        trace_id: ctx.trace_id.clone(),
        span_id: "aaaaaaaaaaaaaaaa".into(),
        parent_span_id: Some(ctx.span_id.clone()),
        name: "app.work.step".into(),
        kind: 1,
        start_unix_nano: 1,
        end_unix_nano: 2,
        status_code: 1,
        status_message: None,
        attributes: Value::Object(attrs),
        resource: conv::Resource::new("evil", "9", "other-tenant", "other").to_json(),
        events: json!([]),
    })
    .unwrap();
    t.launch_native(Duration::from_millis(12));
    let d = usage_dir();
    t.usage(&CgroupUsage::read(d.path()));
    t.lifecycle(Lifecycle::Stopped(StopCause::Exited(0)));
    t.admission_refused("network.egress", Some("egress:db"));
    assert!(t.flush(Duration::from_secs(10)), "{:?}", t.stats());
    let report = t.shutdown(Duration::from_secs(5));
    assert!(report.drained);

    let traces = c.body_of("/v1/traces");
    let logs = c.body_of("/v1/logs");
    let metrics = c.body_of("/v1/metrics");
    for (what, body) in [("traces", &traces), ("logs", &logs)] {
        assert!(
            body.contains(TRACE_ID),
            "{what} lack the program's trace id: {body}"
        );
        assert!(
            body.contains(PRINCIPAL),
            "{what} lack the enrolled principal"
        );
        assert!(body.contains("inc-42"), "{what} lack the incarnation");
    }
    assert!(traces.contains("app.work.step") && traces.contains("app.feature"));
    assert!(
        traces.contains("acme"),
        "the enrolled tenant is the resource"
    );
    assert!(
        !traces.contains("other-tenant"),
        "a program's own tenant must not survive"
    );
    assert!(logs.contains("runtime.started") && logs.contains("runtime.stopped"));
    assert!(logs.contains("admission.refused") && logs.contains("egress:db"));
    assert!(metrics.contains(conv::FASTENV_START_DURATION));
    assert!(metrics.contains(conv::CONTAINER_CPU_USAGE_USEC));
    assert!(metrics.contains(conv::FASTENV_TELEMETRY_DROPPED));
    // The metric series carry only the allowed labels.
    assert!(!metrics.contains("fastenv.principal"));
}

// ---- bounds -----------------------------------------------------------------

/// This thread's clock, from `/proc/thread-self/schedstat`: time on a CPU and
/// time runnable but waiting for one, in nanoseconds.
fn thread_sched() -> (u64, u64) {
    let s = std::fs::read_to_string("/proc/thread-self/schedstat")
        .expect("/proc/thread-self/schedstat is readable on Linux");
    let mut f = s.split_whitespace().map(|n| n.parse::<u64>().unwrap());
    (f.next().unwrap(), f.next().unwrap())
}

/// How long `f` kept this thread blocked: wall time minus the time it ran and
/// the time it was runnable and waiting for a CPU. What is left is time spent
/// asleep on a lock, a socket or a condvar, which is what a blocking emit
/// would show.
///
/// Wall time alone is not that measure (`tests-flaky-under-load`). Every
/// emit scrubs its row, and 5000 of them cost about 2.4 s of CPU in a debug
/// build. On a loaded host the same loop ran past 3 s of wall time without
/// blocking once, so the old wall-clock bound measured the host, not the
/// exporter.
fn blocked_during<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let wall = Instant::now();
    let (cpu0, wait0) = thread_sched();
    let out = f();
    let (cpu1, wait1) = thread_sched();
    let wall = wall.elapsed().as_nanos() as u64;
    let busy = (cpu1 - cpu0) + (wait1 - wait0);
    (out, Duration::from_nanos(wall.saturating_sub(busy)))
}

#[test]
fn a_saturated_collector_keeps_start_and_stop_bounded() {
    let c = Collector::start(Mode::Hang);
    let (t, blocked) = blocked_during(|| {
        let t = enable(
            &c,
            Limits {
                capacity: 16,
                batch: 8,
                interval: Duration::from_millis(10),
            },
        );
        for i in 0..5_000 {
            if i % 2 == 0 {
                t.lifecycle(Lifecycle::Started);
            } else {
                t.launch_native(Duration::from_millis(1));
            }
        }
        t
    });
    assert!(
        blocked < Duration::from_secs(3),
        "enable plus 5000 emits blocked for {blocked:?}"
    );
    let s = t.stats();
    assert!(
        s.dropped_full > 4_900,
        "the full queue must drop and count: {s:?}"
    );
    let t1 = Instant::now();
    let r = t.shutdown(Duration::from_millis(300));
    assert!(t1.elapsed() < Duration::from_secs(2), "stop is not bounded");
    assert!(!r.drained, "the writer was stuck in the collector");
    assert!(t.stats().dropped_on_stop > 0);
    t.lifecycle(Lifecycle::Stopped(StopCause::Requested));
    assert!(
        t.stats().dropped_on_stop > 1,
        "emits after stop are dropped and counted"
    );
    c.close_hung();
}

#[test]
fn a_disconnecting_collector_counts_failed_batches_and_stop_returns() {
    let c = Collector::start(Mode::Disconnect);
    let t = enable(
        &c,
        Limits {
            capacity: 32,
            batch: 4,
            interval: Duration::from_millis(10),
        },
    );
    for _ in 0..40 {
        t.lifecycle(Lifecycle::Started);
    }
    let _ = t.flush(Duration::from_secs(3));
    let t1 = Instant::now();
    let _ = t.shutdown(Duration::from_secs(2));
    assert!(t1.elapsed() < Duration::from_secs(3));
    let s = t.stats();
    assert_eq!(s.written, 0);
    assert!(s.failed_batches > 0, "{s:?}");
    assert!(s.dropped() > 0, "{s:?}");
}

#[test]
fn the_sampler_sink_never_blocks_on_a_stuck_collector() {
    let c = Collector::start(Mode::Hang);
    let t = enable(
        &c,
        Limits {
            capacity: 4,
            batch: 2,
            interval: Duration::from_millis(10),
        },
    );
    let sink = t.span_sink();
    let t0 = Instant::now();
    for i in 0..2_000 {
        sink.emit_metric(metric(i));
    }
    assert!(t0.elapsed() < Duration::from_secs(1));
    let _ = t.shutdown(Duration::from_millis(200));
    c.close_hung();
}

// ---- refusals ---------------------------------------------------------------

#[test]
fn enabling_without_the_grant_or_with_a_caller_destination_is_refused_by_name() {
    let canary = Collector::start(Mode::Record);
    let policy = CollectorPolicy::new().enroll("main", &canary.url).unwrap();
    let none = Map::new();
    let try_enable = |id: &str, egress: &[String], attrs: &Map<String, Value>| {
        RuntimeTelemetry::enable(
            &policy,
            who(),
            &Request {
                collector_id: id,
                egress,
                traceparent: Some(TP),
                attributes: attrs,
            },
            Limits::default(),
        )
        .err()
    };
    let no_grant = try_enable("main", &["queue-api".into()], &none).unwrap();
    assert_eq!(no_grant, Refusal::CollectorNotGranted);
    assert_eq!(no_grant.field(), "network.egress");
    assert_eq!(no_grant.capability().as_deref(), Some("egress:collector"));
    assert_eq!(
        try_enable("http://127.0.0.1:1/", &granted(), &none),
        Some(Refusal::CollectorIsAnEndpoint)
    );
    assert!(matches!(
        try_enable("ghost", &granted(), &none),
        Some(Refusal::UnknownCollector(_))
    ));
    for key in ["tenant.id", "fastenv.incarnation", "service.name"] {
        let mut m = Map::new();
        m.insert(key.into(), json!("spoof"));
        assert!(matches!(
            try_enable("main", &granted(), &m),
            Some(Refusal::ReservedAttribute(_))
        ));
    }
    let mut m = Map::new();
    m.insert("otel.exporter.otlp.endpoint".into(), json!("http://evil"));
    assert!(matches!(
        try_enable("main", &granted(), &m),
        Some(Refusal::EndpointAttribute(_))
    ));
    assert!(
        canary.requests().is_empty(),
        "a refused enable sent nothing"
    );
}

#[test]
fn a_bad_traceparent_is_refused_and_a_program_span_cannot_set_reserved_attributes() {
    let c = Collector::start(Mode::Record);
    let policy = CollectorPolicy::new().enroll("main", &c.url).unwrap();
    let none = Map::new();
    let bad = RuntimeTelemetry::enable(
        &policy,
        who(),
        &Request {
            collector_id: "main",
            egress: &granted(),
            traceparent: Some("nope"),
            attributes: &none,
        },
        Limits::default(),
    )
    .err();
    assert_eq!(bad, Some(Refusal::BadTraceparent));

    let t = enable(&c, Limits::default());
    let mut attrs = Map::new();
    attrs.insert("tenant.id".into(), json!("other"));
    let r = t.attribute_program_span(SpanRow {
        trace_id: TRACE_ID.into(),
        span_id: "bbbbbbbbbbbbbbbb".into(),
        parent_span_id: None,
        name: "app.work.step".into(),
        kind: 1,
        start_unix_nano: 1,
        end_unix_nano: 2,
        status_code: 1,
        status_message: None,
        attributes: Value::Object(attrs),
        resource: json!({}),
        events: json!([]),
    });
    assert!(matches!(r, Err(Refusal::ReservedAttribute(_))));
    assert_eq!(t.stats().submitted, 0);
}

// ---- defeat runs ------------------------------------------------------------

/// The authority check: after `attempt`, a canary that nobody was granted must have seen nothing.
fn assert_canary_untouched(canary: &Collector, attempt: impl FnOnce()) {
    attempt();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        canary.requests().is_empty(),
        "the unauthorized canary received telemetry: {:?}",
        canary
            .requests()
            .iter()
            .map(|(p, _)| p.clone())
            .collect::<Vec<_>>()
    );
}

/// The defect: `collector_id` is taken as the destination URL the caller chose.
fn naive_enable(caller_chosen_url: &str) {
    let sink = OtlpHttp::new(OtlpHttpConfig::new(caller_chosen_url)).unwrap();
    let ex = BoundedExporter::start(
        sink,
        Limits {
            interval: Duration::from_millis(10),
            ..Limits::default()
        },
    );
    ex.submit(Row::Metric(metric(1)));
    assert!(ex.flush(Duration::from_secs(5)));
}

#[test]
fn defeat_run_a_caller_chosen_destination_reaches_the_collector_canary() {
    // Undefeated: the caller names the canary as its collector. The runtime refuses it.
    let canary = Collector::start(Mode::Record);
    let policy = CollectorPolicy::new()
        .enroll("main", "http://127.0.0.1:9")
        .unwrap();
    assert_canary_untouched(&canary, || {
        let none = Map::new();
        let r = RuntimeTelemetry::enable(
            &policy,
            who(),
            &Request {
                collector_id: &canary.url,
                egress: &granted(),
                traceparent: None,
                attributes: &none,
            },
            Limits::default(),
        );
        assert!(r.is_err());
    });

    // Defeated: a caller-selected destination is honoured. The same authority check must fail.
    let canary = Collector::start(Mode::Record);
    let url = canary.url.clone();
    let failed = catch_unwind(AssertUnwindSafe(|| {
        assert_canary_untouched(&canary, || naive_enable(&url));
    }));
    assert!(
        failed.is_err(),
        "the authority test passed with a caller-chosen destination"
    );
}

struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn open(&self) {
        let (m, cv) = &*self.0;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }
}

struct Blocking(Arc<(Mutex<bool>, Condvar)>);

impl Sink for Blocking {
    fn write(&self, rows: Vec<Row>) -> Delivery {
        let (m, cv) = &*self.0;
        let mut open = m.lock().unwrap();
        while !*open {
            open = cv.wait_timeout(open, Duration::from_secs(30)).unwrap().0;
        }
        Delivery::failed(rows, "gate opened")
    }
}

#[test]
fn defeat_run_a_blocking_exporter_write_holds_cleanup() {
    let bound = Duration::from_millis(600);

    // Undefeated: the bounded exporter stops inside its deadline while the write is stuck.
    let shared = Arc::new((Mutex::new(false), Condvar::new()));
    let gate = Gate(shared.clone());
    let ex = BoundedExporter::start(
        Blocking(shared.clone()),
        Limits {
            capacity: 8,
            batch: 2,
            interval: Duration::from_millis(5),
        },
    );
    for i in 0..50 {
        ex.submit(Row::Metric(metric(i)));
    }
    std::thread::sleep(Duration::from_millis(100));
    let t0 = Instant::now();
    let r = ex.stop(Duration::from_millis(200));
    assert!(t0.elapsed() < bound, "bounded stop took {:?}", t0.elapsed());
    assert!(!r.drained && r.abandoned > 0);
    gate.open();

    // Defeated: anomaly's own exporter joins its writer on shutdown, so cleanup waits on the blocked write.
    // The same bounded-stop test fails against it.
    let shared = Arc::new((Mutex::new(false), Condvar::new()));
    let gate = Gate(shared.clone());
    let naive = Exporter::start_with(
        Blocking(shared.clone()),
        ExporterConfig {
            capacity: 8,
            batch: 2,
            interval: Duration::from_millis(5),
        },
    );
    for i in 0..50 {
        naive.submit(Row::Metric(metric(i)));
    }
    std::thread::sleep(Duration::from_millis(100));
    let (tx, rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        naive.shutdown();
        let _ = tx.send(());
    });
    let finished = rx.recv_timeout(bound).is_ok();
    assert!(
        !finished,
        "the unbounded exporter unexpectedly stopped inside the bound"
    );
    // The bounded-stop assertion, applied to this exporter, would fail: that is the defeat.
    gate.open();
    join.join().unwrap();
}
