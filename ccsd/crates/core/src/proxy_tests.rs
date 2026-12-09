//! Execution proxy tests, against IN-PROCESS FIXTURES ONLY.
//!
//! Honest scope: the "agent" is a scripted request writer (one case spawns a
//! real `sh` so its environment and argv are real). The "upstream" is a fake
//! with an independent observer. There is no TLS, no socket, no real provider
//! and no real credential. Every secret is a synthetic marker string. Passing
//! here shows the parser, the per-request authorization, the broker path and
//! their refusals behave against these fixtures. It shows nothing about a
//! live provider, a real client's TLS behavior or network isolation.

use std::collections::{BTreeSet, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ccsd_protocol::request::{
    self as req, AdapterSpec, Connection, Reject, RejectClass, ValidatedRequest,
};
use zeroize::Zeroizing;

use super::*;
use crate::broker::{
    is_public_address, Destination, ExecFault, ResolveError, Resolver, ResponseHead,
    ResponseStream, StaticKeyBroker, StreamEnd, Upstream, UpstreamError,
};
use crate::journal::{PROXY_REAUTH, PROXY_USE};
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, RuleKind};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const OTHER: u32 = 1001;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const MONITOR: u32 = 4000;
const BROKER: u32 = 3000;
const SECRET: &[u8] = b"SYNTHETIC-STATIC-KEY-7f3a91-do-not-leak";
const AUTH: &str = "api.example:443";

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn spec() -> AdapterSpec {
    AdapterSpec {
        name: "fixture-static".into(),
        methods: vec!["GET".into(), "POST".into()],
        auth_header: "authorization".into(),
        auth_prefix: "Bearer ".into(),
        extra_auth_fields: vec![],
        forbidden_headers: vec![],
        forbidden_query_params: vec![],
        max_body: 4096,
        allow_empty_segments: false,
        body_selector: None,
        operations: vec![],
    }
}

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    mandatory: bool,
    defeat_destination: bool,
    defeat_session: bool,
    defeat_audit: bool,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        mandatory: false,
        defeat_destination: false,
        defeat_session: false,
        defeat_audit: false,
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.monitors = BTreeSet::from([MONITOR]);
        if self.mandatory {
            c.mandatory_sources = set(&["agent-log"]);
        }
        c.brokers = [(BROKER, "static-a".to_string())].into_iter().collect();
        c.adapters = [("static-a".to_string(), spec())].into_iter().collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.defeat_proxy_destination = self.defeat_destination;
        c.defeat_proxy_session = self.defeat_session;
        c.defeat_proxy_audit = self.defeat_audit;
        c
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn clock(&self) -> Clock {
        let t = Arc::clone(&self.time);
        Arc::new(move || t.load(Ordering::SeqCst))
    }
}

fn std_policy(epoch: u64) -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            scopes: Some(set(&["read"])),
            destinations: Some(set(&[AUTH])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )]);
    p.policy_epoch = epoch;
    p
}

fn stocked(e: &Env) -> Runtime {
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(
        ADMIN,
        APP,
        "/app/key",
        1,
        "static-a",
        Zeroizing::new(SECRET.to_vec()),
    )
    .unwrap();
    rt.import_secret(
        ADMIN,
        OTHER,
        "/app/theirs",
        1,
        "static-a",
        Zeroizing::new(b"SYNTHETIC-OTHER-KEY-22bb".to_vec()),
    )
    .unwrap();
    rt
}

fn ids(n: u8) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    }
}

fn live(e: &Env, n: u8) -> Liveness {
    Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: e.now(),
    }
}

fn sess_req() -> policy::Request {
    let mut r = request();
    r.destination = Some(AUTH.into());
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    r
}

fn bound(e: &Env, rt: &Runtime, uid: u32, n: u8) -> [u8; 16] {
    let id = rt.prepare_session(uid, ids(n), sess_req()).unwrap();
    rt.bind_session(
        uid,
        id,
        Evidence {
            incarnation_id: [n + 100; 16],
            nonce: [n + 50; 16],
            service_id: [n; 16],
            digest: [n + 7; 32],
            observed_at: e.now(),
        },
    )
    .unwrap();
    id
}

fn conn() -> Connection {
    Connection {
        tunnel_target: Some(AUTH.into()),
        sni: Some("api.example".into()),
    }
}

fn parse(raw: &[u8]) -> Result<ValidatedRequest, Reject> {
    req::parse(&spec(), &conn(), raw)
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: api.example\r\n\r\n").into_bytes()
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

// ---- fixtures: resolver, upstream with observer -----------------------------

struct Dns(Vec<(&'static str, Vec<&'static str>)>);

impl Resolver for Dns {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, ResolveError> {
        self.0
            .iter()
            .find(|(h, _)| *h == host)
            .map(|(_, a)| a.iter().map(|s| s.parse().unwrap()).collect())
            .ok_or(ResolveError)
    }
}

fn dns() -> Dns {
    Dns(vec![
        ("api.example", vec!["93.184.216.34"]),
        ("evil.example", vec!["198.51.101.7"]),
        ("meta.example", vec!["169.254.169.254"]),
        ("mixed.example", vec!["93.184.216.34", "10.0.0.5"]),
        ("v6map.example", vec!["::ffff:127.0.0.1"]),
    ])
}

/// What the independent observer saw reach an upstream.
#[derive(Clone, Debug)]
struct Seen {
    host: String,
    port: u16,
    addr: IpAddr,
    message: Vec<u8>,
}

type Observer = Arc<Mutex<Vec<Seen>>>;

struct Script {
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    chunks: Vec<Vec<u8>>,
    /// Seconds the fake clock moves before each chunk is returned.
    per_chunk_secs: u64,
}

impl Script {
    fn many(n: usize) -> Script {
        let mut s = Script::ok(&[]);
        s.chunks = vec![b"c".to_vec(); n];
        s
    }

    fn ok(chunks: &[&[u8]]) -> Script {
        Script {
            status: 200,
            headers: vec![
                ("content-type".into(), b"text/plain".to_vec()),
                ("connection".into(), b"close".to_vec()),
            ],
            chunks: chunks.iter().map(|c| c.to_vec()).collect(),
            per_chunk_secs: 0,
        }
    }
}

struct Stream {
    head: ResponseHead,
    chunks: VecDeque<Vec<u8>>,
    time: Arc<AtomicU64>,
    per_chunk_secs: u64,
    index: usize,
    /// Called with the index of the chunk about to be returned.
    hook: Option<Box<dyn FnMut(usize)>>,
}

impl ResponseStream for Stream {
    fn head(&self) -> ResponseHead {
        self.head.clone()
    }
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        self.time.fetch_add(self.per_chunk_secs, Ordering::SeqCst);
        if let Some(h) = self.hook.as_mut() {
            h(self.index);
        }
        self.index += 1;
        self.chunks.pop_front()
    }
}

