//! The M2 real-provider evidence at the tier local-forge-provider
//! (`ccsd-m2-working-execution-path`): the Forgejo adapter
//! (`src/provider_forgejo.rs`) against a REAL Forgejo that runs on this host.
//!
//! REAL: Forgejo (the pinned rootless image of
//! `ccsd/crates/core/scripts/forgejo-local.sh`, its version is in the state
//! directory), its tokens, scopes and revocation, over TLS to its HTTPS
//! listener. Core runs in this test process behind the real daemon on a real
//! Unix socket with the system clock, and the provider wire, the response
//! validator and `ccsd-ctl provider leases` are the real ones. The broker is
//! the real `ccsd-provider-broker` binary in one test, and the same broker
//! body (`provider_broker::run_adapter`) in this process in the others, so the
//! test can hold the token and ask Forgejo with it.
//! NOT REAL: a GitHub App, its key and GitHub. They stay at the fixture tier.
//! One host UID: the broker runs as this test's UID.
//!
//! Needs the local Forgejo: `bash ccsd/crates/core/scripts/forgejo-local.sh up`
//! (state in `CCSD_FORGEJO_DIR`, default `$HOME/tmp/ccsd-forgejo`). Without it
//! every test FAILS by name and says so. The CI lane has no container runtime,
//! so these tests are listed in `ci/not-run-in-ci.tsv`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::provider::{
    MintIntent, ProviderAdapter, ProviderCapabilities, ProviderError, ProviderGrant,
    RevocationMode, RevokeOutcome,
};
use ccsd_core::provider_broker::{run_adapter, BrokerConfig, Expiry};
use ccsd_core::provider_client::{ProviderClient, WireIssue, WireMint};
use ccsd_core::provider_forgejo::{basic_auth, Forgejo};
use ccsd_core::provider_github::{HttpRequest, HttpTransport, TlsTransport};
use ccsd_core::runtime::{Clock, Config as RuntimeConfig, Evidence, Runtime, SessionIds};
use serde_json::Value;
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
const PATH: &str = "/app/forgejo";
const INCARNATION: [u8; 16] = [101; 16];
const TLS_NAME: &str = "forgejo.test";
const SCOPE: &str = "read:repository";
/// The reserved lifetime of the expiry tests.
const TTL_SECS: u64 = 15;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---- the local Forgejo ------------------------------------------------------------

/// What `forgejo-local.sh up` wrote.
struct Forge {
    dir: PathBuf,
    addr: SocketAddr,
    ca_pem: String,
    admin: Zeroizing<String>,
    user: String,
    repo: String,
    other: String,
    version: String,
}

/// The local Forgejo, or a failure naming what this host lacks.
fn forge() -> Forge {
    let dir = std::env::var_os("CCSD_FORGEJO_DIR").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("tmp/ccsd-forgejo"),
        PathBuf::from,
    );
    let read = |f: &str| {
        std::fs::read_to_string(dir.join(f))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|e| {
                panic!(
                    "NOT RUN: this test needs the local Forgejo ({}: {e}); run \
                     `bash ccsd/crates/core/scripts/forgejo-local.sh up`",
                    dir.join(f).display()
                )
            })
    };
    let f = Forge {
        addr: read("addr").parse().expect("addr"),
        ca_pem: read("ca.pem"),
        admin: Zeroizing::new(read("admin")),
        user: read("agent"),
        repo: read("repo"),
        other: read("other"),
        version: read("version"),
        dir,
    };
    let (status, _) = f.call(None, "GET", "/api/v1/version");
    assert_eq!(
        status, 200,
        "NOT RUN: the local Forgejo at {} does not answer",
        f.addr
    );
    eprintln!("forgejo {} at {}", f.version, f.addr);
    f
}

fn roots_of(pem: &str) -> rustls::RootCertStore {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(pem.as_bytes()) {
        roots.add(c.unwrap()).unwrap();
    }
    roots
}

