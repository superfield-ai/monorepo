//! The analysis cursor end to end: error clusters, latency outliers, orphan calls, the deduplicated `uniques`
//! summary, resumption without double counting, tenant authority, and the failure paths.
//!
//! `anomaly` links no sibling, so an in-memory driver stands in for Postgres. It evaluates the crate's own SQL
//! constants with the semantics the statements have on Postgres: the keyset page, the parent lookup, the locked
//! cursor read, and the compare-and-advance. The real Postgres path belongs to `melt-telemetry`.

use anomaly::analysis::{
    AnalysisConfig, AnalysisError, Analyzer, CursorKey, FindingKind, CURSOR_ADVANCE_SQL,
    CURSOR_INIT_SQL, CURSOR_LOCK_SQL, WINDOW_COLS, WINDOW_SQL,
};
use anomaly::model::SpanRow;
use anomaly::store::{grant_sql, Database, Session, StoreError, EPISODES_DDL};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const S: i64 = 1_000_000_000;
const MS: i64 = 1_000_000;

#[derive(Default)]
struct Table {
    spans: Vec<SpanRow>,
    cursors: BTreeMap<String, CursorKey>,
    statements: Vec<String>,
    window_queries: usize,
    advances: usize,
}

#[derive(Default)]
struct Knobs {
    /// Fail the cursor advance with this error.
    fail_advance: Option<StoreError>,
    /// Fail the n-th window query (1-based) with a lost connection.
    fail_window: Option<usize>,
    /// After the locked read, move the cursor as a competing runner would.
    move_cursor_after_lock: bool,
}

struct Fake {
    table: Arc<Mutex<Table>>,
    knobs: Knobs,
}

struct FakeSession<'a>(&'a Fake);

fn tenant_of(s: &SpanRow) -> String {
    s.resource
        .get("tenant.id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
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

    fn execute_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<usize, StoreError> {
        let mut t = self.0.table.lock().unwrap();
        t.statements.push(sql.to_string());
        if sql == CURSOR_INIT_SQL {
            let name = params[0].unwrap().to_string();
            if t.cursors.contains_key(&name) {
                return Ok(0);
            }
            t.cursors.insert(name, CursorKey::default());
            return Ok(1);
        }
        if sql == CURSOR_ADVANCE_SQL {
            if let Some(e) = &self.0.knobs.fail_advance {
                return Err(e.clone());
            }
            t.advances += 1;
            let name = params[0].unwrap();
            let new = CursorKey {
                end_unix_nano: params[1].unwrap().parse().unwrap(),
                tenant: params[2].unwrap().into(),
                trace_id: params[3].unwrap().into(),
                span_id: params[4].unwrap().into(),
            };
            let old = CursorKey {
                end_unix_nano: params[5].unwrap().parse().unwrap(),
                tenant: params[6].unwrap().into(),
                trace_id: params[7].unwrap().into(),
                span_id: params[8].unwrap().into(),
            };
            return Ok(match t.cursors.get_mut(name) {
                Some(cur) if *cur == old => {
                    *cur = new;
                    1
                }
                _ => 0,
            });
        }
        panic!("unexpected statement: {sql}");
    }

    fn query(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        let mut t = self.0.table.lock().unwrap();
        t.statements.push(sql.to_string());
        if sql == CURSOR_LOCK_SQL {
            let name = params[0].unwrap();
            let Some(cur) = t.cursors.get(name).cloned() else {
                return Ok(vec![]);
            };
            if self.0.knobs.move_cursor_after_lock {
                t.cursors.get_mut(name).unwrap().end_unix_nano += 1;
            }
            return Ok(vec![vec![
                Some(cur.end_unix_nano.to_string()),
                Some(cur.tenant),
                Some(cur.trace_id),
                Some(cur.span_id),
            ]]);
        }
        if sql == WINDOW_SQL {
            t.window_queries += 1;
            if self.0.knobs.fail_window == Some(t.window_queries) {
                return Err(StoreError::new(Some("08006".into()), "connection lost"));
            }
            let after = (
                params[0].unwrap().parse::<i64>().unwrap(),
                params[1].unwrap().to_string(),
                params[2].unwrap().to_string(),
                params[3].unwrap().to_string(),
            );
            let upper: i64 = params[4].unwrap().parse().unwrap();
            let tenant = params[5].map(str::to_string);
            let limit: usize = params[6].unwrap().parse().unwrap();
            let mut page: Vec<&SpanRow> = t
                .spans
                .iter()
                .filter(|s| {
                    (
                        s.end_unix_nano,
                        tenant_of(s),
                        s.trace_id.clone(),
                        s.span_id.clone(),
                    ) > after
                        && s.end_unix_nano <= upper
                        && tenant.as_ref().is_none_or(|w| tenant_of(s) == *w)
                })
                .collect();
            page.sort_by(|a, b| {
                (a.end_unix_nano, tenant_of(a), &a.trace_id, &a.span_id).cmp(&(
                    b.end_unix_nano,
                    tenant_of(b),
                    &b.trace_id,
                    &b.span_id,
                ))
            });
            let rows = page
                .into_iter()
                .take(limit)
                .map(|s| {
                    let has_parent = match &s.parent_span_id {
                        None => true,
                        Some(p) => t
                            .spans
                            .iter()
                            .any(|q| q.trace_id == s.trace_id && q.span_id == *p),
                    };
                    let row = vec![
                        Some(s.trace_id.clone()),
                        Some(s.span_id.clone()),
                        s.parent_span_id.clone(),
                        Some(s.name.clone()),
                        Some(s.kind.to_string()),
                        Some(s.start_unix_nano.to_string()),
                        Some(s.end_unix_nano.to_string()),
                        Some(s.status_code.to_string()),
                        s.status_message.clone(),
                        s.resource
                            .get("service.name")
                            .and_then(|v| v.as_str())
                            .map(String::from),
                        Some(if has_parent { "1" } else { "0" }.to_string()),
                        Some(tenant_of(s)),
                    ];
                    assert_eq!(row.len(), WINDOW_COLS);
                    row
                })
                .collect();
            return Ok(rows);
        }
        panic!("unexpected query: {sql}");
    }
}

impl Database for Fake {
    fn session(&self, _wait: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        Ok(Box::new(FakeSession(self)))
    }
}

/// A driver without row reads: the trait default applies.
struct NoQuery(Arc<Mutex<Table>>);

struct NoQuerySession<'a>(&'a NoQuery);

