//! The daemon renews from fastenv (feature `ccsd-daemon-renews-from-fastenv`).
//!
//! REAL: a `fastenv::wire_server::Server` in this process on a real journal,
//! serving its real Unix socket behind the real socket grant gate, with jobs
//! that are real forked processes held at the real prepare barrier. The ccsd
//! daemon (`ccsd_core::daemon::Daemon`) on its real Unix socket, with a real
//! store, the enrollment checked by `fastenv_watch::enroll` from real files,
//! and its renewal thread started by `Enrolled::start`, exactly as `ccsd
//! --fastenv` does. The broker is the real `ccsd-pg-broker` binary, started
//! by the real supervisor when the daemon binds the session. The upstream is a
//! real Postgres from melt testpg with `scram-sha-256` (never port 5432).
//! Every clock is the wall clock, so the long tests take minutes.
//!
//! FIXTURE: fastenv's cgroup host is its fixture host, and the job lifecycle
//! requests (create, prepare, activate) go to the server in process
//! (`Server::answer`). The daemon runs in this process, not as the shipped
//! binary, because fastenv binds the watcher's token to the process it was
//! issued to. The shipped binary's flags are proven by the last test here,
//! and the shipped binary against fastenv in its own process, with the token
//! issued to its pid after start, by `tests/fastenv_token_refresh.rs`.
//! Advisory, development host, one UID for every role.
//!
//! - `a_deployed_service_keeps_database_access_for_minutes_and_loses_it_after_revoke`
//! - `defeat_run_with_renewal_stopped_access_ends_at_the_session_bound`
//! - `a_watcher_bind_whose_intent_differs_from_fastenv_s_record_is_refused_and_starts_no_broker`
//! - `without_an_enrolled_fastenv_the_daemon_answers_the_watcher_bind_unavailable`
//! - `the_shipped_ccsd_enrolls_fastenv_by_flag_and_refuses_a_missing_or_foreign_one_by_name`

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use bytes::BytesMut;
use ccsd_core::binding::{ActivationReceipt, ReceiptSigner};
use ccsd_core::broker_supervisor::{Supervisor, WorkloadBroker};
use ccsd_core::daemon::{BoundSession, Config as DaemonConfig, Daemon};
use ccsd_core::fastenv_source::FastenvSource;
use ccsd_core::fastenv_watch::{self, FastenvWatch, RENEW_PERIOD};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{system_clock, Config as RuntimeConfig, LocalState, Runtime};
use ccsd_protocol::{read_frame, write_frame, ErrorCode, Frame, Message};
use fallible_iterator::FallibleIterator;
use fastenv::activation::{ActivationConfig, Enrollment as FastenvEnrollment};
use fastenv::backend::{Credentials, ImageRef, IncarnationId, Limits, NetworkSpec, ServiceSpec};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment as GrantEnrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use postgres_protocol::message::backend::Message as PgMessage;
use postgres_protocol::message::frontend;
use serde_json::{json, Value};

const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const ROLE: &str = "app";
const DATABASE: &str = "appdb";
const SCOPE: &str = "connect";
const SOCKET_NUMBER: u16 = 6549;
const STORE: [u8; 16] = [0x5e; 16];
const WATCHER: &str = "ccsd-watcher";
const AUDIENCE: &str = "fastenv-dom";
const DOMAIN: &str = "dom";
const ISSUER: [u8; 16] = [7; 16];
const JOBS: &str = "jobs";
/// The fastenv service the database workload runs as.
const SERVICE: &str = "render";
/// How long the long test holds its connection and opens new ones.
const HOLD: Duration = Duration::from_secs(180);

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

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