impl Forge {
    fn transport(&self) -> TlsTransport {
        let _ = rustls::crypto::ring::default_provider().install_default();
        TlsTransport {
            addr: self.addr,
            server_name: TLS_NAME.into(),
            roots: roots_of(&self.ca_pem),
        }
    }

    /// One API call, with `token` when given. Returns (status, body).
    fn call(&self, token: Option<&[u8]>, method: &'static str, path: &str) -> (u16, Value) {
        let mut headers = vec![("Accept".to_string(), "application/json".to_string())];
        if let Some(t) = token {
            headers.push((
                "Authorization".into(),
                format!("token {}", std::str::from_utf8(t).unwrap()),
            ));
        }
        let body = if method == "POST" {
            headers.push(("Content-Type".into(), "application/json".into()));
            br#"{"title":"ccsd out-of-scope probe"}"#.to_vec()
        } else {
            Vec::new()
        };
        let r = self
            .transport()
            .send(&HttpRequest {
                method,
                path: path.into(),
                headers,
                body,
            })
            .unwrap_or_else(|e| panic!("{method} {path}: {e:?}"));
        (
            r.status,
            serde_json::from_slice(&r.body).unwrap_or(Value::Null),
        )
    }

    /// The names of the agent account's tokens, as the administrator sees them.
    fn token_names(&self) -> Vec<String> {
        let r = self
            .transport()
            .send(&HttpRequest {
                method: "GET",
                path: format!("/api/v1/users/{}/tokens?limit=50", self.user),
                headers: vec![(
                    "Authorization".into(),
                    basic_auth(self.admin.as_bytes()).to_string(),
                )],
                body: Vec::new(),
            })
            .unwrap();
        assert_eq!(r.status, 200);
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        v.as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    }

    fn adapter(&self) -> Forgejo<TlsTransport> {
        Forgejo {
            transport: self.transport(),
            clock: Arc::new(now),
            admin_auth: basic_auth(self.admin.as_bytes()),
            user: self.user.clone(),
            scopes: set(&[SCOPE, "write:issue"]),
            min_lifetime_secs: 1,
            max_lifetime_secs: 3600,
        }
    }

    fn reserved(&self) -> String {
        format!("/api/v1/repos/{}", self.repo)
    }
}

// ---- adapters wrapped by the tests --------------------------------------------------

/// How a wrapped adapter changes Forgejo's reply before core sees it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tamper {
    None,
    /// Adds a scope that was not reserved.
    BroaderScope,
    /// Reports an expiry one minute past the reserved lifetime, still inside
    /// the identity's maximum.
    LongerExpiry,
}

/// The Forgejo adapter, with a copy of the minted token kept for the test so
/// it can ask Forgejo with it, and an optional change to the reply.
struct Spy {
    inner: Forgejo<TlsTransport>,
    tamper: Tamper,
    token: Arc<Mutex<Option<Zeroizing<Vec<u8>>>>>,
    revokes: Arc<Mutex<Vec<RevokeOutcome>>>,
}

