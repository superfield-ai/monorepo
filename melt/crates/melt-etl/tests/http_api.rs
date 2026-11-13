//! The HTTP API adapter through the real runner into real Postgres, against a local paged HTTP double.
//!
//! The double is a plain HTTP/1.1 server on 127.0.0.1. It serves a configurable item set in the order it holds them,
//! filtered by `after`, with an identity header, a failure script, and a log of every request it saw. Test name
//! prefixes follow the feature's test plan: `epoch_`, `overlap_`, `quarantine_`, `run_ledger_`, `durable_`.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_etl::http::{item_id, HttpApiConfig, HttpApiSource, IdentitySource};
use melt_etl::reconcile::{check_against_source, check_run, quarantined, quarantined_raw};
use melt_etl::store::apply;
use melt_etl::{
    Budget, Config, Cursor, EtlError, Hooks, NoHooks, PoisonPolicy, Report, Runner, Source,
    SourceError, Status,
};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const KEY_ID: &str = "etl-raw";
const TOKEN: &str = "tok-HTTP-SECRET-9f3";
const MARKER: &str = "BODY-MARKER-7c1";
const HDR: &str = "x-collection";
const MAX_ATTEMPTS: u32 = 3;
const MAX_ITEM: usize = 256;

// ---------------------------------------------------------------------------------------------------------------
// The paged HTTP double.

#[derive(Clone, Debug)]
enum Fail {
    /// Serve normally.
    Pass,
    Status(u16, Option<&'static str>),
    Drop,
    Body(u16, Vec<u8>),
}

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    after: Option<i64>,
    auth: Option<String>,
}

/// (hidden sort key, raw element) pairs.
type Items = Vec<(i64, String)>;

#[derive(Default)]
struct State {
    /// (hidden sort key, raw element). Served in this order, those with key > after.
    items: Vec<(i64, String)>,
    identity: Option<Vec<u8>>,
    identity_doc: String,
    /// Failures for list requests (those that carry `after`), one per request, in order.
    script: VecDeque<Fail>,
    /// A failure for every list request once the script is empty.
    always: Option<Fail>,
    log: Vec<Req>,
    lists: usize,
    /// On list request number n (1-based), switch to this identity and these items before serving.
    switch: Option<(usize, Vec<u8>, Items)>,
    ignore_after: bool,
}

struct Double {
    addr: SocketAddr,
    st: Arc<Mutex<State>>,
}

impl Double {
    fn new(identity: &str, items: Vec<(i64, String)>) -> Double {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::new(Mutex::new(State {
            items,
            identity: Some(identity.as_bytes().to_vec()),
            identity_doc: format!(r#"{{"generation":"{identity}"}}"#),
            ..State::default()
        }));
        let shared = st.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = shared.clone();
                std::thread::spawn(move || serve(stream, &st));
            }
        });
        Double { addr, st }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.st.lock().unwrap())
    }

    fn log(&self) -> Vec<Req> {
        self.with(|s| s.log.clone())
    }

    fn clear_log(&self) {
        self.with(|s| s.log.clear());
    }

    /// The `after` of every list request, in order.
    fn afters(&self) -> Vec<i64> {
        self.log().iter().filter_map(|r| r.after).collect()
    }
}

fn serve(mut stream: TcpStream, st: &Mutex<State>) {
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
        if head.len() > 64 * 1024 {
            return;
        }
    }
    let text = String::from_utf8_lossy(&head).to_string();
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let target = first.next().unwrap_or("").to_string();
    let auth = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.trim().to_string());
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let param = |name: &str| {
        query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    };
    let after = param("after").and_then(|v| v.parse::<i64>().ok());
    let limit = param("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(usize::MAX);
    let mut s = st.lock().unwrap();
    s.log.push(Req {
        method,
        path: path.to_string(),
        after,
        auth,
    });
    let mut fail = None;
    if after.is_some() {
        s.lists += 1;
        if s.switch.as_ref().is_some_and(|(n, _, _)| *n == s.lists) {
            let (_, id, items) = s.switch.take().unwrap();
            s.identity = Some(id);
            s.items = items;
        }
        fail = s.script.pop_front().or_else(|| s.always.clone());
    }
    let identity = s.identity.clone();
    let (status, body, retry_after) = match fail {
        Some(Fail::Drop) => return,
        Some(Fail::Pass) | None if path == "/identity" => {
            (200, s.identity_doc.clone().into_bytes(), None)
        }
        Some(Fail::Status(code, ra)) => {
            (code, format!("{{\"error\":\"{MARKER}\"}}").into_bytes(), ra)
        }
        Some(Fail::Body(code, b)) => (code, b, None),
        Some(Fail::Pass) | None => {
            let from = if s.ignore_after {
                -1
            } else {
                after.unwrap_or(-1)
            };
            let page: Vec<&str> = s
                .items
                .iter()
                .filter(|(k, _)| *k > from)
                .take(limit)
                .map(|(_, raw)| raw.as_str())
                .collect();
            (200, format!("[{}]", page.join(",")).into_bytes(), None)
        }
    };
    drop(s);
    let mut out = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    )
    .into_bytes();
    if let Some(ra) = retry_after {
        out.extend_from_slice(format!("retry-after: {ra}\r\n").as_bytes());
    }
    if let Some(id) = identity {
        out.extend_from_slice(format!("{HDR}: ").as_bytes());
        out.extend_from_slice(&id);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&body);
    let _ = stream.write_all(&out);
    let _ = stream.flush();
}

