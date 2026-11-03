//! The error rollup end to end: the store updates it, `RollupQuery::top` ranks it, and a rebuild restores it.
//!
//! `anomaly` links no sibling, so an in-memory driver stands in for Postgres. It evaluates the crate's own SQL
//! constants with the semantics the statements have on Postgres: the upsert with its combination cap, the
//! tenant and value filters, and the history reads. The real Postgres path belongs to `melt-telemetry`.

use anomaly::model::{LogRow, Row, SpanRow};
use anomaly::query::{
    Caller, QueryError, RankBy, RollupQuery, TopQuery, DAILY_SQL, DEPLOYS_SQL, FIRST_SEEN_SQL,
    READ_ROLE, TOP_ROWS_SQL,
};
use anomaly::rollup::{
    self, CLEAR_SQL, MAX_COMBOS, PRUNE_SQL, REBUILD_LOGS_SQL, REBUILD_SPANS_SQL, SET_CAP,
};
use anomaly::store::{Database, Session, Store, StoreError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MIN: i64 = 60_000_000_000;
const NOW_MIN: i64 = 30_000_000;
const NOW: i64 = NOW_MIN * MIN + 30_000_000_000;

/// A time inside the minute that is `ago` minutes before the current one.
fn at(ago: i64) -> i64 {
    (NOW_MIN - ago) * MIN + 5_000_000_000
}

#[derive(Clone, Debug)]
struct RollRow {
    bucket: i64,
    fp: String,
    overflow: bool,
    dims: Vec<String>,
    label: String,
    count: i64,
    first: i64,
    last: i64,
    severity: i64,
    examples: Vec<String>,
    users: BTreeSet<String>,
    tenants: BTreeSet<String>,
    hosts: BTreeSet<String>,
    merged: i64,
}

#[derive(Default)]
struct State {
    spans: Vec<SpanRow>,
    span_keys: BTreeSet<(String, String)>,
    logs: Vec<(i64, LogRow)>,
    rollups: Vec<RollRow>,
    /// Raw rows handed to a reader.
    raw_rows_read: usize,
    /// Rollup rows handed to a reader.
    rollup_rows_read: usize,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State>>);

struct Sess<'a>(&'a Fake);

fn set_of(s: &str) -> BTreeSet<String> {
    serde_json::from_str::<Vec<String>>(s)
        .unwrap()
        .into_iter()
        .collect()
}

fn list_json<'a>(i: impl IntoIterator<Item = &'a String>) -> String {
    Value::Array(i.into_iter().map(|s| json!(s)).collect()).to_string()
}

fn is_error(s: &SpanRow) -> bool {
    rollup::is_error_span(s)
}

fn tenant_col(s: &SpanRow) -> String {
    s.resource
        .get("tenant.id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn span_cols(s: &SpanRow) -> Vec<Option<String>> {
    vec![
        Some(s.trace_id.clone()),
        Some(s.span_id.clone()),
        s.parent_span_id.clone(),
        Some(s.name.clone()),
        Some(s.kind.to_string()),
        Some(s.start_unix_nano.to_string()),
        Some(s.end_unix_nano.to_string()),
        Some(s.status_code.to_string()),
        s.status_message.clone(),
        Some(s.attributes.to_string()),
        Some(s.resource.to_string()),
        Some(s.events.to_string()),
        Some(tenant_col(s)),
    ]
}

impl Sess<'_> {
    fn upsert(&self, p: &[Option<&str>]) -> usize {
        let mut st = self.0 .0.lock().unwrap();
        let g = |i: usize| p[i].unwrap().to_string();
        let n = |i: usize| p[i].unwrap().parse::<i64>().unwrap();
        let (bucket, fp) = (n(0), g(1));
        let dims: Vec<String> = (2..12).map(g).collect();
        let overflow = g(21) == "true";
        let row = RollRow {
            bucket,
            fp: fp.clone(),
            overflow,
            dims: dims.clone(),
            label: g(12),
            count: n(13),
            first: n(14),
            last: n(15),
            severity: n(16),
            examples: serde_json::from_str(&g(17)).unwrap(),
            users: set_of(&g(18)),
            tenants: set_of(&g(19)),
            hosts: set_of(&g(20)),
            merged: n(22),
        };
        let same = |r: &RollRow| {
            r.bucket == bucket && r.fp == fp && r.overflow == overflow && r.dims == dims
        };
        if let Some(r) = st.rollups.iter_mut().find(|r| same(r)) {
            r.count += row.count;
            r.first = r.first.min(row.first);
            r.last = r.last.max(row.last);
            r.severity = r.severity.max(row.severity);
            r.merged += row.merged;
            r.examples.extend(row.examples);
            r.examples.truncate(3);
            for (mine, theirs) in [
                (&mut r.users, row.users),
                (&mut r.tenants, row.tenants),
                (&mut r.hosts, row.hosts),
            ] {
                mine.extend(theirs);
                while mine.len() > SET_CAP + 1 {
                    mine.pop_last();
                }
            }
            return 1;
        }
        let combos = st
            .rollups
            .iter()
            .filter(|r| r.bucket == bucket && r.fp == fp && !r.overflow)
            .count();
        if overflow || combos < MAX_COMBOS {
            st.rollups.push(row);
            1
        } else {
            0
        }
    }
}