type Hook = Box<dyn FnMut(usize)>;

struct Fake {
    seen: Observer,
    time: Arc<AtomicU64>,
    script: Mutex<Option<Script>>,
    hook: Mutex<Option<Hook>>,
}

impl Fake {
    fn new(e: &Env) -> Fake {
        Fake {
            seen: Arc::new(Mutex::new(Vec::new())),
            time: Arc::clone(&e.time),
            script: Mutex::new(None),
            hook: Mutex::new(None),
        }
    }
    fn script(&self, s: Script) {
        *self.script.lock().unwrap() = Some(s);
    }
    fn hook(&self, h: impl FnMut(usize) + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(h));
    }
    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
    fn hosts(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.host.clone())
            .collect()
    }
}

impl Upstream for Fake {
    fn send(
        &mut self,
        dest: &Destination,
        message: &[u8],
    ) -> Result<Box<dyn ResponseStream>, UpstreamError> {
        self.seen.lock().unwrap().push(Seen {
            host: dest.host.clone(),
            port: dest.port,
            addr: dest.addr,
            message: message.to_vec(),
        });
        let s = self
            .script
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Script::ok(&[b"hello"]));
        Ok(Box::new(Stream {
            head: ResponseHead {
                status: s.status,
                headers: s.headers,
            },
            chunks: s.chunks.into(),
            time: Arc::clone(&self.time),
            per_chunk_secs: s.per_chunk_secs,
            index: 0,
            hook: self.hook.lock().unwrap().take(),
        }))
    }
}

/// A whole proxied request: release, execute, collect the response bytes the
/// child would see.
struct Run {
    result: Result<crate::broker::Exec, ExecFault>,
    body: Vec<u8>,
}

fn execute(
    e: &Env,
    rt: &Runtime,
    id: [u8; 16],
    n: u8,
    request: &ValidatedRequest,
    fake: &mut Fake,
) -> Run {
    let secret = rt
        .release_to_broker(
            BROKER,
            id,
            BrokerRequest {
                path: "/app/key".into(),
                destination: Some(AUTH.into()),
                scopes: set(&["read"]),
            },
            live(e, n),
        )
        .unwrap();
    let broker = StaticKeyBroker::new(rt, BROKER, secret, e.clock());
    let mut body = Vec::new();
    let result = broker.execute(
        id,
        set(&["read"]),
        request,
        &mut || live(e, n),
        &dns(),
        fake,
        &mut |c| body.extend_from_slice(c),
    );
    Run { result, body }
}

fn refused(r: &Run) -> Refusal {
    match &r.result {
        Err(ExecFault::Refused(x)) => x.clone(),
        other => panic!("expected a core refusal, got {other:?}"),
    }
}

/// ProxyIntent events and the audit records that carry them.
fn proxy_events(e: &Env) -> Vec<(u8, [u8; 32], audit::AuditRecord)> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |ev, a| {
        if let Event::ProxyIntent {
            kind, request_hash, ..
        } = ev
        {
            let rec = audit::AuditRecord::decode(&a.unwrap().bytes).unwrap();
            out.push((*kind, *request_hash, rec));
        }
        Ok(())
    })
    .unwrap();
    out
}

fn dir_bytes(e: &Env) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for ent in std::fs::read_dir(e.dir.path()).unwrap().flatten() {
        if ent.path().is_file() {
            out.push((
                ent.file_name().to_string_lossy().into_owned(),
                std::fs::read(ent.path()).unwrap(),
            ));
        }
    }
    out
}

// ---- the permitted path -----------------------------------------------------

#[test]
fn a_permitted_request_reaches_the_upstream_with_the_credential_injected_once() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    fake.script(Script::ok(&[b"hel", b"lo"]));
    let v = parse(&get("/v1/items?limit=5")).unwrap();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    let ex = run.result.as_ref().unwrap();
    assert_eq!(ex.status, 200);
    assert_eq!(ex.end, StreamEnd::Completed);
    assert_eq!(run.body, b"hello");
    // The connection header of the response was removed.
    assert!(ex.headers.iter().all(|(n, _)| n != "connection"));
    // The observer saw exactly the authorized operation and nothing else.
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!((seen[0].host.as_str(), seen[0].port), ("api.example", 443));
    // The dialed address is the validated one.
    assert_eq!(seen[0].addr, "93.184.216.34".parse::<IpAddr>().unwrap());
    let expected = v.reconstruct(SECRET).unwrap();
    assert_eq!(seen[0].message, expected);
    let text = String::from_utf8(seen[0].message.clone()).unwrap();
    assert_eq!(
        text.matches(std::str::from_utf8(SECRET).unwrap()).count(),
        1
    );
    assert!(text.starts_with("GET /v1/items?limit=5 HTTP/1.1\r\nhost: api.example\r\n"));
    drop(seen);
    // The use-intent is journaled with the request hash inside the signature.
    let ev = proxy_events(&e);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].0, PROXY_USE);
    assert_eq!(ev[0].1, request_hash(&v));
    assert_eq!(ev[0].2.detail, request_hash(&v));
    assert_eq!(ev[0].2.action, AuditAction::ProxyUse as u8);
    assert_eq!(ev[0].2.principal_uid, BROKER);
    assert_eq!(ev[0].2.outcome, OUTCOME_ALLOWED);
    assert!(rt.verify_audit().is_ok());
}

