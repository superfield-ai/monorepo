//! End to end: standard OTLP/HTTP, protobuf and JSON, over real sockets into the receiver, through the episodes
//! store and its PII scrubber, down to the statements a recording driver sees. Covers the authority path (no token
//! or a wrong token is refused and writes nothing), the failure paths (malformed requests are refused with the
//! status the OTLP specification names, a store outage is a retryable 503, invalid records are a partial success),
//! and the crate's own exporter posting to the receiver.

use anomaly::exporter::{Exporter, ExporterConfig};
use anomaly::model::TENANT_KEY;
use anomaly::model::{LogRow, Row, SpanRow};
use anomaly::otlp::{OtlpHttp, OtlpHttpConfig};
use anomaly::proto::collector::logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse};
use anomaly::proto::collector::trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse};
use anomaly::proto::common::v1::{any_value, AnyValue, InstrumentationScope, KeyValue};
use anomaly::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use anomaly::proto::resource::v1::Resource;
use anomaly::proto::trace::v1::{ResourceSpans, ScopeSpans, Span};
use anomaly::receiver::{
    Credential, Receiver, ReceiverConfig, Server, JSON, LOGS_PATH, PROTOBUF, TRACES_PATH,
};
use anomaly::store::{Database, Session, Store, StoreError};
use prost::Message;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "dev-loop-token";
const TENANT: &str = "loop-dev";
const OTHER_TOKEN: &str = "ci-token";
const OTHER_TENANT: &str = "loop-ci";

/// Every parameterised statement the receiver's store ran, with its parameters.
#[derive(Default)]
struct Log {
    statements: Vec<(String, Vec<Option<String>>)>,
}

impl Log {
    fn inserts(&self, table: &str) -> Vec<Vec<Option<String>>> {
        self.statements
            .iter()
            .filter(|(sql, _)| sql.starts_with(&format!("insert into episodes.{table}")))
            .map(|(_, params)| params.clone())
            .collect()
    }

    fn text(&self) -> String {
        self.statements
            .iter()
            .flat_map(|(_, p)| p.iter().flatten())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Records statements. With `down` set, refuses every session with SQLSTATE 08006. A span named `bad` raises a
/// data error (22P02), the way Postgres would for a value the column cannot hold.
struct Fake {
    log: Arc<Mutex<Log>>,
    down: bool,
}

struct FakeSession<'a>(&'a Fake);

impl Session for FakeSession<'_> {
    fn execute(&mut self, _sql: &str) -> Result<(), StoreError> {
        Ok(())
    }

    fn execute_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<usize, StoreError> {
        if params.contains(&Some("bad")) {
            return Err(StoreError::new(Some("22P02".into()), "bad input"));
        }
        let cols = if sql.contains("episodes.spans") {
            anomaly::store::SPAN_COLS
        } else {
            anomaly::store::LOG_COLS
        };
        let n = params.len() / cols;
        self.0.log.lock().unwrap().statements.push((
            sql.to_string(),
            params.iter().map(|p| p.map(String::from)).collect(),
        ));
        Ok(n)
    }
}

impl Database for Fake {
    fn session(&self, _wait: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        if self.down {
            return Err(StoreError::new(Some("08006".into()), "connection refused"));
        }
        Ok(Box::new(FakeSession(self)))
    }
}

fn start(down: bool, cfg: ReceiverConfig) -> (Server, Arc<Mutex<Log>>) {
    let log = Arc::new(Mutex::new(Log::default()));
    let store = Store::new(Box::new(Fake {
        log: log.clone(),
        down,
    }));
    let receiver = Receiver::new(store, cfg).unwrap();
    let server = receiver
        .serve(TcpListener::bind("127.0.0.1:0").unwrap())
        .unwrap();
    (server, log)
}

