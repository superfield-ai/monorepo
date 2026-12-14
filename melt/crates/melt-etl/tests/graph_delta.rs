//! The Microsoft Graph drive delta source through `Runner::run_tokens` into real Postgres, against a local fake Graph
//! drive on 127.0.0.1. No test contacts a Microsoft endpoint.
//!
//! The fake models one drive: items with a version each, a change log, full rounds paged by `@odata.nextLink`, and
//! delta rounds from an `@odata.deltaLink` that return the latest state of each item changed since the link. It can
//! answer 410 Gone to a token, run a failure script, and demand one bearer token. Every request is logged, with its
//! `Prefer` header. In sharing-gated mode it acts like a SharePoint library granted by list or by item: a delta request
//! whose `Prefer` does not name both `deltashowsharingchanges` and `hierarchicalsharing` gets the drive root element
//! alone on each page. It also answers the drive root item and an item's `/content`.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_etl::graph::{item_id, GraphDeltaConfig, GraphDeltaSource, GRAPH_DELTA_PREFER};
use melt_etl::reconcile::{check_run, read_payload};
use melt_etl::runner::{advance_token, token_epoch};
use melt_etl::store::apply;
use melt_etl::{
    Budget, Config, EtlError, Hooks, ItemBody, NoHooks, PoisonPolicy, SourceError, Status,
    TokenReport,
};
use melt_http::{AccessToken, StaticToken, TokenFuture, TokenProvider};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const KEY_ID: &str = "etl-raw";
const BEARER: &str = "tok-GRAPH-SECRET-51d";
const DRIVE: &str = "b!drv";
const ROOT: &str = "ROOT01";

// ---------------------------------------------------------------------------------------------------------------
// The fake Graph drive.

#[derive(Clone, Debug)]
struct Req {
    method: String,
    target: String,
    auth: Option<String>,
    prefer: Option<String>,
}

#[derive(Default)]
struct Drive {
    /// id -> (version, deleted)
    items: BTreeMap<String, (u32, bool)>,
    /// The item changed at each log position.
    log: Vec<String>,
    page: usize,
    /// Items served with no cTag and no eTag.
    untagged: HashSet<String>,
    /// Tokens answered 410 Gone.
    gone: HashSet<String>,
    /// Failures for the next requests, one each: (status, Retry-After).
    script: VecDeque<(u16, Option<&'static str>)>,
    /// The one `Authorization` value accepted. `None` accepts any.
    valid: Option<String>,
    /// Without a `Prefer` naming both sharing preferences, each delta page holds only the drive root element.
    sharing_gated: bool,
    reqs: Vec<Req>,
}

impl Drive {
    fn add(&mut self, id: &str) {
        self.items.insert(id.into(), (1, false));
        self.log.push(id.into());
    }
    fn change(&mut self, id: &str) {
        self.items.get_mut(id).unwrap().0 += 1;
        self.log.push(id.into());
    }
    fn delete(&mut self, id: &str) {
        self.items.get_mut(id).unwrap().1 = true;
        self.log.push(id.into());
    }
    /// A change Graph reports again with the same tags.
    fn touch(&mut self, id: &str) {
        self.log.push(id.into());
    }

    /// The drive root item, as `GET /drives/{id}/root` and a gated delta page answer it.
    fn root_element(&self) -> String {
        format!(
            r#"{{"id":"{ROOT}","name":"root","root":{{}},"folder":{{}},"cTag":"c{ROOT}","eTag":"e{ROOT}"}}"#
        )
    }

    fn element(&self, id: &str) -> String {
        let (v, deleted) = self.items[id];
        if deleted {
            format!(
                r#"{{"id":"{id}","deleted":{{"state":"deleted"}},"parentReference":{{"driveId":"{DRIVE}"}}}}"#
            )
        } else if self.untagged.contains(id) {
            format!(r#"{{"id":"{id}","name":"{id}.txt"}}"#)
        } else {
            format!(
                r#"{{"id":"{id}","name":"{id}.txt","cTag":"c{id}{v}","eTag":"e{id}{v}","file":{{}}}}"#
            )
        }
    }
}

struct Graph {
    addr: SocketAddr,
    st: Arc<Mutex<Drive>>,
}

impl Graph {
    fn new(ids: &[&str], page: usize) -> Graph {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut d = Drive {
            page,
            ..Drive::default()
        };
        for id in ids {
            d.add(id);
        }
        let st = Arc::new(Mutex::new(d));
        let shared = st.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = shared.clone();
                std::thread::spawn(move || serve(stream, &st));
            }
        });
        Graph { addr, st }
    }

    fn base(&self) -> String {
        format!("http://{}/v1.0", self.addr)
    }

    fn with<R>(&self, f: impl FnOnce(&mut Drive) -> R) -> R {
        f(&mut self.st.lock().unwrap())
    }

    fn reqs(&self) -> Vec<Req> {
        self.with(|d| d.reqs.clone())
    }

    fn tokens(&self) -> Vec<Option<String>> {
        self.reqs()
            .iter()
            .map(|r| r.target.split_once("token=").map(|(_, t)| t.to_string()))
            .collect()
    }

    fn link(&self, token: &str) -> String {
        format!("{}/drives/{DRIVE}/root/delta?token={token}", self.base())
    }
}

