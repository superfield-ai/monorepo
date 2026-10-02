//! The cross-tier trace query end to end: spans and logs of one trace joined by trace id, the authority
//! paths (no read role, a tenant-bound caller, a database role without the grant), and the failure paths
//! (a malformed trace id, a lost connection, a malformed row, a trace over the bound).
//!
//! `anomaly` links no sibling, so an in-memory driver stands in for Postgres. It evaluates the crate's own SQL
//! constants with the semantics the statements have on Postgres: the trace id match, the tenant filter, the
//! order, and the limit. The real Postgres path belongs to `melt-telemetry` and the `melt telemetry` command.

use anomaly::model::{LogRow, SpanRow, TENANT_KEY};
use anomaly::query::{
    Caller, QueryError, TraceQuery, INSUFFICIENT_PRIVILEGE, READ_ROLE, TRACE_LOGS_SQL,
    TRACE_LOG_COLS, TRACE_SPANS_SQL, TRACE_SPAN_COLS,
};
use anomaly::store::{Database, Session, StoreError};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TRACE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TRACE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Default)]
struct Table {
    spans: Vec<SpanRow>,
    logs: Vec<LogRow>,
    statements: Vec<String>,
}

#[derive(Default)]
struct Knobs {
    /// Fail every query with this error.
    fail: Option<StoreError>,
    /// Drop the last column from every span row.
    truncate_span_rows: bool,
}

struct Fake {
    table: Arc<Mutex<Table>>,
    knobs: Knobs,
}

struct FakeSession<'a>(&'a Fake);

fn tenant_of(resource: &serde_json::Value) -> String {
    resource
        .get(TENANT_KEY)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn opt(v: &Option<String>) -> Option<String> {
    v.clone()
}

impl Session for FakeSession<'_> {
    fn execute(&mut self, sql: &str) -> Result<(), StoreError> {
        self.0
            .table
            .lock()
            .unwrap()
            .statements
            .push(sql.to_string());
        Ok(())
    }

    fn execute_params(&mut self, sql: &str, _: &[Option<&str>]) -> Result<usize, StoreError> {
        panic!("the trace query must not write: {sql}");
    }

    fn query(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        let t = self.0.table.lock().unwrap();
        if let Some(e) = &self.0.knobs.fail {
            return Err(e.clone());
        }
        assert_eq!(params.len(), 3, "{sql}");
        let trace_id = params[0].unwrap();
        let tenant = params[1];
        let limit: usize = params[2].unwrap().parse().unwrap();
        let scoped = |resource: &serde_json::Value| tenant.is_none_or(|t| tenant_of(resource) == t);
        if sql == TRACE_SPANS_SQL {
            let mut spans: Vec<&SpanRow> = t
                .spans
                .iter()
                .filter(|s| s.trace_id == trace_id && scoped(&s.resource))
                .collect();
            spans.sort_by(|a, b| {
                (a.start_unix_nano, &a.span_id).cmp(&(b.start_unix_nano, &b.span_id))
            });
            return Ok(spans
                .into_iter()
                .take(limit)
                .map(|s| {
                    let mut row = vec![
                        Some(s.trace_id.clone()),
                        Some(s.span_id.clone()),
                        opt(&s.parent_span_id),
                        Some(s.name.clone()),
                        Some(s.kind.to_string()),
                        Some(s.start_unix_nano.to_string()),
                        Some(s.end_unix_nano.to_string()),
                        Some(s.status_code.to_string()),
                        opt(&s.status_message),
                        Some(s.attributes.to_string()),
                        Some(s.resource.to_string()),
                        Some(s.events.to_string()),
                    ];
                    assert_eq!(row.len(), TRACE_SPAN_COLS);
                    if self.0.knobs.truncate_span_rows {
                        row.pop();
                    }
                    row
                })
                .collect());
        }
        if sql == TRACE_LOGS_SQL {
            // `id` is the insert order, which the vector already holds; a stable sort keeps it for ties.
            let mut logs: Vec<&LogRow> = t
                .logs
                .iter()
                .filter(|l| l.trace_id.as_deref() == Some(trace_id) && scoped(&l.resource))
                .collect();
            logs.sort_by_key(|l| l.time_unix_nano);
            return Ok(logs
                .into_iter()
                .take(limit)
                .map(|l| {
                    let row = vec![
                        Some(l.time_unix_nano.to_string()),
                        Some(l.severity_number.to_string()),
                        Some(l.severity_text.clone()),
                        Some(l.body.clone()),
                        opt(&l.trace_id),
                        opt(&l.span_id),
                        Some(l.attributes.to_string()),
                        Some(l.resource.to_string()),
                    ];
                    assert_eq!(row.len(), TRACE_LOG_COLS);
                    row
                })
                .collect());
        }
        panic!("unexpected query: {sql}");
    }
}