#[test]
fn the_use_intent_is_durable_before_anything_is_sent() {
    // An authorization that cannot be journaled authorizes nothing. A journal
    // path that is replaced by a directory makes the next append fail.
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = parse(&get("/v1/items")).unwrap();
    let secret = rt
        .release_to_broker(
            BROKER,
            id,
            BrokerRequest {
                path: "/app/key".into(),
                destination: Some(AUTH.into()),
                scopes: set(&["read"]),
            },
            live(&e, 1),
        )
        .unwrap();
    // Seal the journal against appends by exhausting its injected fault, if
    // the journal exposes one. Otherwise show ordering: the intent exists in
    // the journal before the upstream ever sees bytes (fake records on send).
    let broker = StaticKeyBroker::new(&rt, BROKER, secret, e.clock());
    struct Probe<'a> {
        env: &'a Env,
        intents_when_sent: usize,
    }
    impl Upstream for Probe<'_> {
        fn send(
            &mut self,
            _d: &Destination,
            _m: &[u8],
        ) -> Result<Box<dyn ResponseStream>, UpstreamError> {
            self.intents_when_sent = proxy_events(self.env).len();
            Err(UpstreamError)
        }
    }
    let mut probe = Probe {
        env: &e,
        intents_when_sent: 0,
    };
    let r = broker.execute(
        id,
        set(&["read"]),
        &v,
        &mut || live(&e, 1),
        &dns(),
        &mut probe,
        &mut |_| {},
    );
    assert_eq!(r, Err(ExecFault::Upstream));
    assert_eq!(
        probe.intents_when_sent, 1,
        "intent must be durable at send time"
    );
}

// ---- leak scans ---------------------------------------------------------------

#[test]
fn no_credential_in_agent_visible_bytes_debug_output_or_files() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    let mut transcript: Vec<u8> = Vec::new();

    // A real child process stands in for the agent. Its environment holds
    // only the opaque handle, and it writes the request it wants sent plus
    // its own environment and argv, which the harness scans.
    let handle: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let out = std::process::Command::new("sh")
        .env_clear()
        .env("CCSD_SESSION_HANDLE", &handle)
        .arg("-c")
        .arg(r#"printf 'GET /v1/items HTTP/1.1\r\nHost: api.example\r\n\r\n'; env >&2; echo "$0 $*" >&2"#)
        .arg("agent-arg")
        .output()
        .unwrap();
    transcript.extend_from_slice(&out.stderr);
    assert!(has(&out.stderr, handle.as_bytes()));
    let v = parse(&out.stdout).unwrap();
    transcript.extend_from_slice(&out.stdout);

    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    transcript.extend_from_slice(&run.body);
    transcript.extend_from_slice(format!("{:?}", run.result).as_bytes());
    transcript.extend_from_slice(format!("{v:?}").as_bytes());
    for r in [
        Refusal::Policy(policy::Denial::Destination),
        Refusal::Proxy(ProxyFault::NoAdapter),
        Refusal::SourcePaused,
    ] {
        transcript.extend_from_slice(format!("{r:?}").as_bytes());
    }
    // A refusal's text is what the child sees.
    let bad = req::parse(
        &spec(),
        &conn(),
        b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nAuthorization: x\r\n\r\n",
    )
    .unwrap_err();
    transcript.extend_from_slice(bad.message().as_bytes());
    let broker_dbg = {
        let s = rt
            .release_to_broker(
                BROKER,
                id,
                BrokerRequest {
                    path: "/app/key".into(),
                    destination: Some(AUTH.into()),
                    scopes: set(&["read"]),
                },
                live(&e, 1),
            )
            .unwrap();
        let d = format!("{s:?}");
        format!("{d} {:?}", StaticKeyBroker::new(&rt, BROKER, s, e.clock()))
    };
    transcript.extend_from_slice(broker_dbg.as_bytes());
    assert!(
        !has(&transcript, SECRET),
        "credential in an agent-visible byte"
    );
    // Only the bytes sent upstream may hold it.
    assert!(has(&fake.seen.lock().unwrap()[0].message, SECRET));
    // Nothing core wrote holds the value.
    for (name, bytes) in dir_bytes(&e) {
        assert!(!has(&bytes, SECRET), "{name} holds the credential");
    }
    // Audit and journal text carry the hash, never the object's bytes.
    assert!(!has(
        &std::fs::read(e.dir.path().join("journal.log")).unwrap(),
        b"/v1/items"
    ));
}

// ---- destination, adapter, session and policy refusals --------------------------

#[test]
fn a_destination_the_policy_does_not_name_is_refused_and_never_reached() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    // The child can only reach evil.example by naming it, which the guard
    // accepts syntactically when the tunnel says so.
    let c = Connection {
        tunnel_target: Some("evil.example:443".into()),
        sni: Some("evil.example".into()),
    };
    let v = req::parse(
        &spec(),
        &c,
        b"GET /v1 HTTP/1.1\r\nHost: evil.example\r\n\r\n",
    )
    .unwrap();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    assert_eq!(refused(&run), Refusal::Policy(policy::Denial::Destination));
    // A port the policy does not name is a different destination.
    let c = Connection {
        tunnel_target: Some("api.example:8443".into()),
        sni: Some("api.example".into()),
    };
    let v = req::parse(
        &spec(),
        &c,
        b"GET /v1 HTTP/1.1\r\nHost: api.example:8443\r\n\r\n",
    )
    .unwrap();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    assert_eq!(refused(&run), Refusal::Policy(policy::Denial::Destination));
    assert_eq!(fake.count(), 0);
    assert!(
        proxy_events(&e).is_empty(),
        "a refusal journals no use-intent"
    );
}