fn el(i: i64) -> (i64, String) {
    (
        i,
        format!(r#"{{"id":"d{i}","position":{i},"body":"doc {i}"}}"#),
    )
}

fn els(from: i64, to: i64) -> Vec<(i64, String)> {
    (from..=to).map(el).collect()
}

fn conf(d: &Double, name: &str) -> HttpApiConfig {
    HttpApiConfig {
        bearer: Some(Redacted::new(TOKEN.to_string())),
        timeout: Duration::from_secs(10),
        max_attempts: MAX_ATTEMPTS,
        backoff_base: Duration::from_millis(1),
        backoff_cap: Duration::from_millis(20),
        max_response_bytes: 64 * 1024,
        max_item_bytes: MAX_ITEM,
        max_overlap: 10,
        ..HttpApiConfig::new(name, &d.url("/items"), IdentitySource::Header(HDR.into()))
    }
}

fn source(d: &Double, name: &str) -> HttpApiSource {
    HttpApiSource::new(conf(d, name)).unwrap()
}

fn key(name: &str) -> String {
    format!("http:{name}")
}

// ---------------------------------------------------------------------------------------------------------------
// Postgres.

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

struct Env {
    pg: Scope,
    kms: Arc<Kms>,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            kms: Arc::new(Kms::new(vec![(1, [9u8; 32])]).unwrap()),
        }
    }

    fn app(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            &self.pg.name("app_rw"),
            "pw",
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn run_with(
        &self,
        src: &mut HttpApiSource,
        cfg: Config,
        hooks: &mut dyn Hooks,
    ) -> Result<Report, EtlError> {
        src.check_runner_config(&cfg).unwrap();
        let mut conn = self.app();
        Runner::new(&mut conn, self.kms.clone(), cfg).run(src, hooks)
    }

    fn run(&self, src: &mut HttpApiSource) -> Report {
        self.run_with(src, batch(10), &mut NoHooks).unwrap()
    }

    fn rows(&self, sql: &str, params: &[&str]) -> Vec<Vec<Option<String>>> {
        let p: Vec<Option<&str>> = params.iter().map(|s| Some(*s)).collect();
        self.admin().query(sql, &p).unwrap().rows
    }

    fn one(&self, sql: &str, params: &[&str]) -> Option<String> {
        self.rows(sql, params).first().and_then(|r| r[0].clone())
    }

    fn count(&self, sql: &str, params: &[&str]) -> i64 {
        self.one(sql, params).unwrap().parse().unwrap()
    }

    fn raw_count(&self, key: &str) -> i64 {
        self.count(
            "select count(*)::text from etl_raw where source_key = $1",
            &[key],
        )
    }

    fn quarantine_count(&self, key: &str) -> i64 {
        self.count(
            "select count(*)::text from etl_quarantine where source_key = $1",
            &[key],
        )
    }

    fn manifest_count(&self, key: &str) -> i64 {
        self.count(
            "select count(*)::text from etl_manifest m join etl_runs r using (run_id) where r.source_key = $1",
            &[key],
        )
    }

    fn cursor_of(&self, key: &str) -> Option<(i64, i64)> {
        self.rows(
            "select committed_pos::text, committed_tie::text from etl_journal where source_key = $1",
            &[key],
        )
        .first()
        .map(|r| {
            (
                r[0].as_deref().unwrap().parse().unwrap(),
                r[1].as_deref().unwrap().parse().unwrap(),
            )
        })
    }

    /// Item ids landed for a stream, each with how many rows it has.
    fn ids(&self, key: &str) -> Vec<(String, String, i64)> {
        self.rows(
            "select epoch, item_id, count(*)::text from etl_raw where source_key = $1 group by epoch, item_id order by epoch, item_id",
            &[key],
        )
        .into_iter()
        .map(|r| {
            (
                r[0].clone().unwrap(),
                r[1].clone().unwrap(),
                r[2].as_deref().unwrap().parse().unwrap(),
            )
        })
        .collect()
    }

    /// (status, epoch, error, end_pos, end_tie) of every run of a stream, oldest first.
    fn runs(&self, key: &str) -> Vec<RunRow> {
        self.rows(
            "select status, epoch, error, end_pos::text, end_tie::text, run_id::text from etl_runs where source_key = $1 order by started_at, run_id",
            &[key],
        )
        .into_iter()
        .map(|r| RunRow {
            status: r[0].clone().unwrap(),
            epoch: r[1].clone().unwrap(),
            error: r[2].clone(),
            end: r[3]
                .as_deref()
                .map(|p| (p.parse().unwrap(), r[4].as_deref().unwrap().parse().unwrap())),
        })
        .collect()
    }

    fn history_is_non_decreasing(&self, key: &str) -> bool {
        let pos: Vec<(i64, i64)> = self
            .rows(
                "select committed_pos::text, committed_tie::text from etl_journal_history where source_key = $1 order by id",
                &[key],
            )
            .into_iter()
            .map(|r| {
                (
                    r[0].as_deref().unwrap().parse().unwrap(),
                    r[1].as_deref().unwrap().parse().unwrap(),
                )
            })
            .collect();
        pos.windows(2).all(|w| w[0] <= w[1])
    }
}

#[derive(Debug)]
struct RunRow {
    status: String,
    epoch: String,
    error: Option<String>,
    end: Option<(i64, i64)>,
}

fn batch(n: usize) -> Config {
    Config {
        batch: n,
        ..Config::new(KEY_ID)
    }
}

/// No secret and no response body in a text the adapter or the runner produced.
fn assert_clean(text: &str) {
    assert!(!text.contains(TOKEN), "the bearer token leaked: {text}");
    assert!(!text.contains(MARKER), "a response body leaked: {text}");
}

fn every_request_is_a_get_with_the_token(d: &Double) {
    for r in d.log() {
        assert_eq!(r.method, "GET", "{r:?}");
        assert!(
            r.path == "/items" || r.path == "/identity",
            "only the list and identity endpoints: {r:?}"
        );
        assert_eq!(r.auth.as_deref(), Some(format!("Bearer {TOKEN}").as_str()));
    }
}