impl Database for Fake {
    fn session(&self, _: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        Ok(Box::new(FakeSession(self)))
    }
}

fn resource(service: &str, tenant: &str) -> serde_json::Value {
    json!({ "service.name": service, TENANT_KEY: tenant })
}

fn span(
    trace: &str,
    n: u64,
    parent: Option<u64>,
    start: i64,
    service: &str,
    tenant: &str,
) -> SpanRow {
    SpanRow {
        trace_id: trace.into(),
        span_id: format!("{n:016x}"),
        parent_span_id: parent.map(|p| format!("{p:016x}")),
        name: format!("step-{n}"),
        kind: 1,
        start_unix_nano: start,
        end_unix_nano: start + 1_000,
        status_code: 0,
        status_message: None,
        attributes: json!({ "n": n }),
        resource: resource(service, tenant),
        events: json!([]),
    }
}

fn log(trace: Option<&str>, n: u64, time: i64, body: &str, tenant: &str) -> LogRow {
    LogRow {
        time_unix_nano: time,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: body.into(),
        trace_id: trace.map(String::from),
        span_id: trace.map(|_| format!("{n:016x}")),
        attributes: json!({}),
        resource: resource("worker", tenant),
    }
}

/// Two tenants, two traces. Trace A is cross-tier: an app span, a worker span, and a CI span, with logs
/// from two tiers. Trace B belongs to another tenant and must never leak into A.
fn seeded() -> (Arc<Mutex<Table>>, Fake) {
    let table = Arc::new(Mutex::new(Table::default()));
    {
        let mut t = table.lock().unwrap();
        t.spans
            .push(span(TRACE_A, 3, Some(2), 300, "ci-runner", "loop-dev"));
        t.spans.push(span(TRACE_A, 1, None, 100, "app", "loop-dev"));
        t.spans
            .push(span(TRACE_A, 2, Some(1), 200, "worker", "loop-dev"));
        t.spans.push(span(TRACE_B, 9, None, 100, "app", "loop-ci"));
        t.logs
            .push(log(Some(TRACE_A), 2, 250, "worker started", "loop-dev"));
        t.logs
            .push(log(Some(TRACE_A), 1, 150, "request in", "loop-dev"));
        t.logs
            .push(log(Some(TRACE_B), 9, 150, "other tenant", "loop-ci"));
        t.logs.push(log(None, 0, 160, "no trace", "loop-dev"));
    }
    let fake = Fake {
        table: table.clone(),
        knobs: Knobs::default(),
    };
    (table, fake)
}

fn reader() -> Caller {
    Caller::operator([READ_ROLE])
}

#[test]
fn one_trace_returns_its_spans_and_logs_joined_by_trace_id_in_time_order() {
    let (table, fake) = seeded();
    let q = TraceQuery::new(Box::new(fake));
    let trace = q.trace(&reader(), TRACE_A).unwrap();

    assert_eq!(trace.trace_id, TRACE_A);
    assert!(!trace.truncated);
    let services: Vec<&str> = trace
        .spans
        .iter()
        .map(|s| s.resource["service.name"].as_str().unwrap())
        .collect();
    assert_eq!(
        services,
        ["app", "worker", "ci-runner"],
        "three tiers, start order"
    );
    assert_eq!(
        trace.spans[1].parent_span_id.as_deref(),
        Some(&*format!("{:016x}", 1))
    );
    let bodies: Vec<&str> = trace.logs.iter().map(|l| l.body.as_str()).collect();
    assert_eq!(bodies, ["request in", "worker started"]);
    assert!(trace
        .logs
        .iter()
        .all(|l| l.trace_id.as_deref() == Some(TRACE_A)));

    // The JSON shape a CLI prints.
    let j = trace.to_json();
    assert_eq!(j["trace_id"], TRACE_A);
    assert_eq!(j["spans"].as_array().unwrap().len(), 3);
    assert_eq!(j["logs"][0]["body"], "request in");
    assert_eq!(j["spans"][0]["attributes"]["n"], 1);

    // Uppercase input finds the same trace, and nothing was written.
    let again = q.trace(&reader(), &TRACE_A.to_uppercase()).unwrap();
    assert_eq!(again, trace);
    assert!(table.lock().unwrap().statements.is_empty());
}

#[test]
fn an_unknown_trace_is_empty_not_an_error() {
    let (_, fake) = seeded();
    let q = TraceQuery::new(Box::new(fake));
    let trace = q.trace(&reader(), &"c".repeat(32)).unwrap();
    assert!(trace.is_empty());
    assert_eq!(trace.to_json()["spans"], json!([]));
}