impl Session for Sess<'_> {
    fn execute(&mut self, _: &str) -> Result<(), StoreError> {
        Ok(())
    }

    fn execute_params(&mut self, sql: &str, p: &[Option<&str>]) -> Result<usize, StoreError> {
        if sql == rollup::upsert_sql() {
            return Ok(self.upsert(p));
        }
        let mut st = self.0 .0.lock().unwrap();
        if sql == CLEAR_SQL {
            st.rollups.clear();
            return Ok(0);
        }
        if sql == PRUNE_SQL {
            let cut: i64 = p[0].unwrap().parse().unwrap();
            let before = st.rollups.len();
            st.rollups.retain(|r| r.bucket >= cut);
            return Ok(before - st.rollups.len());
        }
        if sql.starts_with("insert into episodes.spans") {
            let mut added = 0;
            for c in p.chunks(anomaly::store::SPAN_COLS) {
                let g = |i: usize| c[i].map(str::to_string);
                let s = SpanRow {
                    trace_id: g(0).unwrap(),
                    span_id: g(1).unwrap(),
                    parent_span_id: g(2),
                    name: g(3).unwrap(),
                    kind: g(4).unwrap().parse().unwrap(),
                    start_unix_nano: g(5).unwrap().parse().unwrap(),
                    end_unix_nano: g(6).unwrap().parse().unwrap(),
                    status_code: g(7).unwrap().parse().unwrap(),
                    status_message: g(8),
                    attributes: serde_json::from_str(&g(9).unwrap()).unwrap(),
                    resource: serde_json::from_str(&g(10).unwrap()).unwrap(),
                    events: serde_json::from_str(&g(11).unwrap()).unwrap(),
                };
                if st.span_keys.insert((s.trace_id.clone(), s.span_id.clone())) {
                    st.spans.push(s);
                    added += 1;
                }
            }
            return Ok(added);
        }
        if sql.starts_with("insert into episodes.logs") {
            let mut added = 0;
            for c in p.chunks(anomaly::store::LOG_COLS) {
                let g = |i: usize| c[i].map(str::to_string);
                let id = st.logs.len() as i64 + 1;
                st.logs.push((
                    id,
                    LogRow {
                        time_unix_nano: g(0).unwrap().parse().unwrap(),
                        severity_number: g(1).unwrap().parse().unwrap(),
                        severity_text: g(2).unwrap(),
                        body: g(3).unwrap(),
                        trace_id: g(4),
                        span_id: g(5),
                        attributes: serde_json::from_str(&g(6).unwrap()).unwrap(),
                        resource: serde_json::from_str(&g(7).unwrap()).unwrap(),
                    },
                ));
                added += 1;
            }
            return Ok(added);
        }
        if sql.starts_with("delete from episodes.") {
            return Ok(0);
        }
        panic!("unexpected statement: {sql}");
    }

    fn query(
        &mut self,
        sql: &str,
        p: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        let mut st = self.0 .0.lock().unwrap();
        let tenant_ok = |tenant: Option<&str>, row: &RollRow| {
            tenant.is_none_or(|t| row.dims[rollup::TENANT_DIM] == t)
        };
        if sql == TOP_ROWS_SQL {
            let (from, to): (i64, i64) = (
                p[0].unwrap().parse().unwrap(),
                p[1].unwrap().parse().unwrap(),
            );
            let min_sev: i64 = p[3].unwrap().parse().unwrap();
            let limit: usize = p[14].unwrap().parse().unwrap();
            let mut rows: Vec<&RollRow> = st
                .rollups
                .iter()
                .filter(|r| r.bucket >= from && r.bucket <= to)
                .filter(|r| tenant_ok(p[2], r) && r.severity >= min_sev)
                .filter(|r| (0..10).all(|i| p[4 + i].is_none_or(|v| r.dims[i] == v)))
                .collect();
            rows.sort_by(|a, b| {
                (a.bucket, &a.fp, a.overflow, &a.dims).cmp(&(b.bucket, &b.fp, b.overflow, &b.dims))
            });
            let out: Vec<Vec<Option<String>>> = rows
                .into_iter()
                .take(limit)
                .map(|r| {
                    let mut v = vec![
                        Some(r.bucket.to_string()),
                        Some(r.fp.clone()),
                        Some(r.overflow.to_string()),
                    ];
                    v.extend(r.dims.iter().cloned().map(Some));
                    v.extend([
                        Some(r.label.clone()),
                        Some(r.count.to_string()),
                        Some(r.first.to_string()),
                        Some(r.last.to_string()),
                        Some(r.severity.to_string()),
                        Some(json!(r.examples).to_string()),
                        Some(list_json(&r.users)),
                        Some(list_json(&r.tenants)),
                        Some(list_json(&r.hosts)),
                        Some(r.merged.to_string()),
                    ]);
                    v
                })
                .collect();
            st.rollup_rows_read += out.len();
            return Ok(out);
        }
        let list = |s: &str| -> BTreeSet<String> {
            s.trim_matches(|c| c == '{' || c == '}')
                .split(',')
                .map(|x| x.trim_matches('"').to_string())
                .collect()
        };
        if sql == FIRST_SEEN_SQL {
            let fps = list(p[0].unwrap());
            let mut m: BTreeMap<String, i64> = BTreeMap::new();
            for r in st
                .rollups
                .iter()
                .filter(|r| fps.contains(&r.fp) && tenant_ok(p[1], r))
            {
                let e = m.entry(r.fp.clone()).or_insert(i64::MAX);
                *e = (*e).min(r.first);
            }
            let out: Vec<_> = m
                .into_iter()
                .map(|(k, v)| vec![Some(k), Some(v.to_string())])
                .collect();
            st.rollup_rows_read += out.len();
            return Ok(out);
        }
        if sql == DAILY_SQL {
            let fps = list(p[0].unwrap());
            let (from, to): (i64, i64) = (
                p[2].unwrap().parse().unwrap(),
                p[3].unwrap().parse().unwrap(),
            );
            let mut m: BTreeMap<(String, i64), i64> = BTreeMap::new();
            for r in st.rollups.iter().filter(|r| {
                fps.contains(&r.fp) && tenant_ok(p[1], r) && r.bucket >= from && r.bucket <= to
            }) {
                *m.entry((r.fp.clone(), r.bucket / 1440)).or_default() += r.count;
            }
            let out: Vec<_> = m
                .into_iter()
                .map(|((f, d), c)| vec![Some(f), Some(d.to_string()), Some(c.to_string())])
                .collect();
            st.rollup_rows_read += out.len();
            return Ok(out);
        }
        if sql == DEPLOYS_SQL {
            let svcs = list(p[0].unwrap());
            let mut m: BTreeMap<(String, String), i64> = BTreeMap::new();
            for r in st.rollups.iter().filter(|r| {
                svcs.contains(&r.dims[0]) && !r.dims[2].is_empty() && tenant_ok(p[1], r)
            }) {
                let e = m
                    .entry((r.dims[0].clone(), r.dims[2].clone()))
                    .or_insert(i64::MAX);
                *e = (*e).min(r.first);
            }
            let out: Vec<_> = m
                .into_iter()
                .map(|((s, d), f)| vec![Some(s), Some(d), Some(f.to_string())])
                .collect();
            st.rollup_rows_read += out.len();
            return Ok(out);
        }
        if sql == REBUILD_SPANS_SQL {
            let key = (
                p[0].unwrap().to_string(),
                p[1].unwrap().to_string(),
                p[2].unwrap().to_string(),
            );
            let limit: usize = p[3].unwrap().parse().unwrap();
            let mut spans: Vec<&SpanRow> = st
                .spans
                .iter()
                .filter(|s| {
                    is_error(s) && (tenant_col(s), s.trace_id.clone(), s.span_id.clone()) > key
                })
                .collect();
            spans.sort_by_key(|s| (tenant_col(s), s.trace_id.clone(), s.span_id.clone()));
            let out: Vec<_> = spans.into_iter().take(limit).map(span_cols).collect();
            st.raw_rows_read += out.len();
            return Ok(out);
        }
        if sql == REBUILD_LOGS_SQL {
            let after: i64 = p[0].unwrap().parse().unwrap();
            let limit: usize = p[1].unwrap().parse().unwrap();
            let out: Vec<_> = st
                .logs
                .iter()
                .filter(|(id, l)| *id > after && l.severity_number >= 17)
                .take(limit)
                .map(|(id, l)| {
                    vec![
                        Some(id.to_string()),
                        Some(l.time_unix_nano.to_string()),
                        Some(l.severity_number.to_string()),
                        Some(l.severity_text.clone()),
                        Some(l.body.clone()),
                        l.trace_id.clone(),
                        l.span_id.clone(),
                        Some(l.attributes.to_string()),
                        Some(l.resource.to_string()),
                    ]
                })
                .collect();
            st.raw_rows_read += out.len();
            return Ok(out);
        }
        panic!("unexpected query: {sql}");
    }
}