/// A fresh directory under `~/tmp` with core-only permissions. Unix socket
/// paths stay short there.
fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("ccsd-fr-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn private_write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

// ---- Postgres -----------------------------------------------------------------

struct Pg {
    pg: melt_runtime::testpg::TestPg,
    password: String,
}

fn pg() -> &'static Pg {
    static PG: OnceLock<Pg> = OnceLock::new();
    PG.get_or_init(|| {
        let pg = melt_runtime::testpg::start();
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let password = format!("ccsd-fastenv-renewal-secret-{}", hex(&raw));
        pg.psql(&format!(
            "set password_encryption = 'scram-sha-256'; \
             create role {ROLE} login password '{password}';"
        ))
        .expect("create the role");
        pg.psql(&format!("create database {DATABASE} owner {ROLE}"))
            .expect("create the database");
        Pg { pg, password }
    })
}

fn upstream() -> String {
    let p = pg();
    format!("{}:{}", p.pg.host, p.pg.port)
}

// ---- fastenv, in process ------------------------------------------------------

/// A real fastenv server with CCSD's receipt key enrolled, and the files the
/// operator gives `ccsd --fastenv`: the token for this process and the key.
struct Fastenv {
    _root: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    sock: PathBuf,
    token: String,
    /// The `--fastenv` enrollment file.
    enrollment: PathBuf,
}

fn fastenv(tag: &str) -> Fastenv {
    let root = private_dir(&format!("fe-{tag}"));
    // The receipt issuer key, as `ccsd-ctl receipt-key create` writes it.
    let signer = ReceiptSigner::generate().unwrap();
    let key_file = root.path().join("receipt.key");
    private_write(&key_file, &signer.to_key_text());

    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let boot = host_boot_id().unwrap();
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &boot,
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    cfg.activation = Some(ActivationConfig {
        enrollment: FastenvEnrollment {
            issuer_id: ISSUER,
            key_epoch: 3,
            audience: AUDIENCE.into(),
            domain: DOMAIN.into(),
            public_key: signer.public_key(),
        },
        // The epoch of the policy below, which core puts in every receipt.
        policy_epoch: 1,
        slots: vec![],
        resources: Default::default(),
        prepare_ttl_ms: 600_000,
    });
    let server = wire_server::Server::open(
        cfg,
        Arc::new(PlainHold {
            dir: job,
            defeat: None,
        }),
        Box::new(host.probe()),
    )
    .unwrap();

    // The watcher is this process: the daemon runs here.
    let pid = std::process::id();
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    let peer = Peer {
        uid: me(),
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(GrantEnrollment::controller(WATCHER, &peer, &boot))
        .unwrap();
    let grant = Grant {
        ops: ["attest", "attest_snapshot", "present_receipt"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ..Default::default()
    };
    let issued = server
        .authority()
        .issue_root(WATCHER, "job-ccsd-watcher", grant, None, None)
        .expect("issue the watcher's token");
    let token = issued.token.expose().to_owned();
    let token_file = root.path().join("fastenv.token");
    private_write(&token_file, &format!("{token}\n"));

    let sock = root.path().join("fastenv.sock");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });

    let enrollment = root.path().join("fastenv.json");
    std::fs::write(
        &enrollment,
        json!({
            "socket": sock,
            "peer_uid": me(),
            "token_file": token_file,
            "receipt_key_file": key_file,
            "domain": DOMAIN,
            "audience": AUDIENCE,
            "issuer_id": hex(&ISSUER),
            "key_epoch": 3,
        })
        .to_string(),
    )
    .unwrap();
    Fastenv {
        _root: root,
        server,
        sock,
        token,
        enrollment,
    }
}

impl Fastenv {
    fn call(&self, service: &str, n: u64, inc: Option<&str>, body: Value) -> Value {
        let mut req = json!({
            "protocol": 1,
            "session": uuid(1),
            "request": uuid(n),
            "scope": {"deployment_id": "dep", "service_id": service},
            "expected_generation": 1,
            "body": body,
        });
        if let Some(i) = inc {
            req["incarnation"] = json!(i);
        }
        if body["op"] == json!("create") {
            req.as_object_mut().unwrap().remove("expected_generation");
        }
        self.server.answer(JOBS, &req)
    }