fn config() -> ReceiverConfig {
    ReceiverConfig::new(vec![
        Credential::new(TENANT, TOKEN),
        Credential::new(OTHER_TENANT, OTHER_TOKEN),
    ])
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn post(server: &Server, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
    let mut req =
        ureq::post(&format!("{}{path}", server.endpoint())).timeout(Duration::from_secs(5));
    for (name, value) in headers {
        req = req.set(name, value);
    }
    let resp = match req.send_bytes(body) {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("transport failure: {e}"),
    };
    let status = resp.status();
    let headers = resp
        .headers_names()
        .into_iter()
        .map(|n| (n.clone(), resp.header(&n).unwrap_or("").to_string()))
        .collect();
    let mut body = Vec::new();
    resp.into_reader().read_to_end(&mut body).unwrap();
    Reply {
        status,
        headers,
        body,
    }
}

fn authed(content_type: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("Authorization", "Bearer dev-loop-token"),
        ("Content-Type", content_type),
    ]
}

fn kv(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
        ..Default::default()
    }
}

fn span(trace_id: Vec<u8>, span_id: Vec<u8>, name: &str) -> Span {
    Span {
        trace_id,
        span_id,
        name: name.into(),
        kind: 2,
        start_time_unix_nano: 1_000,
        end_time_unix_nano: 2_000,
        ..Default::default()
    }
}

fn traces(spans: Vec<Span>) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![kv("service.name", "dev-tool"), kv("melt.tier", "app")],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "dev-tool/tracer".into(),
                    ..Default::default()
                }),
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn logs(records: Vec<LogRecord>) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![kv("service.name", "dev-tool")],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                log_records: records,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

#[test]
fn protobuf_traces_and_logs_are_written_and_scrubbed_at_the_sink() {
    let (server, log) = start(false, config());
    let mut s = span(vec![0xab; 16], vec![0x01; 8], "GET /orders");
    s.attributes = vec![
        kv("http.method", "GET"),
        kv("user.email", "jane@example.com"),
        kv(
            "note",
            "contact jane@example.com or card 4111 1111 1111 1111",
        ),
    ];
    let reply = post(
        &server,
        TRACES_PATH,
        &authed(PROTOBUF),
        &traces(vec![s]).encode_to_vec(),
    );
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(reply.header("content-type"), Some(PROTOBUF));
    let decoded = ExportTraceServiceResponse::decode(reply.body.as_slice()).unwrap();
    assert!(decoded.partial_success.is_none(), "{decoded:?}");

    let record = LogRecord {
        time_unix_nano: 5_000,
        severity_number: 17,
        severity_text: "ERROR".into(),
        body: Some(AnyValue {
            value: Some(any_value::Value::StringValue(
                "login failed for jane@example.com password=hunter2".into(),
            )),
        }),
        trace_id: vec![0xab; 16],
        span_id: vec![0x01; 8],
        attributes: vec![kv("authorization", "Bearer secret-token")],
        ..Default::default()
    };
    let reply = post(
        &server,
        LOGS_PATH,
        &authed(PROTOBUF),
        &logs(vec![record]).encode_to_vec(),
    );
    assert_eq!(reply.status, 200);
    let decoded = ExportLogsServiceResponse::decode(reply.body.as_slice()).unwrap();
    assert!(decoded.partial_success.is_none());

    let log = log.lock().unwrap();
    let spans = log.inserts("spans");
    assert_eq!(spans.len(), 1, "one span insert statement");
    let row = &spans[0];
    assert_eq!(row[0].as_deref(), Some("abababababababababababababababab"));
    assert_eq!(row[1].as_deref(), Some("0101010101010101"));
    assert_eq!(row[2], None, "no parent");
    assert_eq!(row[3].as_deref(), Some("GET /orders"));
    assert_eq!(row[4].as_deref(), Some("2"));
    assert_eq!(row[5].as_deref(), Some("1000"));
    assert_eq!(row[6].as_deref(), Some("2000"));
    let attrs: Value = serde_json::from_str(row[9].as_deref().unwrap()).unwrap();
    assert_eq!(attrs["http.method"], json!("GET"));
    assert_eq!(attrs["otel.scope.name"], json!("dev-tool/tracer"));
    assert_eq!(
        attrs["user.email"],
        json!("[redacted]"),
        "sensitive key is redacted"
    );
    let note = attrs["note"].as_str().unwrap();
    assert!(
        !note.contains("jane@example.com") && !note.contains("4111"),
        "{note}"
    );
    let resource: Value = serde_json::from_str(row[10].as_deref().unwrap()).unwrap();
    assert_eq!(
        resource,
        json!({ "service.name": "dev-tool", "melt.tier": "app", TENANT_KEY: TENANT })
    );
    assert_eq!(row[12].as_deref(), Some(TENANT), "tenant column");

    let logs = log.inserts("logs");
    assert_eq!(logs.len(), 1, "one log insert statement");
    let row = &logs[0];
    assert_eq!(row[0].as_deref(), Some("5000"));
    assert_eq!(row[1].as_deref(), Some("17"));
    assert_eq!(row[2].as_deref(), Some("ERROR"));
    let body = row[3].as_deref().unwrap();
    assert!(
        !body.contains("jane@example.com") && !body.contains("hunter2"),
        "{body}"
    );
    assert!(body.starts_with("login failed for"), "{body}");
    assert_eq!(row[4].as_deref(), Some("abababababababababababababababab"));
    assert_eq!(row[5].as_deref(), Some("0101010101010101"));
    let attrs: Value = serde_json::from_str(row[6].as_deref().unwrap()).unwrap();
    assert_eq!(attrs["authorization"], json!("[redacted]"));
    assert_eq!(row[8].as_deref(), Some(TENANT), "tenant column");
    assert!(!log.text().contains("secret-token"));
}

