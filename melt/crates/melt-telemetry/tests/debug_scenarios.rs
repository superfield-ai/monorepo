//! A debugging agent played against recorded faults. Each scenario is a fixture of spans for a small system (web,
//! worker, Postgres) with one injected fault and a known cause. The "agent" is a plain function that follows
//! `melt/docs/debugging.md` exactly: `findings`, then `explain`, then `trace --summary`, then `changes`. Every
//! scenario asserts the right cause, at most four commands and at most 16 KB of output. Every scenario has a
//! defeat run: the one attribute that carries the cause is stripped from the fixture and the scenario must fail.
//! That proves the telemetry content matters, not only the code.
//!
//! Scenarios 6 to 9 play the `top` recipes (urgency against count, one bad host, one bad version, one flooding
//! tenant or user) at 1000 and at 100000 raw spans and assert that the same rollup rows are read.
//!
//! `melt-telemetry` links no Postgres here. An in-memory driver evaluates the `anomaly` crate's own SQL constants,
//! as in `anomaly/crates/anomaly/tests/agent_commands.rs`, and refuses every write.
#![allow(dead_code)]

use anomaly::agent::{
    Agent, Reply, TopArgs, TraceView, CHANGES_SQL, PRIOR_SQL, SEARCH_SQL, SPAN_TRACE_SQL,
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
    /// (name, unit, labels, time, value, tenant)
    metrics: Vec<(String, String, Value, i64, f64, String)>,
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

    fn metric(&self, name: &str, unit: &str, host: &str, time: i64, value: f64) {
        self.0.lock().unwrap().metrics.push((
            name.into(),
            unit.into(),
            json!({"host.name": host}),
            time,
            value,
            String::new(),
        ));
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
        if sql == DAILY_SQL {
            let fps = list(p[0].unwrap());
            let mut m: BTreeMap<(String, i64), i64> = BTreeMap::new();
            for r in st
                .rollups
                .iter()
                .filter(|r| fps.contains(&r.fingerprint))
                .filter(|r| p[1].is_none_or(|t| r.dims[rollup::TENANT_DIM] == t))
                .filter(|r| r.bucket_min >= num(2) && r.bucket_min <= num(3))
            {
                *m.entry((r.fingerprint.clone(), r.bucket_min / 1440))
                    .or_default() += r.count;
            }
            return Ok(m
                .into_iter()
                .map(|((f, d), c)| vec![Some(f), Some(d.to_string()), Some(c.to_string())])
                .collect());
        }
        if sql == DEPLOYS_SQL {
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
            let rows = st
                .metrics
                .iter()
                .filter(|m| {
                    Some(m.0.as_str()) == p[0]
                        && p[1].is_none_or(|t| m.5 == t)
                        && m.3 >= num(2)
                        && m.3 <= num(3)
                        && want
                            .as_object()
                            .unwrap()
                            .iter()
                            .all(|(k, v)| m.2.get(k) == Some(v))
                })
                .map(|m| {
                    vec![
                        Some("gauge".to_string()),
                        Some(m.1.clone()),
                        Some(m.2.to_string()),
                        Some(m.3.to_string()),
                        Some(m.4.to_string()),
                        Some("[]".to_string()),
                    ]
                })
                .collect();
            return Ok(rows);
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

fn items(r: &Reply) -> &Vec<Value> {
    r.json["items"].as_array().unwrap()
}

// ---- the debugging agent -------------------------------------------------------------------------------------

/// Output budget per command. Four commands at 4 KB each stay inside the 16 KB the recipe promises.
const STEP_BUDGET: usize = 4096;
const MAX_COMMANDS: usize = 4;
const MAX_OUTPUT: usize = 16 * 1024;

/// The commands run and the bytes read.
#[derive(Default)]
struct Run {
    commands: Vec<String>,
    bytes: usize,
}

impl Run {
    fn read(&mut self, command: &str, r: Reply) -> Reply {
        self.commands.push(command.to_string());
        self.bytes += r.json.to_string().len();
        r
    }

    fn within_budget(&self) {
        assert!(self.commands.len() <= MAX_COMMANDS, "{:?}", self.commands);
        assert!(self.bytes <= MAX_OUTPUT, "{} bytes", self.bytes);
    }
}

/// What the agent learned from the four replies.
struct Facts {
    verdict: String,
    unseen: Vec<String>,
    failing_span: Option<String>,
    failing_service: Option<String>,
    error: Option<Value>,
    usage: Vec<Value>,
    history: Option<Value>,
    calls: Vec<Value>,
    changes: Vec<Value>,
    metrics: Vec<Value>,
}

fn of_kind(r: &Reply, kind: &str) -> Vec<Value> {
    items(r)
        .iter()
        .filter(|i| i["kind"] == kind)
        .cloned()
        .collect()
}

/// `findings`, then `explain`, then `trace --summary`, then `changes`: the recipe of `melt/docs/debugging.md`.
fn debug(f: &Fake) -> (Run, Facts) {
    let agent = f.agent().with_budget(STEP_BUDGET);
    let me = caller();
    let mut run = Run::default();

    let findings = agent.findings(&me, 60 * MIN, None, None, 50).unwrap();
    let findings = run.read("melt telemetry findings --since 1h", findings);
    let pick = items(&findings)
        .iter()
        .find(|i| i["kind"] == "error")
        .or_else(|| items(&findings).first())
        .expect("findings has a row");
    let next = pick["next"].as_str().unwrap().to_string();
    assert!(next.starts_with("melt telemetry explain "), "{next}");
    let trace_id = next.rsplit(' ').next().unwrap().to_string();
    let service = pick["service"].as_str().map(str::to_string);

    let explain = agent.explain(&me, &trace_id).unwrap();
    let explain = run.read(&next, explain);

    let trace = agent
        .trace(&me, &trace_id, TraceView::Summary, None, 1000)
        .unwrap();
    let trace = run.read(&format!("melt telemetry trace {trace_id} --summary"), trace);

    let failing = of_kind(&explain, "failing_span").into_iter().next();
    let service = failing
        .as_ref()
        .and_then(|f| f["service"].as_str().map(str::to_string))
        .or(service);
    let changes = agent
        .changes(&me, service.as_deref(), 24 * 60 * MIN, None, 20)
        .unwrap();
    let changes = run.read(
        &format!(
            "melt telemetry changes --service {}",
            service.as_deref().unwrap_or("")
        ),
        changes,
    );

    let facts = Facts {
        verdict: explain.json["verdict"].as_str().unwrap().to_string(),
        unseen: explain.json["unseen"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u.as_str().unwrap().to_string())
            .collect(),
        failing_span: failing
            .as_ref()
            .map(|f| f["span_id"].as_str().unwrap().to_string()),
        failing_service: service,
        error: of_kind(&explain, "error").into_iter().next(),
        usage: of_kind(&explain, "usage"),
        metrics: of_kind(&explain, "metric"),
        history: of_kind(&explain, "history").into_iter().next(),
        calls: of_kind(&trace, "calls"),
        changes: items(&changes).clone(),
    };
    (run, facts)
}

fn expect(what: &str, got: &Value, want: Value) -> Result<(), String> {
    if *got == want {
        Ok(())
    } else {
        Err(format!("{what}: got {got}, want {want}"))
    }
}

/// Plays a scenario, checks its budget, and returns the verdict of its checker.
fn play(f: &Fake, check: fn(&Facts) -> Result<(), String>) -> Result<(), String> {
    let (run, facts) = debug(f);
    run.within_budget();
    check(&facts)
}

// ---- scenario 1: a slow request caused by an N+1 query ------------------------------------------------------

const N1_SUMMARY: &str = "SELECT * FROM orders WHERE customer_id = ?";

/// `GET /orders` loads 214 orders with one query each. The last query hits the statement timeout.
fn n_plus_one(strip: bool) -> Fake {
    let f = Fake::default();
    let t = 910;
    let base = at(5);
    f.put(sp(t, 1, None, "GET /orders", base, 1_000).service("web"));
    f.put(sp(t, 3, Some(1), "load orders", base + 20 * MS, 960).service("web"));
    for i in 0..214u64 {
        let mut q = sp(
            t,
            100 + i,
            Some(3),
            "db.query",
            base + 30 * MS + i as i64 * 4 * MS,
            3,
        )
        .service("postgres");
        if !strip {
            q = q.attr("db.query.summary", json!(N1_SUMMARY));
        }
        if i == 213 {
            q = q
                .fail("canceling statement due to statement timeout")
                .exception("PgError", "canceling statement due to statement timeout");
        }
        f.put(q);
    }
    f
}

fn check_n_plus_one(x: &Facts) -> Result<(), String> {
    expect("verdict", &json!(x.verdict), json!("found"))?;
    expect("span", &json!(x.failing_span), json!(sid(313)))?;
    let e = x.error.as_ref().ok_or("no error item")?;
    expect("attribute", &e["db.query.summary"], json!(N1_SUMMARY))?;
    let calls = x.calls.first().ok_or("no repeated calls row")?;
    expect("repeats", &calls["x"], json!(213))?;
    expect("repeated span", &calls["name"], json!("db.query"))
}

#[test]
fn an_n_plus_one_is_named_by_span_query_and_repeat_count() {
    assert_eq!(play(&n_plus_one(false), check_n_plus_one), Ok(()));
}

#[test]
fn n_plus_one_defeat_without_db_query_summary() {
    assert!(play(&n_plus_one(true), check_n_plus_one).is_err());
}

// ---- scenario 2: a worker killed for memory -----------------------------------------------------------------

/// `POST /export` queues a job. The worker's run is killed three times by the kernel.
fn memory_kill(strip: bool) -> Fake {
    let f = Fake::default();
    let t = 920;
    let base = at(8);
    f.put(sp(t, 1, None, "POST /export", base, 900).service("web"));
    let mut job = sp(t, 2, Some(1), "job.run", base + 50 * MS, 800)
        .service("worker")
        .attr("container.memory.limit", json!(268_435_456))
        .fail("worker exited with signal 9")
        .exception("WorkerKilled", "worker exited with signal 9");
    if !strip {
        job = job.attr("container.memory.oom_kills", json!(3));
    }
    f.put(job);
    f
}

fn check_memory_kill(x: &Facts) -> Result<(), String> {
    expect("verdict", &json!(x.verdict), json!("found"))?;
    expect("span", &json!(x.failing_span), json!(sid(2)))?;
    expect("service", &json!(x.failing_service), json!("worker"))?;
    let u = x
        .usage
        .iter()
        .find(|u| u["service"] == "worker")
        .ok_or("no usage item for the worker")?;
    expect(
        "oom_kills",
        &u["attributes"]["container.memory.oom_kills"],
        json!(3),
    )
}

#[test]
fn a_memory_kill_is_named_by_span_and_oom_count() {
    assert_eq!(play(&memory_kill(false), check_memory_kill), Ok(()));
}

#[test]
fn memory_kill_defeat_without_oom_kills() {
    assert!(play(&memory_kill(true), check_memory_kill).is_err());
}

// ---- scenario 2b: an error on a host that ran out of memory -------------------------------------------------

/// `POST /report` fails on host `h1`. The sampler stored a low `system.memory.available` for `h1` while it ran.
/// Host `h2` is also low, but the trace never touched it.
fn low_memory_host(strip: bool) -> Fake {
    let f = Fake::default();
    let t = 925;
    let base = at(6);
    f.put(sp(t, 1, None, "POST /report", base, 400).service("web"));
    f.put(
        sp(t, 2, Some(1), "report.render", base + 20 * MS, 300)
            .service("worker")
            .fail("render failed: cannot allocate memory")
            .exception("AllocError", "cannot allocate memory"),
    );
    if !strip {
        for (i, v) in [900e6, 120e6, 80e6].into_iter().enumerate() {
            f.metric(
                "system.memory.available",
                "By",
                "h1",
                base + i as i64 * 10 * MS,
                v,
            );
        }
        f.metric("system.memory.available", "By", "h2", base, 50e6);
        // A healthy disk is not named.
        f.metric("system.filesystem.available", "By", "h1", base, 50e9);
    }
    f
}

fn check_low_memory_host(x: &Facts) -> Result<(), String> {
    expect("verdict", &json!(x.verdict), json!("found"))?;
    expect("service", &json!(x.failing_service), json!("worker"))?;
    expect("metric items", &json!(x.metrics.len()), json!(1))?;
    let m = &x.metrics[0];
    expect("metric", &m["metric"], json!("system.memory.available"))?;
    expect("host", &m["host"], json!("h1"))?;
    expect("observed", &m["observed"], json!(80e6))?;
    let next = m["next"].as_str().unwrap_or("");
    if next.starts_with("melt telemetry metrics system.memory.available --since ") {
        Ok(())
    } else {
        Err(format!("next: {next}"))
    }
}

#[test]
fn a_low_memory_host_is_explained_next_to_the_error() {
    assert_eq!(play(&low_memory_host(false), check_low_memory_host), Ok(()));
}

#[test]
fn low_memory_host_defeat_without_the_metric() {
    assert!(play(&low_memory_host(true), check_low_memory_host).is_err());
}

// ---- scenario 3: errors that begin right after a deploy -----------------------------------------------------

/// `checkout` 2.3.0 is healthy. A deploy of 2.4.0 at 40 minutes ago, then every cart fails to parse.
fn deploy_errors(strip: bool) -> Fake {
    let f = Fake::default();
    let mut deploy = sp(300, 1, None, "melt.runtime.deploy", at(40), 5)
        .service("checkout")
        .version("2.4.0")
        .res_set("vcs.ref.head.revision", "abc1234")
        .res_set("deployment.id", "dep-9");
    if strip {
        deploy
            .res
            .as_object_mut()
            .unwrap()
            .remove("service.version");
    }
    f.put(deploy);
    for i in 0..6u64 {
        f.put(
            sp(310 + i, 10 + i, None, "GET /cart", at(55 - i as i64), 20)
                .service("checkout")
                .version("2.3.0"),
        );
    }
    for i in 0..6u64 {
        f.put(
            sp(
                320 + i,
                30 + i,
                None,
                "GET /cart",
                at(30 - i as i64 * 3),
                20,
            )
            .service("checkout")
            .version("2.4.0")
            .fail("cart schema mismatch")
            .exception("SchemaError", "cart schema mismatch"),
        );
    }
    f
}

fn check_deploy_errors(x: &Facts) -> Result<(), String> {
    expect("verdict", &json!(x.verdict), json!("found"))?;
    expect("service", &json!(x.failing_service), json!("checkout"))?;
    let h = x.history.as_ref().ok_or("no history item")?;
    expect("prior count", &h["prior_count"], json!(0))?;
    let d = x
        .changes
        .iter()
        .find(|c| c["kind"] == "deployment")
        .ok_or("no deployment")?;
    expect("version", &d["version"], json!("2.4.0"))?;
    expect("deployment", &d["deployment_id"], json!("dep-9"))
}

#[test]
fn errors_after_a_deploy_are_named_by_version() {
    assert_eq!(play(&deploy_errors(false), check_deploy_errors), Ok(()));
}

#[test]
fn deploy_defeat_without_service_version() {
    assert!(play(&deploy_errors(true), check_deploy_errors).is_err());
}

// ---- scenario 4: a call that lost its trace context ---------------------------------------------------------

/// `web` called the `worker`, but the worker's span names a parent that was never stored: the trace is split.
fn lost_context(strip: bool) -> Fake {
    let f = Fake::default();
    let t = 940;
    let base = at(6);
    f.put(sp(t, 1, None, "POST /pay", base, 400).service("web"));
    let mut job = sp(t, 7, Some(6), "payment.capture", base + 100 * MS, 200)
        .service("worker")
        .fail("capture failed")
        .exception("CaptureError", "capture failed");
    if strip {
        // Without the dangling parent id the worker span is a plain root, so the trace looks whole.
        job.parent = None;
    }
    f.put(job);
    f
}

fn check_lost_context(x: &Facts) -> Result<(), String> {
    expect("verdict", &json!(x.verdict), json!("inconclusive"))?;
    let u = x.unseen.first().ok_or("nothing is named as unseen")?;
    for needle in [
        &sid(7),
        "worker",
        &sid(6),
        "orphan call",
        "no propagated context",
    ] {
        if !u.contains(needle) {
            return Err(format!("unseen {u:?} lacks {needle:?}"));
        }
    }
    Ok(())
}

#[test]
fn a_lost_trace_context_ends_inconclusive_and_names_the_missing_propagation() {
    assert_eq!(play(&lost_context(false), check_lost_context), Ok(()));
}

#[test]
fn lost_context_defeat_without_the_dangling_parent() {
    assert!(play(&lost_context(true), check_lost_context).is_err());
}

// ---- scenario 5: a client error with a server 500 -----------------------------------------------------------

/// The browser's `fetch` fails with a 500. The cause is the `web` span below it.
fn client_500(strip: bool) -> Fake {
    let f = Fake::default();
    let t = 950;
    let base = at(4);
    f.put(
        sp(t, 1, None, "fetch /api/cart", base, 300)
            .service("browser")
            .attr("http.response.status_code", json!(500))
            .fail("HTTP 500"),
    );
    let mut server = sp(t, 2, Some(1), "GET /api/cart", base + 20 * MS, 260)
        .service("web")
        .attr("http.response.status_code", json!(500))
        .fail("internal error");
    if !strip {
        server = server.exception("PgError", "connection refused");
    }
    f.put(server);
    f
}

fn check_client_500(x: &Facts) -> Result<(), String> {
    expect("verdict", &json!(x.verdict), json!("found"))?;
    expect("span", &json!(x.failing_span), json!(sid(2)))?;
    expect("service", &json!(x.failing_service), json!("web"))?;
    let e = x.error.as_ref().ok_or("no error item")?;
    expect("exception", &e["exception.type"], json!("PgError"))
}

#[test]
fn a_client_error_is_traced_to_the_server_span() {
    assert_eq!(play(&client_500(false), check_client_500), Ok(()));
}

#[test]
fn client_500_defeat_without_the_server_exception() {
    assert!(play(&client_500(true), check_client_500).is_err());
}

// ---- scenarios 6 to 9: the `top` recipes at two raw volumes -------------------------------------------------

/// One group of identical error spans in one minute.
#[derive(Clone)]
struct Cell {
    ago: i64,
    weight: i64,
    service: &'static str,
    kind: &'static str,
    message: &'static str,
    host: String,
    version: String,
    tenant: String,
    user: String,
}

fn cell(
    ago: i64,
    weight: i64,
    service: &'static str,
    kind: &'static str,
    message: &'static str,
) -> Cell {
    Cell {
        ago,
        weight,
        service,
        kind,
        message,
        host: "h1".into(),
        version: "1.0.0".into(),
        tenant: "acme".into(),
        user: String::new(),
    }
}

/// Writes about `volume` raw error spans over the cells, in proportion to their weight and at least one each, so
/// the number of rollup rows does not depend on the volume. `strip` names attributes to remove from every span.
fn load(f: &Fake, volume: i64, cells: &[Cell], strip: &[&str]) {
    let total: i64 = cells.iter().map(|c| c.weight).sum();
    let mut n = 0u64;
    for c in cells {
        for _ in 0..(volume * c.weight / total).max(1) {
            n += 1;
            let mut s = sp(100_000 + n, 1_000_000 + n, None, "work", at(c.ago), 3)
                .service(c.service)
                .host(&c.host)
                .version(&c.version)
                .tenant(&c.tenant)
                .fail(c.message)
                .exception(c.kind, c.message);
            if !c.user.is_empty() {
                s = s.attr("enduser.pseudo.id", json!(c.user));
            }
            for k in strip {
                s.res.as_object_mut().unwrap().remove(*k);
                s.attrs.as_object_mut().unwrap().remove(*k);
            }
            f.put(s);
        }
    }
}

/// What a `top` reply read: the rollup rows and the keys in order.
struct Seen {
    rows_read: u64,
    keys: Vec<Value>,
}

fn seen(r: &Reply) -> Seen {
    Seen {
        rows_read: r.json["rollup_rows_read"].as_u64().unwrap(),
        keys: of_kind(r, "error")
            .iter()
            .map(|i| i["key"].clone())
            .collect(),
    }
}

/// Plays a scenario at both volumes and requires the same rollup rows to be read.
fn at_both_volumes<T>(
    build: impl Fn(i64) -> Fake,
    play: impl Fn(&Fake) -> (Vec<Reply>, T),
) -> (T, T) {
    let (small, large) = (build(1_000), build(100_000));
    let (a, ta) = play(&small);
    let (b, tb) = play(&large);
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(&b) {
        let (x, y) = (seen(x), seen(y));
        assert_eq!(x.rows_read, y.rows_read, "the same rollup rows are read");
        assert_eq!(x.keys, y.keys);
    }
    (ta, tb)
}

fn top(
    f: &Fake,
    who: &Caller,
    by: &[&str],
    rank: RankBy,
    fingerprint: Option<&str>,
) -> Result<Reply, QueryError> {
    let args = TopArgs {
        by: by.iter().map(|d| d.to_string()).collect(),
        rank_by: rank,
        filters: fingerprint
            .map(|p| vec![("fingerprint".to_string(), p.to_string())])
            .unwrap_or_default(),
        // The answer is in the first row. Three rows keep the reply small.
        limit: 3,
        ..TopArgs::default()
    };
    f.agent().top(who, &args)
}

// ---- scenario 6: noise against urgency ----

/// A tenant's flat, loud retry error for a week. A rare ledger error is new in this hour and hits twelve tenants.
fn noise_and_rare(volume: i64, strip: &[&str]) -> Fake {
    let f = Fake::default();
    let mut cells = Vec::new();
    let noisy = |ago: i64| {
        let mut c = cell(ago, 50_000, "sync", "RetryError", "retry limit reached");
        c.tenant = "noisy".into();
        c
    };
    // One cell in each of the seven full days before today (today began 480 minutes ago).
    for d in 0..7 {
        cells.push(noisy(480 + 1440 * d + 700));
    }
    // And a flat rate through the last hour.
    for ago in [2, 12, 17, 27] {
        cells.push(noisy(ago));
    }
    for t in 1..=12 {
        let mut c = cell(3, 1, "billing", "LedgerError", "ledger invariant violated");
        c.tenant = format!("t{t:02}");
        c.host = format!("h{t}");
        cells.push(c);
    }
    load(&f, volume, &cells, strip);
    f
}

/// The service first by urgency, the service first by count, and the tenants of the first urgent row.
fn urgency_and_count(f: &Fake) -> (Vec<Reply>, (Value, Value, Value)) {
    let by = ["service", "error_type"];
    let urgent = top(f, &caller(), &by, RankBy::Urgency, None).unwrap();
    let counted = top(f, &caller(), &by, RankBy::Count, None).unwrap();
    let first = |r: &Reply| of_kind(r, "error")[0].clone();
    let answer = (
        first(&urgent)["key"]["service"].clone(),
        first(&counted)["key"]["service"].clone(),
        first(&urgent)["tenants"].clone(),
    );
    (vec![urgent, counted], answer)
}

#[test]
fn the_rare_new_error_ranks_first_by_urgency_and_the_loud_one_by_count() {
    let (small, large) = at_both_volumes(|v| noise_and_rare(v, &[]), urgency_and_count);
    for (urgent, counted, tenants) in [small, large] {
        assert_eq!(urgent, json!("billing"));
        assert_eq!(counted, json!("sync"));
        assert_eq!(tenants, json!(12));
    }
}

#[test]
fn noise_defeat_without_tenant_id() {
    let f = noise_and_rare(1_000, &["tenant.id"]);
    let (_, (_, _, tenants)) = urgency_and_count(&f);
    assert_ne!(tenants, json!(12));
}

// ---- scenarios 7 to 9: one bad host, version, tenant or user ----

/// `top`, then `top --by <dim> --filter fingerprint=...`: two calls and under 4 KB. Returns the first row's key.
fn locate(f: &Fake, who: &Caller, dim: &str) -> (Vec<Reply>, Value) {
    let first = top(f, who, &["service", "error_type"], RankBy::Urgency, None).unwrap();
    let print = of_kind(&first, "error")[0]["fingerprint"]
        .as_str()
        .unwrap()
        .to_string();
    let second = top(f, who, &[dim], RankBy::Count, Some(&print)).unwrap();
    let key = of_kind(&second, "error")[0]["key"][dim].clone();
    let bytes = first.json.to_string().len() + second.json.to_string().len();
    assert!(bytes < 4096, "{bytes} bytes");
    (vec![first, second], key)
}

/// Eight hosts, versions, tenants and users. The one named by `dim` gets ten times the weight, as `bad`.
fn spread(
    dim: &'static str,
    bad: &'static str,
    strip: &'static [&'static str],
) -> impl Fn(i64) -> Fake {
    move |volume| {
        let f = Fake::default();
        let mut cells = Vec::new();
        for i in 0..8 {
            for ago in [3, 5] {
                let mut c = cell(ago, 1, "api", "ResetError", "upstream reset");
                c.host = format!("h{i}");
                c.version = "1.9.0".into();
                c.tenant = format!("t{i}");
                c.user = format!("u{i}");
                if i == 0 {
                    c.weight = 10;
                    match dim {
                        "host" => c.host = bad.into(),
                        "version" => c.version = bad.into(),
                        "tenant" => c.tenant = bad.into(),
                        _ => c.user = bad.into(),
                    }
                }
                cells.push(c);
            }
        }
        load(&f, volume, &cells, strip);
        f
    }
}

fn find(
    dim: &'static str,
    bad: &'static str,
    who: Caller,
    strip: &'static [&'static str],
) -> (Value, Value) {
    at_both_volumes(spread(dim, bad, strip), |f| locate(f, &who, dim))
}

#[test]
fn one_bad_host_is_the_first_row() {
    let want = json!("bad-host");
    assert_eq!(
        find("host", "bad-host", caller(), &[]),
        (want.clone(), want)
    );
}

#[test]
fn one_bad_version_is_the_first_row() {
    let want = json!("2.0.1");
    assert_eq!(
        find("version", "2.0.1", caller(), &[]),
        (want.clone(), want)
    );
}

#[test]
fn one_flooding_tenant_is_the_first_row_for_an_operator() {
    let want = json!("t-flood");
    assert_eq!(
        find("tenant", "t-flood", caller(), &[]),
        (want.clone(), want)
    );
}

#[test]
fn one_flooding_user_is_the_first_row_for_a_tenant_caller() {
    // The tenant is acme for every span: the flood is one of its users.
    let build = |volume: i64| {
        let f = Fake::default();
        let mut cells = Vec::new();
        for i in 0..8 {
            for ago in [3, 5] {
                let weight = if i == 0 { 10 } else { 1 };
                let mut c = cell(ago, weight, "api", "ResetError", "upstream reset");
                c.user = if i == 0 {
                    "u-flood".into()
                } else {
                    format!("u{i}")
                };
                cells.push(c);
            }
        }
        load(&f, volume, &cells, &[]);
        f
    };
    let who = acme();
    let (a, b) = at_both_volumes(build, |f| locate(f, &who, "user"));
    assert_eq!((a, b), (json!("u-flood"), json!("u-flood")));
}

#[test]
fn a_tenant_caller_cannot_group_by_tenant() {
    let f = spread("tenant", "t-flood", &[])(1_000);
    let who = Caller::tenant("t0", [READ_ROLE]);
    let r = top(&f, &who, &["tenant"], RankBy::Count, None);
    assert!(matches!(r, Err(QueryError::Forbidden(_))), "{r:?}");
}

#[test]
fn host_defeat_without_host_name() {
    let (a, _) = find("host", "bad-host", caller(), &["host.name"]);
    assert_ne!(a, json!("bad-host"));
}

#[test]
fn version_defeat_without_service_version() {
    let (a, _) = find("version", "2.0.1", caller(), &["service.version"]);
    assert_ne!(a, json!("2.0.1"));
}

#[test]
fn tenant_defeat_without_tenant_id() {
    let (a, _) = find("tenant", "t-flood", caller(), &["tenant.id"]);
    assert_ne!(a, json!("t-flood"));
}

#[test]
fn user_defeat_without_enduser_id() {
    let f = Fake::default();
    let mut cells = Vec::new();
    for i in 0..8 {
        let weight = if i == 0 { 10 } else { 1 };
        let mut c = cell(3, weight, "api", "ResetError", "upstream reset");
        c.user = if i == 0 {
            "u-flood".into()
        } else {
            format!("u{i}")
        };
        cells.push(c);
    }
    load(&f, 1_000, &cells, &["enduser.pseudo.id"]);
    let (_, key) = locate(&f, &acme(), "user");
    assert_ne!(key, json!("u-flood"));
}