    /// Creates and prepares one `ccsd-proxy` service: its job is held.
    fn prepare(&self, service: &str, base: u64) -> IncarnationId {
        let spec = ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: format!("sha256:{}", "c".repeat(64)),
            },
            command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()],
            env: BTreeMap::new(),
            network: NetworkSpec::default(),
            limits: Limits {
                memory_bytes: Some(256 << 20),
                cpus: Some(1.0),
                pids: Some(64),
                disk_bytes: Some(64 << 20),
                wall_clock_secs: Some(0),
            },
            tier: "grant".into(),
            profile: fastenv::conformance::CORE_PROFILE.into(),
            credentials: Credentials {
                mode: "ccsd-proxy".into(),
            },
            volumes: vec![],
            files: vec![],
            readiness: None,
            incarnation_env: None,
            image_user: None,
        };
        let r = self.call(service, base, None, json!({"op": "create", "spec": spec}));
        assert_eq!(r["ok"], json!(true), "create: {r}");
        let r = self.call(service, base + 1, None, json!({"op": "prepare"}));
        assert_eq!(r["ok"], json!(true), "prepare: {r}");
        let inc = r["result"]["result"]["incarnation"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"));
        IncarnationId::parse(inc).unwrap()
    }

    /// Stops the job of `inc`.
    fn stop(&self, service: &str, n: u64, inc: &IncarnationId) {
        let r = self.call(
            service,
            n,
            Some(inc.as_str()),
            json!({"op": "stop", "grace_secs": 1}),
        );
        assert_eq!(r["ok"], json!(true), "stop: {r}");
    }

    /// The caller's step 6: present the receipt, then activate.
    fn activate(&self, service: &str, n: u64, inc: &IncarnationId, r: &ActivationReceipt) {
        FastenvSource::new(self.sock.clone(), self.token.clone(), system_clock())
            .present_receipt(r)
            .expect("present the receipt");
        let r = self.call(service, n, Some(inc.as_str()), json!({"op": "activate"}));
        assert_eq!(r["ok"], json!(true), "activate: {r}");
    }
}

// ---- the daemon, in process ---------------------------------------------------