impl Spy {
    fn new(f: &Forge, tamper: Tamper) -> Spy {
        Spy {
            inner: f.adapter(),
            tamper,
            token: Arc::new(Mutex::new(None)),
            revokes: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl ProviderAdapter for Spy {
    fn capabilities(&self, identity: &str) -> Option<ProviderCapabilities> {
        self.inner.capabilities(identity)
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        let mut g = self.inner.mint(intent)?;
        *self.token.lock().unwrap() = Some(g.secret.clone());
        match self.tamper {
            Tamper::None => {}
            Tamper::BroaderScope => {
                g.granted_scopes.insert("write:issue".into());
            }
            Tamper::LongerExpiry => g.provider_expires_at += 60,
        }
        Ok(g)
    }

    fn revoke(&self, handle: &[u8], op: &[u8; 16]) -> RevokeOutcome {
        let r = self.inner.revoke(handle, op);
        self.revokes.lock().unwrap().push(r);
        r
    }
}

// ---- core in this process ---------------------------------------------------------

struct Core {
    _dir: tempfile::TempDir,
    _sock_dir: tempfile::TempDir,
    socket: PathBuf,
    session: [u8; 16],
    _tokio: tokio::runtime::Runtime,
}

/// Core with the `forgejo` provider identity, brokered by this UID, and one
/// bound session that may hold a token of [`SCOPE`] for `upstream_secs`.
fn core(upstream_secs: u64, defeat_validator: bool) -> Core {
    let owner = me();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RuntimeConfig::new(dir.path(), STORE);
    cfg.admins = BTreeSet::from([owner]);
    cfg.brokers = BTreeMap::from([(owner, "forgejo".to_string())]);
    cfg.providers = BTreeMap::from([(
        "forgejo".to_string(),
        ProviderCapabilities {
            scopes: set(&[SCOPE]),
            min_lifetime_secs: 1,
            max_lifetime_secs: 3600,
            revocation: RevocationMode::Supported,
        },
    )]);
    let clock: Clock = Arc::new(now);
    cfg.clock = clock;
    cfg.defeat_provider_validator = defeat_validator;
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "forgejo".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([owner]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                max_upstream_lifetime_secs: Some(3600),
                scopes: Some(set(&[SCOPE])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: BTreeMap::new(),
    };
    rt.apply_policy(owner, &policy.encode()).unwrap();
    rt.init_vault(owner).unwrap();
    // The vault entry names the provider identity. It is a reference, not the
    // administrator's credential, which only the broker reads.
    rt.import_secret(
        owner,
        owner,
        PATH,
        1,
        "forgejo",
        Zeroizing::new(b"FORGEJO-ROOT-reference-only".to_vec()),
    )
    .unwrap();
    let ids = SessionIds {
        service_id: [1; 16],
        incarnation_id: INCARNATION,
        nonce: [51; 16],
        digest: [8; 32],
        job_deadline: None,
    };
    let req = ccsd_core::policy::Request {
        action: Action::Authorize,
        uid: owner,
        path: PATH.into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: Some(upstream_secs),
        scopes: set(&[SCOPE]),
        destination: Some("forgejo.test".into()),
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let session = rt.prepare_session(owner, ids, req).unwrap();
    rt.bind_session(
        owner,
        session,
        Evidence {
            incarnation_id: INCARNATION,
            nonce: [51; 16],
            service_id: [1; 16],
            digest: [8; 32],
            observed_at: now(),
        },
    )
    .unwrap();
    let sock_dir = tempfile::tempdir().unwrap();
    let socket = sock_dir.path().join("core.sock");
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    {
        let _g = tokio_rt.enter();
        let daemon = Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([owner]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
        .with_runtime(rt);
        tokio_rt.spawn(daemon.run());
    }
    let started = Instant::now();
    while !socket.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "core did not bind"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Core {
        _dir: dir,
        _sock_dir: sock_dir,
        socket,
        session,
        _tokio: tokio_rt,
    }
}

impl Core {
    fn client(&self) -> ProviderClient {
        ProviderClient::new(&self.socket)
    }

    fn mint(&self, adapter: &dyn ProviderAdapter, upstream_secs: u64) -> WireIssue {
        let scopes = set(&[SCOPE]);
        self.client()
            .issue(
                adapter,
                WireMint {
                    session_id: self.session,
                    path: PATH,
                    scopes: &scopes,
                    destination: Some("forgejo.test"),
                    upstream_lifetime_secs: upstream_secs,
                    incarnation_id: INCARNATION,
                    observed_at: now(),
                },
            )
            .unwrap_or_else(|e| panic!("core call: {e:?}"))
    }

    fn broker_config(&self, f: &Forge, upstream_secs: u64) -> BrokerConfig {
        BrokerConfig {
            core_socket: self.socket.clone(),
            core_timeout: Duration::from_secs(10),
            session_id: self.session,
            incarnation_id: INCARNATION,
            path: PATH.into(),
            scopes: set(&[SCOPE]),
            destination: Some("forgejo.test".into()),
            upstream_lifetime_secs: upstream_secs,
            app_id: 0,
            installation_id: 0,
            api_addr: f.addr,
            api_name: TLS_NAME.into(),
            roots: roots_of(&f.ca_pem),
            allowed_scopes: set(&[SCOPE]),
            poll: Duration::from_millis(100),
        }
    }

    /// What `ccsd-ctl provider leases` prints.
    fn leases(&self) -> String {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .arg("--socket")
            .arg(&self.socket)
            .args(["provider", "leases"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
}

/// Polls `f` every 100 ms until it is true or `secs` pass.
fn wait_for(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn token_of(spy: &Spy) -> Zeroizing<Vec<u8>> {
    spy.token
        .lock()
        .unwrap()
        .clone()
        .expect("a token was minted")
}

// ---- mint, scope and revoke --------------------------------------------------------

#[test]
fn a_token_is_minted_for_the_reserved_scope_forgejo_enforces_the_scope_and_refuses_it_after_revoke()
{
    let f = forge();
    let core = core(300, false);
    let spy = Spy::new(&f, Tamper::None);
    let WireIssue::Accepted {
        operation_id,
        credential,
        provider_expires_at,
        ..
    } = core.mint(&spy, 300)
    else {
        panic!("core did not accept the Forgejo mint");
    };
    // What Forgejo granted is what was reserved, and the expiry is ccsd's.
    assert_eq!(credential.granted_scopes, set(&[SCOPE]));
    let t = token_of(&spy);
    assert_eq!(&credential.secret[..], &t[..]);
    assert!(provider_expires_at <= now() + 300 && provider_expires_at + 30 > now() + 300);
    let name = format!("ccsd-{}-{provider_expires_at}", hex(&operation_id));
    assert!(
        f.token_names().contains(&name),
        "no token {name} at Forgejo"
    );

    // In scope: the reserved repository.
    let (status, body) = f.call(Some(&t), "GET", &f.reserved());
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["full_name"], Value::String(f.repo.clone()));
    // Forgejo itself refuses what the token's scope does not cover.
    assert_eq!(
        f.call(Some(&t), "GET", "/api/v1/user").0,
        403,
        "read:user is not granted"
    );
    let issues = format!("{}/issues", f.reserved());
    assert_eq!(
        f.call(Some(&t), "POST", &issues).0,
        403,
        "write:issue is not granted"
    );
    // Another account's private repository is not reachable with it.
    let other = format!("/api/v1/repos/{}", f.other);
    assert_eq!(f.call(Some(&t), "GET", &other).0, 404);

    // ccsd-ctl shows the expiry ccsd enforces.
    let leases = core.leases();
    assert!(
        leases.contains(&format!("lease {} state=active", hex(&operation_id)))
            && leases.contains(&format!("provider_expires_at={provider_expires_at} ")),
        "{leases}"
    );

    // Revoke through core's order. Forgejo then refuses the token.
    let client = core.client();
    client.request_revoke(operation_id).unwrap();
    let handle = credential.handle.to_vec();
    let lookup = move |_: &[u8; 16]| Some(Zeroizing::new(handle.clone()));
    assert_eq!(client.carry_out_revocations(&spy, &lookup).unwrap(), 1);
    assert_eq!(*spy.revokes.lock().unwrap(), vec![RevokeOutcome::Confirmed]);
    assert_eq!(f.call(Some(&t), "GET", &f.reserved()).0, 401);
    assert!(!f.token_names().contains(&name));
    assert!(
        core.leases().contains("revoke=confirmed"),
        "{}",
        core.leases()
    );
}

#[test]
fn defeat_run_a_revoked_token_gets_401_and_a_call_outside_its_scope_gets_403() {
    // The control for the two refusals above: the same calls with the
    // administrator's credential succeed, so 403 and 404 are the token's limits.
    let f = forge();
    let admin = basic_auth(f.admin.as_bytes());
    let send = |method: &'static str, path: String| {
        f.transport()
            .send(&HttpRequest {
                method,
                path,
                headers: vec![("Authorization".into(), admin.to_string())],
                body: Vec::new(),
            })
            .unwrap()
            .status
    };
    assert_eq!(send("GET", "/api/v1/user".into()), 200);
    assert_eq!(send("GET", format!("/api/v1/repos/{}", f.other)), 200);
    // A token deleted at Forgejo, used again.
    let a = f.adapter();
    let g = a
        .mint(&MintIntent {
            operation_id: *b"defeat-401-probe",
            session_id: [0; 16],
            identity: "forgejo".into(),
            path: PATH.into(),
            scopes: set(&[SCOPE]),
            requested_upstream_secs: 60,
            issued_at: now(),
            deadline: now() + 10,
        })
        .unwrap();
    assert_eq!(f.call(Some(&g.secret), "GET", &f.reserved()).0, 200);
    assert_eq!(a.revoke(&g.handle, &[0; 16]), RevokeOutcome::Confirmed);
    assert_eq!(f.call(Some(&g.secret), "GET", &f.reserved()).0, 401);
    // A second revoke of a token that is gone is still confirmed: Forgejo refuses it.
    assert_eq!(a.revoke(&g.handle, &[0; 16]), RevokeOutcome::Confirmed);
}

// ---- expiry ----------------------------------------------------------------------

/// Runs the broker body with `spy` in a thread until stopped. Returns the stop
/// flag, the log and the thread.
fn broker_thread(
    core: &Core,
    f: &Forge,
    spy: Arc<Spy>,
    expiry: Expiry,
    secs: u64,
) -> (
    Arc<AtomicBool>,
    Arc<Mutex<Vec<String>>>,
    std::thread::JoinHandle<()>,
) {
    let cfg = core.broker_config(f, secs);
    let stop = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (s, l) = (Arc::clone(&stop), Arc::clone(&log));
    let h = std::thread::spawn(move || {
        let sink = |line: &str| l.lock().unwrap().push(line.to_string());
        run_adapter(&cfg, &*spy, expiry, &sink, &s);
    });
    (stop, log, h)
}

fn minted_expiry(log: &Mutex<Vec<String>>) -> Option<u64> {
    log.lock().unwrap().iter().find_map(|l| {
        l.strip_prefix("minted ")?
            .split(' ')
            .find_map(|kv| kv.strip_prefix("provider_expires_at="))?
            .parse()
            .ok()
    })
}

#[test]
fn the_token_stops_working_at_its_ttl_because_the_broker_revokes_it_at_forgejo() {
    let f = forge();
    // Long enough that a slow Forgejo under host load still answers well
    // before the broker's revocation, short enough to watch it happen.
    let core = core(TTL_SECS, false);
    let spy = Arc::new(Spy::new(&f, Tamper::None));
    let (stop, log, h) = broker_thread(&core, &f, Arc::clone(&spy), Expiry::Broker, TTL_SECS);
    wait_for(40, "the mint", || minted_expiry(&log).is_some());
    let expires = minted_expiry(&log).unwrap();
    let t = token_of(&spy);
    assert_eq!(f.call(Some(&t), "GET", &f.reserved()).0, 200);
    // Forgejo refuses the token by the expiry ccsd reported, not later.
    wait_for(40, "Forgejo to refuse the token", || {
        f.call(Some(&t), "GET", &f.reserved()).0 == 401
    });
    let refused_at = now();
    assert!(
        refused_at <= expires,
        "refused at {refused_at}, expiry {expires}"
    );
    assert!(
        core.leases().contains("revoke=confirmed"),
        "{}",
        core.leases()
    );
    stop.store(true, Ordering::SeqCst);
    h.join().unwrap();
    let log = log.lock().unwrap().join("\n");
    assert!(
        log.contains("provider expiry reached, revoked by the broker"),
        "{log}"
    );
    assert!(log.contains("core_order=ok core_report=ok"), "{log}");
    assert!(
        !log.contains(std::str::from_utf8(&t).unwrap()),
        "the log holds the token"
    );
}

#[test]
fn defeat_run_forgejo_itself_never_expires_a_token() {
    // The same broker told the provider expires its own credentials (the
    // GitHub case): past the reported expiry Forgejo still honours the token,
    // so the broker's revocation above is what ends it.
    let f = forge();
    let core = core(TTL_SECS, false);
    let spy = Arc::new(Spy::new(&f, Tamper::None));
    let (stop, log, h) = broker_thread(&core, &f, Arc::clone(&spy), Expiry::Provider, TTL_SECS);
    wait_for(40, "the mint", || minted_expiry(&log).is_some());
    let expires = minted_expiry(&log).unwrap();
    let t = token_of(&spy);
    wait_for(40, "the reported expiry to pass", || now() > expires + 2);
    assert_eq!(
        f.call(Some(&t), "GET", &f.reserved()).0,
        200,
        "Forgejo expired it itself"
    );
    stop.store(true, Ordering::SeqCst);
    h.join().unwrap();
    // Clean up the token this run left valid.
    let names = f.token_names();
    let name = names
        .iter()
        .find(|n| n.ends_with(&format!("-{expires}")))
        .expect("the token is still at Forgejo");
    let id = f
        .transport()
        .send(&HttpRequest {
            method: "GET",
            path: format!("/api/v1/users/{}/tokens?limit=50", f.user),
            headers: vec![(
                "Authorization".into(),
                basic_auth(f.admin.as_bytes()).to_string(),
            )],
            body: Vec::new(),
        })
        .ok()
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .and_then(|v| {
            v.as_array()?
                .iter()
                .find(|x| x["name"] == Value::String(name.clone()))
                .and_then(|x| x["id"].as_u64())
        })
        .unwrap();
    assert_eq!(
        f.adapter().revoke(id.to_string().as_bytes(), &[0; 16]),
        RevokeOutcome::Confirmed
    );
    assert_eq!(f.call(Some(&t), "GET", &f.reserved()).0, 401);
}

// ---- a reply broader or longer than reserved ---------------------------------------

fn rejected_and_revoked(tamper: Tamper, violation: u8) {
    let f = forge();
    let core = core(300, false);
    let spy = Spy::new(&f, tamper);
    match core.mint(&spy, 300) {
        WireIssue::Rejected {
            violation: v,
            revoke,
        } => {
            assert_eq!(v, violation);
            assert_eq!(revoke, Some(RevokeOutcome::Confirmed));
        }
        WireIssue::Accepted { .. } => panic!("core accepted a reply beyond what it reserved"),
        WireIssue::NotIssued => panic!("Forgejo issued nothing"),
        _ => panic!("the mint outcome is unknown"),
    }
    // The token was real at Forgejo, and Forgejo now refuses it.
    assert_eq!(*spy.revokes.lock().unwrap(), vec![RevokeOutcome::Confirmed]);
    assert_eq!(f.call(Some(&token_of(&spy)), "GET", &f.reserved()).0, 401);
    assert!(
        core.leases().contains("state=rejected"),
        "{}",
        core.leases()
    );
}

#[test]
fn a_reply_with_broader_scope_is_rejected_and_the_token_is_revoked_at_forgejo() {
    rejected_and_revoked(
        Tamper::BroaderScope,
        ccsd_core::provider::Violation::ScopeBroader as u8,
    );
}

#[test]
fn a_reply_with_a_longer_expiry_is_rejected_and_the_token_is_revoked_at_forgejo() {
    rejected_and_revoked(
        Tamper::LongerExpiry,
        ccsd_core::provider::Violation::ExpiryTooLong as u8,
    );
}

#[test]
fn defeat_run_without_the_core_validator_the_broader_token_stays_usable() {
    let f = forge();
    let core = core(300, true);
    let spy = Spy::new(&f, Tamper::BroaderScope);
    let WireIssue::Accepted { credential, .. } = core.mint(&spy, 300) else {
        panic!("with the validator off the broader reply should be accepted");
    };
    let t = token_of(&spy);
    assert_eq!(f.call(Some(&t), "GET", &f.reserved()).0, 200);
    assert!(spy.revokes.lock().unwrap().is_empty());
    // Clean up.
    assert_eq!(
        spy.inner.revoke(&credential.handle, &[0; 16]),
        RevokeOutcome::Confirmed
    );
}

// ---- the broker binary -----------------------------------------------------------

struct Broker {
    child: Child,
    log: Arc<Mutex<String>>,
}

impl Drop for Broker {
    fn drop(&mut self) {
        // `Child::kill` sends nothing to a child already waited for.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_broker(core: &Core, f: &Forge, admin_file: &std::path::Path, secs: u64) -> Broker {
    let ca = f.dir.join("ca.pem");
    let mut child = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-provider-broker")
            .unwrap()
            .leak(),
    )
    .arg("--core-socket")
    .arg(&core.socket)
    .args(["--broker-uid", &me().to_string()])
    .args(["--session-id", &hex(&core.session)])
    .args(["--incarnation-id", &hex(&INCARNATION)])
    .args(["--path", PATH])
    .args(["--forgejo-user", &f.user])
    .arg("--forgejo-admin-file")
    .arg(admin_file)
    .args(["--api-addr", &f.addr.to_string()])
    .arg("--api-tls-ca")
    .arg(&ca)
    .args(["--api-tls-name", TLS_NAME])
    .args(["--scope", SCOPE, "--allowed-scope", SCOPE])
    .args(["--destination", "forgejo.test"])
    .args(["--upstream-lifetime-secs", &secs.to_string()])
    .args(["--poll-ms", "100"])
    .env_clear()
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let log = Arc::new(Mutex::new(String::new()));
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let sink = Arc::clone(&log);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            sink.lock().unwrap().push_str(&line);
            line.clear();
        }
    });
    Broker { child, log }
}

#[test]
fn the_broker_binary_mints_at_forgejo_and_revokes_the_token_by_the_expiry_it_reported() {
    let f = forge();
    let core = core(TTL_SECS, false);
    let b = start_broker(&core, &f, &f.dir.join("admin"), TTL_SECS);
    wait_for(30, "the broker's mint", || {
        b.log.lock().unwrap().contains("minted op=")
    });
    let line = b.log.lock().unwrap().clone();
    let expires: u64 = line
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("provider_expires_at="))
        .unwrap()
        .parse()
        .unwrap();
    let op = line
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("op="))
        .unwrap()
        .to_string();
    let name = format!("ccsd-{op}-{expires}");
    assert!(
        f.token_names().contains(&name),
        "no token {name} at Forgejo"
    );
    assert!(
        core.leases()
            .contains(&format!("provider_expires_at={expires} ")),
        "{}",
        core.leases()
    );
    wait_for(40, "the broker to delete the token at Forgejo", || {
        !f.token_names().contains(&name)
    });
    assert!(now() <= expires, "deleted after the expiry it reported");
    wait_for(5, "core to record the revocation", || {
        core.leases().contains("revoke=confirmed")
    });
    let admin = f.admin.split_once(':').unwrap().1.to_string();
    assert!(
        !b.log.lock().unwrap().contains(&admin),
        "the log holds the admin password"
    );
}

#[test]
fn the_broker_binary_refuses_an_admin_file_others_may_read() {
    use std::os::unix::fs::PermissionsExt;
    let f = forge();
    let core = core(6, false);
    let dir = tempfile::tempdir().unwrap();
    let loose = dir.path().join("admin");
    std::fs::write(&loose, f.admin.as_bytes()).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o640)).unwrap();
    let mut b = start_broker(&core, &f, &loose, 6);
    let st = b.child.wait().unwrap();
    assert_eq!(st.code(), Some(2));
    wait_for(5, "the refusal in the broker's log", || {
        b.log
            .lock()
            .unwrap()
            .contains("no group or other permission")
    });
}