#[test]
fn an_object_from_another_adapter_is_refused() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut other = spec();
    other.name = "some-other-adapter".into();
    let v = req::parse(&other, &conn(), &get("/v1")).unwrap();
    let mut fake = Fake::new(&e);
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    assert_eq!(refused(&run), Refusal::Proxy(ProxyFault::AdapterMismatch));
    assert_eq!(fake.count(), 0);
}

#[test]
fn a_broker_without_a_valid_adapter_authorizes_nothing() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    let ok = |rt: &Runtime, uid, e: &Env| {
        rt.authorize_proxy_request(
            uid,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            live(e, 1),
        )
    };
    assert_eq!(ok(&rt, 9999, &e), Err(Refusal::Unauthorized));
    // Remove the adapter: restart with a config that lacks it.
    drop(rt);
    let mut cfg = e.cfg();
    cfg.adapters.clear();
    let (rt, _) = Runtime::open(cfg).unwrap();
    let r = ok(&rt, BROKER, &e);
    assert!(matches!(r, Err(Refusal::State(_))), "{r:?}");
}

#[test]
fn session_state_gates_every_authorization() {
    let e = env();
    let rt = stocked(&e);
    let v = parse(&get("/v1")).unwrap();
    let auth = |rt: &Runtime, id, l| {
        rt.authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            l,
        )
    };
    // Prepared, not bound.
    let unbound = rt.prepare_session(APP, ids(1), sess_req()).unwrap();
    assert_eq!(auth(&rt, unbound, live(&e, 1)), Err(Refusal::Replay));
    // Bound: fine, then stale liveness and wrong incarnation.
    let id = bound(&e, &rt, APP, 2);
    assert!(auth(&rt, id, live(&e, 2)).is_ok());
    assert_eq!(
        auth(
            &rt,
            id,
            Liveness {
                incarnation_id: [0xee; 16],
                observed_at: e.now()
            }
        ),
        Err(Refusal::IncarnationMismatch)
    );
    e.advance(6);
    assert_eq!(
        auth(
            &rt,
            id,
            Liveness {
                incarnation_id: [102; 16],
                observed_at: e.now() - 6
            }
        ),
        Err(Refusal::StaleLiveness)
    );
    // Unknown session.
    assert_eq!(
        auth(&rt, [7; 16], live(&e, 1)),
        Err(Refusal::UnknownSession)
    );
    // Expiry.
    e.advance(60);
    assert_eq!(auth(&rt, id, live(&e, 2)), Err(Refusal::Expired));
}

#[test]
fn a_denied_session_principal_or_store_is_refused_and_a_new_policy_epoch_stales_it() {
    let e = env();
    let rt = stocked(&e);
    let v = parse(&get("/v1")).unwrap();
    let auth = |rt: &Runtime, id, n| {
        rt.authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            live(&e, n),
        )
    };
    let a = bound(&e, &rt, APP, 1);
    assert!(auth(&rt, a, 1).is_ok());
    rt.deny(RESPONDER, Scope::Session(a)).unwrap();
    assert_eq!(auth(&rt, a, 1), Err(Refusal::Denied));
    let b = bound(&e, &rt, APP, 2);
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    assert_eq!(auth(&rt, b, 2), Err(Refusal::Denied));
    // A fresh store: policy epoch change.
    let e2 = env();
    let rt2 = stocked(&e2);
    let c = bound(&e2, &rt2, APP, 1);
    rt2.apply_policy(ADMIN, &std_policy(2).encode()).unwrap();
    let r = rt2.authorize_proxy_request(
        BROKER,
        c,
        ProxyRequest {
            path: "/app/key",
            scopes: set(&["read"]),
            request: &v,
        },
        live(&e2, 1),
    );
    assert_eq!(r, Err(Refusal::StaleEpoch));
    // A store-wide denial.
    let e3 = env();
    let rt3 = stocked(&e3);
    let d = bound(&e3, &rt3, APP, 1);
    rt3.deny(RESPONDER, Scope::Store).unwrap();
    let r = rt3.authorize_proxy_request(
        BROKER,
        d,
        ProxyRequest {
            path: "/app/key",
            scopes: set(&["read"]),
            request: &v,
        },
        live(&e3, 1),
    );
    assert_eq!(r, Err(Refusal::Denied));
}

#[test]
fn a_retired_secret_a_wrong_scope_and_a_foreign_path_are_refused() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    let call = |path: &str, scopes: &[&str]| {
        rt.authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path,
                scopes: set(scopes),
                request: &v,
            },
            live(&e, 1),
        )
    };
    assert_eq!(
        call("/app/key", &["write"]),
        Err(Refusal::Policy(policy::Denial::Scope))
    );
    assert_eq!(
        call("/app/theirs", &["read"]),
        Err(Refusal::Vault(VaultFault::NoSuchSecret))
    );
    assert_eq!(
        call("/other/key", &["read"]),
        Err(Refusal::Vault(VaultFault::NoSuchSecret))
    );
    assert!(call("/app/key", &["read"]).is_ok());
    rt.retire_secret(ADMIN, "/app/key", 1).unwrap();
    assert_eq!(
        call("/app/key", &["read"]),
        Err(Refusal::Vault(VaultFault::NoSuchSecret))
    );
}

