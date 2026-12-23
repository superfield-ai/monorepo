//! The shipped `ccsd` binary starts and supervises the real `ccsd-proxy`
//! (feature `ccsd-m2-installer-starts-proxy-per-session`, ADR 0009).
//!
//! Every test starts the real `ccsd` binary with `--store` and talks to it
//! only over its Unix socket. The proxy is the real `ccsd-proxy` binary that
//! `ccsd` starts itself. The upstream is a fixture TLS server on loopback. No
//! real provider and no real credential is involved.
//!
//! The UIDs are the development host's one UID: this process is the
//! administrator, the session's principal and the workload, and the proxy runs
//! as the same UID. Core decides `ReleaseToBroker` from the socket's kernel
//! peer UID. NOT PROVEN here: a proxy supervised under a second real UID (the
//! cross-UID cases are `launch_path_for` unit tests with a fake daemon UID in
//! `src/proxy_supervisor_tests.rs`), and a real provider.
//!
//! - `the_daemon_starts_the_proxy_of_a_bound_workload_restarts_it_and_replaces_it_on_a_new_bind`:
//!   no proxy before a bind. A bind starts `ccsd-proxy` as the broker UID on
//!   that session. The credential is in no
//!   argument, environment variable or file of the supervised process. A
//!   killed proxy is started again. A new bind replaces it. Stopping `ccsd`
//!   stops it.
//! - `defeat_run_without_a_configured_proxy_workload_no_proxy_serves_the_bound_session`:
//!   the same bind with no `--proxy-workload`: nothing listens.
//! - `with_http_adapter_the_real_daemon_and_proxy_reach_the_upstream_with_the_credential`:
//!   the daemon started with `--http-adapter` registers the adapter, and a
//!   request through its proxy reaches the upstream with the credential in the
//!   declared header and in no argument, environment variable or file. The
//!   first test above is its defeat run: the same daemon with the broker as a
//!   `--pg-broker` and no adapter ends in `NoAdapter` with nothing upstream.
//! - `a_proxy_under_another_uid_without_the_capabilities_refuses_to_start_by_name`.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::broker_supervisor::{workload_service_id, Programs, Supervisor, Target};
use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::proxy::PerRunCa;
use ccsd_core::proxy_workload::ProxyWorkload;
use ccsd_core::runtime::{Clock, Config as RuntimeConfig, Evidence, Runtime, SessionIds};
use ccsd_protocol::request::AdapterSpec;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use zeroize::Zeroizing;

const PROVIDER: &str = "http-app";
const PATH: &str = "/app/key";
const SCOPE: &str = "chat";
const WORKLOAD: &str = "web";
const DEST: &str = "api.example.test:8443";
const SECRET: &str = "SYNTHETIC-TOKEN-daemon-proxy-4c1e9a7b";
const DIGEST: [u8; 32] = [8; 32];
const REQ: &[u8] =
    b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi";