impl Database for Fake {
    fn session(&self, _: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        Ok(Box::new(Sess(self)))
    }
}

/// One error occurrence and its dimensions, in `rollup::DIMS` order.
#[derive(Clone)]
struct Occ {
    n: u64,
    message: String,
    ago: i64,
    dims: [String; 10],
}

impl Occ {
    fn new(n: u64, message: &str, ago: i64) -> Occ {
        Occ {
            n,
            message: message.into(),
            ago,
            dims: [
                "api",
                "v1",
                "d1",
                "h1",
                "c1",
                "t1",
                "p1",
                "/r",
                "ValueError",
                "u1",
            ]
            .map(String::from),
        }
    }

    fn with(mut self, dim: &str, value: &str) -> Occ {
        let i = rollup::DIMS.iter().position(|d| *d == dim).unwrap();
        self.dims[i] = value.into();
        self
    }

    fn span(&self) -> Row {
        let d = &self.dims;
        Row::Span(SpanRow {
            trace_id: format!("{:032x}", self.n),
            span_id: format!("{:016x}", self.n),
            parent_span_id: None,
            name: "GET /r".into(),
            kind: 2,
            start_unix_nano: at(self.ago) - 1_000,
            end_unix_nano: at(self.ago),
            status_code: 2,
            status_message: Some(self.message.clone()),
            attributes: json!({
                "http.route": d[7], "exception.type": d[8], "enduser.pseudo.id": d[9],
            }),
            resource: json!({
                "service.name": d[0], "service.version": d[1], "deployment.id": d[2], "host.name": d[3],
                "container.id": d[4], "tenant.id": d[5], "project": d[6],
            }),
            events: json!([]),
        })
    }