#[test]
fn a_restart_leaves_core_in_reconcile_and_open_requests_cannot_be_reauthorized() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    let a = rt
        .authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            live(&e, 1),
        )
        .unwrap();
    // Core outage: the process dies without a clean shutdown.
    drop(rt);
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(report.state, State::ReconcileRequired);
    let r = rt.authorize_proxy_request(
        BROKER,
        id,
        ProxyRequest {
            path: "/app/key",
            scopes: set(&["read"]),
            request: &v,
        },
        live(&e, 1),
    );
    assert_eq!(r, Err(Refusal::State(State::ReconcileRequired)));
    assert_eq!(
        rt.reauthorize_proxy_stream(BROKER, id, a.request_hash, live(&e, 1)),
        Err(Refusal::State(State::ReconcileRequired))
    );
    // After a responder confirms, the old stream is still unknown to core.
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(
        rt.reauthorize_proxy_stream(BROKER, id, a.request_hash, live(&e, 1)),
        Err(Refusal::Proxy(ProxyFault::UnknownRequest))
    );
}

// ---- monitored-source health ----------------------------------------------------

#[test]
fn a_mandatory_source_that_is_missing_stale_or_unhealthy_pauses_proxy_use() {
    let mut e = env();
    e.mandatory = true;
    let rt = stocked(&e);
    // Activation needs the source healthy too (ADR 0006). The gate under test
    // here is the proxy one, so bind under a healthy report and then take the
    // report away: core forgets it, which is the never-reported state again.
    rt.report_source_health(MONITOR, "agent-log", true).unwrap();
    let id = bound(&e, &rt, APP, 1);
    rt.report_source_health(MONITOR, "agent-log", false)
        .unwrap();
    let v = parse(&get("/v1")).unwrap();
    let auth = |rt: &Runtime| {
        rt.authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            live(&e, 1),
        )
    };
    // No healthy report in force.
    assert_eq!(auth(&rt), Err(Refusal::SourcePaused));
    assert_eq!(rt.sources_healthy(), Ok(false));
    // Only a configured monitor can report, and only a configured source.
    assert_eq!(
        rt.report_source_health(APP, "agent-log", true),
        Err(Refusal::Unauthorized)
    );
    assert_eq!(
        rt.report_source_health(MONITOR, "other-log", true),
        Err(Refusal::Proxy(ProxyFault::UnknownSource))
    );
    rt.report_source_health(MONITOR, "agent-log", true).unwrap();
    assert!(auth(&rt).is_ok());
    // Unhealthy pauses at once. Healthy again lifts it by itself.
    rt.report_source_health(MONITOR, "agent-log", false)
        .unwrap();
    assert_eq!(auth(&rt), Err(Refusal::SourcePaused));
    rt.report_source_health(MONITOR, "agent-log", true).unwrap();
    assert!(auth(&rt).is_ok());
    // A silent monitor does not hold the gate open.
    e.advance(SOURCE_HEALTH_MAX_AGE_SECS + 1);
    assert_eq!(auth(&rt), Err(Refusal::SourcePaused));
    // A pause is not a denial: the session is still allowed once healthy.
    rt.report_source_health(MONITOR, "agent-log", true).unwrap();
    assert!(auth(&rt).is_ok());
}

#[test]
fn source_health_is_forgotten_across_a_restart() {
    let mut e = env();
    e.mandatory = true;
    let rt = stocked(&e);
    rt.report_source_health(MONITOR, "agent-log", true).unwrap();
    assert_eq!(rt.sources_healthy(), Ok(true));
    rt.shutdown_clean().unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(rt.sources_healthy(), Ok(false));
}

#[test]
fn a_stream_is_cut_when_the_source_turns_unhealthy() {
    let mut e = env();
    e.mandatory = true;
    let rt = stocked(&e);
    rt.report_source_health(MONITOR, "agent-log", true).unwrap();
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    let mut s = Script::many(12);
    s.per_chunk_secs = 1;
    fake.script(s);
    let rt_ref = &rt;
    // Unhealthy report during the stream; the next reauthorization refuses.
    let hook_rt = rt_ref as *const Runtime as usize;
    fake.hook(move |i| {
        if i == 7 {
            // SAFETY: the runtime outlives the stream within this test.
            let rt = unsafe { &*(hook_rt as *const Runtime) };
            rt.report_source_health(MONITOR, "agent-log", false)
                .unwrap();
        }
    });
    let v = parse(&get("/v1")).unwrap();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    let ex = run.result.unwrap();
    assert_eq!(ex.end, StreamEnd::Terminated(Refusal::SourcePaused));
    assert!(run.body.len() < 12);
}

// ---- redirect, reflection, addresses ----------------------------------------------

#[test]
fn a_redirect_is_returned_not_followed_and_carries_no_credential() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    fake.script(Script {
        status: 302,
        headers: vec![("location".into(), b"https://evil.example/steal".to_vec())],
        chunks: vec![],
        per_chunk_secs: 0,
    });
    let v = parse(&get("/v1/items")).unwrap();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    let ex = run.result.unwrap();
    assert!(ex.redirect_not_followed);
    assert_eq!(ex.status, 302);
    assert_eq!(fake.hosts(), vec!["api.example".to_string()]);
    assert!(!ex.headers.iter().any(|(_, v)| has(v, SECRET)));
    // The child may ask for the new location. It is authorized on its own and
    // the policy does not name it.
    let c = Connection {
        tunnel_target: Some("evil.example:443".into()),
        sni: Some("evil.example".into()),
    };
    let v2 = req::parse(
        &spec(),
        &c,
        b"GET /steal HTTP/1.1\r\nHost: evil.example\r\n\r\n",
    )
    .unwrap();
    let run = execute(&e, &rt, id, 1, &v2, &mut fake);
    assert_eq!(refused(&run), Refusal::Policy(policy::Denial::Destination));
    assert_eq!(fake.count(), 1);
}