impl Session for NoQuerySession<'_> {
    fn execute(&mut self, sql: &str) -> Result<(), StoreError> {
        self.0 .0.lock().unwrap().statements.push(sql.to_string());
        Ok(())
    }

    fn execute_params(&mut self, sql: &str, _params: &[Option<&str>]) -> Result<usize, StoreError> {
        self.0 .0.lock().unwrap().statements.push(sql.to_string());
        Ok(1)
    }
}

impl Database for NoQuery {
    fn session(&self, _wait: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        Ok(Box::new(NoQuerySession(self)))
    }
}

struct Span {
    trace: u64,
    span: u64,
    parent: Option<u64>,
    name: &'static str,
    service: &'static str,
    tenant: &'static str,
    start: i64,
    end: i64,
    status: i16,
    message: Option<&'static str>,
}

impl Span {
    fn ok(trace: u64, span: u64, name: &'static str, start: i64, end: i64) -> Span {
        Span {
            trace,
            span,
            parent: None,
            name,
            service: "api",
            tenant: "",
            start,
            end,
            status: 1,
            message: None,
        }
    }

    fn error(self, message: &'static str) -> Span {
        Span {
            status: 2,
            message: Some(message),
            ..self
        }
    }

    fn child_of(self, parent: u64) -> Span {
        Span {
            parent: Some(parent),
            ..self
        }
    }

    fn tenant(self, tenant: &'static str) -> Span {
        Span { tenant, ..self }
    }

    fn row(&self) -> SpanRow {
        let mut resource = json!({"service.name": self.service});
        if !self.tenant.is_empty() {
            resource["tenant.id"] = json!(self.tenant);
        }
        let row = SpanRow {
            trace_id: format!("{:032x}", self.trace),
            span_id: format!("{:016x}", self.span),
            parent_span_id: self.parent.map(|p| format!("{p:016x}")),
            name: self.name.into(),
            kind: 2,
            start_unix_nano: self.start,
            end_unix_nano: self.end,
            status_code: self.status,
            status_message: self.message.map(String::from),
            attributes: json!({}),
            resource,
            events: json!([]),
        };
        row.validate().unwrap();
        row
    }
}

