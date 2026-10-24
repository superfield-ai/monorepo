//! End to end: the dev loop collector on real Postgres. A `workctl`-shaped client (the `anomaly` OTLP/HTTP
//! exporter) and a CI-shaped client (a bare HTTP POST) send OTLP into one collector. Covers the acceptance
//! criteria (rows are scoped to the tenant the credential names, retention is bounded and enforced), the
//! authority paths (no token, a wrong token, and a payload that claims another tenant), and the failure paths
//! (a refused configuration, a database that is unreachable at start, a malformed body, an invalid record,
//! and a database that goes away while serving).

use anomaly::exporter::{Exporter, ExporterConfig};
use anomaly::model::{LogRow, Row, SpanRow, TENANT_KEY};
use anomaly::otlp::{OtlpHttp, OtlpHttpConfig};
use anomaly::receiver::{LOGS_PATH, TRACES_PATH};
use anomaly::store::Written;
use melt_core::{Config, Redacted};
use melt_data::init::{default_roles, run, InitPlan};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use melt_telemetry::collector::{
    seed, Collector, CollectorConfig, CREDENTIALS_KEY, LISTEN_KEY, MAX_RETENTION,
    PRUNE_INTERVAL_KEY, RETENTION_KEY,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEV_TOKEN: &str = "workctl-token-1";
const CI_TOKEN: &str = "ci-runner-token-1";
const DEV: &str = "loop-dev";
const CI: &str = "loop-ci";

fn opts(pg: &TestPg, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

/// A database with the roles `melt-data` creates and the `episodes` schema seeded for `app_rw`.
fn setup() -> TestPg {
    let pg = start();
    let roles = default_roles()
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(&pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
    seed(&opts(&pg, USER, &pg.password, "superfield_app"), "app_rw").unwrap();
    // Seeding twice proves the DDL converges.
    seed(&opts(&pg, USER, &pg.password, "superfield_app"), "app_rw").unwrap();
    pg
}

fn admin(pg: &TestPg) -> Connection {
    Connection::connect(&opts(pg, USER, &pg.password, "superfield_app")).unwrap()
}

/// The retention window every test collector uses.
const RETENTION: &str = "1h";

fn pairs(pg: &TestPg, port: u16) -> Vec<(&'static str, String)> {
    pairs_with_interval(pg, port, "1s")
}

fn pairs_with_interval(pg: &TestPg, port: u16, interval: &str) -> Vec<(&'static str, String)> {
    vec![
        ("MELT_DB_HOST", pg.host.into()),
        ("MELT_DB_PORT", port.to_string()),
        ("MELT_DB_USER", "app_rw".into()),
        ("MELT_DB_PASSWORD", "pw".into()),
        ("MELT_DB_NAME", "superfield_app".into()),
        (LISTEN_KEY, "127.0.0.1:0".into()),
        (
            CREDENTIALS_KEY,
            format!("{DEV}:{DEV_TOKEN},{CI}:{CI_TOKEN}"),
        ),
        (RETENTION_KEY, RETENTION.into()),
        (PRUNE_INTERVAL_KEY, interval.into()),
    ]
}

fn config(pg: &TestPg, interval: &str) -> CollectorConfig {
    CollectorConfig::from_config(
        &Config::from_pairs(pairs_with_interval(pg, pg.port, interval)),
        &|_| Err("no file".into()),
    )
    .unwrap()
}

type Prunes = Receiver<Result<Written, String>>;

/// A collector whose scheduled prune cannot fire during a test: the interval equals the retention, so the
/// first scheduled prune is an hour away. The start-up prune still runs. A test that needs a prune calls
/// `Collector::prune_now`, so it never races the schedule on a slow host.
fn start_collector(pg: &TestPg) -> (Collector, Prunes) {
    start_collector_with_interval(pg, RETENTION)
}

fn start_collector_with_interval(pg: &TestPg, interval: &str) -> (Collector, Prunes) {
    let (tx, rx) = channel();
    let collector = Collector::start(config(pg, interval), move |r| {
        let _ = tx.send(r.map_err(|e| e.to_string()));
    })
    .unwrap();
    (collector, rx)
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

struct Reply {
    status: u16,
    headers: String,
    body: String,
}

/// One HTTP/1.1 POST over a plain socket, the way a CI container with curl would send it.
fn post(collector: &Collector, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
    let mut s = TcpStream::connect(collector.addr()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        collector.addr(),
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Reply {
        status,
        headers: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

fn json_span(trace: &str, span: &str, name: &str, start: i64, resource: Vec<Value>) -> Value {
    json!({
        "resourceSpans": [{
            "resource": { "attributes": resource },
            "scopeSpans": [{
                "scope": { "name": "ci-runner" },
                "spans": [{
                    "traceId": trace,
                    "spanId": span,
                    "name": name,
                    "kind": 1,
                    "startTimeUnixNano": start.to_string(),
                    "endTimeUnixNano": (start + 1_000).to_string(),
                }]
            }]
        }]
    })
}

fn attr(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

fn rows(pg: &TestPg, sql: &str) -> Vec<Vec<Option<String>>> {
    admin(pg).query(sql, &[]).unwrap().rows
}

fn span_row(name: &str, n: u64, start: i64, resource: Value) -> Row {
    Row::Span(SpanRow {
        trace_id: format!("{n:032x}"),
        span_id: format!("{n:016x}"),
        parent_span_id: None,
        name: name.into(),
        kind: 1,
        start_unix_nano: start,
        end_unix_nano: start + 500,
        status_code: 0,
        status_message: None,
        attributes: json!({ "workctl.step": name }),
        resource,
        events: json!([]),
    })
}

#[test]
fn workctl_and_ci_telemetry_land_scoped_to_their_tenant_and_retention_is_enforced() {
    let pg = setup();
    let (collector, prunes) = start_collector(&pg);
    let first = prunes
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!((first.spans, first.logs), (0, 0), "the start-up prune ran");
    assert_eq!(collector.retention(), Duration::from_secs(3600));
    let now = now_nanos();
    let old = now - 2 * 3_600_000_000_000;

    // workctl: the crate's own exporter posting OTLP/HTTP with the dev tenant's token. One span is fresh, one
    // is older than the retention window, and one claims to belong to the CI tenant.
    let mut cfg = OtlpHttpConfig::new(collector.endpoint());
    cfg.headers
        .push(("Authorization".into(), format!("Bearer {DEV_TOKEN}")));
    let exporter = Exporter::start_with(
        OtlpHttp::new(cfg).unwrap(),
        ExporterConfig {
            capacity: 100,
            batch: 10,
            interval: Duration::from_millis(10),
        },
    );
    assert!(exporter.submit(span_row(
        "workctl.develop",
        1,
        now,
        json!({ "service.name": "workctl" })
    )));
    assert!(exporter.submit(span_row(
        "workctl.stale",
        2,
        old,
        json!({ "service.name": "workctl" })
    )));
    assert!(exporter.submit(span_row(
        "workctl.impostor",
        3,
        now,
        json!({ "service.name": "workctl", TENANT_KEY: CI })
    )));
    assert!(exporter.submit(Row::Log(LogRow {
        time_unix_nano: now,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: "flowd: feature claimed by agent ada@example.com".into(),
        trace_id: Some(format!("{:032x}", 1)),
        span_id: Some(format!("{:016x}", 1)),
        attributes: json!({ "flowd.feature": "anomaly-loop-collector" }),
        resource: json!({ "service.name": "flowd" }),
    })));
    assert!(exporter.flush(Duration::from_secs(10)));
    let stats = exporter.stats();
    assert_eq!(
        (stats.written_spans, stats.written_logs, stats.rejected),
        (3, 1, 0),
        "{stats:?}"
    );

    // A CI container: a bare POST of OTLP JSON with the CI token.
    let fresh = json_span(
        &format!("{:032x}", 10),
        &format!("{:016x}", 10),
        "ci.clippy",
        now,
        vec![attr("service.name", "ci-gates"), attr(TENANT_KEY, DEV)],
    );
    let reply = post(
        &collector,
        TRACES_PATH,
        &[
            ("Authorization", &format!("Bearer {CI_TOKEN}")),
            ("Content-Type", "application/json"),
        ],
        fresh.to_string().as_bytes(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body, "{}", "full success");
    let stale = json_span(
        &format!("{:032x}", 11),
        &format!("{:016x}", 11),
        "ci.stale",
        old,
        vec![attr("service.name", "ci-gates")],
    );
    let reply = post(
        &collector,
        TRACES_PATH,
        &[
            ("Authorization", &format!("Bearer {CI_TOKEN}")),
            ("Content-Type", "application/json"),
        ],
        stale.to_string().as_bytes(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);

    // Every row carries the tenant its credential named, whatever the payload claimed.
    let got = rows(
        &pg,
        "select name, tenant, resource->>'tenant.id' from episodes.spans order by name",
    );
    let got: Vec<(String, String, String)> = got
        .into_iter()
        .map(|r| {
            (
                r[0].clone().unwrap(),
                r[1].clone().unwrap(),
                r[2].clone().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("ci.clippy".into(), CI.into(), CI.into()),
            ("ci.stale".into(), CI.into(), CI.into()),
            ("workctl.develop".into(), DEV.into(), DEV.into()),
            ("workctl.impostor".into(), DEV.into(), DEV.into()),
            ("workctl.stale".into(), DEV.into(), DEV.into()),
        ]
    );
    let logs = rows(&pg, "select tenant, body from episodes.logs");
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0][0].as_deref(), Some(DEV));
    let body = logs[0][1].as_deref().unwrap();
    assert!(!body.contains("ada@example.com"), "PII scrubbed: {body}");

    // Tenant-scoped reads and writes work from SQL.
    assert_eq!(
        rows(
            &pg,
            "select count(*)::text from episodes.spans where tenant = 'loop-ci'"
        )[0][0]
            .as_deref(),
        Some("2")
    );
    assert_eq!(
        rows(
            &pg,
            "select count(*)::text from episodes.spans where tenant = ''"
        )[0][0]
            .as_deref(),
        Some("0"),
        "no row is left without a tenant"
    );

    // Retention: a prune removes the rows older than one hour from every tenant and nothing else. The
    // schedule cannot fire in this test, so the stale rows were still there for every read above.
    let removed = collector.prune_now().unwrap();
    assert_eq!((removed.spans, removed.logs), (2, 0));
    let names = rows(&pg, "select name from episodes.spans order by name");
    let names: Vec<&str> = names.iter().map(|r| r[0].as_deref().unwrap()).collect();
    assert_eq!(names, ["ci.clippy", "workctl.develop", "workctl.impostor"]);
    assert_eq!(
        rows(&pg, "select count(*)::text from episodes.logs")[0][0].as_deref(),
        Some("1")
    );
    let again = collector.prune_now().unwrap();
    assert_eq!((again.spans, again.logs), (0, 0));

    // The database goes away while serving: a retryable 503, nothing lost on the client side.
    exporter.shutdown();
    drop(pg);
    let reply = post(
        &collector,
        TRACES_PATH,
        &[
            ("Authorization", &format!("Bearer {CI_TOKEN}")),
            ("Content-Type", "application/json"),
        ],
        fresh.to_string().as_bytes(),
    );
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert!(reply.headers.contains("retry-after"), "{}", reply.headers);
}

/// The schedule itself: with a short interval the prune thread removes an expired row and keeps a fresh one,
/// and reports each prune. Nothing else reads the table while it waits, so no read can race the prune.
#[test]
fn the_scheduled_prune_removes_expired_rows_and_keeps_fresh_ones() {
    let pg = setup();
    let (collector, prunes) = start_collector_with_interval(&pg, "1s");
    let first = prunes
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!((first.spans, first.logs), (0, 0), "the start-up prune ran");
    let now = now_nanos();
    let old = now - 2 * 3_600_000_000_000;
    for (n, name, start) in [(30, "sched.fresh", now), (31, "sched.stale", old)] {
        let body = json_span(
            &format!("{n:032x}"),
            &format!("{n:016x}"),
            name,
            start,
            vec![attr("service.name", "ci-gates")],
        );
        let reply = post(
            &collector,
            TRACES_PATH,
            &[
                ("Authorization", &format!("Bearer {CI_TOKEN}")),
                ("Content-Type", "application/json"),
            ],
            body.to_string().as_bytes(),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    // Wait for the schedule to report the removal. Every scheduled prune is reported, so none is missed.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut removed = 0;
    while removed < 1 {
        assert!(std::time::Instant::now() < deadline, "no scheduled prune");
        let w = prunes
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(w.logs, 0);
        removed += w.spans;
    }
    assert_eq!(removed, 1, "only the expired row is removed");
    let names = rows(&pg, "select name from episodes.spans order by name");
    let names: Vec<&str> = names.iter().map(|r| r[0].as_deref().unwrap()).collect();
    assert_eq!(names, ["sched.fresh"]);
}

#[test]
fn requests_without_the_right_token_write_nothing() {
    let pg = setup();
    let (collector, _prunes) = start_collector(&pg);
    let body = json_span(
        &format!("{:032x}", 20),
        &format!("{:016x}", 20),
        "secret work",
        now_nanos(),
        vec![],
    )
    .to_string();
    let json = ("Content-Type", "application/json");
    let reply = post(&collector, TRACES_PATH, &[json], body.as_bytes());
    assert_eq!(reply.status, 401);
    assert!(reply.headers.contains("www-authenticate: bearer"));
    let wrong = [("Authorization", "Bearer workctl-token-2"), json];
    assert_eq!(
        post(&collector, TRACES_PATH, &wrong, body.as_bytes()).status,
        401
    );
    let logs = json!({ "resourceLogs": [{ "scopeLogs": [{ "logRecords": [{ "body": { "stringValue": "x" } }] }] }] });
    let basic = [("Authorization", "Basic d29ya2N0bC10b2tlbi0x"), json];
    assert_eq!(
        post(&collector, LOGS_PATH, &basic, logs.to_string().as_bytes()).status,
        401
    );
    assert_eq!(
        rows(&pg, "select count(*)::text from episodes.spans")[0][0].as_deref(),
        Some("0")
    );
    assert_eq!(
        rows(&pg, "select count(*)::text from episodes.logs")[0][0].as_deref(),
        Some("0")
    );
}

#[test]
fn malformed_and_invalid_records_are_answered_as_the_specification_says() {
    let pg = setup();
    let (collector, _prunes) = start_collector(&pg);
    let auth = ("Authorization", "Bearer ci-runner-token-1");
    let json = ("Content-Type", "application/json");
    assert_eq!(
        post(&collector, TRACES_PATH, &[auth, json], b"not json").status,
        400
    );
    assert_eq!(
        post(&collector, "/v1/profiles", &[auth, json], b"{}").status,
        404
    );
    assert_eq!(
        post(
            &collector,
            TRACES_PATH,
            &[auth, ("Content-Type", "text/plain")],
            b"{}"
        )
        .status,
        415
    );
    // One valid span and one with an unusable id: a partial success that names the count.
    let mut body = json_span(
        &format!("{:032x}", 30),
        &format!("{:016x}", 30),
        "ok",
        now_nanos(),
        vec![],
    );
    body["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "traceId": "00000000000000000000000000000000",
            "spanId": "0000000000000000",
            "name": "all zero ids",
            "startTimeUnixNano": "1",
            "endTimeUnixNano": "2"
        }));
    let reply = post(
        &collector,
        TRACES_PATH,
        &[auth, json],
        body.to_string().as_bytes(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let v: Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(v["partialSuccess"]["rejectedSpans"], json!(1), "{v}");
    assert_eq!(
        rows(&pg, "select name, tenant from episodes.spans"),
        vec![vec![Some("ok".into()), Some(CI.into())]]
    );
}

#[test]
fn a_refused_configuration_or_an_unreachable_database_never_serves() {
    let pg = setup();
    // Unbounded retention is refused before anything is touched.
    let mut unbounded = pairs(&pg, pg.port);
    unbounded.push((RETENTION_KEY, format!("{}s", MAX_RETENTION.as_secs() + 1)));
    let e = CollectorConfig::from_config(&Config::from_pairs(unbounded), &|_| Err("".into()))
        .unwrap_err();
    assert!(e.contains("at most 90d"), "{e}");
    // A database that is not there fails the start, so a deployment never reports healthy without its store.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = dead.local_addr().unwrap().port();
    drop(dead);
    let cfg =
        CollectorConfig::from_config(&Config::from_pairs(pairs(&pg, port)), &|_| Err("".into()))
            .unwrap();
    let e = Collector::start(cfg, |_| {}).unwrap_err();
    assert!(e.contains("database is not usable"), "{e}");
    // A role without the grants cannot prune, so it cannot serve either.
    let mut wrong_role = pairs(&pg, pg.port);
    wrong_role.push(("MELT_DB_USER", "audit_w".into()));
    wrong_role.push(("MELT_DB_NAME", "superfield_audit".into()));
    let cfg =
        CollectorConfig::from_config(&Config::from_pairs(wrong_role), &|_| Err("".into())).unwrap();
    let e = Collector::start(cfg, |_| {}).unwrap_err();
    assert!(e.contains("database is not usable"), "{e}");
}