fn me() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(s: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the pid exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

// ---- the ccsd process -------------------------------------------------------

struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    fn start(socket: &Path, args: &[String]) -> Ccsd {
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(socket)
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ccsd did not start: {}", stderr.lock().unwrap());
        }
        Ccsd {
            child,
            socket: socket.to_path_buf(),
            stderr,
        }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn created_store_id(&self) -> [u8; 16] {
        let err = self.stderr();
        let line = err
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {err}"));
        unhex16(line.rsplit(' ').next().unwrap())
    }

    fn ok(&self, message: Message) -> Message {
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
        let reply = read_frame(&mut s).unwrap().message;
        assert!(
            !matches!(reply, Message::RuntimeRefused { .. } | Message::Error(_)),
            "refused: {reply:?}"
        );
        reply
    }

    fn stop(mut self) -> String {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = self.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let err = self.stderr();
        assert!(status.success(), "ccsd exited {status}: {err}");
        err
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ---- the deployment ---------------------------------------------------------

struct Deployment {
    store: tempfile::TempDir,
    _sock: tempfile::TempDir,
    conf: tempfile::TempDir,
    ccsd: Ccsd,
    listen: SocketAddr,
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn proxy_file(conf: &Path, broker_uid: u32, listen: SocketAddr, upstream: SocketAddr) -> PathBuf {
    let f = conf.join("proxy-workload.json");
    let body = serde_json::json!({
        "workload": WORKLOAD,
        "workload_uid": me(),
        "broker_uid": broker_uid,
        "broker_gid": broker_uid,
        "listen": listen.to_string(),
        "ca_out": conf.join("child-ca.pem"),
        "upstream_ca": conf.join("upstream-ca.pem"),
        "path": PATH,
        "adapter": "test-adapter",
        "auth_header": "authorization",
        "auth_prefix": "Bearer ",
        "methods": ["GET", "POST"],
        "allowed_destinations": [DEST],
        "scopes": [SCOPE],
        "test_pin_upstream": upstream.to_string(),
    });
    std::fs::write(&f, body.to_string()).unwrap();
    f
}

/// A created store whose ccsd has `extra` flags, a policy that lets this UID
/// reach the destination through a broker, and the credential in the vault.
///
/// With `http_adapter` the broker is registered by `--http-adapter` as an HTTP
/// broker with the `test-adapter` adapter. Without it the same UID is a
/// `--pg-broker` of the same provider, which has no HTTP adapter.
fn deploy(
    upstream: SocketAddr,
    upstream_ca: &PerRunCa,
    with_proxy: bool,
    http_adapter: bool,
) -> Deployment {
    let store = private_dir();
    let sock = private_dir();
    let conf = private_dir();
    std::fs::write(conf.path().join("upstream-ca.pem"), upstream_ca.cert_pem()).unwrap();
    let listen: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let uid = me().to_string();
    let mut args: Vec<String> = vec![
        "--allow-uid".into(),
        uid.clone(),
        "--test-software-seal".into(),
        "--store".into(),
        store.path().display().to_string(),
        "--create-store".into(),
        "--admin".into(),
        uid.clone(),
        "--responder".into(),
        uid.clone(),
    ];
    if http_adapter {
        let f = conf.path().join("http-adapter.json");
        let body = serde_json::json!({
            "broker_uid": me(),
            "provider": PROVIDER,
            "name": "test-adapter",
            "methods": ["GET", "POST"],
            "auth_header": "authorization",
            "auth_prefix": "Bearer ",
            "max_body": 4096,
        });
        std::fs::write(&f, body.to_string()).unwrap();
        args.extend(["--http-adapter".into(), f.display().to_string()]);
    } else {
        args.extend(["--pg-broker".into(), format!("{uid}={PROVIDER}")]);
    }
    if with_proxy {
        let file = proxy_file(conf.path(), me(), listen, upstream);
        args.extend([
            "--proxy-workload".into(),
            file.display().to_string(),
            "--proxy-bin".into(),
            (&*std::env::var("CARGO_BIN_EXE_ccsd-proxy").unwrap().leak()).into(),
        ]);
    }
    let ccsd = Ccsd::start(&sock.path().join("core.sock"), &args);
    let store_id = ccsd.created_store_id();
    let policy = Policy {
        store_id,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app-proxy".into(),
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
                destinations: Some(BTreeSet::from([DEST.to_string()])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    };
    ccsd.ok(Message::PolicyApply {
        policy: policy.encode(),
    });
    ccsd.ok(Message::VaultInit);
    ccsd.ok(Message::VaultImport {
        owner_uid: me(),
        path: PATH.into(),
        tier: 1,
        provider: PROVIDER.into(),
        material: SECRET.as_bytes().to_vec(),
    });
    Deployment {
        store,
        _sock: sock,
        conf,
        ccsd,
        listen,
    }
}

/// `ccsd-ctl session bind` for [`WORKLOAD`] as this UID, the administrator.
/// Returns the session ID.
fn ctl_bind(socket: &Path) -> [u8; 16] {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .arg("--socket")
        .arg(socket)
        .args(["session", "bind", "--workload", WORKLOAD])
        .args(["--uid", &me().to_string(), "--path", PATH])
        .args(["--destination", DEST, "--scope", SCOPE])
        .args(["--digest", &format!("sha256:{}", hex(&DIGEST))])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "session bind: {text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let words: Vec<&str> = text.split_whitespace().collect();
    match words.as_slice() {
        ["--session-id", s, "--incarnation-id", _] => unhex16(s),
        other => panic!("unexpected bind output {other:?}"),
    }
}

/// The pid of start number `n` of the supervised proxy, from ccsd's log.
fn supervised_pid(ccsd: &Ccsd, n: u64) -> u32 {
    let want = format!("start {n} session");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let err = ccsd.stderr();
        if let Some(line) = err
            .lines()
            .find(|l| l.contains("started ccsd-proxy") && l.contains(&want))
        {
            let words: Vec<&str> = line.split_whitespace().collect();
            let i = words.iter().position(|w| *w == "pid").unwrap();
            return words[i + 1].parse().unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "ccsd never logged proxy start {n}: {err}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---- the fixture upstream and the child's client ----------------------------

struct Upstream {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<Vec<u8>>>>,
    running: Arc<AtomicBool>,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

/// Every test here that uses TLS starts its upstream first, so this installs the
/// process's rustls provider for the upstream and for [`try_request`]. A test must not
/// lean on a sibling for it: each one can run alone in its own process.
async fn start_upstream(ca: &PerRunCa) -> Upstream {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (cert, key) = ca.issue_server_cert("api.example.test").unwrap();
    let mut sc = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    sc.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(sc));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let running = Arc::new(AtomicBool::new(true));
    let (rec, run) = (Arc::clone(&received), Arc::clone(&running));
    tokio::spawn(async move {
        while run.load(Ordering::Relaxed) {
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
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nupstream-pong",
                                )
                                .await;
                        }
                    }
                }
            });
        }
    });
    Upstream {
        addr,
        received,
        running,
    }
}

