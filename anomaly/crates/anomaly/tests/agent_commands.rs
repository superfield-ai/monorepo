//! The agent reading surface end to end: `top`, `findings`, `search`, `trace`, `explain` and `changes` over
//! fixture traces. Each command's output, the byte budget cut, the cursor continuation and the stable order are
//! asserted, with the tenant isolation of every command, the `inconclusive` verdict of an orphan call, and the
//! N+1 collapse (defeat run: set `COLLAPSE_MIN` above 214 and `an_n_plus_one_is_one_row`
//! fails).
//!
//! `anomaly` links no sibling, so an in-memory driver stands in for Postgres. It evaluates the crate's own SQL
//! constants with the semantics the statements have on Postgres. It refuses every write, so a command that
//! wrote would fail. The real Postgres path belongs to `melt-telemetry` and the `melt telemetry` command.

use anomaly::agent::{
    iso, parse_duration, Agent, Reply, SearchArgs, TopArgs, TraceView, CHANGES_SQL, DEFAULT_BUDGET,
    MIN_BUDGET, PRIOR_SQL, SCHEMA, SEARCH_SQL, SPAN_TRACE_SQL,
};
use anomaly::analysis::WINDOW_SQL;
use anomaly::metrics::METRIC_POINTS_SQL;
use anomaly::model::{LogRow, SpanRow};
use anomaly::query::{
    Caller, QueryError, RankBy, DAILY_SQL, DEPLOYS_SQL, FIRST_SEEN_SQL, READ_ROLE, TOP_ROWS_SQL,
    TRACE_LOGS_SQL, TRACE_SPANS_SQL,
};
use anomaly::rollup::{self, Contribution};
use anomaly::store::{Database, Session, StoreError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MIN: i64 = 60_000_000_000;
const MS: i64 = 1_000_000;
const NOW_MIN: i64 = 30_000_000;
const NOW: i64 = NOW_MIN * MIN + 30_000_000_000;

fn at(ago_min: i64) -> i64 {
    (NOW_MIN - ago_min) * MIN + 5_000_000_000
}

fn tid(n: u64) -> String {
    format!("{n:032x}")
}

fn sid(n: u64) -> String {
    format!("{n:016x}")
}

// ---- the in-memory driver ------------------------------------------------------------------------------------

#[derive(Default)]
struct State {
    spans: Vec<SpanRow>,
    logs: Vec<LogRow>,
    rollups: Vec<Contribution>,
    /// (name, host, time, value)
    metrics: Vec<(String, String, i64, f64)>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State>>);

impl Fake {
    fn add(&self, span: SpanRow) {
        let mut st = self.0.lock().unwrap();
        if let Some(c) = rollup::from_span(&span) {
            let same = |r: &Contribution| {
                r.bucket_min == c.bucket_min && r.fingerprint == c.fingerprint && r.dims == c.dims
            };
            if let Some(r) = st.rollups.iter_mut().find(|r| same(r)) {
                r.count += c.count;
                r.first_seen = r.first_seen.min(c.first_seen);
                r.last_seen = r.last_seen.max(c.last_seen);
                r.examples.extend(c.examples);
                r.examples.truncate(3);
                r.users.extend(c.users);
                r.tenants.extend(c.tenants);
                r.hosts.extend(c.hosts);
            } else {
                st.rollups.push(c);
            }
        }
        st.spans.push(span);
    }

    fn log(&self, log: LogRow) {
        self.0.lock().unwrap().logs.push(log);
    }

    fn agent(&self) -> Agent {
        let me = self.clone();
        Agent::new(move || Box::new(me.clone()), NOW)
    }
}

struct Sess<'a>(&'a Fake);

fn tenant_of(resource: &Value) -> String {
    resource
        .get("tenant.id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn service(resource: &Value) -> String {
    resource
        .get("service.name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn list(s: &str) -> Vec<String> {
    s.trim_matches(|c| c == '{' || c == '}')
        .split(',')
        .filter(|x| !x.is_empty())
        .map(|x| x.trim_matches('"').to_string())
        .collect()
}

fn set_json<'a>(i: impl IntoIterator<Item = &'a String>) -> String {
    Value::Array(i.into_iter().map(|s| json!(s)).collect()).to_string()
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
    ]
}

fn attribute(s: &SpanRow, key: &str) -> Option<String> {
    let text = |v: &Value| v.as_str().map(str::to_string);
    s.attributes
        .get(key)
        .and_then(text)
        .or_else(|| s.resource.get(key).and_then(text))
        .or_else(|| {
            s.events
                .as_array()?
                .iter()
                .find(|e| e["name"] == "exception")?
                .get("attributes")?
                .get(key)
                .and_then(text)
        })
}

fn like(pattern: &str, text: &str) -> bool {
    let needle = pattern
        .trim_matches('%')
        .replace("\\%", "%")
        .replace("\\_", "_")
        .to_lowercase();
    text.to_lowercase().contains(&needle)
}