/// A page of `ids` from `offset`, with a nextLink token from `more(next offset)` or the deltaLink `end`. A `gated`
/// page keeps the links but holds only the drive root element.
fn page_of(
    d: &Drive,
    base: &str,
    ids: &[String],
    offset: usize,
    more: impl Fn(usize) -> String,
    end: String,
    gated: bool,
) -> String {
    let chunk: Vec<String> = if gated {
        vec![d.root_element()]
    } else {
        ids.iter()
            .skip(offset)
            .take(d.page)
            .map(|id| d.element(id))
            .collect()
    };
    let next = offset + d.page;
    let (name, token) = if next < ids.len() {
        ("@odata.nextLink", more(next))
    } else {
        ("@odata.deltaLink", end)
    };
    format!(
        r#"{{"@odata.context":"x","value":[{}],"{name}":"{base}/drives/{DRIVE}/root/delta?token={token}"}}"#,
        chunk.join(",")
    )
}

/// Whether a `Prefer` header names both sharing preferences, the way Graph reads it.
fn names_sharing(prefer: Option<&str>) -> bool {
    let p = prefer.unwrap_or("").to_ascii_lowercase();
    let names = |want: &str| p.split([',', ';']).any(|t| t.trim() == want);
    names("deltashowsharingchanges") && names("hierarchicalsharing")
}