struct RefuseAt(u32);

impl Hooks for RefuseAt {
    fn before_commit(&mut self, batch_no: u32) -> Result<(), String> {
        if batch_no == self.0 {
            Err("simulated crash between persist and commit".into())
        } else {
            Ok(())
        }
    }
}

/// Kills the runner's own Postgres connection after the page was fetched and written, before the commit.
struct KillAt {
    admin: Connection,
    pid: String,
    at: u32,
}

impl Hooks for KillAt {
    fn before_commit(&mut self, batch_no: u32) -> Result<(), String> {
        if batch_no == self.at {
            self.admin
                .query(
                    "select pg_terminate_backend($1::int, 10000)::text",
                    &[Some(&self.pid)],
                )
                .unwrap();
        }
        Ok(())
    }
}

/// Counts of the four tables a page touches, for one stream.
fn four_tables(env: &Env, key: &str) -> (i64, i64, i64, Option<(i64, i64)>) {
    (
        env.raw_count(key),
        env.quarantine_count(key),
        env.manifest_count(key),
        env.cursor_of(key),
    )
}

// ---------------------------------------------------------------------------------------------------------------
// Full ingest.

#[test]
fn a_full_ingest_lands_every_item_once_and_reconciles() {
    let env = Env::new();
    let d = Double::new("g1", els(1, 25));
    let mut src = source(&d, "full");
    let r = env.run(&mut src);
    assert_eq!(
        (r.status, r.persisted, r.batches),
        (Status::Completed, 25, 3)
    );
    assert_eq!(env.raw_count(&key("full")), 25);
    assert_eq!(env.cursor_of(&key("full")), Some((25, 0)));
    assert_eq!(r.ended_at, Cursor::new(25, 0));
    let check = check_run(&mut env.app(), &r.run_id).unwrap();
    assert!(check.counts_add_up, "{check:?}");
    assert!(check.missing.is_empty());
    let missing = check_against_source(&mut env.app(), &mut src, "g1", Cursor::START).unwrap();
    assert!(missing.is_empty(), "{missing:?}");
    assert!(env
        .ids(&key("full"))
        .iter()
        .all(|(_, id, n)| *n == 1 && id.starts_with("g1:d")));
    every_request_is_a_get_with_the_token(&d);
}

// ---------------------------------------------------------------------------------------------------------------
// Durable before advance (ETL-P-001).

#[test]
fn durable_a_refused_commit_rolls_the_page_back_and_the_next_run_asks_again() {
    let env = Env::new();
    let k = key("refuse");
    let d = Double::new("g1", els(1, 25));
    let mut src = source(&d, "refuse");
    let err = env
        .run_with(&mut src, batch(10), &mut RefuseAt(2))
        .unwrap_err();
    assert!(matches!(err, EtlError::Aborted(_)), "{err:?}");
    assert_eq!(
        d.afters(),
        [0, 10],
        "the refused page was asked for after 10"
    );
    assert_eq!(
        four_tables(&env, &k),
        (10, 0, 1, Some((10, 0))),
        "nothing of the refused page in etl_raw, etl_quarantine, etl_manifest or etl_journal"
    );
    assert_eq!(
        env.count(
            "select count(*)::text from etl_raw where source_key = $1 and cursor_pos > 10",
            &[&k]
        ),
        0
    );
    // The same source asks again from the committed cursor: it keeps no position of its own.
    d.clear_log();
    let r = env.run(&mut src);
    assert_eq!(
        d.afters(),
        [10, 20, 25],
        "every 'after' is the committed or the last-read cursor"
    );
    assert_eq!(r.started_from, Cursor::new(10, 0));
    assert_eq!(env.raw_count(&k), 25);
    assert!(
        env.ids(&k).iter().all(|(_, _, n)| *n == 1),
        "every item exactly once"
    );
    // A fresh source built on the same journal: its first request asks after the committed position.
    d.clear_log();
    env.run(&mut source(&d, "refuse"));
    assert_eq!(d.afters(), [25]);
    every_request_is_a_get_with_the_token(&d);
}

