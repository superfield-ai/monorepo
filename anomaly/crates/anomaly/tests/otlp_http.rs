//! End to end: the buffered exporter posts OTLP/HTTP to a receiver in this process, over real sockets, with the
//! real client. Covers the authority path (a bearer header reaches the receiver, a refusal is final and counted),
//! the failure path (a down endpoint loses no rows, a retryable status keeps them, the bounded queue still counts
//! drops), and trace context arriving unchanged.

use anomaly::exporter::{Exporter, ExporterConfig};
use anomaly::model::{LogRow, Row, SpanRow};
use anomaly::otlp::{OtlpHttp, OtlpHttpConfig};
use anomaly::trace::TraceContext;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Received {
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

/// A minimal HTTP/1.1 receiver: one request per connection, answered with the configured status and body.
struct Receiver {
    endpoint: String,
    requests: Arc<Mutex<Vec<Received>>>,
    status: Arc<AtomicU16>,
    reply: Arc<Mutex<String>>,
    delay_ms: Arc<AtomicU64>,
    seen: Arc<AtomicU64>,
}

impl Receiver {
    fn start() -> Receiver {
        Receiver::on(TcpListener::bind("127.0.0.1:0").unwrap())
    }

    fn on(listener: TcpListener) -> Receiver {
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let r = Receiver {
            endpoint,
            requests: Arc::default(),
            status: Arc::new(AtomicU16::new(200)),
            reply: Arc::new(Mutex::new("{}".into())),
            delay_ms: Arc::new(AtomicU64::new(0)),
            seen: Arc::new(AtomicU64::new(0)),
        };
        let (requests, status, reply, delay, seen) = (
            r.requests.clone(),
            r.status.clone(),
            r.reply.clone(),
            r.delay_ms.clone(),
            r.seen.clone(),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let Some(received) = read_request(&stream) else {
                    continue;
                };
                requests.lock().unwrap().push(received);
                seen.fetch_add(1, Ordering::SeqCst);
                let wait = delay.load(Ordering::SeqCst);
                if wait > 0 {
                    std::thread::sleep(Duration::from_millis(wait));
                }
                let body = reply.lock().unwrap().clone();
                let _ = write!(
                    &stream,
                    "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status.load(Ordering::SeqCst),
                    body.len(),
                    body
                );
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        });
        r
    }

    fn received(&self) -> Vec<Received> {
        self.requests.lock().unwrap().clone()
    }

    fn wait_for_requests(&self, n: u64, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        while self.seen.load(Ordering::SeqCst) < n {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }
}

fn read_request(stream: &TcpStream) -> Option<Received> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let path = parts.next()?.to_string();
    assert_eq!(method, "POST");
    let mut headers = Vec::new();
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        let (name, value) = h.split_once(':')?;
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().ok()?;
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    let body = serde_json::from_slice(&body).ok()?;
    Some(Received {
        path,
        headers,
        body,
    })
}

fn span(trace: &TraceContext, parent: Option<&str>, name: &str) -> Row {
    Row::Span(SpanRow {
        trace_id: trace.trace_id.clone(),
        span_id: trace.span_id.clone(),
        parent_span_id: parent.map(str::to_string),
        name: name.into(),
        kind: 2,
        start_unix_nano: 1_700_000_000_000_000_000,
        end_unix_nano: 1_700_000_000_000_500_000,
        status_code: 1,
        status_message: None,
        attributes: json!({"http.method": "GET", "retries": 2}),
        resource: json!({"service.name": "melt-app", "melt.tier": "app"}),
        events: json!([]),
    })
}

fn log(trace: &TraceContext, body: &str) -> Row {
    Row::Log(LogRow {
        time_unix_nano: 1_700_000_000_000_100_000,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: body.into(),
        trace_id: Some(trace.trace_id.clone()),
        span_id: Some(trace.span_id.clone()),
        attributes: json!({}),
        resource: json!({"service.name": "melt-app", "melt.tier": "app"}),
    })
}