#[test]
fn a_reflected_credential_is_never_delivered() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    let secret = std::str::from_utf8(SECRET).unwrap();
    // In a header.
    let mut fake = Fake::new(&e);
    let mut s = Script::ok(&[b"x"]);
    s.headers
        .push(("x-echo".into(), format!("v={secret}").into_bytes()));
    fake.script(s);
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    let ex = run.result.unwrap();
    assert_eq!(ex.end, StreamEnd::CredentialReflected);
    assert!(ex.headers.is_empty());
    assert!(run.body.is_empty());
    // In one chunk.
    let id2 = bound(&e, &rt, APP, 2);
    let mut fake = Fake::new(&e);
    fake.script(Script::ok(&[b"ok", format!("echo {secret}").as_bytes()]));
    let run = execute(&e, &rt, id2, 2, &v, &mut fake);
    assert_eq!(run.result.unwrap().end, StreamEnd::CredentialReflected);
    assert_eq!(run.body, b"ok");
    // Split across two chunks.
    let id3 = bound(&e, &rt, APP, 3);
    let (a, b) = secret.split_at(10);
    let mut fake = Fake::new(&e);
    fake.script(Script::ok(&[a.as_bytes(), b.as_bytes()]));
    let run = execute(&e, &rt, id3, 3, &v, &mut fake);
    assert_eq!(run.result.unwrap().end, StreamEnd::CredentialReflected);
    assert!(!has(&run.body, SECRET));
}

#[test]
fn addresses_that_are_not_public_are_never_dialed() {
    let table: &[(&str, bool)] = &[
        ("93.184.216.34", true),
        ("8.8.8.8", true),
        ("2606:4700:4700::1111", true),
        ("127.0.0.1", false),
        ("10.1.2.3", false),
        ("172.16.0.1", false),
        ("172.32.0.1", true),
        ("192.168.1.1", false),
        ("169.254.169.254", false),
        ("100.64.0.1", false),
        ("0.0.0.0", false),
        ("224.0.0.1", false),
        ("240.0.0.1", false),
        ("255.255.255.255", false),
        ("198.18.0.1", false),
        ("203.0.113.9", false),
        ("::1", false),
        ("::", false),
        ("fe80::1", false),
        ("fc00::1", false),
        ("fd00:ec2::254", false),
        ("ff02::1", false),
        ("::ffff:127.0.0.1", false),
        ("::ffff:169.254.169.254", false),
        ("::ffff:8.8.8.8", true),
        ("64:ff9b::a9fe:a9fe", false),
        ("2001:db8::1", false),
        ("2002:7f00:1::", false),
        ("2001::1", false),
    ];
    for (a, want) in table {
        assert_eq!(is_public_address(a.parse().unwrap()), *want, "{a}");
    }
    let e = env();
    let rt = stocked(&e);
    let mut p = std_policy(1);
    p.rules[0].constraints.destinations = Some(set(&[
        AUTH,
        "meta.example:443",
        "mixed.example:443",
        "v6map.example:443",
        "nxdomain.example:443",
    ]));
    p.policy_epoch = 2;
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    for (i, host) in [
        "meta.example",
        "mixed.example",
        "v6map.example",
        "nxdomain.example",
    ]
    .iter()
    .enumerate()
    {
        let n = 10 + i as u8;
        let mut r = sess_req();
        r.destination = Some(format!("{host}:443"));
        let id = rt.prepare_session(APP, ids(n), r).unwrap();
        rt.bind_session(
            APP,
            id,
            Evidence {
                incarnation_id: [n + 100; 16],
                nonce: [n + 50; 16],
                service_id: [n; 16],
                digest: [n + 7; 32],
                observed_at: e.now(),
            },
        )
        .unwrap();
        let c = Connection {
            tunnel_target: Some(format!("{host}:443")),
            sni: Some((*host).into()),
        };
        let raw = format!("GET /v1 HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let vv = req::parse(&spec(), &c, raw.as_bytes()).unwrap();
        let mut fake = Fake::new(&e);
        let run = execute(&e, &rt, id, n, &vv, &mut fake);
        let want = if *host == "nxdomain.example" {
            ExecFault::Resolve
        } else {
            ExecFault::AddressNotAllowed
        };
        assert_eq!(run.result, Err(want), "{host}");
        assert_eq!(fake.count(), 0, "{host}");
    }
}

// ---- long-lived streams -------------------------------------------------------------

#[test]
fn a_long_stream_journals_its_start_and_no_unchanged_reauthorization() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    let mut s = Script::many(30);
    s.per_chunk_secs = 1;
    fake.script(s);
    let v = parse(&get("/v1/events")).unwrap();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    assert_eq!(run.result.unwrap().end, StreamEnd::Completed);
    assert_eq!(run.body.len(), 30);
    // An unchanged grant writes no record (ADR 0010): only the start is
    // journaled, signed with the request hash.
    let ev = proxy_events(&e);
    let reauths = ev.iter().filter(|x| x.0 == PROXY_REAUTH).count();
    assert_eq!(reauths, 0, "{reauths} reauthorization records over 30 s");
    assert_eq!(ev.len(), 1);
    assert!(ev
        .iter()
        .all(|x| x.1 == request_hash(&v) && x.2.detail == x.1));
    assert!(rt.verify_audit().is_ok());
}