#[test]
fn rows_are_scoped_to_the_tenant_of_the_token_not_the_payload() {
    let (server, log) = start(false, config());
    // The dev loop's token, with a payload that claims to be the CI tenant.
    let mut req = traces(vec![span(vec![0x11; 16], vec![0x01; 8], "claimed")]);
    req.resource_spans[0]
        .resource
        .as_mut()
        .unwrap()
        .attributes
        .push(kv(TENANT_KEY, OTHER_TENANT));
    let reply = post(
        &server,
        TRACES_PATH,
        &authed(PROTOBUF),
        &req.encode_to_vec(),
    );
    assert_eq!(reply.status, 200);
    // The CI token, with no tenant in the payload.
    let ci = [
        ("Authorization", "Bearer ci-token"),
        ("Content-Type", PROTOBUF),
    ];
    let body = traces(vec![span(vec![0x22; 16], vec![0x02; 8], "ci run")]).encode_to_vec();
    assert_eq!(post(&server, TRACES_PATH, &ci, &body).status, 200);
    let body = logs(vec![LogRecord {
        time_unix_nano: 7,
        body: Some(AnyValue {
            value: Some(any_value::Value::StringValue("ci log".into())),
        }),
        ..Default::default()
    }])
    .encode_to_vec();
    assert_eq!(post(&server, LOGS_PATH, &ci, &body).status, 200);

    let log = log.lock().unwrap();
    let spans = log.inserts("spans");
    assert_eq!(spans.len(), 2);
    let by_name = |name: &str| {
        spans
            .iter()
            .find(|r| r[3].as_deref() == Some(name))
            .unwrap()
            .clone()
    };
    let claimed = by_name("claimed");
    assert_eq!(claimed[12].as_deref(), Some(TENANT), "the token wins");
    let resource: Value = serde_json::from_str(claimed[10].as_deref().unwrap()).unwrap();
    assert_eq!(resource[TENANT_KEY], json!(TENANT));
    assert_eq!(by_name("ci run")[12].as_deref(), Some(OTHER_TENANT));
    assert_eq!(log.inserts("logs")[0][8].as_deref(), Some(OTHER_TENANT));
}

