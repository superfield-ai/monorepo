//! The real `ccsd-proxy` process reports one `ProxyEvent` per request to the
//! real `ccsd-monitor` process over a Unix stream socket (feature
//! `ccsd-m4-proxy-emits-events-to-monitor`).
//!
//! Every test starts the real `ccsd-proxy` binary and, except the wire-spy
//! tests, the real `ccsd-monitor` binary (`--kind proxy`). Core is the real
//! `Runtime` behind the real daemon socket, in this process. The monitor and the
//! proxy talk to it over that socket. The upstream is a planted local TLS
//! server. The monitor's events are read off its own log lines, and its gaps off
//! core's journal (`Runtime::monitor_gaps`).
//!
//! What is fixture: the upstream, the credential (`SYNTHETIC-...`), the host
//! (one UID plays administrator, broker, monitor and client), no provider. This
//! is developer-host (advisory) evidence.
//!
//! Not proven here: a proxy under a broker UID other than the monitor's (a
//! 0600 socket owned by the monitor UID cannot be reached by another UID, so
//! that needs an operator group or ACL this feature does not create), events
//! the proxy wrote into the kernel buffer that a killed monitor never read (no
//! count holds them, the restarted monitor's `Restart` gap does), a core cursor
//! past a restarted monitor's queue at process level, and a real agent.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::policy::{Constraints, DeliveryMode, Mode, Policy, RuleKind, Selectors, SourceMode};
use ccsd_core::proxy::PerRunCa;
use ccsd_core::runtime::{Config as RuntimeConfig, Runtime, SessionIds};
use ccsd_protocol::request::AdapterSpec;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
const SOURCE: &str = "proxy-events";
const DEST: &str = "api.example.test:8443";
const TEST_SECRET: &[u8] = b"SYNTHETIC-TOKEN-e2e-secret-key-123";
const PLANT: &str = "PLANTEDCREDENTIALa1b2c3d4e5";
const GOOD_REQ: &[u8] =
    b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi";

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn real_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn adapter() -> AdapterSpec {
    AdapterSpec {
        name: "test-adapter".into(),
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

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

// ---- core, in this process --------------------------------------------------

struct Core {
    dir: tempfile::TempDir,
    socket: PathBuf,
    runtime: Arc<Runtime>,
    session_id: [u8; 16],
    incarnation_id: [u8; 16],
}

async fn core() -> Core {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = private_dir();
    let socket = dir.path().join("core.sock");
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let uid = me();
    let mut cfg = RuntimeConfig::new(&store, STORE);
    cfg.admins = BTreeSet::from([uid]);
    cfg.responders = BTreeSet::from([uid]);
    cfg.monitors = BTreeSet::from([uid]);
    cfg.brokers = [(uid, "test-adapter".to_string())].into_iter().collect();
    cfg.adapters = [("test-adapter".to_string(), adapter())]
        .into_iter()
        .collect();
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let mut p = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![ccsd_core::policy::Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([ccsd_core::policy::Action::Authorize]),
                uids: BTreeSet::from([uid]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                scopes: Some(BTreeSet::from(["chat".to_string()])),
                destinations: None,
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: std::collections::BTreeMap::new(),
    };
    // Optional: the proxy keeps working while the monitor is down, which is
    // what the transport-loss test needs. The loss is still counted.
    p.sources.insert(SOURCE.into(), SourceMode::Optional);
    rt.apply_policy(uid, &p.encode()).unwrap();
    rt.init_vault(uid).unwrap();
    rt.import_secret(
        uid,
        uid,
        "/app/key",
        1,
        "test-adapter",
        Zeroizing::new(TEST_SECRET.to_vec()),
    )
    .unwrap();
    let incarnation_id = [42u8; 16];
    let ids = SessionIds {
        service_id: [1u8; 16],
        incarnation_id,
        nonce: [2u8; 16],
        digest: [3u8; 32],
        job_deadline: Some(real_now() + 99_999),
    };
    let req = ccsd_core::policy::Request {
        action: ccsd_core::policy::Action::Authorize,
        uid,
        path: "/app/key".into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: Some(300),
        scopes: BTreeSet::from(["chat".to_string()]),
        destination: None,
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let session_id = rt.prepare_session(uid, ids, req).unwrap();
    let ev = ccsd_core::runtime::Evidence {
        incarnation_id,
        nonce: [2u8; 16],
        service_id: [1u8; 16],
        digest: [3u8; 32],
        observed_at: real_now(),
    };
    rt.bind_session(uid, session_id, ev).unwrap();
    let daemon = Daemon::bind(DaemonConfig {
        socket_path: socket.clone(),
        allowed_uids: BTreeSet::from([uid]),
        frame_deadline: Duration::from_secs(5),
    })
    .unwrap()
    .with_runtime(Arc::clone(&rt));
    tokio::spawn(daemon.run());
    let started = Instant::now();
    while !socket.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(started.elapsed() < Duration::from_secs(5), "core socket");
    }
    Core {
        dir,
        socket,
        runtime: rt,
        session_id,
        incarnation_id,
    }
}

// ---- the planted upstream ---------------------------------------------------

struct Upstream {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<Vec<u8>>>>,
}

async fn upstream() -> (Upstream, PerRunCa) {
    let ca = PerRunCa::generate().unwrap();
    let (cert, key): (CertificateDer<'static>, PrivateKeyDer<'static>) =
        ca.issue_server_cert("api.example.test").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut sc = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    sc.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(sc));
    let rec = Arc::clone(&received);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let (acceptor, rec) = (acceptor.clone(), Arc::clone(&rec));
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let mut buf = vec![0u8; 8192];
                    if let Ok(n) = tls.read(&mut buf).await {
                        if n > 0 {
                            rec.lock().unwrap().push(buf[..n].to_vec());
                            let _ = tls
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nContent-Type: text/plain\r\n\r\nupstream-pong")
                                .await;
                        }
                    }
                }
            });
        }
    });
    (Upstream { addr, received }, ca)
}