    fn log(&self, severity: i16) -> Row {
        let Row::Span(s) = self.span() else {
            unreachable!()
        };
        Row::Log(LogRow {
            time_unix_nano: at(self.ago),
            severity_number: severity,
            severity_text: if severity >= 21 { "FATAL" } else { "ERROR" }.into(),
            body: self.message.clone(),
            trace_id: Some(s.trace_id),
            span_id: Some(s.span_id),
            attributes: s.attributes,
            resource: s.resource,
        })
    }
}

fn ingest(store: &Store, occs: &[Occ]) {
    for chunk in occs.chunks(500) {
        let rows: Vec<Row> = chunk.iter().map(Occ::span).collect();
        let (written, rejected) = store.write(&rows).unwrap();
        assert_eq!((written.spans, rejected), (chunk.len(), 0));
    }
}

fn setup() -> (Fake, Store, RollupQuery) {
    let fake = Fake::default();
    (
        fake.clone(),
        Store::new(Box::new(fake.clone())),
        RollupQuery::new(Box::new(fake.clone())),
    )
}

fn operator() -> Caller {
    Caller::operator([READ_ROLE])
}

fn class_of(label: &str) -> &'static str {
    ["timeout", "pointer", "disk"]
        .into_iter()
        .find(|c| label.contains(c))
        .unwrap_or_else(|| panic!("no class in {label}"))
}

fn mixed() -> Vec<Occ> {
    (0..48u64)
        .map(|i| {
            let message = match i % 3 {
                0 => format!("timeout after {i}s"),
                1 => format!("null pointer at 0x{:08x}", 0xdead_beef_u64 + i),
                _ => format!("disk full on volume {i}"),
            };
            Occ::new(i + 1, &message, (i % 20) as i64)
                .with("host", &format!("h{}", i % 4))
                .with("container", &format!("c{}", i % 5))
                .with("version", &format!("v{}", (i / 2) % 2))
                .with("deployment", &format!("d{}", i % 2))
                .with("tenant", &format!("t{}", i % 2))
                .with("user", &format!("u{}", i % 7))
                .with("route", &format!("/r{}", i % 3))
                .with("error_type", &format!("E{}", i % 6))
                .with("project", &format!("p{}", i % 2))
        })
        .collect()
}