#[test]
fn json_requests_are_accepted_in_the_otlp_json_mapping() {
    let (server, log) = start(false, config());
    let body = json!({
        "resourceSpans": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "js-tool" } }] },
            "scopeSpans": [{
                "scope": { "name": "js" },
                "spans": [{
                    "traceId": "0af7651916cd43dd8448eb211c80319c",
                    "spanId": "b7ad6b7169203331",
                    "parentSpanId": "00f067aa0ba902b7",
                    "name": "render",
                    "kind": 1,
                    "startTimeUnixNano": "1700000000000000000",
                    "endTimeUnixNano": "1700000000500000000",
                    "attributes": [{ "key": "retries", "value": { "intValue": "3" } }],
                    "status": { "code": 2, "message": "timed out" },
                    "events": [{ "name": "retry", "timeUnixNano": "1700000000100000000", "attributes": [] }]
                }]
            }]
        }]
    });
    let reply = post(
        &server,
        TRACES_PATH,
        &authed("application/json; charset=utf-8"),
        body.to_string().as_bytes(),
    );
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(reply.header("content-type"), Some(JSON));
    assert_eq!(
        reply.json(),
        json!({}),
        "full success carries no partialSuccess"
    );
    let body = json!({
        "resourceLogs": [{
            "scopeLogs": [{
                "logRecords": [{
                    "timeUnixNano": "1700000000000000001",
                    "severityNumber": 13,
                    "severityText": "WARN",
                    "body": { "stringValue": "slow query" },
                    "traceId": "0af7651916cd43dd8448eb211c80319c",
                    "spanId": "b7ad6b7169203331"
                }]
            }]
        }]
    });
    let reply = post(
        &server,
        LOGS_PATH,
        &authed(JSON),
        body.to_string().as_bytes(),
    );
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    let log = log.lock().unwrap();
    let spans = log.inserts("spans");
    assert_eq!(spans.len(), 1);
    let row = &spans[0];
    assert_eq!(row[0].as_deref(), Some("0af7651916cd43dd8448eb211c80319c"));
    assert_eq!(row[2].as_deref(), Some("00f067aa0ba902b7"));
    assert_eq!(row[5].as_deref(), Some("1700000000000000000"));
    assert_eq!(row[7].as_deref(), Some("2"));
    assert_eq!(row[8].as_deref(), Some("timed out"));
    let attrs: Value = serde_json::from_str(row[9].as_deref().unwrap()).unwrap();
    assert_eq!(attrs["retries"], json!(3));
    let events: Value = serde_json::from_str(row[11].as_deref().unwrap()).unwrap();
    assert_eq!(events[0]["name"], json!("retry"));
    let logs = log.inserts("logs");
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0][1].as_deref(), Some("13"));
    assert_eq!(logs[0][3].as_deref(), Some("slow query"));
    assert_eq!(
        logs[0][4].as_deref(),
        Some("0af7651916cd43dd8448eb211c80319c")
    );
}

#[test]
fn the_crate_exporter_round_trips_into_the_receiver() {
    let (server, log) = start(false, config());
    let mut cfg = OtlpHttpConfig::new(server.endpoint());
    cfg.headers
        .push(("Authorization".into(), format!("Bearer {TOKEN}")));
    let exporter = Exporter::start_with(
        OtlpHttp::new(cfg).unwrap(),
        ExporterConfig {
            capacity: 100,
            batch: 10,
            interval: Duration::from_millis(10),
        },
    );
    assert!(exporter.submit(Row::Span(SpanRow {
        trace_id: "0af7651916cd43dd8448eb211c80319c".into(),
        span_id: "b7ad6b7169203331".into(),
        parent_span_id: None,
        name: "exported".into(),
        kind: 3,
        start_unix_nano: 1,
        end_unix_nano: 2,
        status_code: 0,
        status_message: None,
        attributes: json!({ "k": "v" }),
        resource: json!({ "service.name": "exporter" }),
        events: json!([]),
    })));
    assert!(exporter.submit(Row::Log(LogRow {
        time_unix_nano: 3,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: "exported log".into(),
        trace_id: None,
        span_id: None,
        attributes: json!({}),
        resource: json!({ "service.name": "exporter" }),
    })));
    // Returns as soon as the queue drains. The bound only has to outlast a loaded host.
    assert!(exporter.flush(Duration::from_secs(30)));
    let stats = exporter.stats();
    assert_eq!(
        (stats.written_spans, stats.written_logs, stats.rejected),
        (1, 1, 0),
        "{stats:?}"
    );
    let log = log.lock().unwrap();
    assert_eq!(log.inserts("spans")[0][3].as_deref(), Some("exported"));
    assert_eq!(log.inserts("logs")[0][3].as_deref(), Some("exported log"));
}