fn fake(spans: &[Span], knobs: Knobs) -> (Arc<Mutex<Table>>, Box<dyn Database>) {
    let table = Arc::new(Mutex::new(Table {
        spans: spans.iter().map(Span::row).collect(),
        ..Table::default()
    }));
    (
        table.clone(),
        Box::new(Fake {
            table: table.clone(),
            knobs,
        }),
    )
}

fn config() -> AnalysisConfig {
    AnalysisConfig {
        lag: Duration::from_secs(0),
        outlier_min_samples: 4,
        outlier_factor: 4.0,
        outlier_floor_ns: MS,
        ..AnalysisConfig::default()
    }
}

/// A realistic minute: a timeout bug hit three times with different numbers in the message, one other error,
/// a slow database call among fast ones, two spans whose parent never arrived, and one child whose parent did.
fn fixture() -> Vec<Span> {
    let mut v = vec![
        Span::ok(1, 1, "GET /users/{id}", 10 * S, 10 * S + 40 * MS)
            .error("timeout after 30s calling 0af7651916cd43dd8448eb211c80319c"),
        Span::ok(2, 1, "GET /users/{id}", 11 * S, 11 * S + 40 * MS)
            .error("timeout after 31s calling deadbeefdeadbeefdeadbeefdeadbeef"),
        Span::ok(3, 1, "GET /users/{id}", 12 * S, 12 * S + 40 * MS)
            .error("timeout after 29s calling cafebabecafebabecafebabecafebabe"),
        Span::ok(4, 1, "POST /orders", 13 * S, 13 * S + 5 * MS).error("validation failed"),
        // orphans: parent span 99 was never written
        Span::ok(5, 2, "db.query", 14 * S, 14 * S + MS).child_of(99),
        Span::ok(6, 2, "db.query", 15 * S, 15 * S + MS).child_of(99),
        // a child whose parent is in the store
        Span::ok(7, 1, "GET /health", 16 * S, 16 * S + MS),
        Span::ok(7, 2, "db.query", 16 * S, 16 * S + MS).child_of(1),
    ];
    // nine fast db.query spans and one slow one
    for i in 0..9u64 {
        v.push(Span::ok(
            20 + i,
            1,
            "db.query",
            20 * S,
            20 * S + MS + i as i64 * 10_000,
        ));
    }
    v.push(Span::ok(30, 1, "db.query", 21 * S, 21 * S + 50 * MS));
    v
}