#[test]
fn top_by_each_dimension_matches_the_fixture() {
    let (_, store, q) = setup();
    let occs = mixed();
    ingest(&store, &occs);
    for (di, dim) in rollup::DIMS.iter().enumerate() {
        let mut want: BTreeMap<(String, String), i64> = BTreeMap::new();
        for o in &occs {
            let class = class_of(&o.message);
            *want.entry((class.into(), o.dims[di].clone())).or_default() += 1;
        }
        let r = q
            .top(
                &operator(),
                &TopQuery::new(NOW).by(&[dim]).limit(100).window_minutes(60),
            )
            .unwrap();
        let got: BTreeMap<(String, String), i64> = r
            .groups
            .iter()
            .map(|g| {
                (
                    (class_of(&g.label).to_string(), g.key[0].1.clone()),
                    g.count,
                )
            })
            .collect();
        assert_eq!(got, want, "by {dim}");
    }
    // Two dimensions at once.
    let r = q
        .top(
            &operator(),
            &TopQuery::new(NOW).by(&["tenant", "host"]).limit(100),
        )
        .unwrap();
    assert_eq!(r.groups.iter().map(|g| g.count).sum::<i64>(), 48);
    assert!(r.groups.iter().all(|g| g.key.len() == 2));
}

#[test]
fn numbers_and_ids_do_not_split_a_fingerprint() {
    let (_, store, q) = setup();
    let occs: Vec<Occ> = (0..30u64)
        .map(|i| {
            Occ::new(
                i + 1,
                &format!(
                    "order {i} failed for {:032x}",
                    0xabcdef0123456789_u128 + i as u128
                ),
                1,
            )
        })
        .collect();
    ingest(&store, &occs);
    let r = q.top(&operator(), &TopQuery::new(NOW)).unwrap();
    assert_eq!(r.groups.len(), 1);
    assert_eq!(r.groups[0].count, 30);
    assert_eq!(r.groups[0].label, "GET /r: order # failed for #");
}

#[test]
fn filters_by_value_and_minimum_severity() {
    let (_, store, q) = setup();
    let a = Occ::new(1, "timeout after 1s", 1).with("host", "h1");
    let b = Occ::new(2, "timeout after 2s", 1).with("host", "h2");
    ingest(&store, &[a.clone(), b.clone()]);
    store.write(&[b.log(21)]).unwrap();
    let run = |query: TopQuery| -> BTreeMap<String, i64> {
        let mut by_host = BTreeMap::new();
        for g in q.top(&operator(), &query).unwrap().groups {
            *by_host.entry(g.key[0].1.clone()).or_default() += g.count;
        }
        by_host
    };
    let all = run(TopQuery::new(NOW).by(&["host"]));
    assert_eq!(all["h1"], 1);
    assert_eq!(all["h2"], 2);
    let only_h2 = run(TopQuery::new(NOW).by(&["host"]).filter("host", "h2"));
    assert_eq!(only_h2.keys().collect::<Vec<_>>(), ["h2"]);
    let fatal = run(TopQuery::new(NOW).by(&["host"]).min_severity(21));
    assert_eq!(fatal, BTreeMap::from([("h2".to_string(), 1)]));
    let none = run(TopQuery::new(NOW).by(&["host"]).filter("host", "nope"));
    assert!(none.is_empty());
    // A bad question is refused by name.
    let bad = q.top(&operator(), &TopQuery::new(NOW).by(&["colour"]));
    assert!(matches!(bad, Err(QueryError::InvalidQuery(_))), "{bad:?}");
    let bad = q.top(&operator(), &TopQuery::new(NOW).limit(0));
    assert!(matches!(bad, Err(QueryError::InvalidQuery(_))));
}

fn rank_fixture(store: &Store) {
    let mut occs = Vec::new();
    let mut n = 1;
    // X: many, early in the window, one host. Older than the window too.
    for i in 0..40 {
        occs.push(Occ::new(n, "timeout after 3s", 20 + i % 10));
        n += 1;
    }
    for _ in 0..10 {
        occs.push(Occ::new(n, "timeout after 3s", 300));
        n += 1;
    }
    // Y: few, spread over six hosts, all in the last quarter.
    for i in 0..6 {
        occs.push(Occ::new(n, "disk full on volume 1", 2 + i % 3).with("host", &format!("y{i}")));
        n += 1;
    }
    // Z: new, in the last two minutes only.
    for i in 0..3 {
        occs.push(Occ::new(n, "null pointer at 0x00000001", i % 2).with("host", "z1"));
        n += 1;
    }
    ingest(store, &occs);
}