struct Core {
    _store: tempfile::TempDir,
    _sock_dir: tempfile::TempDir,
    endpoint_dir: tempfile::TempDir,
    socket: PathBuf,
    rt: Arc<Runtime>,
    watch: Option<Arc<FastenvWatch>>,
    sup: Arc<Supervisor>,
    tokio: Option<tokio::runtime::Runtime>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Drop for Core {
    fn drop(&mut self) {
        self.sup.stop();
        if let Some(w) = &self.watch {
            w.stop_renewal();
        }
        if let Some(t) = self.tokio.take() {
            t.shutdown_background();
        }
    }
}

/// A store with a policy and the role password, the daemon serving it, the
/// database workload configured for the fastenv service [`SERVICE`] and,
/// with `fe`, fastenv enrolled from its file and renewing.
fn core(tag: &str, fe: Option<&Fastenv>) -> Core {
    let store = private_dir(&format!("store-{tag}"));
    let sock_dir = private_dir(&format!("sock-{tag}"));
    let endpoint_dir = private_dir(&format!("ep-{tag}"));
    let mut cfg = RuntimeConfig::new(store.path(), STORE);
    cfg.admins = BTreeSet::from([me()]);
    cfg.responders = BTreeSet::from([me()]);
    cfg.brokers = BTreeMap::from([(me(), PROVIDER.to_string())]);
    cfg.pg_providers = BTreeSet::from([PROVIDER.to_string()]);
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let rule = Rule {
        id: "app-db".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([Action::Authorize]),
            uids: BTreeSet::from([me()]),
            paths: BTreeSet::from(["/app/**".to_string()]),
            tiers: BTreeSet::from([1]),
        },
        constraints: Constraints {
            max_local_lifetime_secs: Some(60),
            scopes: Some(BTreeSet::from([SCOPE.to_string()])),
            destinations: Some(BTreeSet::from([upstream()])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    };
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![rule],
        sources: Default::default(),
    };
    rt.apply_policy(me(), &policy.encode()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.import_secret(
        me(),
        me(),
        PATH,
        1,
        PROVIDER,
        zeroize::Zeroizing::new(pg().password.as_bytes().to_vec()),
    )
    .unwrap();

    let socket = sock_dir.path().join("core.sock");
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let sup = Arc::new(
        Supervisor::start(
            socket.clone(),
            PathBuf::from(
                &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                    .unwrap()
                    .leak(),
            )
            .into(),
            vec![WorkloadBroker {
                workload: "app".into(),
                workload_uid: me(),
                broker_uid: me(),
                broker_gid: None,
                socket_dir: endpoint_dir.path().to_path_buf(),
                socket_number: SOCKET_NUMBER,
                upstream: upstream(),
                path: PATH.into(),
                database: DATABASE.into(),
                role: ROLE.into(),
                scopes: BTreeSet::from([SCOPE.to_string()]),
                upstream_tls_ca: None,
                upstream_tls_name: None,
                channel_binding: None,
                fastenv_service: Some(SERVICE.into()),
            }],
            Arc::new(move |l: &str| sink.lock().unwrap().push(l.to_owned())),
        )
        .unwrap_or_else(|(w, why)| panic!("{w}: {why:?}")),
    );

    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let daemon = {
        let _g = tokio.enter();
        Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([me()]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
    }
    .with_runtime(Arc::clone(&rt));
    let s = Arc::clone(&sup);
    let daemon = daemon.with_bind_hook(Arc::new(move |b: BoundSession| {
        s.bound(b.owner_uid, b.service_id, b.session_id, b.incarnation_id);
    }));
    // What `ccsd --fastenv FILE` does: enroll from the file, start renewing.
    let watch = fe.map(|fe| {
        let enrolled = fastenv_watch::enroll(&fe.enrollment, system_clock()).expect("enroll");
        Arc::new(enrolled.start(Arc::clone(&rt), RENEW_PERIOD).unwrap())
    });
    let daemon = match &watch {
        Some(w) => {
            let w = Arc::clone(w);
            daemon.with_watcher(Arc::new(
                move |rt: &Runtime, intent: &ccsd_core::binding::BindingIntent| w.bind(rt, intent),
            ))
        }
        None => daemon,
    };
    tokio.spawn(daemon.run());
    Core {
        _store: store,
        _sock_dir: sock_dir,
        endpoint_dir,
        socket,
        rt,
        watch,
        sup,
        tokio: Some(tokio),
        log,
    }
}

impl Core {
    /// One request frame from this process, whose UID is the peer core sees.
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id,
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    fn endpoint(&self) -> PathBuf {
        self.endpoint_dir
            .path()
            .join(format!(".s.PGSQL.{SOCKET_NUMBER}"))
    }

    /// The workload principal prepares its session for the incarnation
    /// fastenv prepared, over the wire.
    fn prepare(&self, rec: &fastenv::activation::PreparedRecord) -> [u8; 16] {
        match self.call(Message::SessionPrepare {
            service_id: rec.service_id,
            incarnation_id: rec.incarnation_id,
            nonce: rec.nonce,
            digest: rec.digest,
            job_deadline: None,
            path: PATH.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec![SCOPE.into()],
            destination: Some(upstream()),
            delivery_mode: DeliveryMode::CcsdProxy as u8,
        }) {
            Message::SessionPrepared { session_id } => session_id,
            other => panic!("prepare: {other:?}"),
        }
    }

    /// `WatcherSessionBind` with the orchestrator's intent for `rec`.
    fn watcher_bind(
        &self,
        session: [u8; 16],
        rec: &fastenv::activation::PreparedRecord,
    ) -> Message {
        self.call(Message::WatcherSessionBind {
            session_id: session,
            domain: rec.domain.clone(),
            deployment: rec.deployment.clone(),
            service_id: rec.service_id,
            generation: rec.generation,
            incarnation_id: rec.incarnation_id,
            digest: rec.digest,
            nonce: rec.nonce,
        })
    }

    fn local_expires_at(&self, session: [u8; 16]) -> u64 {
        self.rt
            .session_view(me(), session)
            .unwrap()
            .local_expires_at
    }
}

/// Prepares `service` in fastenv, binds its session through the daemon's
/// watcher and activates it with the receipt. Returns the session, when it
/// was bound and the incarnation.
fn deploy(fe: &Fastenv, c: &Core, service: &str, base: u64) -> ([u8; 16], u64, IncarnationId) {
    let inc = fe.prepare(service, base);
    let rec = fe
        .server
        .prepared_activation(&inc)
        .expect("a prepared record");
    let session = c.prepare(&rec);
    let bound_at = now();
    let receipt = match c.watcher_bind(session, &rec) {
        Message::ActivationReceipt(w) => ActivationReceipt::from_wire(&w),
        other => panic!("watcher bind: {other:?}"),
    };
    assert_eq!(receipt.body.session_id, session);
    assert_eq!(receipt.body.incarnation_id, rec.incarnation_id);
    assert_eq!(receipt.body.audience, AUDIENCE);
    fe.activate(service, base + 2, &inc, &receipt);
    (session, bound_at, inc)
}

// ---- a minimal workload client, with no password ------------------------------

struct Client {
    s: UnixStream,
    buf: BytesMut,
}

impl Client {
    fn connect(socket: &Path) -> Result<Client, String> {
        let s = UnixStream::connect(socket).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut c = Client {
            s,
            buf: BytesMut::new(),
        };
        let mut out = BytesMut::new();
        frontend::startup_message([("user", ROLE), ("database", DATABASE)], &mut out).unwrap();
        c.s.write_all(&out).map_err(|e| e.to_string())?;
        loop {
            match c.next()? {
                PgMessage::AuthenticationCleartextPassword
                | PgMessage::AuthenticationMd5Password(_)
                | PgMessage::AuthenticationSasl(_) => {
                    return Err("the endpoint asked the workload for a password".into())
                }
                PgMessage::ErrorResponse(b) => return Err(error_text(&b)),
                PgMessage::ReadyForQuery(_) => return Ok(c),
                _ => {}
            }
        }
    }

    fn next(&mut self) -> Result<PgMessage, String> {
        loop {
            if let Some(m) = PgMessage::parse(&mut self.buf).map_err(|e| e.to_string())? {
                return Ok(m);
            }
            let mut chunk = [0u8; 4096];
            let n = self.s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("connection closed".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn query(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).unwrap();
        self.s.write_all(&out).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        loop {
            match self.next()? {
                PgMessage::DataRow(r) => {
                    let ranges: Vec<_> = r.ranges().collect().unwrap();
                    let v = ranges[0]
                        .clone()
                        .map(|rg| String::from_utf8_lossy(&r.buffer()[rg]).into_owned())
                        .unwrap_or_default();
                    rows.push(v);
                }
                PgMessage::ErrorResponse(b) => return Err(error_text(&b)),
                PgMessage::ReadyForQuery(_) => return Ok(rows),
                _ => {}
            }
        }
    }
}

fn error_text(b: &postgres_protocol::message::backend::ErrorResponseBody) -> String {
    let mut fields = b.fields();
    let mut msg = String::new();
    while let Ok(Some(f)) = fields.next() {
        if f.type_() == b'M' {
            msg = String::from_utf8_lossy(f.value_bytes()).into_owned();
        }
    }
    msg
}

/// A new connection that runs one query as the role.
fn fresh_query(endpoint: &Path) -> Result<(), String> {
    let mut c = Client::connect(endpoint)?;
    let rows = c.query("select current_user")?;
    if rows != vec![ROLE.to_string()] {
        return Err(format!("unexpected rows {rows:?}"));
    }
    Ok(())
}

/// Connects through `endpoint` until the supervised broker serves.
fn connect_when_served(endpoint: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match Client::connect(endpoint) {
            Ok(c) => return c,
            Err(e) => assert!(
                Instant::now() < deadline,
                "the supervised broker never served: {e}"
            ),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---- the tests ----------------------------------------------------------------

#[test]
fn a_deployed_service_keeps_database_access_for_minutes_and_loses_it_after_revoke() {
    let fe = fastenv("long");
    let c = core("long", Some(&fe));
    let (session, bound_at, inc) = deploy(&fe, &c, SERVICE, 10);
    // A second deployed service with no database: the renewer serves every
    // session the watcher bound, not only the broker's.
    let (other, _, inc_b) = deploy(&fe, &c, "render-b", 20);

    let endpoint = c.endpoint();
    let mut held = connect_when_served(&endpoint);
    assert_eq!(
        held.query("select current_user").unwrap(),
        vec![ROLE.to_string()]
    );

    // Minutes of access: the held connection queries every 5 s, and a new
    // connection opens every 10 s, well past the 60 s session bound.
    let start = Instant::now();
    let mut opened = 0;
    let mut round = 0u64;
    while start.elapsed() < HOLD {
        let at = now() - bound_at;
        held.query("select 1")
            .unwrap_or_else(|e| panic!("the held connection failed at +{at} s: {e}"));
        round += 1;
        if round.is_multiple_of(2) {
            fresh_query(&endpoint)
                .unwrap_or_else(|e| panic!("a new connection failed at +{at} s: {e}"));
            opened += 1;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    assert!(opened >= 12, "opened {opened} new connections");
    let watch = c.watch.as_ref().unwrap();
    assert!(watch.renewing());
    for s in [session, other] {
        let v = c.rt.session_view(me(), s).unwrap();
        assert_eq!(v.local, LocalState::Active);
        assert!(
            v.local_expires_at >= bound_at + HOLD.as_secs(),
            "renewed past {} s: expires {} s after bind",
            HOLD.as_secs(),
            v.local_expires_at - bound_at
        );
        assert_eq!(watch.lapsed(&s), None);
    }

    // A responder revokes the session over the socket.
    match c.call(Message::SessionDeny {
        scope_kind: 2,
        scope_id: session.to_vec(),
    }) {
        Message::ControlOk => {}
        other => panic!("deny: {other:?}"),
    }
    // A new connection is refused at once.
    let refused = fresh_query(&endpoint).expect_err("a new connection after revoke");
    assert!(!refused.is_empty());
    // The held connection is cut within one reauthorization window.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if held.query("select 1").is_err() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the held connection outlived revoke"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    // The renewer lets the revoked session lapse and never renews it again.
    let deadline = Instant::now() + Duration::from_secs(10);
    while watch.lapsed(&session).is_none() {
        assert!(
            Instant::now() < deadline,
            "the revoked session never lapsed"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let frozen = c.local_expires_at(session);
    std::thread::sleep(Duration::from_secs(25));
    assert_eq!(c.local_expires_at(session), frozen, "renewed after revoke");
    assert!(fresh_query(&endpoint).is_err(), "connected after revoke");
    // The other service's session is untouched.
    assert_eq!(
        c.rt.session_view(me(), other).unwrap().local,
        LocalState::Active
    );
    let log = c.log.lock().unwrap().join("\n");
    assert!(!log.contains(&pg().password), "{log}");
    fe.stop(SERVICE, 30, &inc);
    fe.stop("render-b", 31, &inc_b);
}

#[test]
fn defeat_run_with_renewal_stopped_access_ends_at_the_session_bound() {
    let fe = fastenv("defeat");
    let c = core("defeat", Some(&fe));
    let (session, _, inc) = deploy(&fe, &c, SERVICE, 10);
    // Renewal stops. Nothing else changes.
    let watch = c.watch.as_ref().unwrap();
    watch.stop_renewal();
    assert!(!watch.renewing());
    // The first window: 60 s from the bind.
    let bound = c.local_expires_at(session);
    assert!(bound <= now() + 60);

    let endpoint = c.endpoint();
    let mut held = connect_when_served(&endpoint);
    held.query("select 1").unwrap();
    let mut lost_at = None;
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        let t = now();
        if fresh_query(&endpoint).is_err() {
            lost_at = Some(t);
            break;
        }
        assert!(
            t < bound,
            "a new connection succeeded {} s past the session bound",
            t - bound
        );
        std::thread::sleep(Duration::from_secs(2));
    }
    let lost_at = lost_at.expect("access never ended");
    assert!(
        lost_at + 5 >= bound && lost_at <= bound + 3,
        "access ended {} s from the 60 s session bound",
        lost_at as i64 - bound as i64
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while held.query("select 1").is_ok() {
        assert!(Instant::now() < deadline, "the held connection survived");
        std::thread::sleep(Duration::from_millis(250));
    }
    let v = c.rt.session_view(me(), session).unwrap();
    assert_eq!(v.local_expires_at, bound, "renewed after stop");
    fe.stop(SERVICE, 30, &inc);
}

#[test]
fn a_watcher_bind_whose_intent_differs_from_fastenv_s_record_is_refused_and_starts_no_broker() {
    let fe = fastenv("mismatch");
    let c = core("mismatch", Some(&fe));
    let inc = fe.prepare(SERVICE, 10);
    let rec = fe.server.prepared_activation(&inc).unwrap();
    // The caller states a digest of its own. The session is prepared with it,
    // so core itself would accept it: only fastenv's record refuses it.
    let mut claimed = rec.clone();
    claimed.digest = [0xee; 32];
    let session = c.prepare(&claimed);
    match c.watcher_bind(session, &claimed) {
        Message::RuntimeRefused { code, reason } => {
            assert_eq!((code, reason.as_str()), (105, "Mismatch"));
        }
        other => panic!("bound on a stated digest: {other:?}"),
    }
    // An incarnation fastenv never prepared.
    let mut made_up = rec.clone();
    made_up.incarnation_id = *b"legacy-launcher!";
    // Its own nonce: core refuses a prepare that reuses one (`Replay`).
    made_up.nonce = [0x42; 16];
    let s2 = c.prepare(&made_up);
    match c.watcher_bind(s2, &made_up) {
        Message::RuntimeRefused { code, reason } => {
            assert_eq!((code, reason.as_str()), (102, "UnknownIncarnation"));
        }
        other => panic!("bound a made-up incarnation: {other:?}"),
    }
    for s in [session, s2] {
        assert_eq!(
            c.rt.session_view(me(), s).unwrap().local,
            LocalState::Inactive
        );
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(!c.endpoint().exists(), "a broker started on a refused bind");
    assert!(c
        .watch
        .as_ref()
        .unwrap()
        .watcher()
        .bound_sessions()
        .is_empty());
}

#[test]
fn without_an_enrolled_fastenv_the_daemon_answers_the_watcher_bind_unavailable() {
    let fe = fastenv("none");
    let c = core("none", None);
    let inc = fe.prepare(SERVICE, 10);
    let rec = fe.server.prepared_activation(&inc).unwrap();
    let session = c.prepare(&rec);
    assert_eq!(
        c.watcher_bind(session, &rec),
        Message::Error(ErrorCode::Unavailable)
    );
}

// ---- the shipped binary ---------------------------------------------------------

/// Runs the shipped `ccsd` with `args` until it prints its listening line or
/// exits, and returns the child (if it listens) and its stderr so far.
fn ccsd(args: &[String]) -> (Option<std::process::Child>, Arc<Mutex<String>>) {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd");
    let err = Arc::new(Mutex::new(String::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let sink = Arc::clone(&err);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            sink.lock().unwrap().push_str(&line);
            if line.contains("listening on") {
                let _ = tx.send(true);
            }
            line.clear();
        }
        let _ = tx.send(false);
    });
    match rx.recv_timeout(LISTEN_WAIT) {
        Ok(true) => (Some(child), err),
        _ => {
            let status = child.wait().unwrap();
            assert_eq!(status.code(), Some(2), "{}", err.lock().unwrap());
            (None, err)
        }
    }
}

#[test]
fn the_shipped_ccsd_enrolls_fastenv_by_flag_and_refuses_a_missing_or_foreign_one_by_name() {
    let d = private_dir("bin");
    // A socket this UID serves. It accepts and never answers, so a bind
    // through it finds the source unavailable.
    let sock = d.path().join("fastenv.sock");
    let _listener = UnixListener::bind(&sock).unwrap();
    let token = d.path().join("token");
    private_write(&token, "a-token\n");
    let key = d.path().join("receipt.key");
    private_write(&key, &ReceiptSigner::generate().unwrap().to_key_text());
    let body = json!({
        "socket": sock,
        "peer_uid": me(),
        "token_file": token,
        "receipt_key_file": key,
        "domain": DOMAIN,
        "audience": AUDIENCE,
        "issuer_id": hex(&ISSUER),
        "key_epoch": 3,
    });
    let args = |tag: &str, body: &Value| -> (Vec<String>, PathBuf) {
        let f = d.path().join(format!("{tag}.json"));
        std::fs::write(&f, body.to_string()).unwrap();
        let store = d.path().join(format!("store-{tag}"));
        (
            vec![
                "--socket".into(),
                d.path().join(format!("{tag}.sock")).display().to_string(),
                "--allow-uid".into(),
                me().to_string(),
                "--test-software-seal".into(),
                "--store".into(),
                store.display().to_string(),
                "--create-store".into(),
                "--fastenv".into(),
                f.display().to_string(),
            ],
            store,
        )
    };
    let refused = |tag: &str, body: &Value, words: &[&str]| {
        let (a, store) = args(tag, body);
        let (child, err) = ccsd(&a);
        assert!(child.is_none(), "{tag} started");
        let err = err.lock().unwrap().clone();
        for w in words {
            assert!(err.contains(w), "{tag}: {err:?} does not name {w:?}");
        }
        assert!(
            !store.exists(),
            "{tag}: a store was created before the refusal"
        );
    };

    let mut b = body.clone();
    b["socket"] = json!(d.path().join("absent.sock"));
    refused("missing-socket", &b, &["--fastenv", "socket", "missing"]);
    let mut b = body.clone();
    b["peer_uid"] = json!(me() + 1);
    refused("foreign-socket", &b, &["--fastenv", "socket", "is foreign"]);
    let mut b = body.clone();
    b["token_file"] = json!(d.path().join("no-token"));
    refused("missing-token", &b, &["--fastenv", "token_file", "missing"]);
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    refused(
        "foreign-key",
        &body,
        &["--fastenv", "receipt_key_file", "is foreign"],
    );
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();

    // A complete enrollment: the daemon serves the watcher bind, which reads
    // fastenv itself, and closes its store cleanly with the renewer stopped.
    let (a, _store) = args("ok", &body);
    let (child, err) = ccsd(&a);
    let mut child = child.unwrap_or_else(|| panic!("{}", err.lock().unwrap()));
    assert!(err
        .lock()
        .unwrap()
        .contains("and an enrolled fastenv watcher"));
    let core_sock = d.path().join("ok.sock");
    let mut s = UnixStream::connect(&core_sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [1; 16],
            message: Message::WatcherSessionBind {
                session_id: [5; 16],
                domain: DOMAIN.into(),
                deployment: "dep".into(),
                service_id: [1; 16],
                generation: 1,
                incarnation_id: [2; 16],
                digest: [4; 32],
                nonce: [3; 16],
            },
        },
    )
    .unwrap();
    match read_frame(&mut s).unwrap().message {
        Message::RuntimeRefused { code, reason } => {
            assert_eq!((code, reason.as_str()), (101, "SourceUnavailable"));
        }
        other => panic!("watcher bind: {other:?}"),
    }
    drop(s);
    // SAFETY: SIGTERM to the pid of our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let status = child.wait().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let err = err.lock().unwrap().clone();
    assert!(status.success(), "{err}");
    assert!(err.contains("store closed cleanly"), "{err}");
}