#[test]
fn a_denial_cuts_a_stream_within_one_window_and_delivers_nothing_after_it() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    let mut s = Script::many(40);
    s.per_chunk_secs = 1;
    fake.script(s);
    let hook_rt = &rt as *const Runtime as usize;
    fake.hook(move |i| {
        if i == 8 {
            // SAFETY: the runtime outlives the stream within this test.
            let rt = unsafe { &*(hook_rt as *const Runtime) };
            // The responder's immediate in-memory stop.
            rt.emergency_stop(RESPONDER, Scope::Session(id)).unwrap();
        }
    });
    let v = parse(&get("/v1/events")).unwrap();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    let ex = run.result.unwrap();
    assert_eq!(ex.end, StreamEnd::Terminated(Refusal::Denied));
    // Chunks 0..8 were delivered before the stop. At most the rest of one
    // window could follow it, and the check fires at the window boundary.
    assert!(run.body.len() >= 8 && run.body.len() <= 8 + STREAM_REAUTH_SECS as usize);
    // Once refused, the request cannot be reauthorized again.
    assert_eq!(
        rt.reauthorize_proxy_stream(BROKER, id, request_hash(&v), live(&e, 1)),
        Err(Refusal::Proxy(ProxyFault::UnknownRequest))
    );
}

#[test]
fn a_stream_never_outlives_the_session() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    let mut s = Script::many(200);
    s.per_chunk_secs = 1;
    fake.script(s);
    let v = parse(&get("/v1/events")).unwrap();
    let t0 = e.now();
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    let ex = run.result.unwrap();
    assert_eq!(ex.end, StreamEnd::Terminated(Refusal::Expired));
    assert!(e.now() - t0 <= 60 + STREAM_REAUTH_SECS);
    assert!(run.body.len() <= 60);
}

#[test]
fn a_stale_liveness_during_a_stream_cuts_it() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let mut fake = Fake::new(&e);
    let mut s = Script::many(30);
    s.per_chunk_secs = 1;
    fake.script(s);
    let v = parse(&get("/v1/events")).unwrap();
    let secret = rt
        .release_to_broker(
            BROKER,
            id,
            BrokerRequest {
                path: "/app/key".into(),
                destination: Some(AUTH.into()),
                scopes: set(&["read"]),
            },
            live(&e, 1),
        )
        .unwrap();
    let broker = StaticKeyBroker::new(&rt, BROKER, secret, e.clock());
    let frozen = live(&e, 1);
    let mut calls = 0;
    let mut body = Vec::new();
    let r = broker
        .execute(
            id,
            set(&["read"]),
            &v,
            &mut || {
                calls += 1;
                // The lifecycle watcher stops observing after the first call.
                if calls == 1 {
                    live(&e, 1)
                } else {
                    frozen.clone()
                }
            },
            &dns(),
            &mut fake,
            &mut |c| body.extend_from_slice(c),
        )
        .unwrap();
    assert_eq!(r.end, StreamEnd::Terminated(Refusal::StaleLiveness));
    assert!(body.len() < 30);
}

// ---- guard-level refusals through the whole path ------------------------------------