#[test]
fn a_caller_without_the_read_role_is_refused_before_the_database_is_touched() {
    let (table, fake) = seeded();
    let q = TraceQuery::new(Box::new(fake));
    for caller in [
        Caller::default(),
        Caller::operator(["telemetry.write"]),
        Caller::tenant("loop-dev", ["admin"]),
    ] {
        let e = q.trace(&caller, TRACE_A).unwrap_err();
        assert!(matches!(e, QueryError::Forbidden(_)), "{caller:?}: {e}");
        assert!(e.to_string().contains(READ_ROLE), "{e}");
    }
    // A refused caller with a bad trace id is still refused, not told the id is bad.
    assert!(matches!(
        q.trace(&Caller::default(), "nope"),
        Err(QueryError::Forbidden(_))
    ));
    assert!(table.lock().unwrap().statements.is_empty());
}

#[test]
fn a_tenant_bound_caller_sees_only_its_tenant() {
    let (_, fake) = seeded();
    let q = TraceQuery::new(Box::new(fake));
    let dev = Caller::tenant("loop-dev", [READ_ROLE]);
    let own = q.trace(&dev, TRACE_A).unwrap();
    assert_eq!(own.spans.len(), 3);
    assert_eq!(own.logs.len(), 2);
    // The other tenant's trace id is known, and still shows nothing.
    let other = q.trace(&dev, TRACE_B).unwrap();
    assert!(other.is_empty());
    let ci = Caller::tenant("loop-ci", [READ_ROLE]);
    assert_eq!(q.trace(&ci, TRACE_B).unwrap().spans.len(), 1);
    assert!(q.trace(&ci, TRACE_A).unwrap().is_empty());
    // The operator sees both.
    assert_eq!(q.trace(&reader(), TRACE_B).unwrap().logs.len(), 1);
    // A caller with an unusable tenant is an error, not an empty answer.
    assert!(matches!(
        q.trace(&Caller::tenant("", [READ_ROLE]), TRACE_A),
        Err(QueryError::Caller(_))
    ));
}

#[test]
fn a_malformed_trace_id_is_refused_without_a_query() {
    let (table, fake) = seeded();
    let q = TraceQuery::new(Box::new(fake));
    for bad in [
        "",
        "abc",
        &"0".repeat(32),
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
    ] {
        assert!(
            matches!(q.trace(&reader(), bad), Err(QueryError::InvalidTraceId(_))),
            "{bad:?}"
        );
    }
    assert!(table.lock().unwrap().statements.is_empty());
}

#[test]
fn a_database_role_without_the_grant_is_a_refusal_and_a_lost_connection_is_not() {
    let (table, _) = seeded();
    let denied = Fake {
        table: table.clone(),
        knobs: Knobs {
            fail: Some(StoreError::new(
                Some(INSUFFICIENT_PRIVILEGE.into()),
                "permission denied for schema episodes",
            )),
            truncate_span_rows: false,
        },
    };
    let e = TraceQuery::new(Box::new(denied))
        .trace(&reader(), TRACE_A)
        .unwrap_err();
    assert!(matches!(e, QueryError::Forbidden(_)), "{e}");
    assert!(e.to_string().contains("permission denied"), "{e}");

    let lost = Fake {
        table,
        knobs: Knobs {
            fail: Some(StoreError::new(Some("08006".into()), "connection lost")),
            truncate_span_rows: false,
        },
    };
    let e = TraceQuery::new(Box::new(lost))
        .trace(&reader(), TRACE_A)
        .unwrap_err();
    assert!(matches!(e, QueryError::Store(_)), "{e}");
}

#[test]
fn a_row_in_an_unknown_shape_fails_closed() {
    let (table, _) = seeded();
    let fake = Fake {
        table,
        knobs: Knobs {
            fail: None,
            truncate_span_rows: true,
        },
    };
    let e = TraceQuery::new(Box::new(fake))
        .trace(&reader(), TRACE_A)
        .unwrap_err();
    assert!(matches!(e, QueryError::MalformedRow(_)), "{e}");
}

#[test]
fn a_trace_over_the_bound_is_truncated_and_says_so() {
    let (_, fake) = seeded();
    let q = TraceQuery::new(Box::new(fake)).with_max_rows(2);
    let trace = q.trace(&reader(), TRACE_A).unwrap();
    assert!(trace.truncated);
    assert_eq!(trace.spans.len(), 2);
    assert_eq!(trace.logs.len(), 2, "exactly at the bound is kept whole");
    assert_eq!(trace.to_json()["truncated"], true);
    // Trace B fits, so it is not truncated.
    assert!(!q.trace(&reader(), TRACE_B).unwrap().truncated);
    assert_eq!(
        TraceQuery::new(Box::new(seeded().1))
            .with_max_rows(0)
            .max_rows(),
        1
    );
}