#[test]
fn unauthenticated_requests_are_refused_and_write_nothing() {
    let (server, log) = start(false, config());
    let body = traces(vec![span(vec![0xab; 16], vec![0x01; 8], "secret work")]).encode_to_vec();
    let reply = post(&server, TRACES_PATH, &[("Content-Type", PROTOBUF)], &body);
    assert_eq!(reply.status, 401);
    assert_eq!(reply.header("www-authenticate"), Some("Bearer"));
    let wrong = [
        ("Authorization", "Bearer dev-loop-token-"),
        ("Content-Type", PROTOBUF),
    ];
    assert_eq!(post(&server, TRACES_PATH, &wrong, &body).status, 401);
    let basic = [
        ("Authorization", "Basic ZGV2LWxvb3AtdG9rZW4="),
        ("Content-Type", PROTOBUF),
    ];
    assert_eq!(post(&server, LOGS_PATH, &basic, &body).status, 401);
    // Even a malformed request is told about the token first, so nothing is learned without one.
    assert_eq!(post(&server, "/v1/metrics", &[], b"junk").status, 401);
    assert!(
        log.lock().unwrap().statements.is_empty(),
        "nothing reached the store"
    );
}

/// Send `head` (request line and headers, no body) on a fresh socket.
fn open_upload(server: &Server, head: &str) -> TcpStream {
    let mut socket = TcpStream::connect(server.addr()).unwrap();
    socket.write_all(head.as_bytes()).unwrap();
    socket
}

fn upload_head(token: &str, content_length: usize) -> String {
    format!(
        "POST {TRACES_PATH} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: {PROTOBUF}\r\nContent-Length: {content_length}\r\n\r\n"
    )
}

#[test]
fn a_bad_token_with_a_large_declared_body_is_refused_before_the_body_is_read() {
    // A long read deadline, so a server that waited for the body would not answer within the client's timeout.
    let mut cfg = config();
    cfg.read_timeout = Duration::from_secs(30);
    let (server, log) = start(false, cfg);
    let mut socket = open_upload(&server, &upload_head("not-the-token", 4_000_000));
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    // Zero body bytes are sent, so the server can have read none of them when it answers.
    let body_bytes_sent = 0;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(&reply).contains("\r\n\r\n") {
        match socket.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => reply.extend_from_slice(&chunk[..n]),
            Err(e) => {
                panic!("no answer before the body was sent ({body_bytes_sent} body bytes): {e}")
            }
        }
    }
    let reply = String::from_utf8_lossy(&reply).to_string();
    assert!(
        reply.starts_with("HTTP/1.1 401"),
        "refused with 401 after {body_bytes_sent} body bytes: {reply}"
    );
    assert!(reply
        .to_ascii_lowercase()
        .contains("www-authenticate: bearer"));
    assert!(
        log.lock().unwrap().statements.is_empty(),
        "nothing reached the store"
    );
}

#[test]
fn four_stalled_connections_do_not_block_a_fifth_valid_upload() {
    let deadline = Duration::from_millis(500);
    let mut cfg = config();
    cfg.workers = 4;
    cfg.read_timeout = deadline;
    let (server, log) = start(false, cfg);
    // Four valid uploads declare a body larger than tiny_http buffers itself, then send none of it.
    let stalled: Vec<TcpStream> = (0..4)
        .map(|_| open_upload(&server, &upload_head(TOKEN, 64 * 1024)))
        .collect();
    // Let every worker take one of them.
    std::thread::sleep(Duration::from_millis(100));
    let body = traces(vec![span(vec![0xab; 16], vec![0x01; 8], "after-stall")]).encode_to_vec();
    let started = Instant::now();
    let reply = post(&server, TRACES_PATH, &authed(PROTOBUF), &body);
    let waited = started.elapsed();
    assert_eq!(reply.status, 200);
    assert!(
        waited < deadline + Duration::from_secs(2),
        "the fifth upload waited {waited:?}, past the {deadline:?} read deadline"
    );
    assert!(log.lock().unwrap().text().contains("after-stall"));
    drop(stalled);
}