#[test]
fn each_rank_by_orders_as_documented() {
    let (_, store, q) = setup();
    rank_fixture(&store);
    let order = |r: RankBy| -> Vec<&'static str> {
        q.top(&operator(), &TopQuery::new(NOW).rank_by(r))
            .unwrap()
            .groups
            .iter()
            .map(|g| class_of(&g.label))
            .collect()
    };
    assert_eq!(order(RankBy::Count), ["timeout", "disk", "pointer"]);
    assert_eq!(order(RankBy::Rate), ["disk", "pointer", "timeout"]);
    assert_eq!(order(RankBy::New), ["pointer", "disk", "timeout"]);
    assert_eq!(order(RankBy::Spread), ["disk", "timeout", "pointer"]);
    let urgent = q.top(&operator(), &TopQuery::new(NOW)).unwrap();
    let scores: Vec<u8> = urgent.groups.iter().map(|g| g.urgency.score).collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
    // pointer: ERROR 15 + new 20 + growth 10 + recency 10, one host adds nothing.
    let z = urgent
        .groups
        .iter()
        .find(|g| class_of(&g.label) == "pointer")
        .unwrap();
    assert_eq!(
        (
            z.urgency.severity,
            z.urgency.spread,
            z.urgency.growth,
            z.urgency.newness,
            z.urgency.recency,
            z.urgency.steady_noise,
            z.urgency.score
        ),
        (15, 0, 10, 20, 10, 0, 55)
    );
    // disk: six hosts earn 4 of spread. It is new too.
    let y = urgent
        .groups
        .iter()
        .find(|g| class_of(&g.label) == "disk")
        .unwrap();
    assert_eq!((y.urgency.spread, y.hosts.count), (4, 6));
    // timeout was seen before the window, and not in the last five minutes.
    let x = urgent
        .groups
        .iter()
        .find(|g| class_of(&g.label) == "timeout")
        .unwrap();
    assert_eq!((x.urgency.newness, x.urgency.recency), (0, 0));
    assert_eq!(x.count, 40);
    assert_eq!(x.trend.recent, 0);
    assert_eq!(x.rate_per_min, 0.67);
    assert!(x.next.starts_with("melt telemetry explain "));
    assert_eq!(x.examples.len(), 3);
    // The same question gives the same answer.
    assert_eq!(urgent, q.top(&operator(), &TopQuery::new(NOW)).unwrap());
    // The limit holds.
    assert_eq!(
        q.top(&operator(), &TopQuery::new(NOW).limit(2))
            .unwrap()
            .groups
            .len(),
        2
    );
}

#[test]
fn a_flat_error_of_seven_days_is_discounted() {
    let (_, store, q) = setup();
    let mut occs = Vec::new();
    let mut n = 1;
    for day in 1..=7 {
        for i in 0..5 {
            occs.push(Occ::new(n, "timeout after 3s", day * 1440 + i));
            n += 1;
        }
    }
    occs.push(Occ::new(n, "timeout after 3s", 1));
    ingest(&store, &occs);
    let g = q.top(&operator(), &TopQuery::new(NOW)).unwrap().groups;
    assert_eq!(g[0].urgency.steady_noise, -25);
    assert_eq!(g[0].urgency.newness, 0);
}

fn hot(count: u64, distinct_minutes: i64) -> Vec<Occ> {
    (0..count)
        .map(|i| {
            let combo = (i / distinct_minutes as u64) % 6;
            Occ::new(
                i + 1,
                &format!("timeout after {i}s"),
                i as i64 % distinct_minutes,
            )
            .with("host", &format!("h{combo}"))
            .with("user", &format!("u{combo}"))
        })
        .collect()
}

#[test]
fn rows_read_do_not_grow_with_raw_spans() {
    let read = |n: u64| {
        let (fake, store, q) = setup();
        ingest(&store, &hot(n, 30));
        let before = fake.0.lock().unwrap().raw_rows_read;
        let r = q
            .top(&operator(), &TopQuery::new(NOW).by(&["host"]).limit(100))
            .unwrap();
        let st = fake.0.lock().unwrap();
        assert_eq!(st.raw_rows_read, before, "top must not read raw rows");
        (r.rows_read, st.rollups.len(), r.groups.len())
    };
    let small = read(1_000);
    let large = read(100_000);
    assert_eq!(small, large);
    assert!(small.0 > 0 && small.0 < 500, "{small:?}");
}