/// One request through the proxy at `listen`, trusting the per-run CA the
/// proxy wrote to `ca_path`. Retries until the proxy serves.
async fn request_through(listen: SocketAddr, ca_path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(pem) = std::fs::read_to_string(ca_path) {
            if let Ok(client) = TcpStream::connect(listen).await {
                if let Some(r) = try_request(client, &pem).await {
                    return r;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "the supervised proxy never served"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn try_request(mut client: TcpStream, ca_pem: &str) -> Option<String> {
    client
        .write_all(format!("CONNECT {DEST} HTTP/1.1\r\nHost: {DEST}\r\n\r\n").as_bytes())
        .await
        .ok()?;
    let mut head = [0u8; 128];
    let n = client.read(&mut head).await.ok()?;
    if !std::str::from_utf8(&head[..n])
        .ok()?
        .starts_with("HTTP/1.1 200 Connection Established")
    {
        return None;
    }
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut std::io::Cursor::new(ca_pem.as_bytes())) {
        roots.add(cert.ok()?).ok()?;
    }
    let cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut tls = TlsConnector::from(Arc::new(cfg))
        .connect(
            ServerName::try_from("api.example.test".to_string()).ok()?,
            client,
        )
        .await
        .ok()?;
    tls.write_all(REQ).await.ok()?;
    let mut all = Vec::new();
    let mut buf = vec![0u8; 4096];
    loop {
        // A loaded host can take seconds for a new proxy's first call to core.
        match tokio::time::timeout(Duration::from_secs(20), tls.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => all.extend_from_slice(&buf[..n]),
        }
        if contains(&all, b"upstream-pong") {
            break;
        }
    }
    Some(String::from_utf8_lossy(&all).into_owned())
}

/// True when the credential is in the process's argument vector or environment.
fn process_leaks(pid: u32) -> bool {
    ["cmdline", "environ"].iter().any(|f| {
        std::fs::read(format!("/proc/{pid}/{f}"))
            .map(|b| contains(&b, SECRET.as_bytes()))
            .unwrap_or(false)
    })
}

fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(b) = std::fs::read(&p) {
                out.push((p, b));
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_starts_the_proxy_of_a_bound_workload_restarts_it_and_replaces_it_on_a_new_bind()
{
    let ca = PerRunCa::generate().unwrap();
    let upstream = start_upstream(&ca).await;
    let d = deploy(upstream.addr, &ca, true, false);
    let ca_path = d.conf.path().join("child-ca.pem");

    // No session, no proxy: a proxy serves one bound session.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        TcpStream::connect(d.listen).await.is_err(),
        "a proxy listened before any bind"
    );
    assert!(!d.ccsd.stderr().contains("started ccsd-proxy"));

    // The operator binds the workload's session. The daemon starts its proxy
    // as the broker UID, and a request through it reaches the upstream with
    // the credential core released to it.
    let session = ctl_bind(&d.ccsd.socket);
    let first = supervised_pid(&d.ccsd, 1);
    let status = std::fs::read_to_string(format!("/proc/{first}/status")).unwrap();
    let uid_line = status.lines().find(|l| l.starts_with("Uid:")).unwrap();
    assert!(
        uid_line
            .split_whitespace()
            .skip(1)
            .all(|u| u == me().to_string()),
        "the proxy runs as the broker UID: {uid_line}"
    );
    let cmdline = std::fs::read(format!("/proc/{first}/cmdline")).unwrap();
    assert!(
        contains(&cmdline, hex(&session).as_bytes()),
        "the proxy serves the bound session"
    );
    // This daemon registers the broker as a `--pg-broker` and no HTTP adapter,
    // so core refuses the proxy's authorization (`NoAdapter`) and nothing
    // reaches the upstream. The same request reaches the upstream when the
    // daemon registers the adapter with `--http-adapter`: see
    // `with_http_adapter_the_real_daemon_and_proxy_reach_the_upstream_with_the_credential`.
    let resp = request_through(d.listen, &ca_path).await;
    assert!(
        resp.starts_with("HTTP/1.1 403 Forbidden") && resp.contains("NoAdapter"),
        "{resp}"
    );
    assert_eq!(upstream.received.lock().unwrap().len(), 0);
    // No credential in the supervised process: argv, environment or files.
    assert!(
        !process_leaks(first),
        "the credential is in the proxy's argv or environment"
    );
    assert_eq!(
        std::fs::read(format!("/proc/{first}/environ"))
            .unwrap()
            .len(),
        0
    );
    let ca_pem = std::fs::read_to_string(&ca_path).unwrap();
    assert!(ca_pem.contains("BEGIN CERTIFICATE") && !ca_pem.contains("PRIVATE KEY"));
    for (path, bytes) in files_under(d.conf.path()) {
        assert!(
            !contains(&bytes, SECRET.as_bytes()),
            "credential in {}",
            path.display()
        );
    }
    assert!(!contains(d.ccsd.stderr().as_bytes(), SECRET.as_bytes()));

    // The proxy dies. The daemon starts it again on the same session, with a
    // new per-run CA, and a request goes through again.
    // SAFETY: SIGKILL to the proxy ccsd logged it started for this test.
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    let second = supervised_pid(&d.ccsd, 2);
    assert_ne!(first, second);
    assert!(contains(
        &std::fs::read(format!("/proc/{second}/cmdline")).unwrap(),
        hex(&session).as_bytes()
    ));
    let resp = request_through(d.listen, &ca_path).await;
    assert!(resp.contains("NoAdapter"), "{resp}");
    assert!(!process_leaks(second));

    // A new bind for the same workload replaces the proxy of the old session.
    let newer = ctl_bind(&d.ccsd.socket);
    assert_ne!(session, newer);
    let third = supervised_pid(&d.ccsd, 3);
    let deadline = Instant::now() + Duration::from_secs(30);
    while alive(second) {
        assert!(
            Instant::now() < deadline,
            "the old session's proxy still runs"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(contains(
        &std::fs::read(format!("/proc/{third}/cmdline")).unwrap(),
        hex(&newer).as_bytes()
    ));
    let resp = request_through(d.listen, &ca_path).await;
    assert!(resp.contains("NoAdapter"), "{resp}");
    assert!(!process_leaks(third));

    // Stopping ccsd stops its proxy first, and the store closes cleanly.
    let out = d.ccsd.stop();
    assert!(
        out.contains("exited") && out.contains("restarting"),
        "{out}"
    );
    assert!(out.contains("store closed cleanly"), "{out}");
    assert!(!alive(third), "the proxy outlived ccsd");
    assert!(
        TcpStream::connect(d.listen).await.is_err(),
        "the stopped proxy still listens"
    );
    assert!(!contains(out.as_bytes(), SECRET.as_bytes()));
    for (path, bytes) in files_under(d.store.path()) {
        assert!(
            !contains(&bytes, SECRET.as_bytes()),
            "plaintext credential in {}",
            path.display()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn defeat_run_without_a_configured_proxy_workload_no_proxy_serves_the_bound_session() {
    let ca = PerRunCa::generate().unwrap();
    let upstream = start_upstream(&ca).await;
    // The same daemon, policy, credential and bind as above, without
    // `--proxy-workload`: nothing starts a proxy, so nothing listens. The
    // first test's request fails the same way if the supervisor skips the spawn.
    let d = deploy(upstream.addr, &ca, false, false);
    ctl_bind(&d.ccsd.socket);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(TcpStream::connect(d.listen).await.is_err());
    assert!(!d.conf.path().join("child-ca.pem").exists());
    assert!(!d.ccsd.stderr().contains("started ccsd-proxy"));
    assert_eq!(upstream.received.lock().unwrap().len(), 0);
    d.ccsd.stop();
}

#[test]
fn a_proxy_under_another_uid_without_the_capabilities_refuses_to_start_by_name() {
    let uid = me().to_string();
    let other = if me() == 4242 { 4243 } else { 4242 };
    let sock = private_dir();
    let socket = sock.path().join("core.sock");
    let store = private_dir();
    let conf = private_dir();
    let listen: SocketAddr = "127.0.0.1:18444".parse().unwrap();
    let run = |file: &Path, pg_broker: u32| -> (Option<i32>, String) {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .args(["--socket", &socket.display().to_string()])
            .args(["--allow-uid", &uid, "--allow-uid", &other.to_string()])
            .args([
                "--test-software-seal",
                "--store",
                &store.path().display().to_string(),
                "--create-store",
            ])
            .args(["--pg-broker", &format!("{pg_broker}={PROVIDER}")])
            .args(["--proxy-workload", &file.display().to_string()])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let up: SocketAddr = "127.0.0.1:9".parse().unwrap();
    // Its broker UID must be a configured broker.
    let mine = proxy_file(conf.path(), me(), listen, up);
    let (code, err) = run(&mine, other);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("is not a --pg-broker UID"), "{err}");

    // A broker UID this process is not, and no CAP_SETUID or CAP_SETGID: the
    // daemon names what the operator must provision and touches no store.
    let theirs = proxy_file(conf.path(), other, listen, up);
    let (code, err) = run(&theirs, other);
    assert_eq!(code, Some(2), "{err}");
    for word in [
        "--proxy-workload",
        "CAP_SETUID",
        "CAP_SETGID",
        &other.to_string(),
    ] {
        assert!(
            err.contains(word),
            "the refusal does not name {word}: {err}"
        );
    }
    assert!(!socket.exists(), "the refused daemon bound its socket");
    assert!(
        std::fs::read_dir(store.path()).unwrap().next().is_none(),
        "the refused daemon created a store"
    );
}

/// The shipped `ccsd` registers the adapter from `--http-adapter`, starts the
/// real `ccsd-proxy` on a bind, and a request through it reaches the fixture
/// upstream with the credential in the declared header and nowhere else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_http_adapter_the_real_daemon_and_proxy_reach_the_upstream_with_the_credential() {
    let ca = PerRunCa::generate().unwrap();
    let upstream = start_upstream(&ca).await;
    let d = deploy(upstream.addr, &ca, true, true);
    let ca_path = d.conf.path().join("child-ca.pem");
    ctl_bind(&d.ccsd.socket);
    let proxy = supervised_pid(&d.ccsd, 1);
    let resp = request_through(d.listen, &ca_path).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert!(
        resp.contains("upstream-pong") && !resp.contains("NoAdapter"),
        "{resp}"
    );
    {
        let seen = upstream.received.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one request reached the upstream");
        let head = String::from_utf8_lossy(&seen[0]).to_ascii_lowercase();
        assert!(
            head.lines()
                .any(|l| l == format!("authorization: bearer {}", SECRET.to_ascii_lowercase())),
            "the credential is in the declared header: {head}"
        );
    }
    // The credential is in no response, argument, environment variable or file
    // of the proxy, of ccsd or of the configuration, and in no ccsd log line.
    assert!(!resp.contains(SECRET));
    assert!(
        !process_leaks(proxy),
        "credential in the proxy's argv or environment"
    );
    assert!(
        !process_leaks(d.ccsd.child.id()),
        "credential in ccsd's argv or environment"
    );
    assert_eq!(
        std::fs::read(format!("/proc/{proxy}/environ"))
            .unwrap()
            .len(),
        0
    );
    for (path, bytes) in files_under(d.conf.path()) {
        assert!(
            !contains(&bytes, SECRET.as_bytes()),
            "credential in {}",
            path.display()
        );
    }
    let ca_pem = std::fs::read_to_string(&ca_path).unwrap();
    assert!(ca_pem.contains("BEGIN CERTIFICATE") && !ca_pem.contains("PRIVATE KEY"));
    let out = d.ccsd.stop();
    assert!(!contains(out.as_bytes(), SECRET.as_bytes()));
    for (path, bytes) in files_under(d.store.path()) {
        assert!(
            !contains(&bytes, SECRET.as_bytes()),
            "plaintext credential in {}",
            path.display()
        );
    }
}

// ---- the request path through a supervised proxy, against an in-process core --

fn real_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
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

/// Prepares and binds one session of [`WORKLOAD`]'s service in `rt`.
fn bind_session(rt: &Runtime, n: u8) -> ([u8; 16], [u8; 16]) {
    let uid = me();
    let incarnation = [40 + n; 16];
    let ids = SessionIds {
        service_id: workload_service_id(WORKLOAD),
        incarnation_id: incarnation,
        nonce: [50 + n; 16],
        digest: [3u8; 32],
        job_deadline: Some(real_now() + 99_999),
    };
    let req = ccsd_core::policy::Request {
        action: Action::Authorize,
        uid,
        path: PATH.into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: Some(300),
        scopes: BTreeSet::from([SCOPE.to_string()]),
        destination: None,
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let session = rt.prepare_session(uid, ids, req).unwrap();
    rt.bind_session(
        uid,
        session,
        Evidence {
            incarnation_id: incarnation,
            nonce: [50 + n; 16],
            service_id: workload_service_id(WORKLOAD),
            digest: [3u8; 32],
            observed_at: real_now(),
        },
    )
    .unwrap();
    (session, incarnation)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_through_the_supervised_proxy_reaches_the_upstream_with_the_released_credential()
{
    let ca = PerRunCa::generate().unwrap();
    let upstream = start_upstream(&ca).await;
    let dir = private_dir();
    let store_dir = dir.path().join("store");
    std::fs::create_dir_all(&store_dir).unwrap();
    let conf = private_dir();
    std::fs::write(conf.path().join("upstream-ca.pem"), ca.cert_pem()).unwrap();
    let uid = me();
    let mut cfg = RuntimeConfig::new(&store_dir, [9; 16]);
    cfg.admins = BTreeSet::from([uid]);
    cfg.responders = BTreeSet::from([uid]);
    cfg.brokers = [(uid, "test-adapter".to_string())].into_iter().collect();
    cfg.adapters = [("test-adapter".to_string(), adapter())]
        .into_iter()
        .collect();
    let clock: Clock = Arc::new(real_now);
    cfg.clock = clock;
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let policy = Policy {
        store_id: [9; 16],
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([uid]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                scopes: Some(BTreeSet::from([SCOPE.to_string()])),
                destinations: None,
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    };
    rt.apply_policy(uid, &policy.encode()).unwrap();
    rt.init_vault(uid).unwrap();
    rt.import_secret(
        uid,
        uid,
        PATH,
        1,
        "test-adapter",
        Zeroizing::new(SECRET.as_bytes().to_vec()),
    )
    .unwrap();
    let core_socket = dir.path().join("core.sock");
    let daemon = Daemon::bind(DaemonConfig {
        socket_path: core_socket.clone(),
        allowed_uids: BTreeSet::from([uid]),
        frame_deadline: Duration::from_secs(5),
    })
    .unwrap()
    .with_runtime(Arc::clone(&rt));
    tokio::spawn(daemon.run());

    let listen: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let ca_path = conf.path().join("child-ca.pem");
    let workload = ProxyWorkload {
        workload: WORKLOAD.into(),
        workload_uid: uid,
        broker_uid: uid,
        broker_gid: None,
        listen,
        ca_out: ca_path.clone(),
        upstream_ca: conf.path().join("upstream-ca.pem"),
        path: PATH.into(),
        adapter: "test-adapter".into(),
        auth_header: "authorization".into(),
        auth_prefix: Some("Bearer ".into()),
        methods: vec!["GET".into(), "POST".into()],
        allowed_destinations: BTreeSet::from([DEST.to_string()]),
        scopes: BTreeSet::from([SCOPE.to_string()]),
        max_body: None,
        read_deadline_ms: None,
        monitor_socket: None,
        fastenv_service: None,
        test_pin_upstream: Some(upstream.addr),
    };
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&lines);
    let sup = Supervisor::start_targets(
        core_socket,
        Programs {
            proxy: PathBuf::from(&*std::env::var("CARGO_BIN_EXE_ccsd-proxy").unwrap().leak())
                .into(),
            ..Default::default()
        },
        vec![Target::Proxy(workload)],
        Arc::new(move |l: &str| sink.lock().unwrap().push(l.to_owned())),
    )
    .unwrap();
    let pid_of = |n: u64| -> u32 {
        let want = format!("start {n} session");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(l) = lines
                .lock()
                .unwrap()
                .iter()
                .find(|l| l.contains("started ccsd-proxy") && l.contains(&want))
            {
                let w: Vec<&str> = l.split_whitespace().collect();
                return w[w.iter().position(|x| *x == "pid").unwrap() + 1]
                    .parse()
                    .unwrap();
            }
            assert!(Instant::now() < deadline, "no proxy start {n}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    // Core binds a session. The daemon's bind hook is this call.
    let (s1, i1) = bind_session(&rt, 1);
    assert!(sup.bound(uid, workload_service_id(WORKLOAD), s1, i1));
    let first = pid_of(1);
    let resp = request_through(listen, &ca_path).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    {
        let seen = upstream.received.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            contains(&seen[0], format!("Bearer {SECRET}").as_bytes()),
            "core released the credential to the supervised proxy"
        );
    }
    assert!(!resp.contains(SECRET));
    assert!(
        !process_leaks(first),
        "credential in the supervised proxy's argv or environment"
    );
    assert_eq!(
        std::fs::read(format!("/proc/{first}/environ"))
            .unwrap()
            .len(),
        0
    );
    for (path, bytes) in files_under(conf.path()) {
        assert!(
            !contains(&bytes, SECRET.as_bytes()),
            "credential in {}",
            path.display()
        );
    }
    let ca_pem = std::fs::read_to_string(&ca_path).unwrap();
    assert!(ca_pem.contains("BEGIN CERTIFICATE") && !ca_pem.contains("PRIVATE KEY"));

    // Killed, started again on the same session, and serving again.
    // SAFETY: SIGKILL to the proxy this test's supervisor started.
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    let second = pid_of(2);
    assert_ne!(first, second);
    let resp = request_through(listen, &ca_path).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert!(!process_leaks(second));

    // A new bind replaces it: the new session's proxy serves, the old ends.
    let (s2, i2) = bind_session(&rt, 2);
    assert!(sup.bound(uid, workload_service_id(WORKLOAD), s2, i2));
    let third = pid_of(3);
    let deadline = Instant::now() + Duration::from_secs(30);
    while alive(second) {
        assert!(
            Instant::now() < deadline,
            "the old session's proxy still runs"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(contains(
        &std::fs::read(format!("/proc/{third}/cmdline")).unwrap(),
        hex(&s2).as_bytes()
    ));
    let resp = request_through(listen, &ca_path).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert!(!process_leaks(third));
    assert_eq!(upstream.received.lock().unwrap().len(), 3);

    sup.stop();
    assert!(!alive(third), "the proxy outlived the supervisor");
    assert!(TcpStream::connect(listen).await.is_err());
}
