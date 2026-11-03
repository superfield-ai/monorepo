//! The analysis cursor and the rollup rebuild keyset include the tenant, on real Postgres.
//!
//! Two tenants may hold identical trace ids, span ids and end times. A keyset without the tenant steps over
//! one of them at a batch boundary. The defeat runs below page with the old statements and show the skip.

use anomaly::analysis::{AnalysisConfig, CursorKey};
use anomaly::rollup::{REBUILD_PAGE, REBUILD_SPANS_SQL};
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_telemetry::store::{analyzer, apply, Store};
use std::collections::BTreeSet;
use std::time::Duration;

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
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

fn roles(pg: &Scope) {
    let roles = default_roles_for(&pg.suffix)
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    run(&InitPlan {
        admin: opts(pg, USER, &pg.password, DATABASE),
        roles,
    })
    .unwrap();
}

fn admin(pg: &Scope) -> Connection {
    Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap()
}

fn setup() -> Scope {
    let pg = shared().scope();
    roles(&pg);
    apply(&mut admin(&pg), &pg.name("app_rw")).unwrap();
    pg
}

fn pool(pg: &Scope) -> Pool {
    Pool::new(
        opts(pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
        2,
    )
}

const END: i64 = 5_000;
const ALL_TENANTS: [&str; 2] = ["tenant-a", "tenant-b"];

/// Three span ids per tenant. Both tenants use the same trace ids, span ids and end time.
fn colliding_spans(pg: &Scope) {
    admin(pg)
        .batch_execute(&format!(
            "insert into episodes.spans (trace_id, span_id, name, start_unix_nano, end_unix_nano, status_code, tenant) \
             select lpad(i::text, 32, '0'), lpad(i::text, 16, '0'), 'op', 1, {END}, 1, t \
             from generate_series(1, 3) i, unnest(array['tenant-a', 'tenant-b']) t"
        ))
        .unwrap();
}

fn config(page: usize, max_spans: usize) -> AnalysisConfig {
    AnalysisConfig {
        cursor: "unscoped".into(),
        tenant: None,
        lag: Duration::ZERO,
        page,
        max_spans,
        ..AnalysisConfig::default()
    }
}

#[test]
fn an_unscoped_run_over_colliding_tenants_visits_every_span_once_across_restarts() {
    let pg = setup();
    colliding_spans(&pg);
    let mut visited: Vec<CursorKey> = Vec::new();
    // One span per run and a new analyzer per run: every batch boundary is also a restart.
    for _ in 0..20 {
        let a = analyzer(pool(&pg), config(1, 1)).unwrap();
        let r = a.run(1_000_000).unwrap();
        if r.spans_scanned == 0 {
            break;
        }
        assert_eq!(r.spans_scanned, 1);
        visited.push(r.to);
    }
    let distinct: BTreeSet<_> = visited
        .iter()
        .map(|k| (k.tenant.clone(), k.trace_id.clone(), k.span_id.clone()))
        .collect();
    assert_eq!(visited.len(), 6, "{visited:?}");
    assert_eq!(distinct.len(), 6, "each span exactly once: {visited:?}");
    for t in ALL_TENANTS {
        assert_eq!(distinct.iter().filter(|k| k.0 == t).count(), 3, "{t}");
    }
    // The cursor row carries the tenant.
    let row = admin(&pg)
        .query(
            "select last_tenant from episodes.analysis_cursor where name = 'unscoped'",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(row[0][0].as_deref(), Some("tenant-b"));

    // Larger pages in one run count the same six spans once, and a rerun counts nothing.
    let a = analyzer(
        pool(&pg),
        AnalysisConfig {
            cursor: "paged".into(),
            ..config(4, 100)
        },
    )
    .unwrap();
    assert_eq!(a.run(1_000_000).unwrap().spans_scanned, 6);
    assert_eq!(a.run(1_000_000).unwrap().spans_scanned, 0);
}

#[test]
fn defeat_a_keyset_without_the_tenant_skips_a_span() {
    let pg = setup();
    colliding_spans(&pg);
    let mut c = admin(&pg);
    // The old statement: no tenant in the key, one row per page.
    let old = "select trace_id, span_id from episodes.spans \
               where (end_unix_nano, trace_id, span_id) > ($1::bigint, $2, $3) \
               order by end_unix_nano, trace_id, span_id limit 1";
    let (mut end, mut trace, mut span) = ("0".to_string(), String::new(), String::new());
    let mut seen = 0;
    loop {
        let rows = c
            .query(old, &[Some(&end), Some(&trace), Some(&span)])
            .unwrap()
            .rows;
        let Some(row) = rows.first() else { break };
        end = END.to_string();
        trace = row[0].clone().unwrap();
        span = row[1].clone().unwrap();
        seen += 1;
    }
    assert_eq!(seen, 3, "the old keyset visits 3 of the 6 spans");
}

/// One error span per id for two tenants, plus one earlier id, so a page boundary splits a pair of spans.
fn rebuild_spans(pg: &Scope) -> usize {
    let n = REBUILD_PAGE;
    admin(pg)
        .batch_execute(&format!(
            "insert into episodes.spans (trace_id, span_id, name, start_unix_nano, end_unix_nano, status_code, tenant, resource) \
             select lpad(i::text, 32, '0'), lpad(i::text, 16, '0'), 'op', 1, 2, 2, t, \
                    jsonb_build_object('service.name', 's', 'tenant.id', t) \
             from generate_series(1, {n}) i, unnest(array['tenant-a', 'tenant-b']) t; \
             insert into episodes.spans (trace_id, span_id, name, start_unix_nano, end_unix_nano, status_code, tenant, resource) \
             values (lpad('0', 32, '0'), lpad('0', 16, '0'), 'op', 1, 2, 2, 'tenant-c', \
                     jsonb_build_object('service.name', 's', 'tenant.id', 'tenant-c'))"
        ))
        .unwrap();
    2 * n + 1
}

#[test]
fn the_rollup_rebuild_reads_every_span_of_colliding_tenants_once() {
    let pg = setup();
    let total = rebuild_spans(&pg);
    let store = Store::new(pool(&pg));
    let rebuilt = store.rebuild_rollups().unwrap();
    assert_eq!(rebuilt.spans, total);
}

#[test]
fn defeat_the_rebuild_keyset_without_the_tenant_skips_a_span() {
    let pg = setup();
    let total = rebuild_spans(&pg);
    let mut c = admin(&pg);
    // The old statement: key (trace_id, span_id), the tenant column is read but not in the key.
    let old = REBUILD_SPANS_SQL
        .replace(
            "(tenant, trace_id, span_id) > ($1, $2, $3)",
            "(trace_id, span_id) > ($2, $3) and $1::text is not null",
        )
        .replace(
            "order by tenant, trace_id, span_id",
            "order by trace_id, span_id",
        );
    let (mut trace, mut span) = (String::new(), String::new());
    let mut seen = 0;
    loop {
        let tenant = String::new();
        let limit = REBUILD_PAGE.to_string();
        let rows = c
            .query(
                &old,
                &[Some(&tenant), Some(&trace), Some(&span), Some(&limit)],
            )
            .unwrap()
            .rows;
        seen += rows.len();
        match rows.last() {
            Some(last) if rows.len() == REBUILD_PAGE => {
                trace = last[0].clone().unwrap();
                span = last[1].clone().unwrap();
            }
            _ => break,
        }
    }
    assert!(seen < total, "the old keyset read {seen} of {total}");
}

#[test]
fn a_cursor_table_without_the_tenant_column_converges_and_a_second_seed_is_a_no_op() {
    let pg = shared().scope();
    roles(&pg);
    let mut a = admin(&pg);
    // The cursor table as it was before the tenant joined the key, holding one row.
    a.batch_execute(
        "CREATE SCHEMA IF NOT EXISTS episodes;
         CREATE TABLE episodes.analysis_cursor (
            name TEXT PRIMARY KEY, last_unix_nano BIGINT NOT NULL,
            last_trace_id TEXT NOT NULL DEFAULT '', last_span_id TEXT NOT NULL DEFAULT '',
            updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
         INSERT INTO episodes.analysis_cursor (name, last_unix_nano, last_trace_id, last_span_id)
            VALUES ('old', 77, 'tr', 'sp');",
    )
    .unwrap();
    let cols = "select string_agg(column_name, ',' order by ordinal_position) from information_schema.columns \
                where table_schema = 'episodes' and table_name = 'analysis_cursor'";
    let row = "select name, last_unix_nano::text, last_tenant, last_trace_id, last_span_id, updated_at::text \
               from episodes.analysis_cursor";
    assert!(!a.query(cols, &[]).unwrap().rows[0][0]
        .clone()
        .unwrap()
        .contains("last_tenant"));

    apply(&mut a, &pg.name("app_rw")).unwrap();
    let after_first = a.query(row, &[]).unwrap().rows;
    let columns = a.query(cols, &[]).unwrap().rows[0][0].clone().unwrap();
    assert!(columns.contains("last_tenant"), "{columns}");
    // The seed rewrote no row: the old key survives and the new column holds the empty tenant, so an
    // unscoped cursor resumes at its end time and counts again only the spans at that instant.
    assert_eq!(
        after_first,
        vec![vec![
            Some("old".into()),
            Some("77".into()),
            Some(String::new()),
            Some("tr".into()),
            Some("sp".into()),
            after_first[0][5].clone(),
        ]]
    );

    apply(&mut a, &pg.name("app_rw")).unwrap();
    assert_eq!(
        a.query(row, &[]).unwrap().rows,
        after_first,
        "a second seed changes nothing"
    );
    assert_eq!(
        a.query(cols, &[]).unwrap().rows[0][0].clone().unwrap(),
        columns
    );
}