// ---- the monitor process ----------------------------------------------------

struct Monitor {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Monitor {
    fn start(core: &Core, socket: &Path) -> Monitor {
        let key = core.dir.path().join("fp.key");
        if !key.exists() {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&key)
                .unwrap();
            std::io::Write::write_all(&mut f, "ab".repeat(32).as_bytes()).unwrap();
        }
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-monitor").unwrap().leak())
            .arg("--core-socket")
            .arg(&core.socket)
            .args(["--monitor-uid", &me().to_string()])
            .args(["--source", SOURCE, "--kind", "proxy"])
            .arg("--path")
            .arg(socket)
            .arg("--fingerprint-key-file")
            .arg(&key)
            .args(["--poll-ms", "25"])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let (l, mut r) = (
            Arc::clone(&lines),
            BufReader::new(child.stderr.take().unwrap()),
        );
        std::thread::spawn(move || loop {
            let mut s = String::new();
            match r.read_line(&mut s) {
                Ok(0) | Err(_) => break,
                Ok(_) => l.lock().unwrap().push(s.trim_end().to_string()),
            }
        });
        let m = Monitor { child, lines };
        m.wait_line("opened at generation", 20);
        m
    }

    fn all(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    fn wait_line(&self, needle: &str, secs: u64) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(l) = self.all().into_iter().find(|l| l.contains(needle)) {
                return l;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle}; monitor said {:?}",
                self.all()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn events(&self) -> Vec<String> {
        self.all()
            .into_iter()
            .filter(|l| l.contains("proxy event:"))
            .collect()
    }

    fn kill(&mut self) {
        // The exact PID, never a pattern.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.kill();
    }
}

// ---- the proxy process ------------------------------------------------------

struct Proxy {
    child: Child,
    addr: SocketAddr,
    ca_pem: String,
    _dir: tempfile::TempDir,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_proxy(core: &Core, up: &Upstream, up_ca: &PerRunCa, sock: &Path, extra: &[&str]) -> Proxy {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("upstream-ca.pem"), up_ca.cert_pem()).unwrap();
    let ca_out = dir.path().join("child-ca.pem");
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-proxy").unwrap().leak())
        .arg("--core-socket")
        .arg(&core.socket)
        .args(["--broker-uid", &me().to_string()])
        .args(["--session-id", &hex(&core.session_id)])
        .args(["--incarnation-id", &hex(&core.incarnation_id)])
        .args(["--listen", "127.0.0.1:0"])
        .arg("--ca-out")
        .arg(&ca_out)
        .arg("--upstream-ca")
        .arg(dir.path().join("upstream-ca.pem"))
        .args(["--path", "/app/key", "--adapter", "test-adapter"])
        .args(["--auth-header", "authorization", "--auth-prefix", "Bearer "])
        .args(["--method", "GET", "--method", "POST"])
        .args(["--allow-destination", DEST, "--scope", "chat"])
        .args(["--test-pin-upstream", &up.addr.to_string()])
        .arg("--monitor-socket")
        .arg(sock)
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr: SocketAddr = line
        .trim()
        .strip_prefix("listening ")
        .unwrap_or_else(|| panic!("no listening line: {line:?}"))
        .parse()
        .unwrap();
    let ca_pem = std::fs::read_to_string(ca_out).unwrap();
    Proxy {
        child,
        addr,
        ca_pem,
        _dir: dir,
    }
}

/// How long one proxied exchange may take, start to close. The proxy ends
/// every exchange by closing the connection: after the upstream's answer, and
/// after a refusal (`Connection: close`). So the reply is read to that close,
/// never to a pause: a loaded host can be silent longer than any short idle
/// limit before the proxied answer arrives.
const EXCHANGE_DEADLINE: Duration = Duration::from_secs(30);

async fn read_all(s: &mut (impl AsyncReadExt + Unpin)) -> String {
    let mut all = Vec::new();
    let mut buf = vec![0u8; 4096];
    let deadline = tokio::time::Instant::now() + EXCHANGE_DEADLINE;
    loop {
        match tokio::time::timeout_at(deadline, s.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => all.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&all).into_owned()
}

/// One request through the proxy by CONNECT to `dest`, then `req` over TLS.
async fn request_via(p: &Proxy, dest: &str, req: &[u8]) -> String {
    let mut c = TcpStream::connect(p.addr).await.unwrap();
    c.write_all(format!("CONNECT {dest} HTTP/1.1\r\nHost: {dest}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut first = [0u8; 256];
    let n = c.read(&mut first).await.unwrap();
    let head = String::from_utf8_lossy(&first[..n]).into_owned();
    if !head.starts_with("HTTP/1.1 200 Connection Established") {
        return head;
    }
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut std::io::Cursor::new(p.ca_pem.as_bytes())) {
        roots.add(cert.unwrap()).unwrap();
    }
    let cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut tls = TlsConnector::from(Arc::new(cfg))
        .connect(
            ServerName::try_from("api.example.test".to_string()).unwrap(),
            c,
        )
        .await
        .unwrap();
    tls.write_all(req).await.unwrap();
    read_all(&mut tls).await
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let pat = format!("{key}=");
    let at = line.find(&pat).unwrap() + pat.len();
    line[at..].split(' ').next().unwrap()
}

fn sock_in(core: &Core) -> PathBuf {
    core.dir.path().join("proxy-events.sock")
}

fn gaps(core: &Core) -> usize {
    core.runtime.monitor_gaps(me(), SOURCE).unwrap().len()
}

// ---- tests ------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_monitor_sees_one_event_per_request_with_destination_status_and_sizes() {
    let core = core().await;
    let (up, ca) = upstream().await;
    let sock = sock_in(&core);
    let monitor = Monitor::start(&core, &sock);
    let md = std::fs::metadata(&sock).unwrap();
    assert_eq!(md.mode() & 0o777, 0o600, "the socket is owner-only");
    assert_eq!(md.uid(), me());
    let proxy = start_proxy(&core, &up, &ca, &sock, &[]);

    let ok = request_via(&proxy, DEST, GOOD_REQ).await;
    assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
    // A refusal is an event too: a destination the operator did not allow.
    let refused = request_via(&proxy, "other.example.test:443", b"").await;
    assert!(refused.starts_with("HTTP/1.1 403 Forbidden"), "{refused}");
    // A request the adapter refuses (method not allowed) is the third.
    let bad = request_via(
        &proxy,
        DEST,
        b"DELETE /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\n\r\n",
    )
    .await;
    assert!(!bad.starts_with("HTTP/1.1 200"), "{bad}");

    let events = wait_for("three events", 20, || {
        let e = monitor.events();
        (e.len() >= 3).then_some(e)
    });
    assert_eq!(events.len(), 3, "one event per request: {events:?}");
    assert_eq!(field(&events[0], "destination"), DEST);
    assert_eq!(field(&events[0], "status"), "200");
    assert_eq!(
        field(&events[0], "request_bytes"),
        GOOD_REQ.len().to_string()
    );
    assert!(
        field(&events[0], "response_bytes").parse::<u64>().unwrap() >= 13,
        "{}",
        events[0]
    );
    assert_eq!(field(&events[1], "destination"), "refused.invalid");
    assert_eq!(field(&events[1], "status"), "403");
    assert_ne!(field(&events[2], "status"), "200");
    let ids: Vec<u64> = events
        .iter()
        .map(|e| field(e, "id").parse().unwrap())
        .collect();
    assert_eq!(ids, vec![1, 2, 3], "ids are the proxy's own counter");
    assert_eq!(
        up.received.lock().unwrap().len(),
        1,
        "only the good request was forwarded"
    );
    // A clean sequence is no gap and no malformed record.
    assert_eq!(gaps(&core), 0);
    assert!(!monitor.all().iter().any(|l| l.contains("proxy coverage")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_planted_credential_never_appears_in_an_event_or_any_monitor_output() {
    let core = core().await;
    let (up, ca) = upstream().await;
    let sock = sock_in(&core);
    let monitor = Monitor::start(&core, &sock);
    let proxy = start_proxy(&core, &up, &ca, &sock, &[]);

    // A planted credential in a destination host label, in the path, in the
    // query and in a header value.
    let dest = format!("{}.evil.example.test:443", PLANT.to_lowercase());
    let _ = request_via(&proxy, &dest, b"").await;
    let req = format!(
        "POST /v1/chat/{PLANT}?key={PLANT} HTTP/1.1\r\nHost: api.example.test:8443\r\nX-Planted: {PLANT}\r\nContent-Length: 2\r\n\r\nhi"
    );
    let _ = request_via(&proxy, DEST, req.as_bytes()).await;
    let _ = request_via(&proxy, DEST, GOOD_REQ).await;

    let events = wait_for("three events", 20, || {
        let e = monitor.events();
        (e.len() >= 3).then_some(e)
    });
    let everything = monitor.all().join("\n");
    for needle in [
        PLANT,
        &PLANT.to_lowercase(),
        std::str::from_utf8(TEST_SECRET).unwrap(),
    ] {
        assert!(
            !everything.contains(needle),
            "{needle} reached the monitor output: {everything}"
        );
    }
    assert_eq!(events.len(), 3);
    assert_eq!(field(&events[0], "destination"), "refused.invalid");
}

/// A Unix socket this test owns, standing where the monitor stands, that
/// records the raw bytes the proxy sends.
fn spy(sock: &Path) -> Arc<Mutex<Vec<u8>>> {
    let listener = UnixListener::bind(sock).unwrap();
    let wire = Arc::new(Mutex::new(Vec::new()));
    let w = Arc::clone(&wire);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let w = Arc::clone(&w);
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                while let Ok(n) = c.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    w.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        }
    });
    wire
}

async fn planted_wire(extra: &[&str]) -> String {
    let core = core().await;
    let (up, ca) = upstream().await;
    let dir = private_dir();
    let sock = dir.path().join("spy.sock");
    let wire = spy(&sock);
    let proxy = start_proxy(&core, &up, &ca, &sock, extra);
    let dest = format!("{}.evil.example.test:443", PLANT.to_lowercase());
    let _ = request_via(&proxy, &dest, b"").await;
    let req = format!(
        "POST /v1/chat/{PLANT}?key={PLANT} HTTP/1.1\r\nHost: api.example.test:8443\r\nX-Planted: {PLANT}\r\nContent-Length: 2\r\n\r\nhi"
    );
    let _ = request_via(&proxy, DEST, req.as_bytes()).await;
    let _ = request_via(&proxy, DEST, GOOD_REQ).await;
    wait_for("three lines on the wire", 20, || {
        let w = wire.lock().unwrap();
        (w.iter().filter(|b| **b == b'\n').count() >= 3)
            .then(|| String::from_utf8_lossy(&w).into_owned())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wire_bytes_hold_no_planted_credential_and_no_injected_one() {
    let wire = planted_wire(&[]).await;
    assert!(wire.starts_with("ccsd-proxy-event/1 1 "), "{wire}");
    for needle in [
        PLANT,
        &PLANT.to_lowercase(),
        "SYNTHETIC-TOKEN",
        "x-planted",
        "/v1/chat",
        "key=",
    ] {
        assert!(
            !wire.to_lowercase().contains(&needle.to_lowercase()),
            "{needle} on the wire: {wire}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn defeat_run_an_event_that_carries_the_request_line_fails_the_secret_test() {
    let wire = planted_wire(&["--test-defeat-leak-request-line"]).await;
    assert!(
        wire.to_lowercase().contains(&PLANT.to_lowercase()),
        "the defeated proxy must put the planted bytes on the wire, or the secret test proves nothing: {wire}"
    );
}

/// Sends `n` requests, each answered, and returns once all are.
async fn traffic(p: &Proxy, n: usize) {
    for _ in 0..n {
        let started = Instant::now();
        let r = request_via(p, DEST, GOOD_REQ).await;
        assert!(
            r.starts_with("HTTP/1.1 200 OK"),
            "a proxied request failed after {:?}: {r}",
            started.elapsed()
        );
    }
}

/// The loss scenario: kill the monitor, send `down` requests, restart it, send
/// one more, and return the restarted monitor's coverage line and gap count.
async fn kill_scenario(extra: &[&str], down: usize) -> (Monitor, Core, Proxy) {
    let core = core().await;
    let (up, ca) = upstream().await;
    let sock = sock_in(&core);
    let mut monitor = Monitor::start(&core, &sock);
    let proxy = start_proxy(&core, &up, &ca, &sock, extra);
    traffic(&proxy, 2).await;
    wait_for("two events", 20, || {
        (monitor.events().len() >= 2).then_some(())
    });
    monitor.kill();
    // The monitor is gone: every request must still succeed.
    traffic(&proxy, down).await;
    let monitor = Monitor::start(&core, &sock);
    // The proxy reconnects when it has something to say or a loss to report.
    traffic(&proxy, 1).await;
    (monitor, core, proxy)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_monitor_killed_mid_traffic_shows_a_counted_gap_and_no_request_failed() {
    let (monitor, core, proxy) = kill_scenario(&[], 3).await;
    let line = monitor.wait_line("proxy coverage: dropped_events=3", 20);
    assert_eq!(field(&line, "dropped_events"), "3", "{line}");
    assert_eq!(field(&line, "complete"), "false", "{line}");
    wait_for("the gap in core's journal", 20, || {
        (gaps(&core) >= 1).then_some(())
    });
    // The event after the reconnect is still seen, with the proxy's own ids:
    // two before the kill, three while down, so the next is the sixth.
    let e = wait_for("the post-reconnect event", 20, || {
        monitor.events().into_iter().next()
    });
    assert_eq!(field(&e, "id"), "6", "{e}");
    drop(proxy);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn defeat_run_an_emitter_that_skips_the_drop_counter_loses_events_silently() {
    let (monitor, _core, proxy) = kill_scenario(&["--test-defeat-skip-drop-counter"], 3).await;
    // The post-reconnect event arrives, so the proxy is plainly talking.
    wait_for("the post-reconnect event", 20, || {
        monitor.events().into_iter().next()
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !monitor
            .all()
            .iter()
            .any(|l| l.contains("proxy coverage:") && !l.contains("dropped_events=0")),
        "with the counter skipped the monitor counted no lost event: the real test's assertion (dropped_events=3) fails here"
    );
    assert!(!monitor.all().iter().any(|l| l.contains("dropped_events=3")));
    drop(proxy);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_with_another_uid_is_refused_and_a_foreign_file_at_the_path_is_not_removed() {
    // The UID check is the same code the monitor runs. This process is the one
    // UID of the host, so the refusal of a different UID is proven in the
    // module's own check: an allowed UID that is not ours refuses us.
    let core = core().await;
    let sock = sock_in(&core);
    let stream = ccsd_core::proxy_source::ProxyStream::new(4096);
    let link = ccsd_core::proxy_receiver::spawn(&sock, me() + 1, stream.clone()).unwrap();
    let mut c = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let _ = std::io::Write::write_all(&mut c, b"ccsd-proxy-event/1 1 x\n");
    wait_for("the refusal", 10, || {
        (link.rejected_peers() >= 1).then_some(())
    });
    assert_eq!(stream.frontier(), 0, "a refused peer's bytes were not read");
    // A regular file where the socket should be is refused, not deleted.
    let file = core.dir.path().join("not-a-socket");
    std::fs::write(&file, b"keep").unwrap();
    assert!(ccsd_core::proxy_receiver::spawn(&file, me(), stream).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"keep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxy_that_dies_is_a_source_unavailable_and_one_that_ends_cleanly_is_not() {
    let core = core().await;
    let (up, ca) = upstream().await;
    let sock = sock_in(&core);
    let monitor = Monitor::start(&core, &sock);

    // A clean shutdown (SIGTERM, to the exact PID) sends the bye line.
    let mut clean = start_proxy(&core, &up, &ca, &sock, &[]);
    traffic(&clean, 1).await;
    wait_for("the event", 20, || {
        (!monitor.events().is_empty()).then_some(())
    });
    // SAFETY: signals the one child this test started, by its exact PID.
    unsafe { libc::kill(clean.child.id() as i32, libc::SIGTERM) };
    let _ = clean.child.wait();
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !monitor.all().iter().any(|l| l.contains("transport down")),
        "a clean end must not pause the source: {:?}",
        monitor.all()
    );

    // A killed proxy is a source unavailable. The proxy connects to the
    // monitor lazily, from a helper thread, once it has an event to send, so
    // its event reaching the monitor is what shows the transport is up. A kill
    // before that would end no connection, and there would be no transport to
    // lose.
    let mut dying = start_proxy(&core, &up, &ca, &sock, &[]);
    traffic(&dying, 1).await;
    wait_for("the dying proxy's event", 20, || {
        (monitor.events().len() >= 2).then_some(())
    });
    let _ = dying.child.kill();
    let _ = dying.child.wait();
    monitor.wait_line("transport down", 20);
    // A new proxy lifts it.
    let again = start_proxy(&core, &up, &ca, &sock, &[]);
    traffic(&again, 1).await;
    monitor.wait_line("transport connected", 20);
}
