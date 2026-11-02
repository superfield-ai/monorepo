//! Tenant-safe, fully scrubbed telemetry on real Postgres, over the collector's local HTTP receiver.
//!
//! Two tenants may submit the same OTLP trace and span ids (cross-tenant propagation, or a client choosing ids).
//! Both rows must be kept and each tenant must read only its own. A retry inside one tenant still deduplicates.
//! A database that holds the old `(trace_id, span_id)` key converges to the tenant key and keeps its rows.
//! Every textual field of a span and a log is scrubbed between OTLP receive and persistence, `severity_text`
//! included.

use anomaly::query::{TRACE_LOGS_SQL, TRACE_SPANS_SQL};
use anomaly::receiver::{LOGS_PATH, TRACES_PATH};
use melt_core::{Config, Redacted};
use melt_data::init::{default_roles, run, InitPlan};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use melt_telemetry::collector::{
    seed, Collector, CollectorConfig, CREDENTIALS_KEY, LISTEN_KEY, PRUNE_INTERVAL_KEY,
    RETENTION_KEY,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const A_TOKEN: &str = "tenant-a-token-1";
const B_TOKEN: &str = "tenant-b-token-1";
const A: &str = "tenant-a";
const B: &str = "tenant-b";
const EMAIL: &str = "ada.lovelace@example.com";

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

fn init_roles(pg: &TestPg) {
    let roles = default_roles()
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
}

fn admin(pg: &TestPg) -> Connection {
    Connection::connect(&opts(pg, USER, &pg.password, "superfield_app")).unwrap()
}

fn setup() -> TestPg {
    let pg = start();
    init_roles(&pg);
    seed(&opts(&pg, USER, &pg.password, "superfield_app"), "app_rw").unwrap();
    pg
}

fn start_collector(pg: &TestPg) -> Collector {
    let pairs = vec![
        ("MELT_DB_HOST", pg.host.to_string()),
        ("MELT_DB_PORT", pg.port.to_string()),
        ("MELT_DB_USER", "app_rw".into()),
        ("MELT_DB_PASSWORD", "pw".into()),
        ("MELT_DB_NAME", "superfield_app".into()),
        (LISTEN_KEY, "127.0.0.1:0".into()),
        (CREDENTIALS_KEY, format!("{A}:{A_TOKEN},{B}:{B_TOKEN}")),
        (RETENTION_KEY, "1h".into()),
        (PRUNE_INTERVAL_KEY, "1h".into()),
    ];
    let cfg = CollectorConfig::from_config(&Config::from_pairs(pairs), &|_| Err("no file".into()))
        .unwrap();
    Collector::start(cfg, |_| {}).unwrap()
}

fn post(collector: &Collector, path: &str, token: &str, body: &Value) -> u16 {
    let body = body.to_string();
    let mut s = TcpStream::connect(collector.addr()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n\r\n{body}",
        collector.addr(),
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    assert_eq!(status, 200, "{text}");
    status
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

fn attr(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

const TRACE: &str = "0123456789abcdef0123456789abcdef";
const SPAN: &str = "0123456789abcdef";

fn span_body(name: &str) -> Value {
    json!({ "resourceSpans": [{
        "resource": { "attributes": [attr("service.name", "svc")] },
        "scopeSpans": [{ "scope": { "name": "t" }, "spans": [{
            "traceId": TRACE, "spanId": SPAN, "name": name, "kind": 1,
            "startTimeUnixNano": now().to_string(),
            "endTimeUnixNano": (now() + 1_000).to_string(),
        }]}]
    }]})
}

fn rows(pg: &TestPg, sql: &str, params: &[Option<&str>]) -> Vec<Vec<Option<String>>> {
    admin(pg).query(sql, params).unwrap().rows
}

fn cell(v: &str) -> Option<String> {
    Some(v.to_string())
}

#[test]
fn two_tenants_keep_the_same_trace_and_span_ids_and_each_reads_only_its_own() {
    let pg = setup();
    let c = start_collector(&pg);
    post(&c, TRACES_PATH, A_TOKEN, &span_body("a.first"));
    post(&c, TRACES_PATH, B_TOKEN, &span_body("b.first"));

    assert_eq!(
        rows(
            &pg,
            "select tenant, name from episodes.spans order by tenant",
            &[]
        ),
        vec![
            vec![cell(A), cell("a.first")],
            vec![cell(B), cell("b.first")]
        ],
        "tenant B's valid insert is not dropped by tenant A's earlier pair"
    );
    for (tenant, name) in [(A, "a.first"), (B, "b.first")] {
        let got = rows(
            &pg,
            TRACE_SPANS_SQL,
            &[Some(TRACE), Some(tenant), Some("100")],
        );
        assert_eq!(got.len(), 1, "{tenant} reads exactly its own span");
        assert_eq!(got[0][3].as_deref(), Some(name));
    }

    // A retry inside one tenant deduplicates, and the first write wins.
    post(&c, TRACES_PATH, A_TOKEN, &span_body("a.retry"));
    assert_eq!(
        rows(
            &pg,
            "select tenant, name from episodes.spans order by tenant",
            &[]
        ),
        vec![
            vec![cell(A), cell("a.first")],
            vec![cell(B), cell("b.first")]
        ]
    );
}

#[test]
fn a_database_with_the_legacy_key_converges_and_keeps_its_rows() {
    let pg = start();
    init_roles(&pg);
    // The schema as it was before the tenant joined the key, holding rows from two tenants.
    let mut a = admin(&pg);
    // Recent times, so the collector's start-up prune keeps them.
    let n = now();
    a.batch_execute(
        &"CREATE SCHEMA IF NOT EXISTS episodes;
         CREATE TABLE episodes.spans (
            trace_id TEXT NOT NULL, span_id TEXT NOT NULL, parent_span_id TEXT, name TEXT NOT NULL,
            kind SMALLINT NOT NULL DEFAULT 0, start_unix_nano BIGINT NOT NULL, end_unix_nano BIGINT NOT NULL,
            status_code SMALLINT NOT NULL DEFAULT 0, status_message TEXT,
            attributes JSONB NOT NULL DEFAULT '{}', resource JSONB NOT NULL DEFAULT '{}',
            events JSONB NOT NULL DEFAULT '[]', tenant TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (trace_id, span_id));
         INSERT INTO episodes.spans (trace_id, span_id, name, start_unix_nano, end_unix_nano, tenant)
            VALUES ('11111111111111111111111111111111', '1111111111111111', 'legacy.a', {n}, {n}, 'tenant-a'),
                   ('22222222222222222222222222222222', '2222222222222222', 'legacy.b', {n}, {n}, 'tenant-b'),
                   ('33333333333333333333333333333333', '3333333333333333', 'legacy.none', {n}, {n}, '')"
            .replace("{n}", &n.to_string()),
    )
    .unwrap();
    let key = "select string_agg(a.attname, ',' order by array_position(c.conkey, a.attnum)) from pg_constraint c join pg_attribute a on a.attrelid = c.conrelid and a.attnum = any(c.conkey) where c.conrelid = 'episodes.spans'::regclass and c.contype = 'p'";
    assert_eq!(
        rows(&pg, key, &[])[0][0].as_deref(),
        Some("trace_id,span_id")
    );

    let admin_opts = opts(&pg, USER, &pg.password, "superfield_app");
    seed(&admin_opts, "app_rw").unwrap();
    seed(&admin_opts, "app_rw").unwrap(); // converged: a second run changes nothing
    assert_eq!(
        rows(&pg, key, &[])[0][0].as_deref(),
        Some("tenant,trace_id,span_id")
    );
    assert_eq!(
        rows(
            &pg,
            "select tenant, name from episodes.spans order by name",
            &[]
        ),
        vec![
            vec![cell(A), cell("legacy.a")],
            vec![cell(B), cell("legacy.b")],
            vec![cell(""), cell("legacy.none")],
        ],
        "legacy rows keep their data and their stamped tenant"
    );

    // The migrated table accepts the same ids from another tenant and still dedupes inside a tenant.
    let c = start_collector(&pg);
    let legacy_trace = "11111111111111111111111111111111";
    let mut body = span_body("b.same.ids");
    body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["traceId"] = json!(legacy_trace);
    body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["spanId"] = json!("1111111111111111");
    post(&c, TRACES_PATH, B_TOKEN, &body);
    post(&c, TRACES_PATH, B_TOKEN, &body);
    assert_eq!(
        rows(
            &pg,
            "select tenant, name from episodes.spans where trace_id = $1 order by tenant",
            &[Some(legacy_trace)]
        ),
        vec![
            vec![cell(A), cell("legacy.a")],
            vec![cell(B), cell("b.same.ids")]
        ]
    );
}

#[test]
fn every_text_field_is_scrubbed_from_otlp_receive_to_persistence() {
    let pg = setup();
    let c = start_collector(&pg);
    let t = now().to_string();
    let spans = json!({ "resourceSpans": [{
        "resource": { "attributes": [attr("service.name", EMAIL)] },
        "scopeSpans": [{ "scope": { "name": "t" }, "spans": [{
            "traceId": TRACE, "spanId": SPAN, "parentSpanId": "fedcba9876543210",
            "name": format!("GET /u/{EMAIL}"), "kind": 1,
            "startTimeUnixNano": t, "endTimeUnixNano": (now() + 1_000).to_string(),
            "attributes": [attr("user", EMAIL)],
            "status": { "code": 2, "message": format!("failed for {EMAIL}") },
            "events": [{ "name": format!("ev {EMAIL}"), "timeUnixNano": t,
                         "attributes": [attr("note", EMAIL)] }],
        }]}]
    }]});
    post(&c, TRACES_PATH, A_TOKEN, &spans);
    let logs = json!({ "resourceLogs": [{
        "resource": { "attributes": [attr("service.name", EMAIL)] },
        "scopeLogs": [{ "scope": { "name": "t" }, "logRecords": [{
            "timeUnixNano": t,
            "severityNumber": 9,
            "severityText": format!("INFO {EMAIL}"),
            "body": { "stringValue": format!("mail {EMAIL}") },
            "attributes": [attr("user", EMAIL)],
            "traceId": TRACE, "spanId": SPAN,
        }]}]
    }]});
    post(&c, LOGS_PATH, A_TOKEN, &logs);

    let stored = rows(&pg, "select severity_text from episodes.logs", &[]);
    assert_eq!(stored.len(), 1, "the log was stored");
    let severity = stored[0][0].clone().unwrap();
    assert!(
        !severity.contains("example.com"),
        "severity_text: {severity}"
    );
    assert!(
        severity.starts_with("INFO"),
        "the level survives: {severity}"
    );

    // No text column of either table holds the address.
    for (table, cols) in [
        (
            "spans",
            "trace_id, span_id, parent_span_id, name, status_message, attributes, resource, events, tenant",
        ),
        (
            "logs",
            "severity_text, body, trace_id, span_id, attributes, resource, tenant",
        ),
    ] {
        let dump = rows(
            &pg,
            &format!("select coalesce(string_agg(t::text, '|'), '') from (select {cols} from episodes.{table}) t"),
            &[],
        )[0][0]
            .clone()
            .unwrap();
        assert!(dump.contains("[redacted]"), "{table} was written: {dump}");
        for leak in ["ada.lovelace", "example.com"] {
            assert!(!dump.contains(leak), "{table} leaked {leak}: {dump}");
        }
    }
    // The tenant-scoped trace readers still answer.
    assert_eq!(
        rows(&pg, TRACE_LOGS_SQL, &[Some(TRACE), Some(A), Some("100")]).len(),
        1
    );
}