fn respond(
    d: &mut Drive,
    base: &str,
    path: &str,
    token: Option<&str>,
    prefer: Option<&str>,
) -> (u16, Option<&'static str>, String) {
    if let Some((code, ra)) = d.script.pop_front() {
        return (code, ra, r#"{"error":{"code":"throttled"}}"#.into());
    }
    if path == format!("/v1.0/drives/{DRIVE}/root") {
        return (200, None, d.root_element());
    }
    if let Some(item) = path
        .strip_prefix(&format!("/v1.0/drives/{DRIVE}/items/"))
        .and_then(|r| r.strip_suffix("/content"))
    {
        return (200, None, format!("the bytes of {item}"));
    }
    let gated = d.sharing_gated && !names_sharing(prefer);
    if let Some(t) = token {
        if d.gone.contains(t) {
            return (410, None, r#"{"error":{"code":"resyncRequired"}}"#.into());
        }
    }
    let token = token.unwrap_or("F0.x");
    let (kind, rest) = token.split_at(1);
    match kind {
        "F" => {
            // A full round: the drive's live items. `rest` is `<offset>.<log length at the round's start>`.
            let (off, len) = rest.split_once('.').unwrap();
            let len = if len == "x" {
                d.log.len().to_string()
            } else {
                len.to_string()
            };
            let ids: Vec<String> = d
                .items
                .iter()
                .filter(|(_, (_, del))| !del)
                .map(|(k, _)| k.clone())
                .collect();
            let body = page_of(
                d,
                base,
                &ids,
                off.parse().unwrap(),
                |n| format!("F{n}.{len}"),
                format!("L{len}"),
                gated,
            );
            (200, None, body)
        }
        "L" | "C" => {
            // Changes after log position `from`: the latest state of each item changed since.
            let (from, off) = match rest.split_once('.') {
                Some((f, o)) => (f.parse::<usize>().unwrap(), o.parse::<usize>().unwrap()),
                None => (rest.parse::<usize>().unwrap(), 0),
            };
            let ids: Vec<String> = d.log[from..]
                .iter()
                .cloned()
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect();
            let end = format!("L{}", d.log.len());
            let body = page_of(d, base, &ids, off, |n| format!("C{from}.{n}"), end, gated);
            (200, None, body)
        }
        _ => (400, None, "{}".into()),
    }
}

fn serve(mut stream: TcpStream, st: &Mutex<Drive>) {
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&head).to_string();
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let target = first.next().unwrap_or("").to_string();
    let mut host = String::new();
    let mut auth = None;
    let mut prefer = None;
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        if k.eq_ignore_ascii_case("authorization") {
            auth = Some(v.trim().to_string());
        }
        if k.eq_ignore_ascii_case("prefer") {
            prefer = Some(v.trim().to_string());
        }
        if k.eq_ignore_ascii_case("host") {
            host = v.trim().to_string();
        }
    }
    let base = format!("http://{host}/v1.0");
    let token = target.split_once("token=").map(|(_, t)| t.to_string());
    let path = target.split('?').next().unwrap_or("").to_string();
    let mut d = st.lock().unwrap();
    d.reqs.push(Req {
        method,
        target: target.clone(),
        auth: auth.clone(),
        prefer: prefer.clone(),
    });
    let (status, ra, body) = if d.valid.is_some() && d.valid != auth {
        (401, None, "{}".to_string())
    } else {
        respond(&mut d, &base, &path, token.as_deref(), prefer.as_deref())
    };
    drop(d);
    let mut out = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    if let Some(ra) = ra {
        out.push_str(&format!("retry-after: {ra}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(&body);
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

/// A provider whose token changes on each `invalidate()`.
#[derive(Default)]
struct Rotating {
    generation: AtomicUsize,
    invalidated: AtomicUsize,
}

impl std::fmt::Debug for Rotating {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rotating")
    }
}

impl TokenProvider for Rotating {
    fn token(&self) -> TokenFuture<'_> {
        let t = format!("{BEARER}-{}", self.generation.load(Ordering::SeqCst) + 1);
        Box::pin(async move { Ok(AccessToken::new(t)) })
    }
    fn invalidate(&self) {
        self.invalidated.fetch_add(1, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

fn conf(g: &Graph, name: &str, provider: Arc<dyn TokenProvider>) -> GraphDeltaConfig {
    GraphDeltaConfig {
        timeout: Duration::from_secs(10),
        max_attempts: 3,
        backoff_base: Duration::from_millis(1),
        backoff_cap: Duration::from_millis(20),
        max_response_bytes: 64 * 1024,
        max_item_bytes: 1024,
        ..GraphDeltaConfig::new(name, &g.base(), DRIVE, provider)
    }
}

fn source(g: &Graph, name: &str) -> GraphDeltaSource {
    GraphDeltaSource::new(conf(
        g,
        name,
        Arc::new(StaticToken::new(BEARER.to_string())),
    ))
    .unwrap()
}

fn key(name: &str) -> String {
    format!("graph:{name}")
}

fn id(item: &str, version: &str) -> String {
    item_id(DRIVE, item, version)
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

    fn run_with(
        &self,
        src: &mut GraphDeltaSource,
        cfg: Config,
        hooks: &mut dyn Hooks,
    ) -> Result<TokenReport, EtlError> {
        src.check_runner_config(&cfg).unwrap();
        let mut conn = self.app();
        melt_etl::Runner::new(&mut conn, self.kms.clone(), cfg).run_tokens(src, hooks)
    }

    fn run(&self, src: &mut GraphDeltaSource) -> TokenReport {
        self.run_with(src, Config::new(KEY_ID), &mut NoHooks)
            .unwrap()
    }

    fn rows(&self, sql: &str, params: &[&str]) -> Vec<Vec<Option<String>>> {
        let p: Vec<Option<&str>> = params.iter().map(|s| Some(*s)).collect();
        self.app().query(sql, &p).unwrap().rows
    }

    fn count(&self, sql: &str, params: &[&str]) -> i64 {
        self.rows(sql, params)[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn raw_count(&self, key: &str) -> i64 {
        self.count(
            "select count(*)::text from etl_raw where source_key = $1",
            &[key],
        )
    }

    fn ids(&self, key: &str, epoch: &str) -> Vec<String> {
        self.rows(
            "select item_id from etl_raw where source_key = $1 and epoch = $2 order by item_id",
            &[key, epoch],
        )
        .into_iter()
        .map(|r| r[0].clone().unwrap())
        .collect()
    }

    fn seq(&self, key: &str) -> i64 {
        self.count(
            "select committed_pos::text from etl_journal where source_key = $1",
            &[key],
        )
    }

    fn payload(&self, key: &str, epoch: &str, item: &str) -> String {
        let bytes = read_payload(&mut self.app(), &self.kms, KEY_ID, key, epoch, item)
            .unwrap()
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    /// Every text the run ledger, the journal and the quarantine hold for a stream, to search for a leaked link.
    fn ledger_text(&self, key: &str) -> String {
        let mut out = String::new();
        for sql in [
            "select concat_ws(' ', epoch, status, error, start_pos, end_pos) from etl_runs where source_key = $1",
            "select concat_ws(' ', epoch, seq, token, digest) from etl_token_journal where source_key = $1",
            "select concat_ws(' ', epoch, item_id, reason) from etl_quarantine where source_key = $1",
            "select concat_ws(' ', reason, generation) from etl_token_streams where source_key = $1",
        ] {
            for r in self.rows(sql, &[key]) {
                out.push_str(r[0].as_deref().unwrap_or(""));
                out.push('\n');
            }
        }
        out
    }
}

fn epoch(generation: i64) -> String {
    token_epoch(DRIVE, generation)
}

fn assert_no_link(text: &str) {
    assert!(
        !text.contains("token=") && !text.contains("/root/delta") && !text.contains(BEARER),
        "a link or a bearer token leaked: {text}"
    );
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

// ---------------------------------------------------------------------------------------------------------------
// Rounds.

#[test]
fn rounds_a_first_round_of_three_pages_lands_every_item_once_and_a_delta_round_only_the_changes() {
    let env = Env::new();
    let g = Graph::new(&["A", "B", "C", "D", "E", "F"], 2);
    let mut src = source(&g, "lib");
    let k = key("lib");

    let r = env.run(&mut src);
    assert_eq!(r.run.status, Status::Completed);
    assert!(r.round_ended);
    assert_eq!(
        (r.run.batches, r.run.persisted, r.run.duplicates),
        (3, 6, 0)
    );
    assert_eq!(r.run.epoch, epoch(0));
    assert_eq!(env.seq(&k), 3);
    assert_eq!(
        g.tokens(),
        [None, Some("F2.6".into()), Some("F4.6".into())],
        "the round starts with no token and follows each nextLink"
    );
    assert!(g.reqs().iter().all(|q| q.method == "GET"));
    assert!(g.reqs()[0].target.ends_with("/drives/b!drv/root/delta"));
    assert_eq!(
        env.rows(
            "select seq::text, round_end::text from etl_token_journal where source_key = $1 order by seq",
            &[&k]
        ),
        vec![
            vec![Some("1".into()), Some("false".into())],
            vec![Some("2".into()), Some("false".into())],
            vec![Some("3".into()), Some("true".into())],
        ]
    );
    let q = check_run(&mut env.app(), &r.run.run_id).unwrap();
    assert!(
        q.counts_add_up && q.missing.is_empty() && q.manifest_ids == 6,
        "{q:?}"
    );

    g.with(|d| {
        d.change("A");
        d.delete("B");
        d.reqs.clear();
    });
    let r2 = env.run(&mut src);
    assert_eq!(
        g.tokens(),
        [Some("L6".into())],
        "the second run sends the committed deltaLink"
    );
    assert_eq!((r2.run.persisted, r2.run.duplicates), (2, 0));
    assert!(r2.round_ended);
    assert_eq!(env.raw_count(&k), 8);
    let ids = env.ids(&k, &epoch(0));
    assert!(ids.contains(&id("A", "cA1")) && ids.contains(&id("A", "cA2")));
    assert!(ids.contains(&id("B", "deleted")));
    assert!(
        env.payload(&k, &epoch(0), &id("B", "deleted"))
            .contains("\"deleted\""),
        "a deletion lands as an item that records it"
    );

    // A change Graph reports again with the same tags is absorbed by the sink.
    g.with(|d| d.touch("C"));
    let r3 = env.run(&mut src);
    assert_eq!((r3.run.persisted, r3.run.duplicates), (0, 1));
    assert_eq!(env.raw_count(&k), 8);

    // Nothing in the ledger, the journal or the report carries a link: only digests.
    assert_no_link(&env.ledger_text(&k));
    assert_no_link(&format!("{r:?}{r2:?}{r3:?}{src:?}"));
    assert_eq!(r3.token_digest.as_ref().map(String::len), Some(12));
}

#[test]
fn rounds_an_item_changed_twice_lands_as_three_versions_and_an_untagged_element_is_quarantined() {
    let env = Env::new();
    let g = Graph::new(&["A", "B"], 10);
    let mut src = source(&g, "twice");
    let k = key("twice");
    env.run(&mut src);
    g.with(|d| d.change("A"));
    env.run(&mut src);
    g.with(|d| {
        d.change("A");
        d.untagged.insert("B".into());
        d.change("B");
    });
    let r = env.run(&mut src);
    assert_eq!((r.run.persisted, r.run.quarantined), (1, 1));
    let a: Vec<String> = env
        .ids(&k, &epoch(0))
        .into_iter()
        .filter(|i| i.contains(":A:"))
        .collect();
    assert_eq!(a, [id("A", "cA1"), id("A", "cA2"), id("A", "cA3")]);
    let reason = env.rows(
        "select reason, item_id from etl_quarantine where source_key = $1",
        &[&k],
    );
    assert_eq!(reason.len(), 1);
    assert!(reason[0][0].as_deref().unwrap().contains("cTag"));
}

#[test]
fn rounds_a_halt_policy_keeps_nothing_of_a_page_with_a_poison_item() {
    let env = Env::new();
    let g = Graph::new(&["A", "B"], 10);
    g.with(|d| {
        d.untagged.insert("B".into());
    });
    let mut src = source(&g, "halt");
    let cfg = Config {
        poison: PoisonPolicy::Halt,
        ..Config::new(KEY_ID)
    };
    let r = env.run_with(&mut src, cfg, &mut NoHooks).unwrap();
    assert_eq!(r.run.status, Status::Halted);
    assert!(r.run.halt_reason.unwrap().contains("cTag"));
    assert_eq!(env.raw_count(&key("halt")), 0);
    assert_eq!(env.seq(&key("halt")), 0, "the token did not move");
}

// ---------------------------------------------------------------------------------------------------------------
// Budget.

#[test]
fn budget_a_one_page_budget_stops_after_one_page_and_the_next_run_finishes_the_round() {
    let env = Env::new();
    let g = Graph::new(&["A", "B", "C", "D", "E", "F"], 2);
    let mut src = source(&g, "budget");
    let k = key("budget");
    let one_page = Config {
        budget: Budget {
            max_items: Some(1),
            ..Budget::default()
        },
        ..Config::new(KEY_ID)
    };
    let r = env.run_with(&mut src, one_page, &mut NoHooks).unwrap();
    assert_eq!(r.run.status, Status::Budget);
    assert!(!r.round_ended);
    assert_eq!((r.run.batches, r.run.persisted), (1, 2));
    assert_eq!(env.seq(&k), 1, "the page's nextLink is committed");

    g.with(|d| d.reqs.clear());
    let r2 = env.run(&mut src);
    assert_eq!(
        g.tokens()[0].as_deref(),
        Some("F2.6"),
        "it resumes from the committed nextLink"
    );
    assert!(r2.round_ended);
    assert_eq!((r2.run.persisted, r2.run.duplicates), (4, 0));
    assert_eq!(env.raw_count(&k), 6);
    assert_eq!(
        env.count(
            "select count(*)::text from (select item_id from etl_raw where source_key = $1 group by item_id having count(*) > 1) x",
            &[&k]
        ),
        0
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Resync.

#[test]
fn resync_a_gone_token_fails_the_run_records_a_resync_and_the_next_run_opens_a_new_epoch() {
    let env = Env::new();
    let g = Graph::new(&["A", "B", "C"], 2);
    let mut src = source(&g, "gone");
    let k = key("gone");
    env.run(&mut src);
    assert_eq!(env.seq(&k), 2);
    g.with(|d| {
        d.gone.insert("L3".into());
        d.change("A");
        d.reqs.clear();
    });

    let err = env
        .run_with(&mut src, Config::new(KEY_ID), &mut NoHooks)
        .unwrap_err();
    match &err {
        EtlError::Source(SourceError::Contract(m)) => assert!(m.contains("resync"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_no_link(&err.to_string());
    assert_eq!(g.reqs().len(), 1, "the run never restarts inside itself");
    assert_eq!(
        env.seq(&k),
        2,
        "nothing of the refused response is committed"
    );
    assert_eq!(env.raw_count(&k), 3);
    assert_eq!(
        env.count(
            "select generation::text from etl_token_streams where source_key = $1",
            &[&k]
        ),
        1
    );
    let failed = env.rows(
        "select status, error from etl_runs where source_key = $1 and status = 'failed'",
        &[&k],
    );
    assert_eq!(failed.len(), 1);

    g.with(|d| d.reqs.clear());
    let r = env.run(&mut src);
    assert!(r.run.epoch_rolled_over);
    assert_eq!(r.run.epoch, epoch(1));
    assert_eq!(
        g.tokens()[0],
        None,
        "the new epoch starts a full round with no token"
    );
    assert!(r.round_ended);
    assert_eq!(
        env.ids(&k, &epoch(0)).len(),
        3,
        "the old epoch's rows are kept"
    );
    assert_eq!(env.ids(&k, &epoch(1)).len(), 3);
    assert!(env.ids(&k, &epoch(1)).contains(&id("A", "cA2")));
    assert_eq!(
        env.count(
            "select count(*)::text from etl_epochs where source_key = $1 and closed_at is not null",
            &[&k]
        ),
        1
    );
    assert_no_link(&env.ledger_text(&k));
}

// ---------------------------------------------------------------------------------------------------------------
// Durability.

#[test]
fn durable_a_crash_between_persisting_a_page_and_committing_its_token_keeps_the_old_token() {
    let env = Env::new();
    let g = Graph::new(&["A", "B", "C", "D", "E", "F"], 2);
    let mut src = source(&g, "crash");
    let k = key("crash");
    let err = env
        .run_with(&mut src, Config::new(KEY_ID), &mut RefuseAt(2))
        .unwrap_err();
    assert!(matches!(err, EtlError::Aborted(_)), "{err:?}");
    assert_eq!(
        env.seq(&k),
        1,
        "the token of page 1 is still the committed one"
    );
    assert_eq!(env.raw_count(&k), 2, "nothing of page 2 was kept");

    g.with(|d| d.reqs.clear());
    let r = env.run(&mut src);
    assert_eq!(
        g.tokens()[0].as_deref(),
        Some("F2.6"),
        "page 2 is read again from page 1's nextLink"
    );
    assert!(r.round_ended);
    assert_eq!(env.raw_count(&k), 6, "no item is lost");
    assert_eq!(
        env.count(
            "select count(*)::text from (select item_id from etl_raw where source_key = $1 group by item_id having count(*) > 1) x",
            &[&k]
        ),
        0,
        "and none is landed twice"
    );
}

#[test]
fn durable_the_journal_refuses_a_token_commit_whose_predecessor_is_not_the_committed_sequence() {
    let env = Env::new();
    let g = Graph::new(&["A", "B", "C"], 2);
    let mut src = source(&g, "pred");
    let k = key("pred");
    env.run(&mut src);
    assert_eq!(env.seq(&k), 2);
    let mut conn = env.app();
    for stale in [0, 1, 3] {
        conn.batch_execute("begin").unwrap();
        let e =
            advance_token(&mut conn, &k, &epoch(0), stale, "sealed", "d", false, None).unwrap_err();
        assert!(matches!(e, EtlError::Invariant(_)), "{e:?}");
        conn.batch_execute("rollback").unwrap();
    }
    conn.batch_execute("begin").unwrap();
    assert_eq!(
        advance_token(&mut conn, &k, &epoch(0), 2, "sealed", "d", false, None).unwrap(),
        3
    );
    conn.batch_execute("rollback").unwrap();
    assert_eq!(env.seq(&k), 2);
}

#[test]
fn overlap_is_refused_by_the_source_and_by_the_runner() {
    let env = Env::new();
    let g = Graph::new(&["A"], 2);
    let mut src = source(&g, "ov");
    let cfg = Config {
        overlap: 1,
        ..Config::new(KEY_ID)
    };
    assert!(src
        .check_runner_config(&cfg)
        .unwrap_err()
        .contains("overlap"));
    let mut conn = env.app();
    let e = melt_etl::Runner::new(&mut conn, env.kms.clone(), cfg)
        .run_tokens(&mut src, &mut NoHooks)
        .unwrap_err();
    assert!(matches!(e, EtlError::Config(_)), "{e:?}");
    assert!(g.reqs().is_empty());
}

// ---------------------------------------------------------------------------------------------------------------
// Retries.

#[test]
fn retry_a_429_with_retry_after_and_a_503_recover_within_one_call() {
    let env = Env::new();
    let g = Graph::new(&["A", "B"], 10);
    g.with(|d| {
        d.script.push_back((429, Some("7")));
        d.script.push_back((503, None));
    });
    let waits = Arc::new(Mutex::new(Vec::new()));
    let w = waits.clone();
    let mut src = source(&g, "throttle").with_sleep(move |d| w.lock().unwrap().push(d));
    let r = env.run(&mut src);
    assert!(r.round_ended);
    assert_eq!(r.run.persisted, 2);
    assert_eq!(g.reqs().len(), 3);
    let waits = waits.lock().unwrap().clone();
    assert_eq!(waits.len(), 2);
    assert_eq!(
        waits[0],
        Duration::from_millis(20),
        "Retry-After is capped by backoff_cap"
    );
}

#[test]
fn retry_a_401_then_a_fresh_token_recovers_within_one_call() {
    let env = Env::new();
    let g = Graph::new(&["A", "B"], 10);
    g.with(|d| d.valid = Some(format!("Bearer {BEARER}-2")));
    let provider = Arc::new(Rotating::default());
    let mut src = GraphDeltaSource::new(conf(&g, "fresh", provider.clone())).unwrap();
    let r = env.run(&mut src);
    assert!(r.round_ended);
    assert_eq!(r.run.persisted, 2);
    assert_eq!(provider.invalidated.load(Ordering::SeqCst), 1);
    let auths: Vec<Option<String>> = g.reqs().into_iter().map(|q| q.auth).collect();
    assert_eq!(
        auths,
        [
            Some(format!("Bearer {BEARER}-1")),
            Some(format!("Bearer {BEARER}-2"))
        ]
    );
}

#[test]
fn retry_a_link_to_another_origin_is_never_followed() {
    let env = Env::new();
    let g = Graph::new(&["A"], 10);
    let other = Graph::new(&["Z"], 10);
    let mut src = source(&g, "origin");
    let k = key("origin");
    env.run(&mut src);
    // Plant a committed token that points at another server, as a tampered journal would.
    let mut conn = env.app();
    let sealed = env
        .kms
        .encrypt(
            KEY_ID,
            &format!("{k}|{}|token:2", epoch(0)),
            other.link("L0").as_bytes(),
        )
        .unwrap();
    conn.batch_execute("begin").unwrap();
    advance_token(&mut conn, &k, &epoch(0), 1, &sealed, "d", true, None).unwrap();
    conn.batch_execute("commit").unwrap();
    let e = env
        .run_with(&mut src, Config::new(KEY_ID), &mut NoHooks)
        .unwrap_err();
    assert!(
        matches!(e, EtlError::Source(SourceError::Contract(_))),
        "{e:?}"
    );
    assert_no_link(&e.to_string());
    assert!(
        other.reqs().is_empty(),
        "the bearer token never went to the other origin"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The sharing Prefer header.

/// A drive that answers like a SharePoint library granted by list or by item.
fn gated(ids: &[&str], page: usize) -> Graph {
    let g = Graph::new(ids, page);
    g.with(|d| d.sharing_gated = true);
    g
}

#[test]
fn prefer_a_drive_granted_by_item_lists_every_item_with_the_sharing_header() {
    let env = Env::new();
    let g = gated(&["A", "B", "C", "D", "E"], 2);
    let mut src = source(&g, "shared");
    let k = key("shared");
    let r = env.run(&mut src);
    assert_eq!(r.run.status, Status::Completed);
    assert!(r.round_ended, "the round ends with the deltaLink");
    assert_eq!(
        (r.run.batches, r.run.persisted, r.run.duplicates),
        (3, 5, 0),
        "every item lands exactly once"
    );
    let want: Vec<String> = ["A", "B", "C", "D", "E"]
        .iter()
        .map(|i| id(i, &format!("c{i}1")))
        .collect();
    assert_eq!(env.ids(&k, &epoch(0)), want, "the root is left out");
    assert_eq!(
        env.rows(
            "select round_end::text from etl_token_journal where source_key = $1 order by seq desc limit 1",
            &[&k]
        ),
        vec![vec![Some("true".into())]],
        "the deltaLink is committed"
    );
    let reqs = g.reqs();
    assert_eq!(reqs.len(), 3);
    for q in &reqs {
        assert_eq!(
            q.prefer.as_deref(),
            Some(GRAPH_DELTA_PREFER),
            "{} carries the default Prefer",
            q.target
        );
    }
}

#[test]
fn prefer_none_sends_no_header_and_a_gated_drive_lists_only_the_root() {
    let env = Env::new();
    let g = gated(&["A", "B", "C", "D", "E"], 2);
    let mut src = GraphDeltaSource::new(GraphDeltaConfig {
        prefer: None,
        ..conf(&g, "bare", Arc::new(StaticToken::new(BEARER.to_string())))
    })
    .unwrap();
    let k = key("bare");
    let r = env.run(&mut src);
    assert!(r.round_ended, "the gated round still ends with a deltaLink");
    assert_eq!(
        (r.run.batches, r.run.persisted, r.run.duplicates),
        (3, 1, 2),
        "each page holds the root alone, so only it lands"
    );
    assert_eq!(
        env.ids(&k, &epoch(0)),
        [id(ROOT, &format!("c{ROOT}"))],
        "only the root item lands"
    );
    let reqs = g.reqs();
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs.iter().all(|q| q.prefer.is_none()),
        "no request carries a Prefer header: {reqs:?}"
    );
}

#[test]
fn prefer_a_custom_value_rides_every_delta_request() {
    let env = Env::new();
    let custom = "hierarchicalsharing; deltashowsharingchanges, odata.track-changes";
    let g = gated(&["A", "B", "C"], 2);
    let mut src = GraphDeltaSource::new(GraphDeltaConfig {
        prefer: Some(custom.to_string()),
        ..conf(&g, "custom", Arc::new(StaticToken::new(BEARER.to_string())))
    })
    .unwrap();
    let r = env.run(&mut src);
    g.with(|d| d.change("A"));
    let r2 = env.run(&mut src);
    let reqs = g.reqs();
    assert_eq!(
        g.tokens(),
        [None, Some("F2.3".into()), Some("L3".into())],
        "the start URL, the followed nextLink and the next run's deltaLink"
    );
    for (q, what) in reqs.iter().zip([
        "the start URL",
        "the followed nextLink",
        "the next run's deltaLink",
    ]) {
        assert_eq!(
            q.prefer.as_deref(),
            Some(custom),
            "{what} carries the custom Prefer verbatim"
        );
    }
    assert!(r.round_ended && r2.round_ended);
    assert_eq!(
        (r.run.persisted, r2.run.persisted),
        (3, 1),
        "the gated drive lists every item under the custom value"
    );

    // fetch_content sends no Prefer header.
    g.with(|d| d.reqs.clear());
    match src.fetch_content("A", 1024) {
        ItemBody::Fetched(b) => assert_eq!(&b[..], b"the bytes of A"),
        other => panic!("{other:?}"),
    }
    let reqs = g.reqs();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].target.ends_with("/items/A/content"));
    assert_eq!(reqs[0].prefer, None, "fetch_content sends no Prefer");
}

#[test]
fn prefer_root_item_id_reads_the_root_the_feed_leaves_out() {
    let g = gated(&["A", "B"], 10);

    // One 503 then a 200 recovers within one call, and the wait comes from the attempt loop.
    g.with(|d| d.script.push_back((503, Some("9"))));
    let waits = Arc::new(Mutex::new(Vec::new()));
    let w = waits.clone();
    let src = source(&g, "root").with_sleep(move |d| w.lock().unwrap().push(d));
    assert_eq!(src.root_item_id().unwrap(), ROOT);
    assert_eq!(
        waits.lock().unwrap().clone(),
        [Duration::from_millis(20)],
        "Retry-After is capped by backoff_cap"
    );
    let reqs = g.reqs();
    assert_eq!(reqs.len(), 2);
    for q in &reqs {
        assert_eq!(q.method, "GET");
        assert_eq!(q.target, format!("/v1.0/drives/{DRIVE}/root"));
        assert_eq!(q.auth.as_deref(), Some(&*format!("Bearer {BEARER}")));
        assert_eq!(q.prefer, None, "root_item_id sends no Prefer");
    }

    // A 401 then a fresh token recovers within one call.
    g.with(|d| {
        d.reqs.clear();
        d.valid = Some(format!("Bearer {BEARER}-2"));
    });
    let provider = Arc::new(Rotating::default());
    let fresh = GraphDeltaSource::new(conf(&g, "root2", provider.clone())).unwrap();
    assert_eq!(fresh.root_item_id().unwrap(), ROOT);
    assert_eq!(provider.invalidated.load(Ordering::SeqCst), 1);
    assert_eq!(g.reqs().len(), 2);

    // A refusal fails with no URL in the error, and the retry bound fails the same way.
    g.with(|d| d.script.push_back((404, None)));
    let e = fresh.root_item_id().unwrap_err().to_string();
    assert!(e.contains("404") && e.contains("root"), "{e}");
    for _ in 0..3 {
        g.with(|d| d.script.push_back((503, None)));
    }
    let e2 = fresh.root_item_id().unwrap_err().to_string();
    assert!(e2.contains("3 times"), "{e2}");
    for e in [&e, &e2] {
        assert!(
            !e.contains("/drives") && !e.contains("127.0.0.1") && !e.contains(DRIVE),
            "the error carries the URL: {e}"
        );
        assert_no_link(e);
    }
}