#[test]
fn produces_error_clusters_latency_outliers_orphan_calls_and_a_deduplicated_uniques_summary() {
    let (table, db) = fake(&fixture(), Knobs::default());
    let analyzer = Analyzer::new(db, config()).unwrap();
    let a = analyzer.run(100 * S).unwrap();

    assert_eq!(a.spans_scanned, 18);
    assert!(!a.truncated);
    assert_eq!(a.from, CursorKey::default());
    assert_eq!(
        a.to,
        CursorKey {
            end_unix_nano: 21 * S + 50 * MS,
            tenant: String::new(),
            trace_id: format!("{:032x}", 30),
            span_id: format!("{:016x}", 1),
        }
    );
    assert_eq!(table.lock().unwrap().cursors["analysis"], a.to);

    // Error clusters: the timeout, three times with different numbers and ids, is one cluster.
    assert_eq!(a.error_clusters.len(), 2);
    let timeout = &a.error_clusters[0];
    assert_eq!(
        (timeout.service.as_str(), timeout.name.as_str()),
        ("api", "GET /users/{id}")
    );
    assert_eq!(timeout.message, "timeout after #s calling #");
    assert_eq!(timeout.count, 3);
    assert_eq!(timeout.sample_trace_id, format!("{:032x}", 1));
    assert_eq!(
        (timeout.first_end_unix_nano, timeout.last_end_unix_nano),
        (10 * S + 40 * MS, 12 * S + 40 * MS)
    );
    assert_eq!(a.error_clusters[1].message, "validation failed");
    assert_eq!(a.error_clusters[1].count, 1);

    // Latency outliers: one slow db.query among thirteen, far above the median.
    assert_eq!(a.latency_outliers.len(), 1);
    let slow = &a.latency_outliers[0];
    assert_eq!(slow.name, "db.query");
    assert_eq!(slow.samples, 13);
    assert_eq!(slow.count, 1);
    assert_eq!(slow.max_ns, 50 * MS);
    assert!(slow.threshold_ns >= 4 * MS && slow.threshold_ns <= 5 * MS);
    assert_eq!(slow.sample_trace_id, format!("{:032x}", 30));

    // Orphan calls: two db.query spans named a parent that is not in the store. Trace 7's child is not one.
    assert_eq!(a.orphan_calls.len(), 1);
    assert_eq!(a.orphan_calls[0].name, "db.query");
    assert_eq!(a.orphan_calls[0].count, 2);
    assert_eq!(a.orphan_calls[0].sample_trace_id, format!("{:032x}", 5));

    // Uniques: one line per distinct finding, sorted by kind, with stable fingerprints and no duplicates.
    let kinds: Vec<(FindingKind, &str, usize)> = a
        .uniques
        .iter()
        .map(|u| (u.kind, u.name.as_str(), u.count))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (FindingKind::Error, "GET /users/{id}", 3),
            (FindingKind::Error, "POST /orders", 1),
            (FindingKind::Latency, "db.query", 1),
            (FindingKind::Orphan, "db.query", 2),
        ]
    );
    let mut prints: Vec<&str> = a.uniques.iter().map(|u| u.fingerprint.as_str()).collect();
    prints.sort_unstable();
    prints.dedup();
    assert_eq!(prints.len(), 4);
    assert!(a.uniques.iter().all(|u| u.fingerprint.len() == 16));

    // The JSON form carries the same four uniques.
    let j = a.to_json();
    assert_eq!(j["uniques"].as_array().unwrap().len(), 4);
    assert_eq!(j["uniques"][0]["kind"], "error");
    assert_eq!(j["uniques"][0]["fingerprint"], a.uniques[0].fingerprint);
    assert_eq!(j["to"]["end_unix_nano"], 21 * S + 50 * MS);
}

#[test]
fn resumes_from_its_cursor_without_double_counting() {
    let (table, db) = fake(&fixture(), Knobs::default());
    let analyzer = Analyzer::new(db, config()).unwrap();
    let first = analyzer.run(100 * S).unwrap();
    assert_eq!(first.spans_scanned, 18);

    // Nothing new: nothing counted, the cursor is not written again.
    let second = analyzer.run(101 * S).unwrap();
    assert_eq!(second.spans_scanned, 0);
    assert_eq!(second.from, first.to);
    assert_eq!(second.to, first.to);
    assert!(second.error_clusters.is_empty());
    assert!(second.latency_outliers.is_empty());
    assert!(second.orphan_calls.is_empty());
    assert!(second.uniques.is_empty());
    assert_eq!(table.lock().unwrap().advances, 1);

    // A span that ends at exactly the cursor's end time with a larger key is counted once, and only once.
    table.lock().unwrap().spans.push(
        Span::ok(31, 1, "POST /orders", 21 * S, 21 * S + 50 * MS)
            .error("validation failed")
            .row(),
    );
    let third = analyzer.run(102 * S).unwrap();
    assert_eq!(third.spans_scanned, 1);
    assert_eq!(third.error_clusters[0].count, 1);
    assert_eq!(third.to.trace_id, format!("{:032x}", 31));
    let fourth = analyzer.run(103 * S).unwrap();
    assert_eq!(fourth.spans_scanned, 0);

    // Fingerprints are stable across runs, so a consumer can deduplicate the uniques over time.
    assert_eq!(third.uniques[0].fingerprint, first.uniques[1].fingerprint);
}