#[test]
fn malformed_requests_are_refused_with_the_otlp_statuses() {
    let mut cfg = config();
    cfg.max_body_bytes = 512;
    let (server, log) = start(false, cfg);
    let good = traces(vec![span(vec![0xab; 16], vec![0x01; 8], "ok")]).encode_to_vec();
    let auth = ("Authorization", "Bearer dev-loop-token");

    let reply = post(&server, "/v1/profiles", &authed(PROTOBUF), &good);
    assert_eq!(reply.status, 404);
    let reply = post(&server, "/v1/traces/", &authed(PROTOBUF), &good);
    assert_eq!(reply.status, 404);

    let get = ureq::get(&format!("{}{TRACES_PATH}", server.endpoint()))
        .set("Authorization", "Bearer dev-loop-token")
        .call();
    match get {
        Err(ureq::Error::Status(405, r)) => assert_eq!(r.header("allow"), Some("POST")),
        other => panic!("GET was not refused with 405: {other:?}"),
    }

    let reply = post(
        &server,
        TRACES_PATH,
        &[auth, ("Content-Type", "text/plain")],
        &good,
    );
    assert_eq!(reply.status, 415);
    let reply = post(&server, TRACES_PATH, &[auth], &good);
    assert_eq!(reply.status, 415, "no content type");

    let reply = post(
        &server,
        TRACES_PATH,
        &authed(PROTOBUF),
        b"\xff\xff\xff\xff not protobuf",
    );
    assert_eq!(reply.status, 400);
    assert!(reply.json()["message"]
        .as_str()
        .unwrap()
        .contains("not OTLP"));
    let reply = post(
        &server,
        TRACES_PATH,
        &authed(JSON),
        b"{\"resourceSpans\": 5}",
    );
    assert_eq!(reply.status, 400);
    let reply = post(&server, LOGS_PATH, &authed(JSON), b"not json");
    assert_eq!(reply.status, 400);
    let reply = post(
        &server,
        TRACES_PATH,
        &authed(JSON),
        br#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"zz"}]}]}]}"#,
    );
    assert_eq!(
        reply.status, 400,
        "a trace id that is not hex is malformed JSON OTLP"
    );

    let big = traces(
        (0..40u8)
            .map(|i| {
                span(
                    vec![0xab; 16],
                    vec![i + 1; 8],
                    "a span with a long enough name",
                )
            })
            .collect(),
    )
    .encode_to_vec();
    assert!(big.len() > 512);
    let reply = post(&server, TRACES_PATH, &authed(PROTOBUF), &big);
    assert_eq!(reply.status, 413);

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&big).unwrap();
    let gz = gz.finish().unwrap();
    assert!(
        gz.len() < 512,
        "compressed body fits, decompressed does not"
    );
    let reply = post(
        &server,
        TRACES_PATH,
        &[
            auth,
            ("Content-Type", PROTOBUF),
            ("Content-Encoding", "gzip"),
        ],
        &gz,
    );
    assert_eq!(reply.status, 413, "the limit applies after decompression");
    let reply = post(
        &server,
        TRACES_PATH,
        &[
            auth,
            ("Content-Type", PROTOBUF),
            ("Content-Encoding", "gzip"),
        ],
        b"not gzip at all",
    );
    assert_eq!(reply.status, 400);
    let reply = post(
        &server,
        TRACES_PATH,
        &[auth, ("Content-Type", PROTOBUF), ("Content-Encoding", "br")],
        &good,
    );
    assert_eq!(reply.status, 415);
    assert!(
        log.lock().unwrap().statements.is_empty(),
        "nothing reached the store"
    );

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&good).unwrap();
    let reply = post(
        &server,
        TRACES_PATH,
        &[
            auth,
            ("Content-Type", PROTOBUF),
            ("Content-Encoding", "gzip"),
        ],
        &gz.finish().unwrap(),
    );
    assert_eq!(
        reply.status, 200,
        "a gzip body within the limit is accepted"
    );
    assert_eq!(log.lock().unwrap().inserts("spans").len(), 1);
}