fn exporter(cfg: OtlpHttpConfig, interval: Duration, capacity: usize) -> Exporter {
    Exporter::start_with(
        OtlpHttp::new(cfg).unwrap(),
        ExporterConfig {
            capacity,
            interval,
            ..ExporterConfig::default()
        },
    )
}

fn spans_in(req: &Received) -> Vec<Value> {
    req.body["resourceSpans"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|rs| rs["scopeSpans"].as_array().unwrap().iter())
        .flat_map(|ss| ss["spans"].as_array().unwrap().iter().cloned())
        .collect()
}

fn header<'a>(req: &'a Received, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

#[test]
fn spans_and_logs_reach_the_collector_with_trace_context_unchanged() {
    let rx = Receiver::start();
    let ex = exporter(
        OtlpHttpConfig::new(&rx.endpoint),
        Duration::from_millis(50),
        100,
    );
    // The trace starts outside this process, in a browser header, and must arrive as the same trace.
    let incoming = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let root = TraceContext::parse(incoming).unwrap();
    let child = root.child().unwrap();
    assert!(ex.submit(span(&root, None, "GET /api")));
    assert!(ex.submit(span(&child, Some(&root.span_id), "SELECT")));
    assert!(ex.submit(log(&child, "query ran for ada@example.com")));
    assert!(ex.flush(Duration::from_secs(5)));
    let stats = ex.stats();
    assert_eq!(
        (
            stats.written_spans,
            stats.written_logs,
            stats.dropped,
            stats.rejected,
            stats.flush_errors
        ),
        (2, 1, 0, 0, 0)
    );
    ex.shutdown();

    let got = rx.received();
    let traces = got.iter().find(|r| r.path == "/v1/traces").unwrap();
    let logs = got.iter().find(|r| r.path == "/v1/logs").unwrap();
    assert_eq!(header(traces, "content-type"), Some("application/json"));
    let spans = spans_in(traces);
    assert_eq!(spans.len(), 2);
    let api = spans
        .iter()
        .find(|s| s["name"] == json!("GET /api"))
        .unwrap();
    let sql = spans.iter().find(|s| s["name"] == json!("SELECT")).unwrap();
    assert_eq!(api["traceId"], json!(root.trace_id));
    assert_eq!(api["spanId"], json!(root.span_id));
    assert!(api.get("parentSpanId").is_none());
    assert_eq!(sql["traceId"], json!(root.trace_id));
    assert_eq!(sql["spanId"], json!(child.span_id));
    assert_eq!(sql["parentSpanId"], json!(root.span_id));
    // The receiver can rebuild the exact header that started the trace.
    let rebuilt = TraceContext {
        trace_id: api["traceId"].as_str().unwrap().into(),
        span_id: api["spanId"].as_str().unwrap().into(),
        sampled: true,
    };
    assert_eq!(rebuilt.to_header(), incoming);
    assert_eq!(api["startTimeUnixNano"], json!("1700000000000000000"));
    assert_eq!(api["kind"], json!(2));
    assert!(api["attributes"]
        .as_array()
        .unwrap()
        .contains(&json!({"key": "retries", "value": {"intValue": "2"}})));
    assert!(traces.body["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .unwrap()
        .contains(&json!({"key": "melt.tier", "value": {"stringValue": "app"}})));

    let record = &logs.body["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
    assert_eq!(record["traceId"], json!(child.trace_id));
    assert_eq!(record["spanId"], json!(child.span_id));
    let body = record["body"]["stringValue"].as_str().unwrap();
    assert!(
        !body.contains("ada@example.com"),
        "scrubbed before it leaves: {body}"
    );
    assert!(body.starts_with("query ran for"));
}

#[test]
fn the_bearer_header_reaches_the_collector_and_a_refusal_is_final_and_counted() {
    let rx = Receiver::start();
    let mut cfg = OtlpHttpConfig::new(&rx.endpoint);
    cfg.headers
        .push(("Authorization".into(), "Bearer collector-token".into()));
    let ex = exporter(cfg, Duration::from_millis(50), 100);
    let t = TraceContext::fresh().unwrap();
    ex.submit(span(&t, None, "authorised"));
    assert!(ex.flush(Duration::from_secs(5)));
    assert_eq!(ex.stats().written_spans, 1);
    let first = &rx.received()[0];
    assert_eq!(
        header(first, "authorization"),
        Some("Bearer collector-token")
    );

    // The receiver now refuses the credential. The rows are counted as rejected, and nothing is retried.
    rx.status.store(401, Ordering::SeqCst);
    ex.submit(span(&TraceContext::fresh().unwrap(), None, "refused"));
    ex.submit(span(&TraceContext::fresh().unwrap(), None, "refused too"));
    assert!(
        ex.flush(Duration::from_secs(5)),
        "a final refusal drains the queue"
    );
    std::thread::sleep(Duration::from_millis(300));
    let stats = ex.stats();
    assert_eq!(
        (
            stats.written_spans,
            stats.rejected,
            stats.flush_errors,
            stats.dropped
        ),
        (1, 2, 1, 0)
    );
    assert_eq!(
        rx.received().len(),
        2,
        "one accepted request, one refused, no retry"
    );
    ex.shutdown();
}

#[test]
fn a_down_endpoint_loses_no_rows_and_they_arrive_when_it_returns() {
    // Reserve a port, then release it so the connection is refused.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let ex = exporter(
        OtlpHttpConfig::new(format!("http://{addr}")),
        Duration::from_millis(20),
        100,
    );
    let traces: Vec<TraceContext> = (0..3).map(|_| TraceContext::fresh().unwrap()).collect();
    for (i, t) in traces.iter().enumerate() {
        assert!(ex.submit(span(t, None, &format!("while-down-{i}"))));
    }
    assert!(
        !ex.flush(Duration::from_millis(400)),
        "nothing can be written while the endpoint is down"
    );
    let down = ex.stats();
    assert!(down.flush_errors >= 1, "{down:?}");
    assert_eq!(
        (down.written_spans, down.dropped, down.rejected),
        (0, 0, 0),
        "{down:?}"
    );

    let rx = Receiver::on(TcpListener::bind(addr).unwrap());
    assert!(
        ex.flush(Duration::from_secs(5)),
        "the queue drains once the endpoint is back"
    );
    let up = ex.stats();
    assert_eq!((up.written_spans, up.dropped), (3, 0), "{up:?}");
    ex.shutdown();
    let mut ids: Vec<String> = rx
        .received()
        .iter()
        .flat_map(spans_in)
        .map(|s| s["spanId"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids.dedup();
    let mut want: Vec<String> = traces.iter().map(|t| t.span_id.clone()).collect();
    want.sort();
    assert_eq!(
        ids, want,
        "every row submitted while down arrived exactly once"
    );
}

#[test]
fn a_retryable_status_keeps_the_rows_until_the_collector_accepts_them() {
    let rx = Receiver::start();
    rx.status.store(503, Ordering::SeqCst);
    let ex = exporter(
        OtlpHttpConfig::new(&rx.endpoint),
        Duration::from_millis(20),
        100,
    );
    let t = TraceContext::fresh().unwrap();
    ex.submit(span(&t, None, "kept"));
    ex.submit(log(&t, "kept log"));
    assert!(!ex.flush(Duration::from_millis(400)));
    assert!(rx.wait_for_requests(1, Duration::from_secs(2)));
    let s = ex.stats();
    assert_eq!(
        (s.written_spans, s.written_logs, s.rejected, s.dropped),
        (0, 0, 0, 0),
        "{s:?}"
    );
    assert!(s.flush_errors >= 1);
    rx.status.store(200, Ordering::SeqCst);
    assert!(ex.flush(Duration::from_secs(5)));
    let s = ex.stats();
    assert_eq!(
        (s.written_spans, s.written_logs, s.dropped),
        (1, 1, 0),
        "{s:?}"
    );
    ex.shutdown();
    let got = rx.received();
    let last_traces = got.iter().rfind(|r| r.path == "/v1/traces").unwrap();
    assert_eq!(spans_in(last_traces)[0]["spanId"], json!(t.span_id));
    assert!(got.iter().any(|r| r.path == "/v1/logs"));
}

#[test]
fn the_bounded_queue_still_counts_drops_while_the_endpoint_hangs() {
    let rx = Receiver::start();
    rx.delay_ms.store(1_500, Ordering::SeqCst);
    rx.status.store(503, Ordering::SeqCst);
    let capacity = 4;
    let ex = Exporter::start_with(
        OtlpHttp::new(OtlpHttpConfig::new(&rx.endpoint)).unwrap(),
        ExporterConfig {
            capacity,
            batch: capacity,
            interval: Duration::from_secs(30),
        },
    );
    // The first full batch is taken by the writer and sits in a request the receiver will not answer yet.
    for i in 0..capacity {
        assert!(ex.submit(span(
            &TraceContext::fresh().unwrap(),
            None,
            &format!("in-flight-{i}")
        )));
    }
    assert!(rx.wait_for_requests(1, Duration::from_secs(5)));
    // Ten more rows into a queue of four: six are displaced and counted, submit never blocks.
    let mut kept = 0;
    for i in 0..10 {
        if ex.submit(span(
            &TraceContext::fresh().unwrap(),
            None,
            &format!("queued-{i}"),
        )) {
            kept += 1;
        }
    }
    assert_eq!(kept, capacity);
    let s = ex.stats();
    assert_eq!(
        (s.submitted, s.dropped, s.written_spans),
        (14, 6, 0),
        "{s:?}"
    );
    // The hung request ends in a retryable refusal, so its four rows come back to the front of the full queue
    // and the oldest four are dropped. Shutdown then cannot drain a refusing endpoint, and counts the rest.
    ex.flush(Duration::from_secs(3));
    let s = ex.stats();
    assert!(s.dropped >= 10, "{s:?}");
    assert_eq!(s.written_spans, 0);
    assert!(s.flush_errors >= 1);
}

#[test]
fn a_partial_success_answer_counts_the_refused_items() {
    let rx = Receiver::start();
    *rx.reply.lock().unwrap() =
        r#"{"partialSuccess":{"rejectedSpans":"1","errorMessage":"too old"}}"#.into();
    let ex = exporter(
        OtlpHttpConfig::new(&rx.endpoint),
        Duration::from_millis(20),
        100,
    );
    ex.submit(span(&TraceContext::fresh().unwrap(), None, "a"));
    ex.submit(span(&TraceContext::fresh().unwrap(), None, "b"));
    assert!(ex.flush(Duration::from_secs(5)));
    let s = ex.stats();
    assert_eq!(
        (s.written_spans, s.rejected, s.flush_errors),
        (1, 1, 0),
        "{s:?}"
    );
    ex.shutdown();
}

#[test]
fn an_invalid_row_is_rejected_locally_and_never_sent() {
    let rx = Receiver::start();
    let ex = exporter(
        OtlpHttpConfig::new(&rx.endpoint),
        Duration::from_millis(20),
        100,
    );
    let mut bad = span(&TraceContext::fresh().unwrap(), None, "bad");
    if let Row::Span(s) = &mut bad {
        s.trace_id = "not-hex".into();
    }
    ex.submit(bad);
    assert!(ex.flush(Duration::from_secs(5)));
    let s = ex.stats();
    assert_eq!(
        (s.written_spans, s.rejected, s.flush_errors),
        (0, 1, 0),
        "{s:?}"
    );
    ex.shutdown();
    assert!(rx.received().is_empty(), "nothing was posted");
}