#[test]
fn defeat_a_raw_scan_reads_rows_in_proportion_to_volume() {
    // Bypass the rollup: answer by scanning the raw error spans, the way the analysis does.
    let scan = |n: u64| {
        let (fake, store, _) = setup();
        ingest(&store, &hot(n, 30));
        let mut s = Sess(&fake);
        let mut total = 0;
        let (mut tn, mut t, mut sp) = (String::new(), String::new(), String::new());
        loop {
            let rows = s
                .query(
                    REBUILD_SPANS_SQL,
                    &[Some(&tn), Some(&t), Some(&sp), Some("5000")],
                )
                .unwrap();
            total += rows.len();
            match rows.last() {
                Some(last) if rows.len() == 5000 => {
                    t = last[0].clone().unwrap();
                    sp = last[1].clone().unwrap();
                    tn = last[12].clone().unwrap();
                }
                _ => break,
            }
        }
        total
    };
    let (small, large) = (scan(1_000), scan(100_000));
    // The equality the rollup test asserts fails for a scan.
    assert_ne!(small, large);
    assert_eq!((small, large), (1_000, 100_000));
}

#[test]
fn a_tenant_caller_sees_only_its_tenant() {
    let (_, store, q) = setup();
    let mut occs = Vec::new();
    for i in 0..10u64 {
        occs.push(
            Occ::new(i + 1, "timeout after 1s", 1)
                .with("tenant", "acme")
                .with("host", "a1"),
        );
        occs.push(
            Occ::new(i + 101, "timeout after 1s", 1)
                .with("tenant", "globex")
                .with("host", "g1"),
        );
        occs.push(Occ::new(i + 201, "secret globex failure 1", 1).with("tenant", "globex"));
    }
    ingest(&store, &occs);
    let acme = Caller::tenant("acme", [READ_ROLE]);
    let r = q.top(&acme, &TopQuery::new(NOW).by(&["host"])).unwrap();
    assert_eq!(r.groups.len(), 1);
    assert_eq!(r.groups[0].count, 10);
    assert_eq!(r.groups[0].key[0].1, "a1");
    assert_eq!(r.groups[0].tenants.count, 1);
    assert!(!r.to_json().to_string().contains("globex"));
    let grouped = q.top(&acme, &TopQuery::new(NOW).by(&["tenant"]));
    assert!(
        matches!(grouped, Err(QueryError::Forbidden(_))),
        "{grouped:?}"
    );
    let peek = q.top(&acme, &TopQuery::new(NOW).filter("tenant", "globex"));
    assert!(matches!(peek, Err(QueryError::Forbidden(_))), "{peek:?}");
    assert!(q
        .top(&acme, &TopQuery::new(NOW).filter("tenant", "acme"))
        .is_ok());
    let no_role = q.top(&Caller::tenant("acme", ["other"]), &TopQuery::new(NOW));
    assert!(matches!(no_role, Err(QueryError::Forbidden(_))));
    let op = q
        .top(&operator(), &TopQuery::new(NOW).by(&["tenant"]).limit(10))
        .unwrap();
    let tenants: BTreeSet<&str> = op.groups.iter().map(|g| g.key[0].1.as_str()).collect();
    assert_eq!(tenants, BTreeSet::from(["acme", "globex"]));
}

#[test]
fn a_rollup_holds_no_name_or_email() {
    let (fake, store, q) = setup();
    let o = Occ::new(1, "login failed for ada@example.com", 1).with("user", "ada@example.com");
    let mut p = o.clone();
    p.n = 2;
    p = p.with("user", "Ada Lovelace");
    ingest(&store, &[o.clone(), p]);
    store
        .write(&[Occ::new(3, "mail ada@example.com bounced", 1).log(17)])
        .unwrap();
    let dump = format!("{:?}", fake.0.lock().unwrap().rollups);
    for banned in ["ada@", "example.com", "Lovelace"] {
        assert!(!dump.contains(banned), "{banned} in {dump}");
    }
    let json = q
        .top(&operator(), &TopQuery::new(NOW).by(&["user"]))
        .unwrap()
        .to_json()
        .to_string();
    assert!(!json.contains('@'));
}

#[test]
fn overflow_combinations_merge_into_a_counted_other_row() {
    let (fake, store, q) = setup();
    let occs: Vec<Occ> = (0..100u64)
        .map(|i| Occ::new(i + 1, "timeout after 1s", 1).with("host", &format!("h{i:03}")))
        .collect();
    ingest(&store, &occs);
    {
        let st = fake.0.lock().unwrap();
        assert_eq!(
            st.rollups.iter().filter(|r| !r.overflow).count(),
            MAX_COMBOS
        );
        let other: Vec<&RollRow> = st.rollups.iter().filter(|r| r.overflow).collect();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].merged, 100 - MAX_COMBOS as i64);
        assert_eq!(other[0].count, 100 - MAX_COMBOS as i64);
    }
    let r = q
        .top(&operator(), &TopQuery::new(NOW).by(&["host"]).limit(100))
        .unwrap();
    assert_eq!(r.groups.iter().map(|g| g.count).sum::<i64>(), 100);
    let other = r.groups.iter().find(|g| g.key[0].1 == "__other__").unwrap();
    assert_eq!(other.merged, 36);
    // The distinct hosts of the whole error are still counted.
    let all = q.top(&operator(), &TopQuery::new(NOW)).unwrap();
    assert_eq!(all.groups[0].hosts.count, 100);
    assert_eq!(all.groups[0].merged, 36);
}