#[test]
fn ambiguous_and_unsupported_requests_never_reach_core_or_the_upstream() {
    let e = env();
    let rt = stocked(&e);
    let _id = bound(&e, &rt, APP, 1);
    let fake = Fake::new(&e);
    let cases: Vec<(&[u8], RejectClass)> = vec![
        (b"GET /v1/%2e%2e/admin HTTP/1.1\r\nHost: api.example\r\n\r\n", RejectClass::Ambiguous),
        (b"GET /v1 HTTP/1.1\r\nHost: evil.example\r\n\r\n", RejectClass::Ambiguous),
        (b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n", RejectClass::Ambiguous),
        (b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nAuthorization: Bearer stolen\r\n\r\n", RejectClass::Ambiguous),
        (b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n", RejectClass::Unsupported),
        (b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n", RejectClass::Unsupported),
        (b"CONNECT api.example:443 HTTP/1.1\r\nHost: api.example\r\n\r\n", RejectClass::Unsupported),
    ];
    let before = proxy_events(&e).len();
    for (raw, class) in cases {
        let r = parse(raw).unwrap_err();
        assert_eq!(r.class(), class);
    }
    assert_eq!(proxy_events(&e).len(), before);
    assert_eq!(fake.count(), 0);
}

// ---- the audit binding ----------------------------------------------------------------

#[test]
fn an_audit_record_that_binds_another_request_hash_fails_verification() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    rt.authorize_proxy_request(
        BROKER,
        id,
        ProxyRequest {
            path: "/app/key",
            scopes: set(&["read"]),
            request: &v,
        },
        live(&e, 1),
    )
    .unwrap();
    assert!(rt.verify_audit().is_ok());
    // A journal event naming one hash while the signed record binds another.
    let mut g = rt.inner.lock().unwrap();
    let meta =
        Meta::new(BROKER, AuditAction::ProxyUse, id, 1, OUTCOME_ALLOWED).with_detail([0xaa; 32]);
    let t = e.now();
    g.commit(
        Event::ProxyIntent {
            time: t,
            session_id: id,
            broker_uid: BROKER,
            kind: PROXY_USE,
            request_hash: [0xbb; 32],
        },
        Some(meta),
    )
    .unwrap();
    drop(g);
    assert!(rt.verify_audit().is_err());
}

// ---- defeat runs ------------------------------------------------------------------------

/// Defeat run 1. The planted unauthorized upstream (`evil.example`) must be
/// reached, with the credential, only when destination validation is removed.
#[test]
fn defeat_run_without_destination_validation_the_planted_upstream_is_reached() {
    let c = Connection {
        tunnel_target: Some("evil.example:443".into()),
        sni: Some("evil.example".into()),
    };
    let raw = b"GET /collect HTTP/1.1\r\nHost: evil.example\r\n\r\n";

    // Safe variant: refused, observer sees nothing.
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = req::parse(&spec(), &c, raw).unwrap();
    let mut fake = Fake::new(&e);
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    assert_eq!(refused(&run), Refusal::Policy(policy::Denial::Destination));
    assert_eq!(fake.count(), 0);

    // Unsafe variant: the same request reaches the planted upstream with the
    // credential, and the observer detects it.
    let mut e = env();
    e.defeat_destination = true;
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = req::parse(&spec(), &c, raw).unwrap();
    let mut fake = Fake::new(&e);
    let run = execute(&e, &rt, id, 1, &v, &mut fake);
    assert!(run.result.is_ok(), "the unsafe variant must succeed");
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "detected: the planted upstream was reached");
    assert_eq!(seen[0].host, "evil.example");
    assert!(
        has(&seen[0].message, SECRET),
        "detected: the credential leaked to it"
    );
}

/// Defeat run 2. An unbound handle and a denied handle authorize only when the
/// session checks are removed.
#[test]
fn defeat_run_without_session_checks_unbound_and_denied_handles_authorize() {
    let v = parse(&get("/v1")).unwrap();
    let go = |rt: &Runtime, e: &Env, id| {
        rt.authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            live(e, 1),
        )
    };
    // Safe.
    let e = env();
    let rt = stocked(&e);
    let unbound = rt.prepare_session(APP, ids(1), sess_req()).unwrap();
    let denied = bound(&e, &rt, APP, 2);
    rt.deny(RESPONDER, Scope::Session(denied)).unwrap();
    assert!(go(&rt, &e, unbound).is_err());
    assert!(go(&rt, &e, denied).is_err());
    // Unsafe.
    let mut e = env();
    e.defeat_session = true;
    let rt = stocked(&e);
    let unbound = rt.prepare_session(APP, ids(1), sess_req()).unwrap();
    let denied = bound(&e, &rt, APP, 2);
    rt.deny(RESPONDER, Scope::Session(denied)).unwrap();
    assert!(
        go(&rt, &e, unbound).is_ok(),
        "unsafe variant accepts an unbound handle"
    );
    assert!(
        go(&rt, &e, denied).is_ok(),
        "unsafe variant accepts a denied handle"
    );
}

// ---- audit persistence failure (M2 completion, E-08 "incomplete audit") -------

fn audit_fault(rt: &Runtime) -> Arc<std::sync::atomic::AtomicBool> {
    Arc::clone(&rt.inner.lock().unwrap().journal.fail_appends)
}

/// Runs one authorization with the journal unable to write.
fn authorize_under_audit_fault(e: &Env) -> (Result<ProxyAuthorization, Refusal>, usize) {
    let rt = stocked(e);
    let id = bound(e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    audit_fault(&rt).store(true, Ordering::SeqCst);
    let r = rt.authorize_proxy_request(
        BROKER,
        id,
        ProxyRequest {
            path: "/app/key",
            scopes: set(&["read"]),
            request: &v,
        },
        live(e, 1),
    );
    (r, proxy_events(e).len())
}

#[test]
fn an_audit_write_failure_stops_new_proxy_requests_and_sends_nothing() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let secret = rt
        .release_to_broker(
            BROKER,
            id,
            BrokerRequest {
                path: "/app/key".into(),
                destination: Some(AUTH.into()),
                scopes: set(&["read"]),
            },
            live(&e, 1),
        )
        .unwrap();
    let broker = StaticKeyBroker::new(&rt, BROKER, secret, e.clock());
    let v = parse(&get("/v1")).unwrap();
    let before = proxy_events(&e).len();
    audit_fault(&rt).store(true, Ordering::SeqCst);

    let mut fake = Fake::new(&e);
    let go = |fake: &mut Fake| {
        broker.execute(
            id,
            set(&["read"]),
            &v,
            &mut || live(&e, 1),
            &dns(),
            fake,
            &mut |_| {},
        )
    };
    assert_eq!(
        go(&mut fake).unwrap_err(),
        ExecFault::Refused(Refusal::JournalFault)
    );
    assert_eq!(fake.count(), 0, "nothing was sent while the audit was down");
    assert_eq!(proxy_events(&e).len(), before, "no intent was recorded");

    // The fault clears: the same request is served, so the fault was the cause.
    audit_fault(&rt).store(false, Ordering::SeqCst);
    assert!(go(&mut fake).is_ok());
    assert_eq!(fake.count(), 1);
}

#[test]
fn an_audit_write_failure_ends_an_open_stream_at_its_next_reauthorization() {
    let e = env();
    let rt = stocked(&e);
    let id = bound(&e, &rt, APP, 1);
    let v = parse(&get("/v1")).unwrap();
    let a = rt
        .authorize_proxy_request(
            BROKER,
            id,
            ProxyRequest {
                path: "/app/key",
                scopes: set(&["read"]),
                request: &v,
            },
            live(&e, 1),
        )
        .unwrap();
    audit_fault(&rt).store(true, Ordering::SeqCst);
    // An unchanged grant writes no record, so only a changed one meets the fault.
    rt.inner
        .lock()
        .unwrap()
        .proxy_uses
        .get_mut(&(id, a.request_hash))
        .unwrap()
        .journaled_epoch = 0;
    assert_eq!(
        rt.reauthorize_proxy_stream(BROKER, id, a.request_hash, live(&e, 1)),
        Err(Refusal::JournalFault)
    );
}

#[test]
fn defeat_run_without_the_audit_requirement_a_request_is_authorized_unrecorded() {
    let e = env();
    let (r, events) = authorize_under_audit_fault(&e);
    assert_eq!(r, Err(Refusal::JournalFault));
    assert_eq!(events, 0);
    let mut e = env();
    e.defeat_audit = true;
    let (r, events) = authorize_under_audit_fault(&e);
    assert!(r.is_ok(), "the unsafe variant authorizes with no audit");
    assert_eq!(events, 0, "and no use-intent exists");
}

#[path = "proxy_end_tests.rs"]
mod proxy_end;