impl Session for Sess<'_> {
    fn execute(&mut self, sql: &str) -> Result<(), StoreError> {
        panic!("a read command must not run a statement: {sql}");
    }

    fn execute_params(&mut self, sql: &str, _: &[Option<&str>]) -> Result<usize, StoreError> {
        panic!("a read command must not write: {sql}");
    }

    fn query(
        &mut self,
        sql: &str,
        p: &[Option<&str>],
    ) -> Result<Vec<Vec<Option<String>>>, StoreError> {
        let st = self.0 .0.lock().unwrap();
        let num = |i: usize| p[i].unwrap().parse::<i64>().unwrap();
        let tenant_ok =
            |t: Option<&str>, resource: &Value| t.is_none_or(|t| tenant_of(resource) == t);
        if sql == TRACE_SPANS_SQL {
            let mut v: Vec<&SpanRow> = st
                .spans
                .iter()
                .filter(|s| s.trace_id == p[0].unwrap() && tenant_ok(p[1], &s.resource))
                .collect();
            v.sort_by_key(|s| (s.start_unix_nano, s.span_id.clone()));
            return Ok(v.into_iter().take(num(2) as usize).map(span_cols).collect());
        }
        if sql == TRACE_LOGS_SQL {
            let mut v: Vec<&LogRow> = st
                .logs
                .iter()
                .filter(|l| l.trace_id.as_deref() == p[0] && tenant_ok(p[1], &l.resource))
                .collect();
            v.sort_by_key(|l| l.time_unix_nano);
            return Ok(v
                .into_iter()
                .take(num(2) as usize)
                .map(|l| {
                    vec![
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
                .collect());
        }
        if sql == WINDOW_SQL {
            let key = (
                num(0),
                p[1].unwrap().to_string(),
                p[2].unwrap().to_string(),
                p[3].unwrap().to_string(),
            );
            let mut v: Vec<&SpanRow> = st
                .spans
                .iter()
                .filter(|s| {
                    (
                        s.end_unix_nano,
                        tenant_of(&s.resource),
                        s.trace_id.clone(),
                        s.span_id.clone(),
                    ) > key
                        && s.end_unix_nano <= num(4)
                        && tenant_ok(p[5], &s.resource)
                })
                .collect();
            v.sort_by_key(|s| {
                (
                    s.end_unix_nano,
                    tenant_of(&s.resource),
                    s.trace_id.clone(),
                    s.span_id.clone(),
                )
            });
            return Ok(v
                .into_iter()
                .take(num(6) as usize)
                .map(|s| {
                    let has_parent = s.parent_span_id.as_ref().is_none_or(|pp| {
                        st.spans
                            .iter()
                            .any(|o| o.trace_id == s.trace_id && &o.span_id == pp)
                    });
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
                        Some(service(&s.resource)),
                        Some(if has_parent { "1" } else { "0" }.into()),
                        Some(tenant_of(&s.resource)),
                    ]
                })
                .collect());
        }
        if sql == TOP_ROWS_SQL {
            let (from, to, min_sev) = (num(0), num(1), num(3));
            let mut v: Vec<&Contribution> = st
                .rollups
                .iter()
                .filter(|r| {
                    r.bucket_min >= from && r.bucket_min <= to && i64::from(r.severity) >= min_sev
                })
                .filter(|r| p[2].is_none_or(|t| r.dims[rollup::TENANT_DIM] == t))
                .filter(|r| (0..10).all(|i| p[4 + i].is_none_or(|x| r.dims[i] == x)))
                .collect();
            v.sort_by_key(|r| (r.bucket_min, r.fingerprint.clone(), r.dims.clone()));
            return Ok(v
                .into_iter()
                .take(num(14) as usize)
                .map(|r| {
                    let mut row = vec![
                        Some(r.bucket_min.to_string()),
                        Some(r.fingerprint.clone()),
                        Some("false".into()),
                    ];
                    row.extend(r.dims.iter().cloned().map(Some));
                    row.extend([
                        Some(r.label.clone()),
                        Some(r.count.to_string()),
                        Some(r.first_seen.to_string()),
                        Some(r.last_seen.to_string()),
                        Some(r.severity.to_string()),
                        Some(json!(r.examples).to_string()),
                        Some(set_json(&r.users)),
                        Some(set_json(&r.tenants)),
                        Some(set_json(&r.hosts)),
                        Some("0".into()),
                    ]);
                    row
                })
                .collect());
        }
        if sql == FIRST_SEEN_SQL {
            let fps = list(p[0].unwrap());
            let mut m: BTreeMap<String, i64> = BTreeMap::new();
            for r in st
                .rollups
                .iter()
                .filter(|r| fps.contains(&r.fingerprint))
                .filter(|r| p[1].is_none_or(|t| r.dims[rollup::TENANT_DIM] == t))
            {
                let e = m.entry(r.fingerprint.clone()).or_insert(i64::MAX);
                *e = (*e).min(r.first_seen);
            }
            return Ok(m
                .into_iter()
                .map(|(k, v)| vec![Some(k), Some(v.to_string())])
                .collect());
        }
        if sql == DAILY_SQL || sql == DEPLOYS_SQL {
            return Ok(Vec::new());
        }
        if sql == SEARCH_SQL {
            return Ok(search(&st, p));
        }
        if sql == CHANGES_SQL {
            let services: Option<Vec<String>> = p[3].map(list);
            let mut v: Vec<&SpanRow> = st
                .spans
                .iter()
                .filter(|s| {
                    s.name.starts_with("melt.runtime.")
                        && ["deploy", "restart", "rollback"].contains(&&s.name[13..])
                })
                .filter(|s| s.start_unix_nano >= num(1) && s.start_unix_nano <= num(2))
                .filter(|s| tenant_ok(p[0], &s.resource))
                .filter(|s| {
                    services
                        .as_ref()
                        .is_none_or(|l| l.contains(&change_service(s)))
                })
                .collect();
            v.sort_by(|a, b| {
                (b.start_unix_nano, a.span_id.clone()).cmp(&(a.start_unix_nano, b.span_id.clone()))
            });
            return Ok(v
                .into_iter()
                .skip(num(5) as usize)
                .take(num(4) as usize)
                .map(|s| {
                    let r = |k: &str| {
                        s.resource
                            .get(k)
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    vec![
                        Some(s.span_id.clone()),
                        Some(s.trace_id.clone()),
                        Some(s.name.clone()),
                        Some(s.start_unix_nano.to_string()),
                        Some(s.status_code.to_string()),
                        Some(change_service(s)),
                        Some(r("service.version")),
                        Some(r("vcs.ref.head.revision")),
                        Some(r("deployment.id")),
                    ]
                })
                .collect());
        }
        if sql == SPAN_TRACE_SQL {
            let ids: BTreeSet<String> = st
                .spans
                .iter()
                .filter(|s| s.span_id == p[0].unwrap() && tenant_ok(p[1], &s.resource))
                .map(|s| s.trace_id.clone())
                .collect();
            return Ok(ids.into_iter().take(2).map(|t| vec![Some(t)]).collect());
        }
        if sql == PRIOR_SQL {
            let rows: Vec<&Contribution> = st
                .rollups
                .iter()
                .filter(|r| r.fingerprint == p[0].unwrap())
                .filter(|r| p[1].is_none_or(|t| r.dims[rollup::TENANT_DIM] == t))
                .filter(|r| r.bucket_min >= num(2) && r.bucket_min < num(3))
                .collect();
            return Ok(vec![vec![
                Some(rows.iter().map(|r| r.count).sum::<i64>().to_string()),
                Some(
                    rows.iter()
                        .map(|r| r.first_seen)
                        .min()
                        .unwrap_or(0)
                        .to_string(),
                ),
                Some(
                    rows.iter()
                        .map(|r| r.last_seen)
                        .max()
                        .unwrap_or(0)
                        .to_string(),
                ),
            ]]);
        }
        if sql == METRIC_POINTS_SQL {
            let want: Value = serde_json::from_str(p[4].unwrap()).unwrap();
            return Ok(st
                .metrics
                .iter()
                .filter(|m| {
                    Some(m.0.as_str()) == p[0]
                        && m.2 >= num(2)
                        && m.2 <= num(3)
                        && want
                            .as_object()
                            .unwrap()
                            .get("host.name")
                            .is_none_or(|h| h == m.1.as_str())
                })
                .map(|m| {
                    vec![
                        Some("gauge".to_string()),
                        Some("By".to_string()),
                        Some(json!({"host.name": m.1}).to_string()),
                        Some(m.2.to_string()),
                        Some(m.3.to_string()),
                        Some("[]".to_string()),
                    ]
                })
                .collect());
        }
        panic!("unexpected query: {sql}");
    }
}

fn change_service(s: &SpanRow) -> String {
    s.attributes
        .get("melt.service")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| service(&s.resource))
}

fn search(st: &State, p: &[Option<&str>]) -> Vec<Vec<Option<String>>> {
    let num = |i: usize| p[i].unwrap().parse::<i64>().unwrap();
    let (keys, values) = (list(p[3].unwrap()), list(p[4].unwrap()));
    let tenant_ok = |s: &SpanRow| p[0].is_none_or(|t| tenant_of(&s.resource) == t);
    let matches = |s: &SpanRow| {
        tenant_ok(s)
            && s.start_unix_nano >= num(1)
            && p[2].is_none_or(|x| service(&s.resource) == x)
            && p[5].is_none_or(|pat| {
                like(pat, &s.name) || s.status_message.as_deref().is_some_and(|m| like(pat, m))
            })
            && keys
                .iter()
                .zip(&values)
                .all(|(k, v)| attribute(s, k).as_deref() == Some(v.as_str()))
    };
    let hit: BTreeSet<&str> = st
        .spans
        .iter()
        .filter(|s| matches(s))
        .map(|s| s.trace_id.as_str())
        .collect();
    let mut rows = Vec::new();
    for t in hit {
        let spans: Vec<&SpanRow> = st
            .spans
            .iter()
            .filter(|s| s.trace_id == t && tenant_ok(s) && s.start_unix_nano >= num(1))
            .collect();
        let failing: Vec<&&SpanRow> = spans.iter().filter(|s| s.status_code == 2).collect();
        let (start, end) = (
            spans.iter().map(|s| s.start_unix_nano).min().unwrap(),
            spans.iter().map(|s| s.end_unix_nano).max().unwrap(),
        );
        if p[6].is_some() && failing.is_empty() || end - start < num(7) {
            continue;
        }
        let services: BTreeSet<String> = spans.iter().map(|s| service(&s.resource)).collect();
        rows.push((
            start,
            t.to_string(),
            vec![
                Some(t.to_string()),
                Some(start.to_string()),
                Some(end.to_string()),
                Some(spans.len().to_string()),
                Some(failing.len().to_string()),
                Some(
                    spans
                        .iter()
                        .filter(|s| s.parent_span_id.is_none())
                        .map(|s| s.name.clone())
                        .min()
                        .unwrap_or_default(),
                ),
                Some(services.into_iter().collect::<Vec<_>>().join(",")),
                Some(
                    failing
                        .iter()
                        .filter_map(|s| s.status_message.clone())
                        .min()
                        .unwrap_or_default(),
                ),
            ],
        ));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    rows.into_iter()
        .skip(num(9) as usize)
        .take(num(8) as usize)
        .map(|r| r.2)
        .collect()
}

impl Database for Fake {
    fn session(&self, _: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        Ok(Box::new(Sess(self)))
    }
}

// ---- fixtures ------------------------------------------------------------------------------------------------

/// A span under construction.
#[derive(Clone)]
struct Sp {
    trace: u64,
    id: u64,
    parent: Option<u64>,
    name: String,
    start: i64,
    dur: i64,
    fail: Option<String>,
    attrs: Value,
    res: Value,
    events: Value,
}

fn sp(trace: u64, id: u64, parent: Option<u64>, name: &str, start: i64, dur_ms: i64) -> Sp {
    Sp {
        trace,
        id,
        parent,
        name: name.into(),
        start,
        dur: dur_ms * MS,
        fail: None,
        attrs: json!({}),
        res: json!({
            "service.name": "api", "service.version": "1.0.0", "tenant.id": "acme",
            "host.name": "h1", "container.id": "c1", "deployment.id": "d1",
        }),
        events: json!([]),
    }
}

impl Sp {
    fn fail(mut self, msg: &str) -> Sp {
        self.fail = Some(msg.into());
        self
    }
    fn service(self, s: &str) -> Sp {
        self.res_set("service.name", s)
    }
    fn tenant(self, t: &str) -> Sp {
        self.res_set("tenant.id", t)
    }
    fn host(self, h: &str) -> Sp {
        self.res_set("host.name", h)
    }
    fn version(self, v: &str) -> Sp {
        self.res_set("service.version", v)
    }
    fn res_set(mut self, k: &str, v: &str) -> Sp {
        self.res[k] = json!(v);
        self
    }
    fn attr(mut self, k: &str, v: Value) -> Sp {
        self.attrs[k] = v;
        self
    }
    fn exception(mut self, kind: &str, msg: &str) -> Sp {
        self.events = json!([{"name": "exception", "attributes": {"exception.type": kind, "exception.message": msg}}]);
        self
    }
    fn row(&self) -> SpanRow {
        SpanRow {
            trace_id: tid(self.trace),
            span_id: sid(self.id),
            parent_span_id: self.parent.map(sid),
            name: self.name.clone(),
            kind: 1,
            start_unix_nano: self.start,
            end_unix_nano: self.start + self.dur,
            status_code: if self.fail.is_some() { 2 } else { 1 },
            status_message: self.fail.clone(),
            attributes: self.attrs.clone(),
            resource: self.res.clone(),
            events: self.events.clone(),
        }
    }
}

impl Fake {
    fn put(&self, s: Sp) {
        self.add(s.row());
    }
}

fn caller() -> Caller {
    Caller::operator([READ_ROLE])
}

fn acme() -> Caller {
    Caller::tenant("acme", [READ_ROLE])
}

fn other() -> Caller {
    Caller::tenant("other", [READ_ROLE])
}

fn items(r: &Reply) -> &Vec<Value> {
    r.json["items"].as_array().unwrap()
}

fn bytes(r: &Reply) -> usize {
    r.json.to_string().len()
}

fn kinds(r: &Reply) -> Vec<String> {
    items(r)
        .iter()
        .map(|i| i["kind"].as_str().unwrap().to_string())
        .collect()
}

/// Every item names its next command, and the whole object names the schema.
fn well_formed(r: &Reply, command: &str) {
    assert_eq!(r.json["schema"], SCHEMA);
    assert_eq!(r.json["command"], command);
    assert!(r.json["omitted"].is_u64());
    for i in items(r) {
        assert!(
            i["next"]
                .as_str()
                .is_some_and(|n| n.starts_with("melt telemetry ")),
            "{i}"
        );
    }
}

/// 25 error groups (service, error type) with different spread, newest in the last ten minutes.
fn seed_groups(f: &Fake) {
    for g in 0..25u64 {
        let svc = format!("svc{g:02}");
        let kind = format!("Error{g:02}");
        // Group g occurs g+1 times on g+1 hosts, so urgency grows with g.
        for k in 0..=g {
            f.put(
                sp(1000 + g, 10_000 + g * 100 + k, None, "work", at(3), 5)
                    .service(&svc)
                    .host(&format!("h{k}"))
                    .fail("boom")
                    .exception(&kind, "boom"),
            );
        }
    }
}

// ---- top -----------------------------------------------------------------------------------------------------

#[test]
fn a_bare_top_returns_the_ten_most_urgent_groups_inside_the_budget() {
    let f = Fake::default();
    seed_groups(&f);
    let r = f.agent().top(&caller(), &TopArgs::default()).unwrap();
    well_formed(&r, "top");
    assert_eq!(items(&r).len(), 10);
    assert!(bytes(&r) <= DEFAULT_BUDGET, "{} bytes", bytes(&r));
    assert_eq!(r.json["omitted"], 15);
    assert_eq!(r.json["next_cursor"], "c10");
    // Most urgent first: the widest groups, in a stable order.
    let scores: Vec<u64> = items(&r)
        .iter()
        .map(|i| i["urgency"]["score"].as_u64().unwrap())
        .collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
    assert_eq!(items(&r)[0]["key"]["service"], "svc24");
    for i in items(&r) {
        for part in [
            "severity",
            "spread",
            "growth",
            "newness",
            "recency",
            "steady_noise",
        ] {
            assert!(i["urgency"]["parts"][part].is_i64(), "{i}");
        }
        assert!(i["count"].is_i64() && i["rate_per_min"].is_number());
        assert!(
            ["rising", "flat", "falling", "new", "none"].contains(&i["trend"].as_str().unwrap())
        );
        assert!(i["first_seen"].as_str().unwrap().ends_with('Z'));
        assert!(i["last_seen"].as_str().unwrap().ends_with('Z'));
        assert!(i["users"].is_u64() && i["tenants"].is_u64() && i["hosts"].is_u64());
        assert!(i["example_trace"].is_string());
        assert_eq!(
            i["next"],
            format!(
                "melt telemetry explain {}",
                i["example_trace"].as_str().unwrap()
            )
        );
    }
    // The same question twice gives the same bytes.
    let again = f.agent().top(&caller(), &TopArgs::default()).unwrap();
    assert_eq!(r, again);
}

#[test]
fn the_cursor_continues_a_cut_listing_without_gaps_or_repeats() {
    let f = Fake::default();
    seed_groups(&f);
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let args = TopArgs {
            limit: 10,
            cursor: cursor.clone(),
            ..TopArgs::default()
        };
        let r = f
            .agent()
            .with_budget(MIN_BUDGET)
            .top(&caller(), &args)
            .unwrap();
        assert!(
            bytes(&r) <= MIN_BUDGET || items(&r).len() == 1,
            "{} bytes",
            bytes(&r)
        );
        assert!(!items(&r).is_empty());
        seen.extend(
            items(&r)
                .iter()
                .map(|i| i["fingerprint"].as_str().unwrap().to_string()),
        );
        pages += 1;
        assert!(pages < 40);
        match r.json["next_cursor"].as_str() {
            None => break,
            Some(c) => {
                assert!(r.json["next_command"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("--cursor {c}")));
                // The next page picks up exactly where this one stopped.
                cursor = Some(c.to_string());
            }
        }
    }
    // Pages of ten rows cut by the budget: every group of the first ten rows once, then the rest is reached by
    // the cursor in the same order as one big listing.
    let all = f
        .agent()
        .with_budget(1_000_000)
        .top(
            &caller(),
            &TopArgs {
                limit: 25,
                ..TopArgs::default()
            },
        )
        .unwrap();
    let want: Vec<String> = items(&all)
        .iter()
        .map(|i| i["fingerprint"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        items(&all).len() as u64 + all.json["omitted"].as_u64().unwrap(),
        25
    );
    let unique: BTreeSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "no repeats");
    assert_eq!(seen.len(), 25);
    assert_eq!(seen, want, "the stable order");
}

#[test]
fn top_with_a_fingerprint_filter_finds_the_one_bad_host_version_and_tenant() {
    let f = Fake::default();
    // The same error everywhere; 40 times on host bad / version 2.0.1 / tenant t3, twice elsewhere.
    let mut n = 0;
    let mut put = |host: &str, version: &str, tenant: &str, times: u64| {
        for _ in 0..times {
            n += 1;
            f.put(
                sp(5, 50_000 + n, None, "charge", at(2), 4)
                    .service("pay")
                    .host(host)
                    .version(version)
                    .tenant(tenant)
                    .fail("card declined")
                    .exception("DeclinedError", "card declined"),
            );
        }
    };
    put("bad", "2.0.1", "t3", 40);
    put("h1", "1.9.0", "t1", 2);
    put("h2", "1.9.0", "t2", 2);
    put("h3", "1.9.0", "t1", 2);
    let first = f.agent().top(&caller(), &TopArgs::default()).unwrap();
    let print = items(&first)[0]["fingerprint"]
        .as_str()
        .unwrap()
        .to_string();
    for (by, value) in [("host", "bad"), ("version", "2.0.1"), ("tenant", "t3")] {
        let args = TopArgs {
            by: vec![by.into()],
            filters: vec![("fingerprint".into(), print.clone())],
            rank_by: RankBy::Count,
            ..TopArgs::default()
        };
        let r = f.agent().top(&caller(), &args).unwrap();
        well_formed(&r, "top");
        assert_eq!(items(&r)[0]["key"][by], value, "{by}: {}", r.json);
        assert_eq!(items(&r)[0]["count"], 40);
        assert!(items(&r).iter().all(|i| i["fingerprint"] == print.as_str()));
        assert!(items(&r).len() >= 2);
    }
    // A dimension filter narrows the same way.
    let args = TopArgs {
        by: vec!["host".into()],
        filters: vec![("version".into(), "1.9.0".into())],
        rank_by: RankBy::Count,
        ..TopArgs::default()
    };
    let r = f.agent().top(&caller(), &args).unwrap();
    assert_eq!(items(&r).len(), 3);
    // A tenant caller may not group by tenant.
    let args = TopArgs {
        by: vec!["tenant".into()],
        ..TopArgs::default()
    };
    assert!(matches!(
        f.agent().top(&acme(), &args),
        Err(QueryError::Forbidden(_))
    ));
}

#[test]
fn top_adds_latency_outliers_and_orphan_calls_as_their_own_kinds() {
    let f = Fake::default();
    seed_latency_and_orphans(&f);
    let r = f.agent().top(&caller(), &TopArgs::default()).unwrap();
    let k = kinds(&r);
    assert!(
        k.contains(&"latency".to_string()) && k.contains(&"orphan".to_string()),
        "{k:?}"
    );
    well_formed(&r, "top");
}

// ---- findings ------------------------------------------------------------------------------------------------

fn seed_latency_and_orphans(f: &Fake) {
    // 10 fast spans, 2 slow ones: a latency outlier. Same name, one service.
    for i in 0..10u64 {
        f.put(sp(200 + i, 2_000 + i, None, "GET /cart", at(20 - i as i64), 10).service("shop"));
    }
    f.put(sp(300, 3_000, None, "GET /cart", at(8), 900).service("shop"));
    f.put(sp(301, 3_001, None, "GET /cart", at(6), 950).service("shop"));
    // An orphan: the parent was never stored.
    f.put(sp(400, 4_001, Some(4_000), "queue.consume", at(5), 7).service("worker"));
    f.put(sp(401, 4_011, Some(4_010), "queue.consume", at(4), 7).service("worker"));
    // An error cluster of three, messages differing only by a number.
    for i in 0..3u64 {
        f.put(
            sp(500 + i, 5_000 + i, None, "POST /pay", at(10 - i as i64), 20)
                .service("shop")
                .fail(&format!("timeout after {}s", 30 + i)),
        );
    }
}

#[test]
fn findings_lists_clusters_outliers_and_orphans_without_a_trace_id() {
    let f = Fake::default();
    seed_latency_and_orphans(&f);
    let r = f
        .agent()
        .findings(&caller(), 60 * MIN, None, None, 50)
        .unwrap();
    well_formed(&r, "findings");
    assert_eq!(kinds(&r), ["error", "latency", "orphan"]);
    let by_kind = |k: &str| items(&r).iter().find(|i| i["kind"] == k).unwrap().clone();
    let e = by_kind("error");
    assert_eq!(e["count"], 3);
    assert_eq!(e["service"], "shop");
    assert_eq!(e["fingerprint"].as_str().unwrap().len(), 16);
    assert_eq!(e["first_seen"], iso(at(10) + 20 * MS));
    assert_eq!(e["last_seen"], iso(at(8) + 20 * MS));
    assert_eq!(e["example_trace"].as_str().unwrap().len(), 32);
    assert!(e["label"].as_str().unwrap().contains("timeout after #s"));
    let l = by_kind("latency");
    assert_eq!(l["count"], 2);
    assert_eq!(l["median_ms"], 10.0);
    assert_eq!(l["max_ms"], 950.0);
    assert_eq!(l["example_trace"], tid(301));
    assert_eq!(by_kind("orphan")["count"], 2);
    assert_eq!(by_kind("orphan")["service"], "worker");
    // A service filter and a window both narrow.
    let w = f
        .agent()
        .findings(&caller(), 60 * MIN, Some("worker"), None, 50)
        .unwrap();
    assert_eq!(kinds(&w), ["orphan"]);
    let none = f.agent().findings(&caller(), MIN, None, None, 50).unwrap();
    assert!(none.empty);
    // The same call gives the same bytes: the command keeps no cursor of its own.
    assert_eq!(
        r,
        f.agent()
            .findings(&caller(), 60 * MIN, None, None, 50)
            .unwrap()
    );
}

// ---- search --------------------------------------------------------------------------------------------------

fn seed_search(f: &Fake) {
    for i in 0..6u64 {
        let mut a = sp(
            600 + i,
            6_000 + i,
            None,
            "GET /orders",
            at(30 - i as i64 * 3),
            10 + i as i64 * 100,
        )
        .service(if i % 2 == 0 { "shop" } else { "api" })
        .host(if i < 3 { "h-a" } else { "h-b" })
        .attr("http.route", json!("/orders"));
        if i == 4 {
            a = a
                .fail("db connection reset")
                .exception("PgError", "db connection reset");
        }
        f.put(a);
    }
    f.put(sp(700, 7_000, None, "GET /old", at(60 * 30), 5));
}

#[test]
fn search_filters_orders_newest_first_and_pages() {
    let f = Fake::default();
    seed_search(&f);
    let run = |a: &SearchArgs| f.agent().search(&caller(), a).unwrap();
    let all = run(&SearchArgs::default());
    well_formed(&all, "search");
    let ids: Vec<&str> = items(&all)
        .iter()
        .map(|i| i["trace_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [tid(605), tid(604), tid(603), tid(602), tid(601), tid(600)]
    );
    assert!(!ids.contains(&tid(700).as_str()), "outside the 24h window");
    assert_eq!(all.json["next_cursor"], Value::Null);
    // Each filter alone.
    let one = |a: SearchArgs| -> Vec<String> {
        items(&run(&a))
            .iter()
            .map(|i| i["trace_id"].as_str().unwrap().to_string())
            .collect()
    };
    let d = SearchArgs::default;
    assert_eq!(
        one(SearchArgs {
            service: Some("api".into()),
            ..d()
        }),
        [tid(605), tid(603), tid(601)]
    );
    assert_eq!(
        one(SearchArgs {
            error_only: true,
            ..d()
        }),
        [tid(604)]
    );
    assert_eq!(
        one(SearchArgs {
            min_duration_ns: 400 * MS,
            ..d()
        }),
        [tid(605), tid(604)]
    );
    assert_eq!(
        one(SearchArgs {
            attrs: vec![("host.name".into(), "h-b".into())],
            ..d()
        }),
        [tid(605), tid(604), tid(603)]
    );
    assert_eq!(
        one(SearchArgs {
            attrs: vec![("exception.type".into(), "PgError".into())],
            ..d()
        }),
        [tid(604)]
    );
    assert_eq!(
        one(SearchArgs {
            text: Some("RESET".into()),
            ..d()
        }),
        [tid(604)]
    );
    assert_eq!(
        one(SearchArgs {
            since_ns: 20 * MIN,
            ..d()
        }),
        [tid(605), tid(604)]
    );
    assert_eq!(
        one(SearchArgs {
            since_ns: 60 * 24 * 40 * MIN,
            ..d()
        })
        .len(),
        7
    );
    // Several filters together.
    assert_eq!(
        one(SearchArgs {
            service: Some("shop".into()),
            attrs: vec![("host.name".into(), "h-b".into())],
            ..d()
        }),
        [tid(604)]
    );
    // A failing trace points at explain, a clean one at trace.
    let err = run(&SearchArgs {
        error_only: true,
        ..d()
    });
    assert_eq!(
        items(&err)[0]["next"],
        format!("melt telemetry explain {}", tid(604))
    );
    assert_eq!(items(&err)[0]["first_error"], "db connection reset");
    assert_eq!(
        items(&all)[0]["next"],
        format!("melt telemetry trace {}", tid(605))
    );
    // Paging: two at a time, a cursor each, no overlap, the same order.
    let mut got = Vec::new();
    let mut cursor = None;
    loop {
        let r = run(&SearchArgs {
            limit: 2,
            cursor: cursor.clone(),
            ..d()
        });
        got.extend(
            items(&r)
                .iter()
                .map(|i| i["trace_id"].as_str().unwrap().to_string()),
        );
        match r.json["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(got, ids);
    // Nothing matches: empty, so exit code 3.
    assert!(
        run(&SearchArgs {
            text: Some("no such text".into()),
            ..d()
        })
        .empty
    );
    // A pattern character is text, not a wildcard.
    assert!(
        run(&SearchArgs {
            text: Some("GET /ord%rs".into()),
            ..d()
        })
        .empty
    );
}

// ---- trace ---------------------------------------------------------------------------------------------------

/// root(0..1000ms) -> auth (ok) , orders -> db.query x214 (N+1) , render (fails, last to end).
fn seed_n_plus_one(f: &Fake) -> String {
    let t = 900;
    f.put(sp(t, 1, None, "GET /orders", 1_000 * MS, 1_000).service("api"));
    f.put(sp(t, 2, Some(1), "auth", 1_000 * MS, 20).service("api"));
    f.put(sp(t, 3, Some(1), "load orders", 1_030 * MS, 700).service("api"));
    for i in 0..214u64 {
        f.put(
            sp(
                t,
                100 + i,
                Some(3),
                "SELECT orders",
                1_030 * MS + i as i64 * 3 * MS,
                2,
            )
            .service("db"),
        );
    }
    f.put(
        sp(t, 4, Some(1), "render", 1_740 * MS, 260)
            .service("api")
            .fail("template failed: card@example.com")
            .exception("RenderError", "template failed"),
    );
    f.log(LogRow {
        time_unix_nano: 1_900 * MS,
        severity_number: 17,
        severity_text: "ERROR".into(),
        body: "render crashed".into(),
        trace_id: Some(tid(t)),
        span_id: Some(sid(4)),
        attributes: json!({}),
        resource: json!({"service.name": "api", "tenant.id": "acme"}),
    });
    f.log(LogRow {
        time_unix_nano: 1_100 * MS,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: "cache warm".into(),
        trace_id: Some(tid(t)),
        span_id: Some(sid(2)),
        attributes: json!({}),
        resource: json!({"service.name": "api", "tenant.id": "acme"}),
    });
    tid(t)
}

#[test]
fn an_n_plus_one_is_one_row() {
    let f = Fake::default();
    let id = seed_n_plus_one(&f);
    let r = f
        .agent()
        .trace(&caller(), &id, TraceView::Summary, None, 10_000)
        .unwrap();
    well_formed(&r, "trace");
    assert!(bytes(&r) <= DEFAULT_BUDGET);
    assert_eq!(r.json["omitted"], 0);
    let rows = items(&r);
    let calls: Vec<&Value> = rows.iter().filter(|i| i["kind"] == "calls").collect();
    assert_eq!(calls.len(), 1, "{}", r.json);
    assert_eq!(calls[0]["x"], 214);
    assert_eq!(calls[0]["name"], "SELECT orders");
    assert_eq!(calls[0]["service"], "db");
    assert_eq!(calls[0]["total_ms"], 428.0);
    assert_eq!(rows.iter().filter(|i| i["kind"] == "span").count(), 4);
}

#[test]
fn the_summary_is_a_tree_with_the_critical_path_and_failing_spans_first() {
    let f = Fake::default();
    let id = seed_n_plus_one(&f);
    let r = f
        .agent()
        .trace(&caller(), &id, TraceView::Summary, None, 10_000)
        .unwrap();
    assert_eq!(r.json["spans"], 218);
    assert_eq!(r.json["failing_spans"], 1);
    assert_eq!(r.json["duration_ms"], 1000.0);
    let rows = items(&r);
    let span = |name: &str| rows.iter().find(|i| i["name"] == name).unwrap();
    // Depth, order: the failing child before its earlier siblings.
    assert_eq!(rows[0]["name"], "GET /orders");
    assert_eq!(rows[0]["depth"], 0);
    assert_eq!(rows[1]["name"], "render");
    assert_eq!(rows[1]["depth"], 1);
    assert_eq!(rows[1]["status"], "error");
    assert!(rows[1]["error"]
        .as_str()
        .unwrap()
        .contains("template failed"));
    // The critical path is the root and the child that ends last.
    assert_eq!(span("GET /orders")["critical"], true);
    assert_eq!(span("render")["critical"], true);
    assert_eq!(span("auth")["critical"], false);
    assert_eq!(span("load orders")["critical"], false);
    // Self time: the parent minus what its children cover.
    assert_eq!(span("load orders")["duration_ms"], 700.0);
    assert!(span("load orders")["self_ms"].as_f64().unwrap() < 700.0);
    // 1000 ms minus the 980 ms its three children cover.
    assert_eq!(span("GET /orders")["self_ms"], 20.0);
    // Logs of failing spans only, scrubbed.
    let logs: Vec<&Value> = rows.iter().filter(|i| i["kind"] == "log").collect();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["body"], "render crashed");
    assert!(!r.json.to_string().contains("card@example.com"));
}

#[test]
fn full_keeps_every_span_and_log_and_pages_by_the_budget() {
    let f = Fake::default();
    let id = seed_n_plus_one(&f);
    let mut spans = 0;
    let mut logs = 0;
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let r = f
            .agent()
            .with_budget(4096)
            .trace(&caller(), &id, TraceView::Full, cursor.as_deref(), 10_000)
            .unwrap();
        assert!(bytes(&r) <= 4096, "{}", bytes(&r));
        spans += items(&r).iter().filter(|i| i["kind"] == "span").count();
        logs += items(&r).iter().filter(|i| i["kind"] == "log").count();
        pages += 1;
        match r.json["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!((spans, logs), (218, 2));
    assert!(pages > 1);
}

#[test]
fn raw_keeps_todays_output_and_scrubs_on_read() {
    let f = Fake::default();
    let id = seed_n_plus_one(&f);
    let raw = f
        .agent()
        .trace(&caller(), &id, TraceView::Raw, None, 10_000)
        .unwrap();
    assert!(raw.json.get("schema").is_none());
    assert_eq!(raw.json["trace_id"], id);
    assert_eq!(raw.json["spans"].as_array().unwrap().len(), 218);
    assert_eq!(raw.json["logs"].as_array().unwrap().len(), 2);
    assert_eq!(raw.json["truncated"], false);
    assert!(raw.json["spans"][0]["start_unix_nano"].is_i64());
    // A row stored unscrubbed is redacted on read, in every view.
    let leak = tid(901);
    f.put(sp(901, 9, None, "mail card@example.com", 5 * MS, 5).fail("bad address bob@example.com"));
    for view in [TraceView::Raw, TraceView::Summary, TraceView::Full] {
        let r = f.agent().trace(&caller(), &leak, view, None, 10).unwrap();
        let text = r.json.to_string();
        assert!(!text.contains("example.com"), "{view:?}: {text}");
    }
    // A truncated trace says so.
    let t = f
        .agent()
        .trace(&caller(), &id, TraceView::Raw, None, 5)
        .unwrap();
    assert_eq!(t.json["truncated"], true);
}

// ---- explain -------------------------------------------------------------------------------------------------

fn seed_explained(f: &Fake) {
    // A deploy of `db` 3 hours before, and a rollback of `api` a week before (outside the 24 hours).
    let mut deploy = sp(800, 8_001, None, "melt.runtime.deploy", at(180), 3_000)
        .attr("melt.service", json!("db"))
        .service("melt-runtime")
        .res_set("service.version", "2.4.0")
        .res_set("vcs.ref.head.revision", "abc1234")
        .res_set("deployment.id", "dep-77");
    deploy.id = 8_001;
    f.put(deploy);
    f.put(
        sp(
            801,
            8_002,
            None,
            "melt.runtime.rollback",
            at(60 * 24 * 7),
            3_000,
        )
        .attr("melt.service", json!("api"))
        .service("melt-runtime"),
    );
    // The same error once before, 2 days ago.
    f.put(
        sp(802, 8_010, None, "GET /checkout", at(60 * 24 * 2), 50)
            .service("api")
            .fail("pool exhausted after 5s")
            .exception("PoolError", "pool exhausted after 5s"),
    );
    // The trace: api -> db.query (slow, 2s) -> pool.acquire fails.
    let t = 810;
    let base = at(30);
    f.put(
        sp(t, 1, None, "GET /checkout", base, 2_600)
            .service("api")
            .attr("container.memory.usage", json!(734_003_200))
            .attr("host.cpu.utilization", json!(0.93)),
    );
    f.put(sp(t, 2, Some(1), "auth", base, 100).service("api"));
    f.put(
        sp(t, 3, Some(1), "db.query", base + 100 * MS, 2_400)
            .service("db")
            .attr("db.query.summary", json!("SELECT orders"))
            .attr("code.file.path", json!("src/pool.rs"))
            .attr("code.line.number", json!(88)),
    );
    f.put(
        sp(t, 4, Some(3), "pool.acquire", base + 200 * MS, 2_200)
            .service("db")
            .fail("pool exhausted after 5s")
            .exception("PoolError", "pool exhausted after 5s"),
    );
}

#[test]
fn explain_names_the_failing_span_the_path_and_each_claim_cites_a_span() {
    let f = Fake::default();
    seed_explained(&f);
    let r = f.agent().explain(&caller(), &tid(810)).unwrap();
    well_formed(&r, "explain");
    assert_eq!(r.json["verdict"], "found", "{}", r.json);
    assert_eq!(r.json["unseen"], json!([]));
    let by = |k: &str| {
        items(&r)
            .iter()
            .find(|i| i["kind"] == k)
            .unwrap_or_else(|| panic!("{k}: {}", r.json))
    };
    let failing = by("failing_span");
    assert_eq!(failing["span_id"], sid(4));
    assert_eq!(failing["service"], "db");
    assert_eq!(failing["on_critical_path"], true);
    let path: Vec<&str> = by("path_from_root")["spans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["span_id"].as_str().unwrap())
        .collect();
    assert_eq!(path, [sid(1), sid(3), sid(4)]);
    let error = by("error");
    assert_eq!(error["span_id"], sid(4));
    assert_eq!(error["exception.type"], "PoolError");
    assert_eq!(error["exception.message"], "pool exhausted after 5s");
    let dominant = by("dominant_latency");
    assert_eq!(dominant["span_id"], sid(4));
    assert_eq!(dominant["self_ms"], 2200.0);
    assert_eq!(dominant["share_pct"], 84);
    // The code location and the query summary of a parent are not claimed for the failing span.
    assert!(error.get("db.query.summary").is_none());
    let usage = by("usage");
    assert_eq!(usage["span_id"], sid(1));
    assert_eq!(usage["attributes"]["container.memory.usage"], 734_003_200);
    // Changes in the 24 hours before: the deploy of db, not the week-old rollback.
    let changes: Vec<&Value> = items(&r)
        .iter()
        .filter(|i| i["kind"] == "deployment")
        .collect();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["span_id"], sid(8_001));
    assert_eq!(changes[0]["version"], "2.4.0");
    assert_eq!(changes[0]["commit"], "abc1234");
    assert_eq!(changes[0]["deployment_id"], "dep-77");
    assert!(!items(&r).iter().any(|i| i["kind"] == "rollback"));
    // The fingerprint was seen before? The earlier error was on `api` with another span name: a new fingerprint.
    let history = by("history");
    assert_eq!(history["span_id"], sid(4));
    assert_eq!(history["prior_count"], 0);
    // Every claim cites a span id.
    for i in items(&r) {
        assert!(i["span_id"].as_str().is_some_and(|s| s.len() == 16), "{i}");
    }
    // A span id is accepted too, and gives the same trace.
    let by_span = f.agent().explain(&caller(), &sid(4)).unwrap();
    assert_eq!(by_span.json["trace_id"], tid(810));
    assert_eq!(by_span.json["verdict"], "found");
}

#[test]
fn explain_counts_the_prior_sightings_of_the_same_fingerprint() {
    let f = Fake::default();
    seed_explained(&f);
    // Two earlier failures of the very same span name, service, and normalized message.
    for i in 0..2u64 {
        f.put(
            sp(
                820 + i,
                8_100 + i,
                None,
                "pool.acquire",
                at(60 * 24 * 3 + i as i64),
                10,
            )
            .service("db")
            .fail("pool exhausted after 9s")
            .exception("PoolError", "pool exhausted after 9s"),
        );
    }
    let r = f.agent().explain(&caller(), &tid(810)).unwrap();
    let history = items(&r).iter().find(|i| i["kind"] == "history").unwrap();
    assert_eq!(history["prior_count"], 2);
    assert!(history["first_seen"].is_string());
    assert!(history["next"].as_str().unwrap().contains("fingerprint="));
}

#[test]
fn explain_says_inconclusive_on_a_trace_with_an_orphan_call() {
    let f = Fake::default();
    // The failing span's parent was never stored: its context was not propagated.
    f.put(sp(830, 1, None, "GET /a", 10 * MS, 100).service("api"));
    f.put(
        sp(830, 9, Some(77), "worker.job", 30 * MS, 40)
            .service("worker")
            .fail("job failed"),
    );
    let r = f.agent().explain(&caller(), &tid(830)).unwrap();
    assert_eq!(r.json["verdict"], "inconclusive");
    let unseen = r.json["unseen"].as_array().unwrap();
    assert!(
        unseen.iter().any(|u| {
            let u = u.as_str().unwrap();
            u.contains(&sid(9)) && u.contains("orphan") && u.contains(&sid(77))
        }),
        "{unseen:?}"
    );
    // A trace that did not fail is inconclusive too, and says what it did not see.
    f.put(sp(831, 1, None, "GET /b", 10 * MS, 100).service("api"));
    let ok = f.agent().explain(&caller(), &tid(831)).unwrap();
    assert_eq!(ok.json["verdict"], "inconclusive");
    assert!(ok.json["unseen"][0]
        .as_str()
        .unwrap()
        .contains("no span in the trace failed"));
    // A trace nobody stored is empty.
    assert!(f.agent().explain(&caller(), &tid(999)).unwrap().empty);
    // Bad ids are bad requests.
    for bad in ["xyz", "abc", &"g".repeat(32)] {
        assert!(
            matches!(
                f.agent().explain(&caller(), bad),
                Err(QueryError::InvalidQuery(_))
            ),
            "{bad}"
        );
    }
}

// ---- changes -------------------------------------------------------------------------------------------------

#[test]
fn changes_lists_deployments_restarts_and_rollbacks() {
    let f = Fake::default();
    for (n, (step, svc, ago, ver)) in [
        ("deploy", "api", 300, "1.0.0"),
        ("restart", "api", 200, "1.0.0"),
        ("rollback", "api", 100, "0.9.0"),
        ("deploy", "db", 50, "2.4.0"),
    ]
    .into_iter()
    .enumerate()
    {
        f.put(
            sp(
                840 + n as u64,
                8_400 + n as u64,
                None,
                &format!("melt.runtime.{step}"),
                at(ago),
                500,
            )
            .attr("melt.service", json!(svc))
            .service("melt-runtime")
            .res_set("service.version", ver)
            .res_set("vcs.ref.head.revision", &format!("rev{n}"))
            .res_set("deployment.id", &format!("dep{n}")),
        );
    }
    // A child step of an operation is not a change.
    f.put(sp(840, 8_410, Some(8_400), "melt.runtime.start", at(300), 5).service("melt-runtime"));
    let r = f
        .agent()
        .changes(&caller(), None, 24 * 60 * MIN, None, 50)
        .unwrap();
    well_formed(&r, "changes");
    assert_eq!(
        kinds(&r),
        ["deployment", "rollback", "restart", "deployment"]
    );
    assert_eq!(items(&r)[0]["service"], "db");
    assert_eq!(items(&r)[0]["version"], "2.4.0");
    assert_eq!(items(&r)[0]["commit"], "rev3");
    assert_eq!(items(&r)[0]["deployment_id"], "dep3");
    assert_eq!(items(&r)[1]["version"], "0.9.0");
    let api = f
        .agent()
        .changes(&caller(), Some("api"), 24 * 60 * MIN, None, 50)
        .unwrap();
    assert_eq!(items(&api).len(), 3);
    let recent = f
        .agent()
        .changes(&caller(), None, 120 * MIN, None, 50)
        .unwrap();
    assert_eq!(items(&recent).len(), 2);
    // Paging.
    let p1 = f
        .agent()
        .changes(&caller(), None, 24 * 60 * MIN, None, 3)
        .unwrap();
    assert_eq!(items(&p1).len(), 3);
    let p2 = f
        .agent()
        .changes(
            &caller(),
            None,
            24 * 60 * MIN,
            p1.json["next_cursor"].as_str(),
            3,
        )
        .unwrap();
    assert_eq!(kinds(&p2), ["deployment"]);
    assert!(
        f.agent()
            .changes(&caller(), Some("none"), 24 * 60 * MIN, None, 5)
            .unwrap()
            .empty
    );
}

// ---- authority, budget, and reads only -----------------------------------------------------------------------

/// Everything belongs to `acme`, and the marker text must never reach `other`.
fn seed_everything(f: &Fake) -> String {
    seed_latency_and_orphans(f);
    seed_search(f);
    seed_explained(f);
    seed_groups(f);
    seed_n_plus_one(f)
}

#[test]
fn a_tenant_caller_never_sees_another_tenant_in_any_command() {
    let f = Fake::default();
    let trace = seed_everything(&f);
    let a = f.agent();
    let o = other();
    let empties: Vec<(&str, Reply)> = vec![
        ("top", a.top(&o, &TopArgs::default()).unwrap()),
        (
            "findings",
            a.findings(&o, 60 * MIN, None, None, 50).unwrap(),
        ),
        ("search", a.search(&o, &SearchArgs::default()).unwrap()),
        (
            "trace",
            a.trace(&o, &trace, TraceView::Summary, None, 100).unwrap(),
        ),
        (
            "trace full",
            a.trace(&o, &trace, TraceView::Full, None, 100).unwrap(),
        ),
        (
            "trace raw",
            a.trace(&o, &trace, TraceView::Raw, None, 100).unwrap(),
        ),
        ("explain trace", a.explain(&o, &tid(810)).unwrap()),
        ("explain span", a.explain(&o, &sid(4)).unwrap()),
        (
            "changes",
            a.changes(&o, None, 24 * 60 * MIN, None, 50).unwrap(),
        ),
    ];
    for (name, r) in &empties {
        assert!(r.empty, "{name}: {}", r.json);
        let text = r.json.to_string();
        for marker in [
            "svc24",
            "GET /orders",
            "pool exhausted",
            "SELECT orders",
            "dep-77",
        ] {
            assert!(!text.contains(marker), "{name} leaked {marker}: {text}");
        }
    }
    // The owner sees all of it.
    assert!(!a.top(&acme(), &TopArgs::default()).unwrap().empty);
    assert!(!a.search(&acme(), &SearchArgs::default()).unwrap().empty);
    assert!(!a.explain(&acme(), &tid(810)).unwrap().empty);
    // A tenant caller may not ask for another tenant by filter either.
    let args = TopArgs {
        filters: vec![("tenant".into(), "acme".into())],
        ..TopArgs::default()
    };
    assert!(matches!(a.top(&o, &args), Err(QueryError::Forbidden(_))));
    let s = a
        .search(
            &o,
            &SearchArgs {
                attrs: vec![("tenant.id".into(), "acme".into())],
                ..SearchArgs::default()
            },
        )
        .unwrap();
    assert!(s.empty);
}

#[test]
fn a_caller_without_the_read_role_is_refused_by_every_command() {
    let f = Fake::default();
    seed_everything(&f);
    let a = f.agent();
    let nobody = Caller::operator(["telemetry.write"]);
    let refused = |e: Result<Reply, QueryError>| matches!(e, Err(QueryError::Forbidden(_)));
    assert!(refused(a.top(&nobody, &TopArgs::default())));
    assert!(refused(a.findings(&nobody, MIN, None, None, 5)));
    assert!(refused(a.search(&nobody, &SearchArgs::default())));
    assert!(refused(a.trace(
        &nobody,
        &tid(810),
        TraceView::Raw,
        None,
        5
    )));
    assert!(refused(a.explain(&nobody, &tid(810))));
    assert!(refused(a.changes(&nobody, None, MIN, None, 5)));
}

#[test]
fn every_command_stays_inside_a_small_budget_and_says_what_it_left_out() {
    let f = Fake::default();
    let trace = seed_everything(&f);
    let a = f.agent().with_budget(MIN_BUDGET);
    let c = caller();
    let replies = vec![
        (
            "top",
            a.top(
                &c,
                &TopArgs {
                    limit: 25,
                    ..TopArgs::default()
                },
            )
            .unwrap(),
        ),
        (
            "findings",
            a.findings(&c, 60 * MIN, None, None, 50).unwrap(),
        ),
        ("search", a.search(&c, &SearchArgs::default()).unwrap()),
        (
            "trace",
            a.trace(&c, &trace, TraceView::Full, None, 1000).unwrap(),
        ),
        ("explain", a.explain(&c, &tid(810)).unwrap()),
        (
            "changes",
            a.changes(&c, None, 24 * 60 * MIN, None, 50).unwrap(),
        ),
    ];
    for (name, r) in &replies {
        assert!(bytes(r) <= MIN_BUDGET, "{name}: {} bytes", bytes(r));
        assert_eq!(r.json["schema"], SCHEMA, "{name}");
        let shown = items(r).len() as u64;
        assert_eq!(r.json["shown"], shown, "{name}");
        if r.json["omitted"].as_u64().unwrap() > 0 {
            assert!(r.json["next_cursor"].is_string(), "{name}");
            assert!(
                r.json["next_command"]
                    .as_str()
                    .unwrap()
                    .contains("--cursor"),
                "{name}"
            );
        } else {
            assert_eq!(r.json["next_cursor"], Value::Null, "{name}");
        }
    }
}

#[test]
fn bad_requests_are_refused_before_the_database() {
    let f = Fake::default();
    let a = f.agent();
    let c = caller();
    let bad = |e: Result<Reply, QueryError>| matches!(e, Err(QueryError::InvalidQuery(_)));
    assert!(bad(a.top(
        &c,
        &TopArgs {
            cursor: Some("zz".into()),
            ..TopArgs::default()
        }
    )));
    assert!(bad(a.top(
        &c,
        &TopArgs {
            limit: 0,
            ..TopArgs::default()
        }
    )));
    assert!(bad(a.search(
        &c,
        &SearchArgs {
            limit: 101,
            ..SearchArgs::default()
        }
    )));
    assert!(bad(a.changes(&c, None, MIN, Some("c-1"), 5)));
    assert!(matches!(
        a.top(
            &c,
            &TopArgs {
                by: vec!["nope".into()],
                ..TopArgs::default()
            }
        ),
        Err(QueryError::InvalidQuery(_))
    ));
}

#[test]
fn durations_and_times_are_plain() {
    assert_eq!(parse_duration("90s"), Some(90_000_000_000));
    assert_eq!(parse_duration("15m"), Some(15 * MIN));
    assert_eq!(parse_duration("1h"), Some(60 * MIN));
    assert_eq!(parse_duration("7d"), Some(7 * 24 * 60 * MIN));
    assert_eq!(parse_duration("250ms"), Some(250 * MS));
    for bad in [
        "",
        "0s",
        "s",
        "5",
        "5x",
        "-5m",
        "1.5h",
        "99999999999999999999d",
    ] {
        assert_eq!(parse_duration(bad), None, "{bad:?}");
    }
    assert_eq!(iso(0), "1970-01-01T00:00:00Z");
    assert_eq!(
        iso(1_000_000_000 * 86_400 * 365 + 3_661 * 1_000_000_000),
        "1971-01-01T01:01:01Z"
    );
    assert_eq!(iso(951_782_400 * 1_000_000_000), "2000-02-29T00:00:00Z");
}

#[test]
fn explain_lists_a_host_series_that_crossed_a_threshold_inside_the_budget() {
    let f = Fake::default();
    seed_explained(&f);
    let host = "h1";
    {
        let mut st = f.0.lock().unwrap();
        let base = at(30);
        st.metrics
            .push(("system.memory.available".into(), host.into(), base, 90e6));
        st.metrics
            .push(("system.memory.available".into(), "other".into(), base, 1e6));
        st.metrics.push((
            "system.filesystem.available".into(),
            host.into(),
            base,
            9e11,
        ));
    }
    let r = f.agent().explain(&caller(), &tid(810)).unwrap();
    assert!(r.json.to_string().len() <= DEFAULT_BUDGET, "{}", r.json);
    let m: Vec<&Value> = items(&r).iter().filter(|i| i["kind"] == "metric").collect();
    assert_eq!(m.len(), 1, "{}", r.json);
    assert_eq!(m[0]["metric"], "system.memory.available");
    assert_eq!(m[0]["host"], host);
    assert!(m[0]["next"]
        .as_str()
        .unwrap()
        .starts_with("melt telemetry metrics system.memory.available --since "));
}