#[test]
fn distinct_sets_cap_and_say_at_least() {
    let (_, store, q) = setup();
    let occs: Vec<Occ> = (0..300u64)
        .map(|i| {
            Occ::new(i + 1, "timeout after 1s", 1)
                .with("user", &format!("u{i:04}"))
                .with("host", "h1")
        })
        .collect();
    ingest(&store, &occs);
    let g = &q.top(&operator(), &TopQuery::new(NOW)).unwrap().groups[0];
    assert_eq!(g.count, 300);
    assert_eq!((g.users.count, g.users.at_least), (SET_CAP, true));
    assert_eq!((g.hosts.count, g.hosts.at_least), (1, false));
}

#[test]
fn a_retried_span_is_counted_once() {
    let (_, store, q) = setup();
    let occs = vec![
        Occ::new(1, "timeout after 1s", 1),
        Occ::new(2, "timeout after 1s", 1),
    ];
    ingest(&store, &occs);
    let rows: Vec<Row> = occs.iter().map(Occ::span).collect();
    let (written, _) = store.write(&rows).unwrap();
    assert_eq!(written.spans, 0);
    assert_eq!(
        q.top(&operator(), &TopQuery::new(NOW)).unwrap().groups[0].count,
        2
    );
}

#[test]
fn spans_that_are_not_errors_and_logs_below_error_are_not_rolled_up() {
    let (fake, store, _) = setup();
    let mut ok = Occ::new(1, "fine", 1).span();
    if let Row::Span(s) = &mut ok {
        s.status_code = 0;
    }
    let mut warn = Occ::new(2, "careful", 1).log(13);
    if let Row::Log(l) = &mut warn {
        l.severity_text = "WARN".into();
    }
    store.write(&[ok, warn]).unwrap();
    assert!(fake.0.lock().unwrap().rollups.is_empty());
    let mut with_exception = Occ::new(3, "ignored", 1).span();
    if let Row::Span(s) = &mut with_exception {
        s.status_code = 0;
        s.status_message = None;
        s.events = json!([{"name": "exception", "attributes": {"exception.type": "Boom", "exception.message": "bad 7"}}]);
    }
    store.write(&[with_exception]).unwrap();
    assert_eq!(fake.0.lock().unwrap().rollups.len(), 1);
}

#[test]
fn the_rollups_rebuild_from_raw_rows_with_one_call() {
    let (fake, store, q) = setup();
    let occs = mixed();
    ingest(&store, &occs);
    store.write(&[occs[0].log(17), occs[1].log(21)]).unwrap();
    let query = TopQuery::new(NOW).by(&["host", "tenant"]).limit(100);
    let before = q.top(&operator(), &query).unwrap();
    fake.0.lock().unwrap().rollups.clear();
    assert!(q.top(&operator(), &query).unwrap().groups.is_empty());
    let rebuilt = store.rebuild_rollups().unwrap();
    assert_eq!((rebuilt.spans, rebuilt.logs), (48, 2));
    let after = q.top(&operator(), &query).unwrap();
    assert_eq!(before.groups.len(), after.groups.len());
    assert_eq!(
        before
            .groups
            .iter()
            .map(|g| (&g.key, &g.fingerprint, g.count, g.urgency))
            .collect::<Vec<_>>(),
        after
            .groups
            .iter()
            .map(|g| (&g.key, &g.fingerprint, g.count, g.urgency))
            .collect::<Vec<_>>(),
    );
    // A rebuild twice is the same as once.
    store.rebuild_rollups().unwrap();
    assert_eq!(
        q.top(&operator(), &query).unwrap().groups.len(),
        after.groups.len()
    );
}

#[test]
fn prune_removes_rollup_buckets_with_the_raw_rows() {
    let (fake, store, _) = setup();
    ingest(
        &store,
        &[
            Occ::new(1, "timeout after 1s", 100),
            Occ::new(2, "disk full on volume 1", 1),
        ],
    );
    let cut = at(50);
    // The fake's raw deletes are not modelled. Only the rollup statement is under test, so ignore their count.
    let _ = store.prune_before(cut);
    let st = fake.0.lock().unwrap();
    assert_eq!(st.rollups.len(), 1);
    assert!(st.rollups[0].label.contains("disk"));
}