#[test]
fn a_bounded_run_continues_from_where_it_stopped_even_through_ties() {
    // Seven spans that all end at the same instant: a keyset on end time alone would lose or repeat some.
    let names = ["op-a", "op-b", "op-c", "op-d", "op-e", "op-f", "op-g"];
    let spans: Vec<Span> = names
        .iter()
        .enumerate()
        .map(|(i, n)| Span::ok(50 + i as u64, 1, n, 5 * S, 6 * S).error("boom"))
        .collect();
    let (_, db) = fake(&spans, Knobs::default());
    let analyzer = Analyzer::new(
        db,
        AnalysisConfig {
            page: 2,
            max_spans: 3,
            ..config()
        },
    )
    .unwrap();
    let mut seen = Vec::new();
    let mut truncations = Vec::new();
    for _ in 0..3 {
        let a = analyzer.run(100 * S).unwrap();
        truncations.push(a.truncated);
        for c in &a.error_clusters {
            for _ in 0..c.count {
                seen.push(c.name.clone());
            }
        }
    }
    assert_eq!(truncations, vec![true, true, false]);
    seen.sort();
    assert_eq!(
        seen,
        names.iter().map(|n| n.to_string()).collect::<Vec<_>>()
    );
    assert_eq!(analyzer.run(100 * S).unwrap().spans_scanned, 0);
}

#[test]
fn spans_inside_the_lag_wait_for_the_next_run() {
    let (_, db) = fake(&fixture(), Knobs::default());
    let analyzer = Analyzer::new(
        db,
        AnalysisConfig {
            lag: Duration::from_secs(10),
            ..config()
        },
    )
    .unwrap();
    // now = 25s, lag 10s: only spans that ended at or before 15s are read.
    let early = analyzer.run(25 * S).unwrap();
    assert_eq!(early.upper_unix_nano, 15 * S);
    assert_eq!(early.spans_scanned, 5);
    assert_eq!(early.to.end_unix_nano, 14 * S + MS);
    let late = analyzer.run(100 * S).unwrap();
    assert_eq!(late.spans_scanned, 13);
    assert_eq!(early.spans_scanned + late.spans_scanned, 18);
}

#[test]
fn a_tenant_scoped_run_never_reads_another_tenants_spans() {
    let spans = vec![
        Span::ok(1, 1, "GET /a", S, S + MS)
            .tenant("acme")
            .error("acme broke"),
        Span::ok(2, 1, "GET /a", 2 * S, 2 * S + MS)
            .tenant("globex")
            .error("globex broke"),
        Span::ok(3, 1, "GET /a", 3 * S, 3 * S + MS).error("nobody broke"),
    ];
    let (table, db) = fake(&spans, Knobs::default());
    let acme = Analyzer::new(
        db,
        AnalysisConfig {
            cursor: "acme".into(),
            tenant: Some("acme".into()),
            ..config()
        },
    )
    .unwrap();
    let a = acme.run(100 * S).unwrap();
    assert_eq!(a.spans_scanned, 1);
    assert_eq!(a.error_clusters[0].message, "acme broke");
    assert_eq!(a.tenant.as_deref(), Some("acme"));
    assert_eq!(a.to.trace_id, format!("{:032x}", 1));

    let (_, db2) = fake(&spans, Knobs::default());
    let all = Analyzer::new(db2, config()).unwrap();
    assert_eq!(all.run(100 * S).unwrap().spans_scanned, 3);
    // The acme cursor is its own row.
    assert_eq!(table.lock().unwrap().cursors.len(), 1);
    assert!(table.lock().unwrap().cursors.contains_key("acme"));
}

#[test]
fn a_lost_connection_mid_run_rolls_back_and_the_retry_counts_everything_once() {
    let (table, db) = fake(
        &fixture(),
        Knobs {
            fail_window: Some(2),
            ..Knobs::default()
        },
    );
    let analyzer = Analyzer::new(
        db,
        AnalysisConfig {
            page: 5,
            ..config()
        },
    )
    .unwrap();
    let err = analyzer.run(100 * S).unwrap_err();
    assert!(matches!(&err, AnalysisError::Store(e) if e.sqlstate.as_deref() == Some("08006")));
    {
        let t = table.lock().unwrap();
        assert_eq!(t.cursors["analysis"], CursorKey::default());
        assert_eq!(t.advances, 0);
        assert_eq!(t.statements.last().map(String::as_str), Some("rollback"));
    }
    let retry = analyzer.run(100 * S).unwrap();
    assert_eq!(retry.spans_scanned, 18);
    assert_eq!(retry.error_clusters[0].count, 3);
    assert_eq!(table.lock().unwrap().advances, 1);
}