#[test]
fn durable_a_connection_killed_between_fetch_and_commit_loses_nothing() {
    let env = Env::new();
    let k = key("kill");
    let d = Double::new("g1", els(1, 25));
    let mut src = source(&d, "kill");
    let mut conn = env.app();
    let pid = conn
        .query("select pg_backend_pid()::text", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    let mut hook = KillAt {
        admin: env.admin(),
        pid,
        at: 2,
    };
    let err = Runner::new(&mut conn, env.kms.clone(), batch(10))
        .run(&mut src, &mut hook)
        .unwrap_err();
    assert!(matches!(err, EtlError::Pg(_)), "{err:?}");
    assert_eq!(
        four_tables(&env, &k),
        (10, 0, 1, Some((10, 0))),
        "the killed transaction left nothing behind"
    );
    d.clear_log();
    let r = env.run(&mut source(&d, "kill"));
    assert_eq!(d.afters()[0], 10, "the same 'after' is asked again");
    assert_eq!(r.persisted, 15);
    assert_eq!(env.raw_count(&k), 25);
    assert!(env.ids(&k).iter().all(|(_, _, n)| *n == 1));
}

#[test]
fn durable_the_adapter_sends_only_get_to_the_list_and_identity_endpoints() {
    let env = Env::new();
    let d = Double::new("g1", els(1, 12));
    let mut src = HttpApiSource::new(HttpApiConfig {
        identity: IdentitySource::Endpoint {
            url: d.url("/identity"),
            field: "generation".into(),
        },
        ..conf(&d, "gets")
    })
    .unwrap();
    let r = env.run(&mut src);
    assert_eq!((r.epoch.as_str(), r.persisted), ("g1", 12));
    let log = d.log();
    assert!(log.iter().any(|r| r.path == "/identity"));
    every_request_is_a_get_with_the_token(&d);
}

// ---------------------------------------------------------------------------------------------------------------
// Overlap (ETL-D-005).

#[test]
fn overlap_rereads_k_items_as_duplicates_and_adds_no_rows() {
    let env = Env::new();
    let k = key("ovl");
    let d = Double::new("g1", els(1, 20));
    env.run(&mut source(&d, "ovl"));
    d.clear_log();
    let r = env
        .run_with(
            &mut source(&d, "ovl"),
            Config {
                overlap: 5,
                ..batch(10)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(
        d.afters()[0],
        15,
        "the run starts K positions behind the cursor"
    );
    assert_eq!((r.fetched, r.persisted, r.duplicates), (5, 0, 5));
    assert_eq!(env.raw_count(&k), 20, "no new rows");
    assert_eq!(env.cursor_of(&k), Some((20, 0)));
    // New items past the cursor are the only ones persisted.
    d.with(|s| s.items.extend(els(21, 22)));
    let r = env
        .run_with(
            &mut source(&d, "ovl"),
            Config {
                overlap: 5,
                ..batch(10)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!((r.persisted, r.duplicates), (2, 5));
    assert_eq!(env.raw_count(&k), 22);
    assert!(env.history_is_non_decreasing(&k));
}

#[test]
fn overlap_a_late_item_inside_the_window_lands_exactly_once() {
    let env = Env::new();
    let k = key("late");
    let mut items = els(1, 10);
    items.retain(|(at, _)| *at != 8);
    let d = Double::new("g1", items);
    env.run(&mut source(&d, "late"));
    assert_eq!(env.raw_count(&k), 9);
    d.with(|s| {
        s.items.insert(7, el(8));
    });
    let ovl = || Config {
        overlap: 5,
        ..batch(10)
    };
    let r = env
        .run_with(&mut source(&d, "late"), ovl(), &mut NoHooks)
        .unwrap();
    assert_eq!((r.persisted, r.duplicates), (1, 4), "the late item lands");
    let r = env
        .run_with(&mut source(&d, "late"), ovl(), &mut NoHooks)
        .unwrap();
    assert_eq!((r.persisted, r.duplicates), (0, 5), "and only once");
    assert_eq!(env.raw_count(&k), 10);
    assert_eq!(env.cursor_of(&k), Some((10, 0)));
    assert!(env.history_is_non_decreasing(&k));
}

#[test]
fn overlap_equal_to_max_overlap_runs_and_more_is_refused() {
    let env = Env::new();
    let d = Double::new("g1", els(1, 30));
    let mut src = source(&d, "maxovl");
    env.run(&mut src);
    d.clear_log();
    let at_max = Config {
        overlap: 10,
        ..batch(10)
    };
    let r = env.run_with(&mut src, at_max, &mut NoHooks).unwrap();
    assert_eq!(d.afters()[0], 20);
    assert_eq!((r.persisted, r.duplicates), (0, 10));
    assert!(src
        .check_runner_config(&Config {
            overlap: 11,
            ..batch(10)
        })
        .is_err());
}

#[test]
fn overlap_a_quarantined_item_inside_the_window_is_counted_once() {
    let env = Env::new();
    let k = key("ovlbad");
    let mut items = els(1, 10);
    items[7] = (8, r#"{"position":8,"body":"no id"}"#.to_string());
    let d = Double::new("g1", items);
    let r = env.run(&mut source(&d, "ovlbad"));
    assert_eq!((r.persisted, r.quarantined), (9, 1));
    let r = env
        .run_with(
            &mut source(&d, "ovlbad"),
            Config {
                overlap: 5,
                ..batch(10)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!((r.persisted, r.quarantined, r.duplicates), (0, 0, 5));
    let q = quarantined(&mut env.app(), &k).unwrap();
    assert_eq!(q.len(), 1, "{q:?}");
    assert_eq!(q[0].item_id, "g1:pos8");
}

// ---------------------------------------------------------------------------------------------------------------
// Epochs (ETL-P-004).

#[test]
fn epoch_a_new_identity_between_runs_opens_a_new_epoch_and_rereads_from_start() {
    let env = Env::new();
    let k = key("roll");
    let d = Double::new("g1", els(1, 5));
    env.run(&mut source(&d, "roll"));
    // The API was reset: a new identity, and its ids start again at d1.
    d.with(|s| {
        s.identity = Some(b"g2".to_vec());
        s.items = els(1, 3);
    });
    d.clear_log();
    let r = env.run(&mut source(&d, "roll"));
    assert!(r.epoch_rolled_over);
    assert_eq!(r.epoch, "g2");
    assert_eq!(d.afters()[0], 0, "re-read from START");
    assert_eq!(
        r.persisted, 3,
        "a repeated api id under a new identity is a new item"
    );
    assert_eq!(r.duplicates, 0);
    assert_eq!(item_id("g2", "d1"), "g2:d1");
    let ids = env.ids(&k);
    assert_eq!(
        ids.iter().filter(|(e, _, _)| e == "g1").count(),
        5,
        "old rows kept"
    );
    assert_eq!(ids.iter().filter(|(e, _, _)| e == "g2").count(), 3);
    assert!(ids
        .iter()
        .all(|(e, id, _)| id.starts_with(&format!("{e}:"))));
    assert_eq!(
        env.count(
            "select count(*)::text from etl_epochs where source_key = $1 and closed_at is not null and epoch = 'g1'",
            &[&k]
        ),
        1
    );
}

#[test]
fn epoch_an_identity_change_mid_run_fails_and_commits_nothing_from_the_new_stream() {
    let env = Env::new();
    let k = key("midrun");
    let d = Double::new("g1", els(1, 30));
    let fresh: Vec<(i64, String)> = (1..=5)
        .map(|i| {
            (
                i,
                format!(r#"{{"id":"n{i}","position":{i},"body":"new {i}"}}"#),
            )
        })
        .collect();
    d.with(|s| s.switch = Some((3, b"g2".to_vec(), fresh)));
    let err = env
        .run_with(&mut source(&d, "midrun"), batch(10), &mut NoHooks)
        .unwrap_err();
    assert!(
        matches!(err, EtlError::Source(SourceError::Contract(_))),
        "{err:?}"
    );
    let runs = env.runs(&k);
    assert_eq!(runs.last().unwrap().status, "failed");
    assert_eq!(env.raw_count(&k), 20, "two pages of the old stream");
    assert_eq!(
        env.count(
            "select count(*)::text from etl_raw where source_key = $1 and epoch = 'g1' and item_id not like 'g1:d%'",
            &[&k]
        ),
        0,
        "no item of the new stream under the old epoch"
    );
    d.clear_log();
    let r = env.run(&mut source(&d, "midrun"));
    assert!(r.epoch_rolled_over);
    assert_eq!((r.epoch.as_str(), r.persisted), ("g2", 5));
    assert_eq!(d.afters()[0], 0);
    assert_eq!(
        env.count(
            "select count(*)::text from etl_epochs where source_key = $1",
            &[&k]
        ),
        2
    );
    assert_eq!(
        env.one(
            "select (closed_at is not null)::text from etl_epochs where source_key = $1 and epoch = 'g1'",
            &[&k]
        )
        .as_deref(),
        Some("true")
    );
    assert_eq!(
        env.count(
            "select count(*)::text from etl_raw where source_key = $1 and epoch = 'g1'",
            &[&k]
        ),
        20,
        "old rows kept"
    );
}

#[test]
fn epoch_an_absent_empty_or_binary_identity_fails_before_anything_moves() {
    let env = Env::new();
    for (name, value) in [
        ("absent", None),
        ("empty", Some(b"".to_vec())),
        ("binary", Some(b"\xff\xfe".to_vec())),
    ] {
        let d = Double::new("g1", els(1, 3));
        d.with(|s| s.identity = value);
        let err = env
            .run_with(&mut source(&d, name), batch(10), &mut NoHooks)
            .unwrap_err();
        assert!(
            matches!(err, EtlError::Source(SourceError::Unavailable(_))),
            "{name}: {err:?}"
        );
        let runs = env.runs(&key(name));
        assert_eq!(runs.len(), 1);
        assert_eq!(
            (runs[0].status.as_str(), runs[0].epoch.as_str()),
            ("failed", "")
        );
        assert_eq!(
            env.cursor_of(&key(name)),
            None,
            "{name}: the journal is untouched"
        );
        assert_eq!(env.raw_count(&key(name)), 0);
    }
}

#[test]
fn epoch_a_fixed_label_is_the_epoch_when_the_api_has_none() {
    let env = Env::new();
    let d = Double::new("ignored", els(1, 4));
    let mut src = HttpApiSource::new(HttpApiConfig {
        identity: IdentitySource::Fixed("static-v1".into()),
        ..conf(&d, "fixed")
    })
    .unwrap();
    let r = env.run(&mut src);
    assert_eq!((r.epoch.as_str(), r.persisted), ("static-v1", 4));
    assert!(env
        .ids(&key("fixed"))
        .iter()
        .all(|(_, id, _)| id.starts_with("static-v1:")));
    assert!(
        d.log().iter().all(|r| r.after.is_some()),
        "no identity probe"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Retry.

#[test]
fn retries_within_the_bound_complete_with_nothing_lost_or_duplicated() {
    let env = Env::new();
    let k = key("retry");
    let d = Double::new("g1", els(1, 25));
    d.with(|s| {
        s.script = VecDeque::from([
            Fail::Status(503, None),
            Fail::Status(429, Some("30")),
            Fail::Pass,
            Fail::Drop,
        ]);
    });
    let started = Instant::now();
    let r = env.run(&mut source(&d, "retry"));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "a Retry-After of 30s is capped by backoff_cap"
    );
    assert_eq!(
        (r.status, r.persisted, r.duplicates),
        (Status::Completed, 25, 0)
    );
    assert_eq!(env.raw_count(&k), 25);
    assert!(env.ids(&k).iter().all(|(_, _, n)| *n == 1));
    let afters = d.afters();
    for a in [0, 10, 20, 25] {
        let n = afters.iter().filter(|x| **x == a).count();
        assert!(
            n >= 1 && n <= MAX_ATTEMPTS as usize,
            "after {a}: {n} requests"
        );
    }
    assert_eq!(afters.iter().filter(|x| **x == 0).count(), 3);
    assert_eq!(
        afters.iter().filter(|x| **x == 10).count(),
        2,
        "the dropped connection was retried"
    );
}

#[test]
fn retries_survive_a_dropped_connection() {
    let env = Env::new();
    let d = Double::new("g1", els(1, 15));
    d.with(|s| s.script = VecDeque::from([Fail::Drop, Fail::Status(502, None)]));
    let r = env.run(&mut source(&d, "drop"));
    assert_eq!((r.persisted, r.duplicates), (15, 0));
    assert_eq!(d.afters().iter().filter(|x| **x == 0).count(), 3);
}

#[test]
fn retries_past_the_bound_fail_without_moving_the_cursor() {
    let env = Env::new();
    let k = key("bound");
    let d = Double::new("g1", els(1, 10));
    env.run(&mut source(&d, "bound"));
    d.with(|s| {
        s.items.extend(els(11, 20));
        s.always = Some(Fail::Status(503, Some("1")));
    });
    d.clear_log();
    let err = env
        .run_with(&mut source(&d, "bound"), batch(10), &mut NoHooks)
        .unwrap_err();
    match &err {
        EtlError::Source(SourceError::Unavailable(m)) => {
            assert!(m.contains("retry bound"), "{m}");
            assert_clean(m);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        d.afters(),
        vec![10; MAX_ATTEMPTS as usize],
        "at most max_attempts requests for the page"
    );
    assert_eq!(env.cursor_of(&k), Some((10, 0)));
    assert_eq!(env.raw_count(&k), 10);
    let last = env.runs(&k).pop().unwrap();
    assert_eq!(last.status, "failed");
    assert_clean(last.error.as_deref().unwrap());
}

// ---------------------------------------------------------------------------------------------------------------
// Whole-page failures and the quarantine ledger (ETL-D-006).

#[test]
fn quarantine_whole_page_failures_fail_once_and_leave_no_rows() {
    let env = Env::new();
    let huge = format!("[{}]", vec![el(1).1; 4000].join(","));
    let cases: Vec<(&str, Fail, &str)> = vec![
        ("s400", Fail::Status(400, None), "HTTP 400"),
        ("s401", Fail::Status(401, None), "HTTP 401"),
        ("s404", Fail::Status(404, None), "HTTP 404"),
        (
            "notjson",
            Fail::Body(200, format!("not json {MARKER}").into_bytes()),
            "not a JSON array",
        ),
        (
            "object",
            Fail::Body(200, format!("{{\"items\":\"{MARKER}\"}}").into_bytes()),
            "not a JSON array",
        ),
        (
            "huge",
            Fail::Body(200, huge.into_bytes()),
            "max_response_bytes",
        ),
    ];
    for (name, fail, cause) in cases {
        let k = key(name);
        let d = Double::new("g1", els(1, 5));
        d.with(|s| s.always = Some(fail));
        let err = env
            .run_with(&mut source(&d, name), batch(10), &mut NoHooks)
            .unwrap_err();
        let EtlError::Source(SourceError::Unavailable(m)) = &err else {
            panic!("{name}: {err:?}");
        };
        assert!(m.contains(cause), "{name}: {m}");
        assert_clean(m);
        assert_eq!(d.afters(), [0], "{name}: no retry");
        assert_eq!(
            env.quarantine_count(&k),
            0,
            "{name}: a page fault is never a poison item"
        );
        assert_eq!(env.raw_count(&k), 0);
        assert_eq!(
            env.cursor_of(&k),
            Some((0, 0)),
            "{name}: no cursor movement"
        );
        let run = env.runs(&k).pop().unwrap();
        assert_eq!(run.status, "failed");
        let e = run.error.unwrap();
        assert!(e.contains(cause), "{name}: {e}");
        assert_clean(&e);
    }
}

fn poisoned() -> Vec<(i64, String)> {
    let mut items = els(1, 8);
    items[2] = (3, r#"{"position":3,"body":"no id"}"#.into());
    items[4] = (
        5,
        r#"{"id":"d5","position":"x","body":"bad position"}"#.into(),
    );
    items[6] = (
        7,
        format!(r#"{{"id":"d7","position":7,"body":"{}"}}"#, "x".repeat(300)),
    );
    items
}

#[test]
fn quarantine_bad_elements_are_recorded_and_passed_under_the_quarantine_policy() {
    let env = Env::new();
    let k = key("poison");
    let items = poisoned();
    let d = Double::new("g1", items.clone());
    let r = env.run(&mut source(&d, "poison"));
    assert_eq!(
        Config::new(KEY_ID).poison,
        PoisonPolicy::Quarantine,
        "the default"
    );
    assert_eq!(r.status, Status::Completed);
    assert_eq!((r.persisted, r.quarantined), (5, 3));
    assert_eq!(
        env.cursor_of(&k),
        Some((8, 0)),
        "the cursor passed the bad items"
    );
    let q = quarantined(&mut env.app(), &k).unwrap();
    let got: Vec<(&str, Cursor)> = q.iter().map(|q| (q.item_id.as_str(), q.cursor)).collect();
    assert_eq!(
        got,
        [
            ("g1:pos3", Cursor::new(3, 0)),
            ("g1:d5", Cursor::new(4, 1)),
            ("g1:d7", Cursor::new(7, 0)),
        ],
        "a missing position is placed just after the previous item, never invented"
    );
    for (row, needle) in q.iter().zip(["\"id\"", "\"position\"", "max_item_bytes"]) {
        assert!(row.reason.contains(needle), "{row:?}");
        assert_clean(&row.reason);
    }
    let run_ids = env.rows(
        "select distinct run_id::text from etl_quarantine where source_key = $1",
        &[&k],
    );
    assert_eq!(run_ids, vec![vec![Some(r.run_id.clone())]]);
    for (row, (_, raw)) in q.iter().zip([&items[2], &items[4], &items[6]]) {
        let got = quarantined_raw(&mut env.app(), &env.kms, KEY_ID, &k, "g1", &row.item_id)
            .unwrap()
            .unwrap();
        let want = &raw.as_bytes()[..raw.len().min(MAX_ITEM)];
        assert_eq!(got, want, "{}", row.item_id);
        assert!(!String::from_utf8_lossy(&got).contains(TOKEN));
    }
    let check = check_run(&mut env.app(), &r.run_id).unwrap();
    assert!(check.counts_add_up);
}

#[test]
fn quarantine_the_halt_policy_stops_before_the_bad_item_and_a_fixed_api_lands_it() {
    let env = Env::new();
    let k = key("halt");
    let d = Double::new("g1", poisoned());
    let halt = || Config {
        poison: PoisonPolicy::Halt,
        ..batch(10)
    };
    let r = env
        .run_with(&mut source(&d, "halt"), halt(), &mut NoHooks)
        .unwrap();
    assert_eq!(r.status, Status::Halted);
    let why = r.halt_reason.clone().unwrap();
    assert!(why.contains("g1:pos3") && why.contains("\"id\""), "{why}");
    assert_eq!(env.quarantine_count(&k), 0, "no quarantine row under Halt");
    assert_eq!(
        env.cursor_of(&k),
        Some((2, 0)),
        "the cursor stays before the bad item"
    );
    assert_eq!(env.runs(&k).pop().unwrap().status, "halted");
    // The API is fixed.
    d.with(|s| s.items = els(1, 8));
    let r = env
        .run_with(&mut source(&d, "halt"), halt(), &mut NoHooks)
        .unwrap();
    assert_eq!((r.status, r.persisted), (Status::Completed, 6));
    assert_eq!(env.raw_count(&k), 8);
    assert!(env.ids(&k).iter().any(|(_, id, _)| id == "g1:d3"));
}

// ---------------------------------------------------------------------------------------------------------------
// Contract violations.

#[test]
fn contract_violations_fail_the_run_and_commit_nothing() {
    let env = Env::new();
    let cases: Vec<(&str, Vec<(i64, String)>)> = vec![
        ("outoforder", vec![el(1), el(3), el(2)]),
        (
            "repeat",
            vec![
                el(1),
                el(2),
                (2, r#"{"id":"d2b","position":2}"#.to_string()),
            ],
        ),
    ];
    for (name, items) in cases {
        let k = key(name);
        let d = Double::new("g1", items);
        let err = env
            .run_with(&mut source(&d, name), batch(10), &mut NoHooks)
            .unwrap_err();
        assert!(
            matches!(err, EtlError::Source(SourceError::Contract(_))),
            "{name}: {err:?}"
        );
        assert_eq!(env.raw_count(&k), 0, "{name}");
        assert_eq!(env.cursor_of(&k), Some((0, 0)));
    }
    // An API that ignores 'after' returns items at or before it.
    let k = key("ignores");
    let d = Double::new("g1", els(1, 5));
    env.run(&mut source(&d, "ignores"));
    d.with(|s| {
        s.ignore_after = true;
        s.items.extend(els(6, 7));
    });
    let err = env
        .run_with(&mut source(&d, "ignores"), batch(10), &mut NoHooks)
        .unwrap_err();
    assert!(
        matches!(err, EtlError::Source(SourceError::Contract(_))),
        "{err:?}"
    );
    assert_eq!(env.raw_count(&k), 5);
    assert_eq!(env.cursor_of(&k), Some((5, 0)));
}

// ---------------------------------------------------------------------------------------------------------------
// A token provider: a 401 to a stale token refreshes once (melt-http-client-credentials-token).

/// A provider whose token changes on each `invalidate()`.
#[derive(Default)]
struct Rotating {
    generation: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for Rotating {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rotating")
    }
}

impl melt_http::TokenProvider for Rotating {
    fn token(&self) -> melt_http::TokenFuture<'_> {
        let g = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { Ok(melt_http::AccessToken::new(format!("{TOKEN}-{g}"))) })
    }

    fn invalidate(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn with_provider(d: &Double, name: &str, p: Arc<Rotating>) -> HttpApiSource {
    HttpApiSource::new(HttpApiConfig {
        bearer: None,
        token_provider: Some(p),
        ..conf(d, name)
    })
    .unwrap()
}

#[test]
fn token_a_stale_token_refreshes_once_and_the_page_lands() {
    let env = Env::new();
    let k = key("tokstale");
    let d = Double::new("g1", els(1, 10));
    d.with(|s| s.script.push_back(Fail::Status(401, None)));
    let p = Arc::new(Rotating::default());
    let r = env.run(&mut with_provider(&d, "tokstale", p.clone()));
    assert_eq!((r.status, r.persisted), (Status::Completed, 10));
    assert_eq!(env.raw_count(&k), 10);
    assert_eq!(env.cursor_of(&k), Some((10, 0)));
    assert_eq!(p.generation.load(std::sync::atomic::Ordering::SeqCst), 1);
    let first_page: Vec<_> = d
        .log()
        .into_iter()
        .filter(|r| r.after == Some(0))
        .map(|r| r.auth)
        .collect();
    assert_eq!(
        first_page,
        [
            Some(format!("Bearer {TOKEN}-0")),
            Some(format!("Bearer {TOKEN}-1"))
        ]
    );
}

#[test]
fn token_an_api_that_always_answers_401_fails_after_one_retry_and_commits_nothing() {
    let env = Env::new();
    let k = key("tok401");
    let d = Double::new("g1", els(1, 10));
    env.run(&mut source(&d, "tok401"));
    d.with(|s| {
        s.items.extend(els(11, 20));
        s.always = Some(Fail::Status(401, None));
    });
    d.clear_log();
    let p = Arc::new(Rotating::default());
    let err = env
        .run_with(
            &mut with_provider(&d, "tok401", p.clone()),
            batch(10),
            &mut NoHooks,
        )
        .unwrap_err();
    match &err {
        EtlError::Source(SourceError::Unavailable(m)) => {
            assert!(m.contains("401"), "{m}");
            assert_clean(m);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        d.afters(),
        vec![10, 10],
        "the first try and exactly one retry"
    );
    assert_eq!(p.generation.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(env.cursor_of(&k), Some((10, 0)), "the cursor did not move");
    assert_eq!(env.raw_count(&k), 10, "nothing of the failed page landed");
    let last = env.runs(&k).pop().unwrap();
    assert_eq!(last.status, "failed");
    assert_clean(last.error.as_deref().unwrap());
}

// ---------------------------------------------------------------------------------------------------------------
// Token redaction.

#[test]
fn the_bearer_token_never_appears_in_debug_errors_or_the_ledger() {
    let env = Env::new();
    let d = Double::new("g1", els(1, 3));
    let src = source(&d, "token");
    assert!(!format!("{src:?}").contains(TOKEN));
    for (name, fail) in [
        ("tok503", Fail::Status(503, None)),
        ("tok401", Fail::Status(401, None)),
        ("tokdrop", Fail::Drop),
    ] {
        let d = Double::new("g1", els(1, 3));
        d.with(|s| s.always = Some(fail));
        let err = env
            .run_with(&mut source(&d, name), batch(10), &mut NoHooks)
            .unwrap_err();
        assert_clean(&err.to_string());
        assert_clean(&format!("{err:?}"));
        assert_clean(&env.runs(&key(name)).pop().unwrap().error.unwrap());
        assert!(d
            .log()
            .iter()
            .all(|r| r.auth.as_deref() == Some(&format!("Bearer {TOKEN}")[..])));
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The run ledger (ETL-D-002).

#[test]
fn run_ledger_a_completed_run_fills_every_column() {
    let env = Env::new();
    let k = key("ledger");
    let d = Double::new("g1", els(1, 10));
    let mut src = source(&d, "ledger");
    env.run(&mut src);
    d.with(|s| s.items.extend(els(11, 20)));
    let r = env
        .run_with(
            &mut src,
            Config {
                overlap: 3,
                ..batch(10)
            },
            &mut NoHooks,
        )
        .unwrap();
    let row = &env.rows(
        "select run_id::text, source_key, epoch, start_pos::text, start_tie::text, end_pos::text, end_tie::text,
                expected::text, (persisted + duplicates + quarantined)::text, status, (ended_at is not null)::text, error
         from etl_runs where run_id = $1::uuid",
        &[&r.run_id],
    )[0];
    let s = |i: usize| row[i].clone();
    assert_eq!(s(0).as_deref(), Some(r.run_id.as_str()));
    assert_eq!(s(1), Some(src.key()));
    assert_eq!(src.key(), k);
    assert_eq!(s(2), Some(src.identity().unwrap()));
    assert_eq!(
        (s(3).as_deref(), s(4).as_deref()),
        (Some("10"), Some("0")),
        "the committed cursor before the run, not the overlap start"
    );
    assert_eq!((s(5).as_deref(), s(6).as_deref()), (Some("20"), Some("0")));
    assert_eq!(s(7), Some(r.fetched.to_string()));
    assert_eq!(r.fetched, 13);
    assert_eq!(s(8), s(7));
    assert_eq!(s(9).as_deref(), Some("completed"));
    assert_eq!(s(10).as_deref(), Some("true"));
    assert_eq!(s(11), None);
}

#[test]
fn run_ledger_failed_halted_and_budget_runs_each_leave_a_row() {
    let env = Env::new();
    // Retry bound spent.
    let d = Double::new("g1", els(1, 5));
    d.with(|s| s.always = Some(Fail::Status(503, None)));
    assert!(env
        .run_with(&mut source(&d, "lbound"), batch(10), &mut NoHooks)
        .is_err());
    // Contract, after one batch that did commit.
    let d = Double::new("g1", vec![el(1), el(2), el(3), el(5), el(4)]);
    assert!(env
        .run_with(&mut source(&d, "lcontract"), batch(3), &mut NoHooks)
        .is_err());
    // A status that is not retried.
    let d = Double::new("g1", els(1, 5));
    d.with(|s| s.always = Some(Fail::Status(404, None)));
    assert!(env
        .run_with(&mut source(&d, "l404"), batch(10), &mut NoHooks)
        .is_err());
    for (name, cause, end) in [
        ("lbound", "retry bound", (0, 0)),
        ("lcontract", "contract", (3, 0)),
        ("l404", "HTTP 404", (0, 0)),
    ] {
        let runs = env.runs(&key(name));
        assert_eq!(runs.len(), 1, "{name}");
        let run = &runs[0];
        assert_eq!(run.status, "failed", "{name}");
        let e = run.error.clone().unwrap();
        assert!(e.contains(cause), "{name}: {e}");
        assert_clean(&e);
        assert!(
            run.end.is_none() || run.end == Some(end),
            "{name}: end {:?} is the last commit",
            run.end
        );
        assert_eq!(env.cursor_of(&key(name)), Some(end));
    }
    // Halted.
    let d = Double::new("g1", poisoned());
    let r = env
        .run_with(
            &mut source(&d, "lhalt"),
            Config {
                poison: PoisonPolicy::Halt,
                ..batch(10)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(r.status, Status::Halted);
    assert_eq!(env.runs(&key("lhalt"))[0].status, "halted");
    // Budget.
    let d = Double::new("g1", els(1, 20));
    let r = env
        .run_with(
            &mut source(&d, "lbudget"),
            Config {
                budget: Budget {
                    max_items: Some(5),
                    ..Budget::default()
                },
                ..batch(5)
            },
            &mut NoHooks,
        )
        .unwrap();
    assert_eq!(r.status, Status::Budget);
    assert_eq!(env.runs(&key("lbudget"))[0].status, "budget");
}

#[test]
fn run_ledger_retries_inside_a_call_make_one_run_row() {
    let env = Env::new();
    let k = key("onerow");
    let d = Double::new("g1", els(1, 25));
    d.with(|s| s.script = VecDeque::from([Fail::Status(503, None), Fail::Status(503, None)]));
    let r = env.run(&mut source(&d, "onerow"));
    assert_eq!(r.persisted, 25);
    assert_eq!(d.afters().iter().filter(|a| **a == 0).count(), 3);
    assert_eq!(env.runs(&k).len(), 1, "one etl_runs row for the run");
    assert_eq!(
        env.count(
            "select count(*)::text from etl_manifest where run_id = $1::uuid",
            &[&r.run_id]
        ),
        i64::from(r.batches)
    );
}