#[test]
fn invalid_records_are_a_partial_success_and_the_rest_are_written() {
    let (server, log) = start(false, config());
    let request = traces(vec![
        span(vec![0xab; 16], vec![0x01; 8], "good"),
        span(vec![0xab; 3], vec![0x02; 8], "short trace id"),
        span(vec![0xab; 16], vec![0x03; 8], ""),
        span(vec![0xab; 16], vec![0x04; 8], "bad"),
    ]);
    let reply = post(
        &server,
        TRACES_PATH,
        &authed(PROTOBUF),
        &request.encode_to_vec(),
    );
    assert_eq!(reply.status, 200);
    let decoded = ExportTraceServiceResponse::decode(reply.body.as_slice()).unwrap();
    let partial = decoded.partial_success.expect("partial success");
    assert_eq!(partial.rejected_spans, 3, "{partial:?}");
    assert!(partial.error_message.contains("trace_id"), "{partial:?}");
    assert!(partial.error_message.contains("span name"), "{partial:?}");
    assert!(
        partial.error_message.contains("store refused"),
        "{partial:?}"
    );
    let written: Vec<String> = log
        .lock()
        .unwrap()
        .inserts("spans")
        .iter()
        .flat_map(|p| p[3].clone())
        .collect();
    assert_eq!(written, vec!["good".to_string()]);

    let record = LogRecord {
        severity_number: 40,
        body: Some(AnyValue {
            value: Some(any_value::Value::StringValue(
                "severity out of range".into(),
            )),
        }),
        ..Default::default()
    };
    let reply = post(
        &server,
        LOGS_PATH,
        &authed(JSON),
        serde_json::to_vec(&logs(vec![record, LogRecord::default()]))
            .unwrap()
            .as_slice(),
    );
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    let body = reply.json();
    assert_eq!(
        body["partialSuccess"]["rejectedLogRecords"],
        json!(1),
        "{body}"
    );
    assert_eq!(log.lock().unwrap().inserts("logs").len(), 1);
}

#[test]
fn a_store_outage_is_a_retryable_refusal() {
    let (server, log) = start(true, config());
    let body = traces(vec![span(vec![0xab; 16], vec![0x01; 8], "ok")]).encode_to_vec();
    let reply = post(&server, TRACES_PATH, &authed(PROTOBUF), &body);
    assert_eq!(reply.status, 503);
    assert_eq!(reply.header("retry-after"), Some("1"));
    assert!(reply.json()["message"].as_str().unwrap().contains("08006"));
    assert!(log.lock().unwrap().statements.is_empty());

    // The crate's own exporter keeps the rows for another attempt instead of counting them as rejected.
    let mut cfg = OtlpHttpConfig::new(server.endpoint());
    cfg.headers
        .push(("Authorization".into(), format!("Bearer {TOKEN}")));
    let exporter = Exporter::start_with(
        OtlpHttp::new(cfg).unwrap(),
        ExporterConfig {
            capacity: 10,
            batch: 10,
            interval: Duration::from_millis(10),
        },
    );
    exporter.submit(Row::Log(LogRow {
        time_unix_nano: 3,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: "kept".into(),
        trace_id: None,
        span_id: None,
        attributes: json!({}),
        resource: json!({}),
    }));
    assert!(!exporter.flush(Duration::from_millis(300)));
    // The first attempt can outlast that wait on a loaded host, so wait for its failure.
    let end = Instant::now() + Duration::from_secs(30);
    while exporter.stats().flush_errors == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let stats = exporter.stats();
    assert_eq!(
        (stats.written_logs, stats.rejected, stats.dropped),
        (0, 0, 0),
        "{stats:?}"
    );
    assert!(stats.flush_errors > 0, "{stats:?}");
}