#[test]
fn a_denied_cursor_advance_rolls_back_and_advances_nothing() {
    let (table, db) = fake(
        &fixture(),
        Knobs {
            fail_advance: Some(StoreError::new(Some("42501".into()), "permission denied")),
            ..Knobs::default()
        },
    );
    let analyzer = Analyzer::new(db, config()).unwrap();
    let err = analyzer.run(100 * S).unwrap_err();
    assert!(matches!(&err, AnalysisError::Store(e) if e.sqlstate.as_deref() == Some("42501")));
    let t = table.lock().unwrap();
    assert_eq!(t.cursors["analysis"], CursorKey::default());
    assert_eq!(t.statements.last().map(String::as_str), Some("rollback"));
    assert!(!t.statements.contains(&"commit".to_string()));
}

#[test]
fn a_cursor_moved_by_another_runner_aborts_the_run() {
    let (table, db) = fake(
        &fixture(),
        Knobs {
            move_cursor_after_lock: true,
            ..Knobs::default()
        },
    );
    let analyzer = Analyzer::new(db, config()).unwrap();
    let err = analyzer.run(100 * S).unwrap_err();
    assert_eq!(err, AnalysisError::CursorMoved("analysis".into()));
    assert_eq!(
        table.lock().unwrap().statements.last().map(String::as_str),
        Some("rollback")
    );
}

#[test]
fn a_driver_without_row_reads_fails_closed_and_advances_nothing() {
    let table = Arc::new(Mutex::new(Table::default()));
    let analyzer = Analyzer::new(Box::new(NoQuery(table.clone())), config()).unwrap();
    let err = analyzer.run(100 * S).unwrap_err();
    assert!(
        matches!(&err, AnalysisError::Store(e) if e.message.contains("does not support queries"))
    );
    let t = table.lock().unwrap();
    assert!(!t.statements.iter().any(|s| s == CURSOR_ADVANCE_SQL));
    assert_eq!(t.statements.last().map(String::as_str), Some("rollback"));
}

#[test]
fn a_bad_configuration_is_refused_before_the_database_is_touched() {
    let (table, db) = fake(&[], Knobs::default());
    let err = Analyzer::new(
        db,
        AnalysisConfig {
            cursor: String::new(),
            page: 0,
            ..config()
        },
    )
    .err()
    .unwrap();
    let AnalysisError::Config(problems) = err else {
        panic!("expected a configuration error")
    };
    assert_eq!(problems.len(), 2);
    assert!(table.lock().unwrap().statements.is_empty());
}

#[test]
fn the_seed_carries_the_cursor_key_and_the_app_role_can_run_the_cursor() {
    let ddl = EPISODES_DDL.join("\n");
    assert!(ddl.contains("last_tenant     TEXT NOT NULL DEFAULT ''"));
    assert!(ddl.contains("last_trace_id   TEXT NOT NULL DEFAULT ''"));
    assert!(ddl.contains("ADD COLUMN IF NOT EXISTS last_tenant"));
    assert!(ddl.contains("ADD COLUMN IF NOT EXISTS last_trace_id"));
    assert!(ddl.contains("ADD COLUMN IF NOT EXISTS last_span_id"));
    assert!(ddl.contains("spans_end_key ON episodes.spans (end_unix_nano, trace_id, span_id)"));
    assert!(ddl.contains(
        "spans_end_tenant_key ON episodes.spans (end_unix_nano, tenant, trace_id, span_id)"
    ));
    let grants = grant_sql("app_rw").unwrap().join("\n");
    assert!(grants.contains("SELECT, INSERT, UPDATE ON episodes.analysis_cursor"));
    assert!(grants.contains("SELECT, INSERT, DELETE ON episodes.spans"));
    // The cursor's statements need nothing beyond those grants.
    for sql in [
        CURSOR_INIT_SQL,
        CURSOR_LOCK_SQL,
        CURSOR_ADVANCE_SQL,
        WINDOW_SQL,
    ] {
        let u = sql.to_uppercase();
        assert!(
            !u.contains("DELETE") && !u.contains("DROP") && !u.contains("ALTER"),
            "{sql}"
        );
        assert!(u.contains("EPISODES.ANALYSIS_CURSOR") || u.contains("EPISODES.SPANS"));
    }
}
