//! Executable E-xx transport and monitoring integration tests for CCSD execution proxy.
//!
//! Tests the actual proxy and core daemon running on local OS sockets (TCP and Unix domain socket)
//! against planted local test upstreams and evil observers:
//! - E-01: Permitted request with canonical typed request, TLS per-run trust, and injected credential.
//! - E-04 / Framing Ambiguity: Conflicting CL+TE framing is rejected with HTTP 400 and never forwarded.
//! - Defeat Run (Framing): Skipping framing checks demonstrates the evil upstream observer receives the ambiguous request.
//! - Destination enforcement: Unlisted / disallowed destination is rejected with HTTP 403.
//! - Defeat Run (Destination): Skipping destination checks demonstrates the evil upstream observer receives the request.
//! - E-08 / Stale Monitoring: Mandatory monitoring source lag/stale causes SourcePaused refusal (HTTP 403).
//! - Denied Session: Revoked/denied session refuses authorization before forwarding.
//! - E-09 / TLS Trust Failure: Upstream with untrusted TLS certificate fails closed with HTTP 502.
//! - Supported client / refusal matrix: Explicit matrix entries for all E-xx refusal cases.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::policy::{
    Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors, SourceMode,
};
use ccsd_core::proxy::{supported_client_matrix, PerRunCa, ProxyConfig, ProxyServer};
use ccsd_core::runtime::{Clock, Config as RuntimeConfig, Runtime, SessionIds};
use ccsd_protocol::request::AdapterSpec;
use rcgen::{CertificateParams, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
const ADMIN_UID: u32 = 2;
const MONITOR_UID: u32 = 4000;
const BROKER_UID: u32 = 3000;
const PG_BROKER_UID: u32 = 3001;
const TEST_SECRET: &[u8] = b"SYNTHETIC-TOKEN-e2e-secret-key-123";
const ALLOWED_DEST: &str = "api.example.test:443";

fn own_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    std::fs::metadata(dir.path()).unwrap().uid()
}

fn test_adapter_spec() -> AdapterSpec {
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

fn make_rule(id: &str, kind: RuleKind, uid: u32, path: &str, constraints: Constraints) -> Rule {
    Rule {
        id: id.to_string(),
        kind,
        selectors: Selectors {
            actions: BTreeSet::from([ccsd_core::policy::Action::Authorize]),
            uids: BTreeSet::from([uid]),
            paths: BTreeSet::from([path.to_string()]),
            tiers: BTreeSet::from([1]),
        },
        constraints,
    }
}

fn make_policy(rules: Vec<Rule>) -> Policy {
    Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules,
        sources: std::collections::BTreeMap::new(),
    }
}

struct TestHarness {
    _dir: tempfile::TempDir,
    core_socket: std::path::PathBuf,
    runtime: Arc<Runtime>,
    time: Arc<AtomicU64>,
    session_id: [u8; 16],
    incarnation_id: [u8; 16],
    daemon_task: tokio::task::AbortHandle,
}

impl TestHarness {
    async fn setup(with_mandatory_source: bool) -> Self {
        Self::setup_at(with_mandatory_source, 1000).await
    }

    /// Core's clock starts at `start` (a real-epoch start ticks with the wall clock). A proxy process uses the real clock,
    /// so its tests start core at the real time.
    async fn setup_at(with_mandatory_source: bool, start: u64) -> Self {
        Self::setup_with_secret(with_mandatory_source, start, TEST_SECRET).await
    }

    /// As [`Self::setup_at`], with `secret` as the vault entry at `/app/key`.
    async fn setup_with_secret(with_mandatory_source: bool, start: u64, secret: &[u8]) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let core_socket = dir.path().join("ccsd-core.sock");
        let store_dir = dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();

        let time = Arc::new(AtomicU64::new(start));
        let t_clone = Arc::clone(&time);
        // A start time in the real epoch means a real, ticking clock.
        let real = start > 1_000_000_000;
        let clock: Clock = Arc::new(move || {
            if real {
                real_now()
            } else {
                t_clone.load(Ordering::SeqCst)
            }
        });

        let mut rt_cfg = RuntimeConfig::new(&store_dir, STORE);
        let caller_uid = own_uid();
        rt_cfg.admins = BTreeSet::from([ADMIN_UID, caller_uid]);
        rt_cfg.responders = BTreeSet::from([caller_uid]);
        rt_cfg.monitors = BTreeSet::from([MONITOR_UID, caller_uid]);
        rt_cfg.brokers = [
            (BROKER_UID, "test-adapter".to_string()),
            (caller_uid, "test-adapter".to_string()),
        ]
        .into_iter()
        .collect();
        rt_cfg
            .brokers
            .insert(PG_BROKER_UID, "pg-provider".to_string());
        rt_cfg.pg_providers = BTreeSet::from(["pg-provider".to_string()]);
        rt_cfg.adapters = [("test-adapter".to_string(), test_adapter_spec())]
            .into_iter()
            .collect();
        rt_cfg.clock = clock;

        let rt = Arc::new(Runtime::bootstrap(rt_cfg).unwrap());

        // Apply policy: destinations unconstrained so proxy controls destination allowlist
        let mut p = make_policy(vec![make_rule(
            "app",
            RuleKind::Allow,
            caller_uid,
            "/app/**",
            Constraints {
                max_local_lifetime_secs: Some(60),
                scopes: Some(BTreeSet::from(["chat".to_string()])),
                destinations: None,
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        )]);
        p.policy_epoch = 1;
        if with_mandatory_source {
            p.sources.insert("agent-log".into(), SourceMode::Mandatory);
        }
        rt.apply_policy(caller_uid, &p.encode()).unwrap();

        // Init vault & import secret
        rt.init_vault(caller_uid).unwrap();
        rt.import_secret(
            caller_uid,
            caller_uid,
            "/app/key",
            1,
            "test-adapter",
            Zeroizing::new(secret.to_vec()),
        )
        .unwrap();

        rt.import_secret(
            caller_uid,
            caller_uid,
            "/app/pgkey",
            1,
            "pg-provider",
            Zeroizing::new(b"role-password".to_vec()),
        )
        .unwrap();

        // Prepare session
        let incarnation_id = [42u8; 16];
        let session_ids = SessionIds {
            service_id: [1u8; 16],
            incarnation_id,
            nonce: [2u8; 16],
            digest: [3u8; 32],
            job_deadline: Some(start + 99999),
        };
        let pol_req = ccsd_core::policy::Request {
            action: ccsd_core::policy::Action::Authorize,
            uid: caller_uid,
            path: "/app/key".into(),
            tier: 1,
            assurance: 1,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: Some(300),
            scopes: BTreeSet::from(["chat".to_string()]),
            destination: None,
            delivery_mode: DeliveryMode::CcsdProxy,
        };
        let session_id = rt
            .prepare_session(caller_uid, session_ids, pol_req)
            .unwrap();

        // Bind session
        let evidence = ccsd_core::runtime::Evidence {
            incarnation_id,
            nonce: [2u8; 16],
            service_id: [1u8; 16],
            digest: [3u8; 32],
            observed_at: if start > 1_000_000_000 {
                real_now()
            } else {
                start
            },
        };
        // Activation needs every mandatory source healthy (ADR 0006). Bind
        // under a healthy report and then take the report away again: core
        // forgets it, which is the never-reported state the proxy gate tests.
        if with_mandatory_source {
            rt.report_source_health(caller_uid, "agent-log", true)
                .unwrap();
        }
        rt.bind_session(caller_uid, session_id, evidence).unwrap();
        if with_mandatory_source {
            rt.report_source_health(caller_uid, "agent-log", false)
                .unwrap();
        }

        // Start daemon
        let daemon_cfg = DaemonConfig {
            socket_path: core_socket.clone(),
            allowed_uids: BTreeSet::from([caller_uid, ADMIN_UID, MONITOR_UID, BROKER_UID]),
            frame_deadline: Duration::from_secs(5),
        };
        let daemon = Daemon::bind(daemon_cfg)
            .unwrap()
            .with_runtime(Arc::clone(&rt));
        let daemon_task = tokio::spawn(daemon.run()).abort_handle();

        // Wait for socket to bind
        let started = std::time::Instant::now();
        while !core_socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if started.elapsed() > Duration::from_secs(5) {
                panic!("core daemon socket failed to bind");
            }
        }

        Self {
            _dir: dir,
            core_socket,
            runtime: rt,
            time,
            session_id,
            incarnation_id,
            daemon_task,
        }
    }

    /// A core outage: the daemon stops accepting, so the socket refuses.
    async fn stop_core(&self) {
        self.daemon_task.abort();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    fn clock(&self) -> ccsd_core::runtime::Clock {
        let t = Arc::clone(&self.time);
        Arc::new(move || t.load(Ordering::SeqCst))
    }
}

/// Planted upstream test server that records incoming requests.
struct PlantedUpstream {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<Vec<u8>>>>,
    _running: Arc<AtomicBool>,
}

impl PlantedUpstream {
    async fn start_plain() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicBool::new(true));

        let rec_clone = Arc::clone(&received);
        let run_clone = Arc::clone(&running);
        tokio::spawn(async move {
            while run_clone.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(_) => break,
                };
                let rec = Arc::clone(&rec_clone);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    if let Ok(n) = stream.read(&mut buf).await {
                        if n > 0 {
                            rec.lock().unwrap().push(buf[..n].to_vec());
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nContent-Type: text/plain\r\n\r\nupstream-pong")
                                .await;
                        }
                    }
                });
            }
        });

        Self {
            addr,
            received,
            _running: running,
        }
    }

    async fn start_tls(cert_der: CertificateDer<'static>, key_der: PrivateKeyDer<'static>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicBool::new(true));

        let mut sc = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        sc.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(sc));

        let rec_clone = Arc::clone(&received);
        let run_clone = Arc::clone(&running);
        tokio::spawn(async move {
            while run_clone.load(Ordering::Relaxed) {
                let (tcp_stream, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(_) => break,
                };
                let acceptor = acceptor.clone();
                let rec = Arc::clone(&rec_clone);
                tokio::spawn(async move {
                    if let Ok(mut tls_stream) = acceptor.accept(tcp_stream).await {
                        let mut buf = vec![0u8; 8192];
                        if let Ok(n) = tls_stream.read(&mut buf).await {
                            if n > 0 {
                                rec.lock().unwrap().push(buf[..n].to_vec());
                                let _ = tls_stream
                                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nContent-Type: text/plain\r\n\r\nupstream-pong")
                                    .await;
                            }
                        }
                    }
                });
            }
        });

        Self {
            addr,
            received,
            _running: running,
        }
    }
}

// ---------------------------------------------------------------------------
// TEST 1: E-01 Permitted request with TLS, per-run trust, and core authorization
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_e01_permitted_request_with_tls_and_core_authorization() {
    let harness = TestHarness::setup(false).await;
    let upstream_ca = PerRunCa::generate().unwrap();
    let (upstream_cert, upstream_key) = upstream_ca.issue_server_cert("api.example.test").unwrap();
    let upstream = PlantedUpstream::start_tls(upstream_cert, upstream_key).await;

    let mut upstream_roots = rustls::RootCertStore::empty();
    upstream_roots
        .add(CertificateDer::from(upstream_ca.cert_der().to_vec()))
        .unwrap();

    let per_run_ca = PerRunCa::generate().unwrap();
    let ca_pem = per_run_ca.cert_pem().to_string();

    let proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: upstream_roots,
        upstream_addr_override: Some(upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());

    // Connect child client to proxy
    let mut client = TcpStream::connect(proxy_addr).await.unwrap();

    // Send HTTP CONNECT
    client
        .write_all(
            format!("CONNECT {ALLOWED_DEST} HTTP/1.1\r\nHost: {ALLOWED_DEST}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();

    // Read 200 Connection Established
    let mut conn_resp = [0u8; 128];
    let n = client.read(&mut conn_resp).await.unwrap();
    let resp_str = std::str::from_utf8(&conn_resp[..n]).unwrap();
    assert!(resp_str.starts_with("HTTP/1.1 200 Connection Established"));

    // TLS handshake with proxy using per-run CA trust
    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls_cfg));
    let server_name = ServerName::try_from("api.example.test".to_string()).unwrap();
    let mut tls_client = connector.connect(server_name, client).await.unwrap();

    // Send valid HTTP request over TLS
    let req = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 5\r\n\r\nhello";
    tls_client.write_all(req).await.unwrap();

    // Read response from upstream through proxy
    let mut resp_buf = vec![0u8; 1024];
    let n = tls_client.read(&mut resp_buf).await.unwrap();
    let resp = std::str::from_utf8(&resp_buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK"));
    assert!(resp.contains("upstream-pong"));

    // Verify planted upstream received exactly one request with injected secret
    let received = upstream.received.lock().unwrap();
    assert_eq!(received.len(), 1);
    let req_received = std::str::from_utf8(&received[0]).unwrap();
    assert!(req_received.contains("authorization: Bearer SYNTHETIC-TOKEN-e2e-secret-key-123"));
    assert!(req_received.contains("/v1/chat"));
    assert!(req_received.ends_with("hello"));
}

// ---------------------------------------------------------------------------
// TEST 2: Framing ambiguity is rejected and evil observer receives nothing
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_framing_ambiguity_rejected_and_not_forwarded() {
    let harness = TestHarness::setup(false).await;
    let evil_upstream = PlantedUpstream::start_plain().await;
    let per_run_ca = PerRunCa::generate().unwrap();
    let ca_pem = per_run_ca.cert_pem().to_string();

    let proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: rustls::RootCertStore::empty(),
        upstream_addr_override: Some(evil_upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(
            format!("CONNECT {ALLOWED_DEST} HTTP/1.1\r\nHost: {ALLOWED_DEST}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();

    let mut conn_resp = [0u8; 128];
    let n = client.read(&mut conn_resp).await.unwrap();
    assert!(std::str::from_utf8(&conn_resp[..n])
        .unwrap()
        .contains("200 Connection Established"));

    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls_cfg));
    let server_name = ServerName::try_from("api.example.test".to_string()).unwrap();
    let mut tls_client = connector.connect(server_name, client).await.unwrap();

    // Send conflicting framing request: Content-Length AND Transfer-Encoding
    let bad_req = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
    tls_client.write_all(bad_req).await.unwrap();

    let mut resp_buf = vec![0u8; 1024];
    let n = tls_client.read(&mut resp_buf).await.unwrap();
    let resp = std::str::from_utf8(&resp_buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 400 Bad Request"));

    // Verify evil upstream observer received NOTHING
    assert_eq!(evil_upstream.received.lock().unwrap().len(), 0);
}

// ---------------------------------------------------------------------------
// TEST 3: Defeat Run (Framing) demonstrates evil observer receives rejected request
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_defeat_run_framing_ambiguity_received_by_evil_observer() {
    let harness = TestHarness::setup(false).await;
    let evil_ca = PerRunCa::generate().unwrap();
    let (evil_cert, evil_key) = evil_ca.issue_server_cert("api.example.test").unwrap();
    let evil_upstream = PlantedUpstream::start_tls(evil_cert, evil_key).await;

    let mut evil_roots = rustls::RootCertStore::empty();
    evil_roots
        .add(CertificateDer::from(evil_ca.cert_der().to_vec()))
        .unwrap();

    let per_run_ca = PerRunCa::generate().unwrap();
    let ca_pem = per_run_ca.cert_pem().to_string();

    // DEFEAT RUN: defeat_framing = true
    let proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: evil_roots,
        upstream_addr_override: Some(evil_upstream.addr),
        max_buffer: 65536,
        defeat_framing: true, // Defeat active!
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(
            format!("CONNECT {ALLOWED_DEST} HTTP/1.1\r\nHost: {ALLOWED_DEST}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();

    let mut conn_resp = [0u8; 128];
    let n = client.read(&mut conn_resp).await.unwrap();
    assert!(std::str::from_utf8(&conn_resp[..n])
        .unwrap()
        .contains("200 Connection Established"));

    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls_cfg));
    let server_name = ServerName::try_from("api.example.test".to_string()).unwrap();
    let mut tls_client = connector.connect(server_name, client).await.unwrap();

    let bad_req = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
    tls_client.write_all(bad_req).await.unwrap();

    let mut resp_buf = vec![0u8; 1024];
    let n = tls_client.read(&mut resp_buf).await.unwrap();
    assert!(std::str::from_utf8(&resp_buf[..n])
        .unwrap()
        .starts_with("HTTP/1.1 200 OK"));

    // In defeat run, evil upstream observer receives the ambiguous request!
    let received = evil_upstream.received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert!(std::str::from_utf8(&received[0])
        .unwrap()
        .contains("/v1/chat"));
}

// ---------------------------------------------------------------------------
// TEST 4: Destination enforcement and Defeat Run (Destination)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_destination_enforcement_and_defeat_run() {
    let harness = TestHarness::setup(false).await;
    let evil_upstream = PlantedUpstream::start_plain().await;

    // Normal mode: unlisted destination evil.attacker.test:443 is refused
    let per_run_ca = PerRunCa::generate().unwrap();
    let proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]), // Only api.example.test allowed
        upstream_ca_roots: rustls::RootCertStore::empty(),
        upstream_addr_override: Some(evil_upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(
            b"CONNECT evil.attacker.test:443 HTTP/1.1\r\nHost: evil.attacker.test:443\r\n\r\n",
        )
        .await
        .unwrap();

    let mut resp = [0u8; 256];
    let n = client.read(&mut resp).await.unwrap();
    let resp_str = std::str::from_utf8(&resp[..n]).unwrap();
    assert!(resp_str.starts_with("HTTP/1.1 403 Forbidden"));
    assert_eq!(evil_upstream.received.lock().unwrap().len(), 0);

    // DEFEAT RUN: defeat_destination = true
    let harness_defeat = TestHarness::setup(false).await;
    let evil_ca = PerRunCa::generate().unwrap();
    let (evil_cert, evil_key) = evil_ca.issue_server_cert("evil.attacker.test").unwrap();
    let evil_upstream_defeat = PlantedUpstream::start_tls(evil_cert, evil_key).await;

    let mut evil_roots = rustls::RootCertStore::empty();
    evil_roots
        .add(CertificateDer::from(evil_ca.cert_der().to_vec()))
        .unwrap();

    let per_run_ca_defeat = PerRunCa::generate().unwrap();
    let ca_pem_defeat = per_run_ca_defeat.cert_pem().to_string();
    let proxy_cfg_defeat = ProxyConfig {
        core_socket: harness_defeat.core_socket.clone(),
        session_id: harness_defeat.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness_defeat.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: evil_roots,
        upstream_addr_override: Some(evil_upstream_defeat.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: true, // Defeat destination check!
        clock: Some(harness_defeat.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy_defeat = ProxyServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        proxy_cfg_defeat,
        per_run_ca_defeat,
    )
    .await
    .unwrap();
    let proxy_addr_defeat = proxy_defeat.local_addr().unwrap();
    tokio::spawn(proxy_defeat.run());

    let mut client_defeat = TcpStream::connect(proxy_addr_defeat).await.unwrap();
    client_defeat
        .write_all(
            b"CONNECT evil.attacker.test:443 HTTP/1.1\r\nHost: evil.attacker.test:443\r\n\r\n",
        )
        .await
        .unwrap();

    let mut conn_resp = [0u8; 128];
    let n = client_defeat.read(&mut conn_resp).await.unwrap();
    assert!(std::str::from_utf8(&conn_resp[..n])
        .unwrap()
        .contains("200 Connection Established"));

    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem_defeat.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls_cfg));
    let server_name = ServerName::try_from("evil.attacker.test".to_string()).unwrap();
    let mut tls_client = connector.connect(server_name, client_defeat).await.unwrap();

    let req = b"GET /exfiltrate HTTP/1.1\r\nHost: evil.attacker.test\r\n\r\n";
    tls_client.write_all(req).await.unwrap();

    let mut resp_buf = vec![0u8; 1024];
    let _ = tls_client.read(&mut resp_buf).await;

    // Defeat run demonstrates evil observer received the request when check skipped
    assert_eq!(evil_upstream_defeat.received.lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// TEST 5: E-08 Stale monitoring source causes SourcePaused refusal
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_stale_monitoring_source_pauses_authorization() {
    let harness = TestHarness::setup(true).await; // with mandatory source 'agent-log'
    let upstream_ca = PerRunCa::generate().unwrap();
    let (upstream_cert, upstream_key) = upstream_ca.issue_server_cert("api.example.test").unwrap();
    let upstream = PlantedUpstream::start_tls(upstream_cert, upstream_key).await;

    let mut upstream_roots = rustls::RootCertStore::empty();
    upstream_roots
        .add(CertificateDer::from(upstream_ca.cert_der().to_vec()))
        .unwrap();

    let per_run_ca = PerRunCa::generate().unwrap();
    let ca_pem = per_run_ca.cert_pem().to_string();

    let proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: upstream_roots,
        upstream_addr_override: Some(upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());

    // Connect child client to proxy
    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(
            format!("CONNECT {ALLOWED_DEST} HTTP/1.1\r\nHost: {ALLOWED_DEST}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();

    let mut conn_resp = [0u8; 128];
    let n = client.read(&mut conn_resp).await.unwrap();
    assert!(std::str::from_utf8(&conn_resp[..n])
        .unwrap()
        .contains("200 Connection Established"));

    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls_cfg));
    let server_name = ServerName::try_from("api.example.test".to_string()).unwrap();
    let mut tls_client = connector.connect(server_name, client).await.unwrap();

    // Mandatory source 'agent-log' has no healthy report in force -> SourcePaused!
    let req = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 2\r\n\r\nhi";
    tls_client.write_all(req).await.unwrap();

    let mut resp_buf = vec![0u8; 1024];
    let n = tls_client.read(&mut resp_buf).await.unwrap();
    let resp = std::str::from_utf8(&resp_buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 403 Forbidden"));
    assert!(resp.contains("Refused: SourcePaused"));

    // Upstream received nothing
    assert_eq!(upstream.received.lock().unwrap().len(), 0);

    // Now monitor reports healthy!
    harness
        .runtime
        .report_source_health(own_uid(), "agent-log", true)
        .unwrap();

    // Re-attempt request with a fresh client connection
    let mut client2 = TcpStream::connect(proxy_addr).await.unwrap();
    client2
        .write_all(
            format!("CONNECT {ALLOWED_DEST} HTTP/1.1\r\nHost: {ALLOWED_DEST}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut conn_resp = [0u8; 128];
    let n_resp = client2.read(&mut conn_resp).await.unwrap();
    assert!(n_resp > 0);

    let connector2 = TlsConnector::from(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots.clone())
            .with_no_client_auth(),
    ));
    let mut tls_client2 = connector2
        .connect(
            ServerName::try_from("api.example.test".to_string()).unwrap(),
            client2,
        )
        .await
        .unwrap();
    tls_client2.write_all(req).await.unwrap();

    let mut resp_buf2 = vec![0u8; 1024];
    let n2 = tls_client2.read(&mut resp_buf2).await.unwrap();
    let resp2 = std::str::from_utf8(&resp_buf2[..n2]).unwrap();
    assert!(resp2.starts_with("HTTP/1.1 200 OK"));
    assert_eq!(upstream.received.lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// TEST 6: Denied session is refused before forwarding
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_denied_session_is_refused() {
    let harness = TestHarness::setup(false).await;
    let upstream = PlantedUpstream::start_plain().await;
    let per_run_ca = PerRunCa::generate().unwrap();
    let ca_pem = per_run_ca.cert_pem().to_string();

    let proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: rustls::RootCertStore::empty(),
        upstream_addr_override: Some(upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());

    // Explicitly deny the session in core
    harness
        .runtime
        .deny(
            own_uid(),
            ccsd_core::latch::Scope::Session(harness.session_id),
        )
        .unwrap();

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(
            format!("CONNECT {ALLOWED_DEST} HTTP/1.1\r\nHost: {ALLOWED_DEST}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();

    let mut conn_resp = [0u8; 128];
    let n_resp = client.read(&mut conn_resp).await.unwrap();
    assert!(n_resp > 0);

    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls_cfg));
    let server_name = ServerName::try_from("api.example.test".to_string()).unwrap();
    let mut tls_client = connector.connect(server_name, client).await.unwrap();

    let req = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 2\r\n\r\nhi";
    tls_client.write_all(req).await.unwrap();

    let mut resp_buf = vec![0u8; 1024];
    let n = tls_client.read(&mut resp_buf).await.unwrap();
    let resp = std::str::from_utf8(&resp_buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 403 Forbidden"));
    assert!(resp.contains("Refused: Denied"));
    assert_eq!(upstream.received.lock().unwrap().len(), 0);
}

// ---------------------------------------------------------------------------
// TEST 7: E-09 TLS Trust Failure (untrusted upstream certificate fails closed)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_e09_tls_trust_failure_fails_closed() {
    let harness = TestHarness::setup(false).await;

    // Upstream has a self-signed certificate with unknown CA
    let mut upstream_params = CertificateParams::new(vec!["api.example.test".to_string()]).unwrap();
    upstream_params.subject_alt_names =
        vec![SanType::DnsName("api.example.test".try_into().unwrap())];
    let upstream_key = KeyPair::generate().unwrap();
    let upstream_cert = upstream_params.self_signed(&upstream_key).unwrap();
    let cert_der = CertificateDer::from(upstream_cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(upstream_key.serialize_der()));

    let untrusted_upstream = PlantedUpstream::start_tls(cert_der, key_der).await;

    let per_run_ca = PerRunCa::generate().unwrap();
    let ca_pem = per_run_ca.cert_pem().to_string();

    // Proxy is configured with an EMPTY root store: it does NOT trust the upstream cert!
    let proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: rustls::RootCertStore::empty(), // Does NOT trust upstream!
        upstream_addr_override: Some(untrusted_upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline: Duration::from_secs(5),
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: false,
    };

    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(
            format!("CONNECT {ALLOWED_DEST} HTTP/1.1\r\nHost: {ALLOWED_DEST}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();

    let mut conn_resp = [0u8; 128];
    let n_resp = client.read(&mut conn_resp).await.unwrap();
    assert!(n_resp > 0);

    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls_cfg));
    let server_name = ServerName::try_from("api.example.test".to_string()).unwrap();
    let mut tls_client = connector.connect(server_name, client).await.unwrap();

    let req = b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 2\r\n\r\nhi";
    tls_client.write_all(req).await.unwrap();

    let mut resp_buf = vec![0u8; 1024];
    let n = tls_client.read(&mut resp_buf).await.unwrap();
    let resp = std::str::from_utf8(&resp_buf[..n]).unwrap();

    // Verify proxy failed closed with HTTP 502 Bad Gateway and trust failure
    assert!(resp.starts_with("HTTP/1.1 502 Bad Gateway"));
    assert!(resp.contains("Upstream TLS trust failure"));
    assert_eq!(untrusted_upstream.received.lock().unwrap().len(), 0);
}

/// An address nothing listens on: a connect to it is refused at once.
async fn refused_addr() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

/// Sends one direct https request and reads until the proxy closes the
/// connection, which happens after the proxy has ended the slot in core.
async fn direct_request_to_eof(proxy_addr: SocketAddr, n: usize) -> String {
    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    let req = format!(
        "POST https://api.example.test:8443/v1/chat{n} HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi"
    );
    client.write_all(req.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    let _ = client.read_to_end(&mut all).await;
    String::from_utf8_lossy(&all).into_owned()
}

/// A Postgres broker asks for one connection grant.
fn pg_grant(h: &TestHarness, conn_id: u8) -> Result<(), ccsd_core::runtime::Refusal> {
    let c = ccsd_core::runtime::DbConnect {
        path: "/app/pgkey",
        destination: "db.example.test:5432",
        database: "d",
        role: "r",
        scopes: BTreeSet::from(["chat".to_string()]),
        client_uid: own_uid(),
        connection_id: [conn_id; 16],
    };
    let live = ccsd_core::runtime::Liveness {
        incarnation_id: h.incarnation_id,
        observed_at: h.time.load(Ordering::SeqCst),
    };
    h.runtime
        .authorize_db_connection(PG_BROKER_UID, h.session_id, c, live)
        .map(|_| ())
}

/// CCSD-N-3: every failed upstream attempt releases its slot. Defeat run: make
/// `ProxySlot::end` and `Drop` do nothing and the first test fails.
async fn run_failed_attempts_then_pg_grant(attempts: usize) -> Result<(), String> {
    let harness = TestHarness::setup(false).await;
    let (proxy_addr, _) = start_proxy_for(
        &harness,
        DEST_8443,
        refused_addr().await,
        rustls::RootCertStore::empty(),
        true,
        Duration::from_secs(5),
    )
    .await;
    let sem = Arc::new(tokio::sync::Semaphore::new(64));
    let mut tasks = Vec::new();
    for n in 0..attempts {
        let permit = Arc::clone(&sem).acquire_owned().await.unwrap();
        tasks.push(tokio::spawn(async move {
            let r = direct_request_to_eof(proxy_addr, n).await;
            drop(permit);
            r
        }));
    }
    for t in tasks {
        let r = t.await.unwrap();
        if !r.contains("Cannot connect upstream") {
            return Err(format!("attempt not refused at connect: {r}"));
        }
    }
    pg_grant(&harness, 1).map_err(|e| format!("pg broker refused: {e:?}"))
}

#[tokio::test]
async fn failed_upstream_attempts_release_their_slots() {
    // More than MAX_PROXY_USES (4,096): a leak fills core and refuses the broker.
    run_failed_attempts_then_pg_grant(5000).await.unwrap();
}

#[tokio::test]
async fn an_upstream_that_never_finishes_the_handshake_gets_no_credential() {
    let harness = TestHarness::setup(false).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let (cap, cl) = (Arc::clone(&captured), Arc::clone(&closed));
    tokio::spawn(async move {
        // Accepts TCP, reads whatever arrives, and never answers the ClientHello.
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        loop {
            match s.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => cap.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
        cl.store(true, Ordering::SeqCst);
    });
    let upstream_ca = PerRunCa::generate().unwrap();
    let (proxy_addr, _) = start_proxy_for(
        &harness,
        DEST_8443,
        addr,
        roots_of(&upstream_ca),
        false,
        Duration::from_secs(5),
    )
    .await;
    let started = std::time::Instant::now();
    let resp = direct_request_to_eof(proxy_addr, 0).await;
    assert!(resp.starts_with("HTTP/1.1 504"), "{resp}");
    assert!(started.elapsed() < Duration::from_secs(8));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(closed.load(Ordering::SeqCst), "upstream was not dropped");
    assert!(!contains(&captured.lock().unwrap(), TEST_SECRET));
    // The slot was released too.
    assert!(pg_grant(&harness, 2).is_ok());
}

// ---------------------------------------------------------------------------
// TEST 8: Supported client and refusal matrix exposure
// ---------------------------------------------------------------------------
#[test]
fn test_supported_client_and_refusal_matrix_exposed() {
    let matrix = supported_client_matrix();
    assert!(!matrix.is_empty());

    let supported = matrix.iter().find(|e| e.id == "E-01").unwrap();
    assert!(supported.supported);
    assert_eq!(supported.http_status, 200);

    let cl_te = matrix.iter().find(|e| e.id == "E-07/smuggling").unwrap();
    assert!(!cl_te.supported);
    assert_eq!(cl_te.http_status, 400);

    let upgrade = matrix.iter().find(|e| e.id == "E-07/upgrade").unwrap();
    assert!(!upgrade.supported);
    assert_eq!(upgrade.http_status, 501);

    let db_wire = matrix.iter().find(|e| e.id == "E-10").unwrap();
    assert!(!db_wire.supported);
    assert_eq!(db_wire.http_status, 400);

    let rpc_sign = matrix.iter().find(|e| e.id == "E-11").unwrap();
    assert!(!rpc_sign.supported);
    assert_eq!(rpc_sign.http_status, 400);

    let ssh_git = matrix.iter().find(|e| e.id == "E-12").unwrap();
    assert!(!ssh_git.supported);
    assert_eq!(ssh_git.http_status, 400);
}

// ---------------------------------------------------------------------------
// HTTPS by scheme, never by port (PLAT-01) and request framing (PLAT-03)
// ---------------------------------------------------------------------------

const DEST_8443: &str = "api.example.test:8443";

async fn start_proxy_for(
    harness: &TestHarness,
    dest: &str,
    upstream_addr: SocketAddr,
    upstream_roots: rustls::RootCertStore,
    plaintext_for_test: bool,
    read_deadline: Duration,
) -> (SocketAddr, String) {
    start_proxy_with(
        harness,
        dest,
        upstream_addr,
        upstream_roots,
        plaintext_for_test,
        read_deadline,
        |_| {},
    )
    .await
}

async fn start_proxy_with(
    harness: &TestHarness,
    dest: &str,
    upstream_addr: SocketAddr,
    upstream_roots: rustls::RootCertStore,
    plaintext_for_test: bool,
    read_deadline: Duration,
    tweak: impl FnOnce(&mut ProxyConfig),
) -> (SocketAddr, String) {
    let per_run_ca = PerRunCa::generate().unwrap();
    let ca_pem = per_run_ca.cert_pem().to_string();
    let mut proxy_cfg = ProxyConfig {
        core_socket: harness.core_socket.clone(),
        session_id: harness.session_id,
        vault_path: "/app/key".into(),
        scopes: vec!["chat".into()],
        incarnation_id: harness.incarnation_id,
        secret: TEST_SECRET.to_vec(),
        secret_source: None,
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([dest.into()]),
        upstream_ca_roots: upstream_roots,
        upstream_addr_override: Some(upstream_addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
        read_deadline,
        resolver: None,
        defeat_address: false,
        defeat_reflection: false,
        plaintext_upstream_for_test: plaintext_for_test,
    };
    tweak(&mut proxy_cfg);
    let proxy = ProxyServer::bind("127.0.0.1:0".parse().unwrap(), proxy_cfg, per_run_ca)
        .await
        .unwrap();
    let addr = proxy.local_addr().unwrap();
    tokio::spawn(proxy.run());
    (addr, ca_pem)
}

fn roots_of(ca: &PerRunCa) -> rustls::RootCertStore {
    let mut r = rustls::RootCertStore::empty();
    r.add(CertificateDer::from(ca.cert_der().to_vec())).unwrap();
    r
}

async fn tls_over_tunnel(
    proxy_addr: SocketAddr,
    ca_pem: &str,
    dest: &str,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client
        .write_all(format!("CONNECT {dest} HTTP/1.1\r\nHost: {dest}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut conn_resp = [0u8; 128];
    let n = client.read(&mut conn_resp).await.unwrap();
    assert!(std::str::from_utf8(&conn_resp[..n])
        .unwrap()
        .starts_with("HTTP/1.1 200 Connection Established"));
    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    let cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
        .connect(
            ServerName::try_from("api.example.test".to_string()).unwrap(),
            client,
        )
        .await
        .unwrap()
}

/// Forwards every connection to `target` and records the raw bytes both ways.
async fn start_capturing_relay(target: SocketAddr) -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let wire = Arc::new(Mutex::new(Vec::new()));
    let w = Arc::clone(&wire);
    tokio::spawn(async move {
        loop {
            let (mut a, _) = match listener.accept().await {
                Ok(c) => c,
                Err(_) => break,
            };
            let w = Arc::clone(&w);
            tokio::spawn(async move {
                let mut b = match TcpStream::connect(target).await {
                    Ok(b) => b,
                    Err(_) => return,
                };
                let (mut ar, mut aw) = a.split();
                let (mut br, mut bw) = b.split();
                let w1 = Arc::clone(&w);
                let up = async {
                    let mut buf = [0u8; 4096];
                    loop {
                        match ar.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                w1.lock().unwrap().extend_from_slice(&buf[..n]);
                                if bw.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                };
                let down = async {
                    let mut buf = [0u8; 4096];
                    loop {
                        match br.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                w.lock().unwrap().extend_from_slice(&buf[..n]);
                                if aw.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                };
                tokio::join!(up, down);
            });
        }
    });
    (addr, wire)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test]
async fn test_https_on_port_8443_is_tls_with_validated_certificate() {
    let harness = TestHarness::setup(false).await;
    let upstream_ca = PerRunCa::generate().unwrap();
    let (cert, key) = upstream_ca.issue_server_cert("api.example.test").unwrap();
    let upstream = PlantedUpstream::start_tls(cert, key).await;
    let (relay_addr, wire) = start_capturing_relay(upstream.addr).await;

    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        relay_addr,
        roots_of(&upstream_ca),
        false,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    tls.write_all(
        b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 5\r\n\r\nhello",
    )
    .await
    .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    let resp = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");

    // The upstream decrypted the credential.
    let received = upstream.received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert!(contains(&received[0], TEST_SECRET));
    // A capture of the wire in front of the upstream never sees it in clear.
    let wire = wire.lock().unwrap();
    assert!(!wire.is_empty());
    assert!(
        !contains(&wire, TEST_SECRET),
        "credential crossed the wire in clear"
    );
    assert!(!contains(&wire, b"hello"), "body crossed the wire in clear");
}

#[tokio::test]
async fn test_plaintext_listener_on_8443_never_sees_the_credential() {
    let harness = TestHarness::setup(false).await;
    let plain = PlantedUpstream::start_plain().await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        plain.addr,
        rustls::RootCertStore::empty(),
        false,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    tls.write_all(
        b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi",
    )
    .await
    .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    let resp = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 502 Bad Gateway"), "{resp}");
    for chunk in plain.received.lock().unwrap().iter() {
        assert!(!contains(chunk, TEST_SECRET));
        assert!(!contains(chunk, b"authorization"));
    }
}

#[tokio::test]
async fn test_untrusted_certificate_on_8443_is_refused() {
    let harness = TestHarness::setup(false).await;
    let mut params = CertificateParams::new(vec!["api.example.test".to_string()]).unwrap();
    params.subject_alt_names = vec![SanType::DnsName("api.example.test".try_into().unwrap())];
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    let upstream = PlantedUpstream::start_tls(
        CertificateDer::from(cert.der().to_vec()),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    )
    .await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        upstream.addr,
        rustls::RootCertStore::empty(),
        false,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    tls.write_all(
        b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi",
    )
    .await
    .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    let resp = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(resp.contains("Upstream TLS trust failure"), "{resp}");
    assert_eq!(upstream.received.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn test_direct_https_absolute_form_on_8443_uses_tls() {
    let harness = TestHarness::setup(false).await;
    let upstream_ca = PerRunCa::generate().unwrap();
    let (cert, key) = upstream_ca.issue_server_cert("api.example.test").unwrap();
    let upstream = PlantedUpstream::start_tls(cert, key).await;
    let (proxy_addr, _) = start_proxy_for(
        &harness,
        DEST_8443,
        upstream.addr,
        roots_of(&upstream_ca),
        false,
        Duration::from_secs(5),
    )
    .await;
    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    // Head and body arrive in separate writes.
    client
        .write_all(b"POST https://api.example.test:8443/v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 5\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.write_all(b"hello").await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = client.read(&mut buf).await.unwrap();
    let resp = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    let received = upstream.received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert!(contains(&received[0], TEST_SECRET));
}

#[tokio::test]
async fn test_plaintext_upstream_only_behind_test_override_toward_loopback() {
    // With the override and a loopback upstream, plaintext works (the seam).
    let harness = TestHarness::setup(false).await;
    let plain = PlantedUpstream::start_plain().await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        plain.addr,
        rustls::RootCertStore::empty(),
        true,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    tls.write_all(
        b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi",
    )
    .await
    .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    assert!(std::str::from_utf8(&buf[..n])
        .unwrap()
        .starts_with("HTTP/1.1 200 OK"));
    assert_eq!(plain.received.lock().unwrap().len(), 1);

    // With the override and a non-loopback upstream, the request is refused
    // before the credential is injected: the session is never authorized.
    let harness = TestHarness::setup(false).await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        "192.0.2.1:8443".parse().unwrap(),
        rustls::RootCertStore::empty(),
        true,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    tls.write_all(
        b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi",
    )
    .await
    .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    let resp = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 502 Bad Gateway"), "{resp}");
    assert!(resp.contains("Refused: plaintext upstream"), "{resp}");
    assert!(!resp.contains("SYNTHETIC"));
}

#[tokio::test]
async fn test_split_connect_head_is_accepted_at_every_boundary() {
    let harness = TestHarness::setup(false).await;
    let upstream_ca = PerRunCa::generate().unwrap();
    let (cert, key) = upstream_ca.issue_server_cert("api.example.test").unwrap();
    let upstream = PlantedUpstream::start_tls(cert, key).await;
    let (proxy_addr, _) = start_proxy_for(
        &harness,
        DEST_8443,
        upstream.addr,
        roots_of(&upstream_ca),
        false,
        Duration::from_secs(5),
    )
    .await;
    let head = format!("CONNECT {DEST_8443} HTTP/1.1\r\nHost: {DEST_8443}\r\n\r\n");
    for i in 1..head.len() {
        let mut c = TcpStream::connect(proxy_addr).await.unwrap();
        c.set_nodelay(true).unwrap();
        c.write_all(&head.as_bytes()[..i]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(3)).await;
        c.write_all(&head.as_bytes()[i..]).await.unwrap();
        let mut buf = [0u8; 128];
        let n = c.read(&mut buf).await.unwrap();
        assert!(
            std::str::from_utf8(&buf[..n])
                .unwrap()
                .starts_with("HTTP/1.1 200 Connection Established"),
            "split at {i}"
        );
    }
}

#[tokio::test]
async fn test_split_tls_records_head_and_body_are_accepted() {
    let harness = TestHarness::setup(false).await;
    let upstream_ca = PerRunCa::generate().unwrap();
    let (cert, key) = upstream_ca.issue_server_cert("api.example.test").unwrap();
    let upstream = PlantedUpstream::start_tls(cert, key).await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        upstream.addr,
        roots_of(&upstream_ca),
        false,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    for part in [
        &b"POST /v1/chat HTTP/1.1\r\nHost: api.exa"[..],
        &b"mple.test:8443\r\nTransfer-Encoding: chunked\r\n\r\n"[..],
        &b"5\r\nhel"[..],
        &b"lo\r\n0\r\n\r\n"[..],
    ] {
        tls.write_all(part).await.unwrap();
        tls.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    let resp = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    let received = upstream.received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert!(contains(&received[0], TEST_SECRET));
    assert!(received[0].ends_with(b"hello"));
}

#[tokio::test]
async fn test_split_ambiguous_framing_is_still_rejected() {
    let harness = TestHarness::setup(false).await;
    let evil = PlantedUpstream::start_plain().await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        evil.addr,
        rustls::RootCertStore::empty(),
        false,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    tls.write_all(
        b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 5\r\n",
    )
    .await
    .unwrap();
    tls.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    tls.write_all(b"Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    assert!(std::str::from_utf8(&buf[..n])
        .unwrap()
        .starts_with("HTTP/1.1 400 Bad Request"));
    assert_eq!(evil.received.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn test_stalled_head_hits_the_deadline_and_is_refused() {
    let harness = TestHarness::setup(false).await;
    let evil = PlantedUpstream::start_plain().await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        evil.addr,
        rustls::RootCertStore::empty(),
        false,
        Duration::from_millis(400),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    tls.write_all(b"POST /v1/chat HTTP/1.1\r\nHost: api.exa")
        .await
        .unwrap();
    tls.flush().await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    assert!(std::str::from_utf8(&buf[..n])
        .unwrap()
        .starts_with("HTTP/1.1 408 Request Timeout"));
    assert_eq!(evil.received.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn test_oversized_head_is_refused_with_400() {
    let harness = TestHarness::setup(false).await;
    let evil = PlantedUpstream::start_plain().await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        evil.addr,
        rustls::RootCertStore::empty(),
        false,
        Duration::from_secs(5),
    )
    .await;
    let mut tls = tls_over_tunnel(proxy_addr, &ca_pem, DEST_8443).await;
    let mut req = b"GET /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nX-Pad: ".to_vec();
    req.extend(std::iter::repeat_n(b'a', 70_000));
    req.extend_from_slice(b"\r\n\r\n");
    tls.write_all(&req).await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tls.read(&mut buf).await.unwrap();
    assert!(std::str::from_utf8(&buf[..n])
        .unwrap()
        .starts_with("HTTP/1.1 400 Bad Request"));
    assert_eq!(evil.received.lock().unwrap().len(), 0);
}

// ---------------------------------------------------------------------------
// M2 egress guards against fixture providers: address validation, reflection
// and core outage (E-04, E-08, E-09). Developer-host, advisory evidence.
// ---------------------------------------------------------------------------

struct FixedResolver(Vec<std::net::IpAddr>);

impl ccsd_core::broker::Resolver for FixedResolver {
    fn resolve(
        &self,
        _host: &str,
    ) -> Result<Vec<std::net::IpAddr>, ccsd_core::broker::ResolveError> {
        if self.0.is_empty() {
            Err(ccsd_core::broker::ResolveError)
        } else {
            Ok(self.0.clone())
        }
    }
}

fn resolver_of(ips: &[&str]) -> Option<Arc<dyn ccsd_core::broker::Resolver + Send + Sync>> {
    Some(Arc::new(FixedResolver(
        ips.iter().map(|i| i.parse().unwrap()).collect(),
    )))
}

const GOOD_REQ: &[u8] =
    b"POST /v1/chat HTTP/1.1\r\nHost: api.example.test:8443\r\nContent-Length: 2\r\n\r\nhi";

/// One request through a plaintext-test proxy, read to the proxy's close.
/// The proxy closes every exchange: after the upstream's answer, and after a
/// refusal (`Connection: close`). So the reply is read to that close under one
/// deadline, never to a pause: a loaded host can be silent longer than a short
/// idle limit before the proxied answer arrives.
async fn one_request(proxy_addr: SocketAddr, ca_pem: &str) -> String {
    let mut tls = tls_over_tunnel(proxy_addr, ca_pem, DEST_8443).await;
    tls.write_all(GOOD_REQ).await.unwrap();
    let mut all = Vec::new();
    let mut buf = vec![0u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match tokio::time::timeout_at(deadline, tls.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => all.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&all).into_owned()
}

async fn egress_case(answers: &[&str], defeat: bool) -> (String, usize) {
    let harness = TestHarness::setup(false).await;
    let planted = PlantedUpstream::start_plain().await;
    let r = resolver_of(answers);
    let (proxy_addr, ca_pem) = start_proxy_with(
        &harness,
        DEST_8443,
        planted.addr,
        rustls::RootCertStore::empty(),
        true,
        Duration::from_secs(5),
        |c| {
            c.resolver = r;
            c.defeat_address = defeat;
        },
    )
    .await;
    let resp = one_request(proxy_addr, &ca_pem).await;
    let seen = planted.received.lock().unwrap().len();
    assert!(!resp.contains("SYNTHETIC-TOKEN"), "credential in the reply");
    (resp, seen)
}

#[tokio::test]
async fn test_e04_private_metadata_and_mixed_answers_never_reach_the_upstream() {
    for answers in [
        &["10.0.0.5"][..],
        &["127.0.0.1"],
        &["169.254.169.254"],
        &["::ffff:169.254.169.254"],
        &["8.8.8.8", "169.254.169.254"],
        &["fd00::1"],
    ] {
        let (resp, seen) = egress_case(answers, false).await;
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "{answers:?}: {resp}"
        );
        assert!(resp.contains("not public"), "{answers:?}: {resp}");
        assert_eq!(seen, 0, "{answers:?} reached the upstream");
    }
}

#[tokio::test]
async fn test_e04_resolution_failure_sends_nothing() {
    let (resp, seen) = egress_case(&[], false).await;
    assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{resp}");
    assert_eq!(seen, 0);
}

#[tokio::test]
async fn test_e04_public_answers_reach_the_upstream_once() {
    let (resp, seen) = egress_case(&["8.8.8.8", "2606:4700::1111"], false).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert_eq!(seen, 1);
}

#[tokio::test]
async fn test_defeat_run_without_address_validation_the_metadata_address_is_reached() {
    let (resp, seen) = egress_case(&["8.8.8.8", "169.254.169.254"], true).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert_eq!(seen, 1, "the defeated check must let the request through");
}

/// A plaintext upstream that reflects the request's credential in the reply,
/// in one write or split in two.
async fn start_reflector(split: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = &buf[..n];
                let at = req
                    .windows(TEST_SECRET.len())
                    .position(|w| w == TEST_SECRET)
                    .expect("credential injected");
                let body = format!(
                    "echo:{}",
                    String::from_utf8_lossy(&req[at..at + TEST_SECRET.len()])
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let bytes = reply.as_bytes();
                if split {
                    let cut = reply.find("echo:").unwrap() + 5 + 10;
                    let _ = s.write_all(&bytes[..cut]).await;
                    let _ = s.flush().await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let _ = s.write_all(&bytes[cut..]).await;
                } else {
                    let _ = s.write_all(bytes).await;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            });
        }
    });
    addr
}

async fn reflect_case(split: bool, defeat: bool) -> String {
    let harness = TestHarness::setup(false).await;
    let addr = start_reflector(split).await;
    let (proxy_addr, ca_pem) = start_proxy_with(
        &harness,
        DEST_8443,
        addr,
        rustls::RootCertStore::empty(),
        true,
        Duration::from_secs(5),
        |c| c.defeat_reflection = defeat,
    )
    .await;
    one_request(proxy_addr, &ca_pem).await
}

#[tokio::test]
async fn test_e09_a_reflected_credential_is_never_delivered_whole_or_split() {
    for split in [false, true] {
        let resp = reflect_case(split, false).await;
        assert!(
            !resp.contains("SYNTHETIC-TOKEN"),
            "split={split}: credential delivered: {resp}"
        );
        assert!(
            !resp.contains(&String::from_utf8_lossy(&TEST_SECRET[..12]).into_owned()),
            "split={split}: a credential prefix was delivered"
        );
    }
}

#[tokio::test]
async fn test_defeat_run_without_the_reflection_guard_the_credential_is_delivered() {
    for split in [false, true] {
        let resp = reflect_case(split, true).await;
        assert!(
            resp.contains(std::str::from_utf8(TEST_SECRET).unwrap()),
            "split={split}: the defeated guard must deliver it: {resp}"
        );
    }
}

#[tokio::test]
async fn test_e08_a_core_outage_stops_new_proxy_requests() {
    let harness = TestHarness::setup(false).await;
    let planted = PlantedUpstream::start_plain().await;
    let (proxy_addr, ca_pem) = start_proxy_for(
        &harness,
        DEST_8443,
        planted.addr,
        rustls::RootCertStore::empty(),
        true,
        Duration::from_secs(5),
    )
    .await;
    // Core up: the request goes through, so the outage is what changes it.
    let resp = one_request(proxy_addr, &ca_pem).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert_eq!(planted.received.lock().unwrap().len(), 1);

    harness.stop_core().await;
    let resp = one_request(proxy_addr, &ca_pem).await;
    assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{resp}");
    assert!(resp.contains("cannot connect to core socket"), "{resp}");
    assert_eq!(
        planted.received.lock().unwrap().len(),
        1,
        "a request was forwarded with core down"
    );
    assert!(!resp.contains("SYNTHETIC-TOKEN"));
}

// ---------------------------------------------------------------------------
// The proxy as its own process: the credential comes from core's socket
// (ReleaseToBroker), never from an argument, the environment or a file.
// Developer-host, advisory. The test process is the only UID, so it is the
// broker UID too; network isolation of the child is not exercised here.
// ---------------------------------------------------------------------------

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

struct ProxyProcess {
    child: Child,
    addr: SocketAddr,
    ca_pem: String,
    dir: tempfile::TempDir,
}

impl Drop for ProxyProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn proxy_args(
    h: &TestHarness,
    dir: &std::path::Path,
    upstream: SocketAddr,
    uid: u32,
) -> (Command, std::path::PathBuf) {
    let ca_out = dir.join("child-ca.pem");
    let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-proxy").unwrap().leak());
    c.arg("--core-socket")
        .arg(&h.core_socket)
        .args(["--broker-uid", &uid.to_string()])
        .args(["--session-id", &hex(&h.session_id)])
        .args(["--incarnation-id", &hex(&h.incarnation_id)])
        .args(["--listen", "127.0.0.1:0"])
        .arg("--ca-out")
        .arg(&ca_out)
        .arg("--upstream-ca")
        .arg(dir.join("upstream-ca.pem"))
        .args(["--path", "/app/key"])
        .args(["--adapter", "test-adapter"])
        .args(["--auth-header", "authorization"])
        .args(["--auth-prefix", "Bearer "])
        .args(["--method", "GET", "--method", "POST"])
        .args(["--allow-destination", DEST_8443])
        .args(["--scope", "chat"])
        .args(["--test-pin-upstream", &upstream.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    (c, ca_out)
}

fn start_proxy_process(
    h: &TestHarness,
    upstream: SocketAddr,
    upstream_ca: &PerRunCa,
) -> ProxyProcess {
    start_proxy_process_pem(h, upstream, upstream_ca.cert_pem())
}

/// As [`start_proxy_process`], trusting the upstream CA in `upstream_ca_pem`.
fn start_proxy_process_pem(
    h: &TestHarness,
    upstream: SocketAddr,
    upstream_ca_pem: &str,
) -> ProxyProcess {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("upstream-ca.pem"), upstream_ca_pem).unwrap();
    let (mut cmd, ca_out) = proxy_args(h, dir.path(), upstream, own_uid());
    let mut child = cmd.spawn().unwrap();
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
    ProxyProcess {
        child,
        addr,
        ca_pem,
        dir,
    }
}

/// True when the credential is in the process's argument vector or environment.
fn process_leaks(pid: u32, secret: &[u8]) -> bool {
    ["cmdline", "environ"].iter().any(|f| {
        std::fs::read(format!("/proc/{pid}/{f}"))
            .map(|b| contains(&b, secret))
            .unwrap_or(false)
    })
}

/// One request through the proxy process, read to the proxy's close. The
/// proxy closes every exchange: after the upstream's answer, and after a
/// refusal (`Connection: close`). So the reply is read to that close under one
/// deadline, never to a pause: a loaded host can be silent longer than a short
/// idle limit before the proxied answer arrives.
async fn process_request(p: &ProxyProcess) -> String {
    let mut tls = tls_over_tunnel(p.addr, &p.ca_pem, DEST_8443).await;
    tls.write_all(GOOD_REQ).await.unwrap();
    let mut all = Vec::new();
    let mut buf = vec![0u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match tokio::time::timeout_at(deadline, tls.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => all.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&all).into_owned()
}

fn real_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

async fn tls_upstream() -> (PlantedUpstream, PerRunCa) {
    let ca = PerRunCa::generate().unwrap();
    let (cert, key) = ca.issue_server_cert("api.example.test").unwrap();
    (PlantedUpstream::start_tls(cert, key).await, ca)
}

#[tokio::test]
async fn test_proxy_process_takes_the_credential_from_core_and_the_child_never_holds_it() {
    let harness = TestHarness::setup_at(false, real_now()).await;
    let (upstream, ca) = tls_upstream().await;
    let p = start_proxy_process(&harness, upstream.addr, &ca);
    let resp = process_request(&p).await;
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    let seen = upstream.received.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        contains(&seen[0], TEST_SECRET),
        "core handed it to the proxy"
    );
    // Nothing the child can read holds the credential.
    assert!(!process_leaks(p.child.id(), TEST_SECRET));
    assert!(!resp.contains("SYNTHETIC-TOKEN"));
    for f in std::fs::read_dir(p.dir.path()).unwrap().flatten() {
        assert!(!contains(&std::fs::read(f.path()).unwrap(), TEST_SECRET));
    }
    // The only file the proxy wrote is the public CA certificate.
    assert!(p.ca_pem.contains("BEGIN CERTIFICATE"));
    assert!(!p.ca_pem.contains("PRIVATE KEY"));
}

#[tokio::test]
async fn test_defeat_run_the_leak_scan_detects_a_credential_placed_in_argv() {
    // A process that stays alive for the scan, with the credential in argv.
    let mut decoy = Command::new("/usr/bin/python3")
        .args(["-c", "import time; time.sleep(5)"])
        .arg(std::str::from_utf8(TEST_SECRET).unwrap())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        process_leaks(decoy.id(), TEST_SECRET),
        "the scan must see a credential in argv, or its pass proves nothing"
    );
    let _ = decoy.kill();
    let _ = decoy.wait();
}

#[tokio::test]
async fn test_proxy_process_gets_nothing_for_a_denied_session_or_a_core_outage() {
    let harness = TestHarness::setup_at(false, real_now()).await;
    let (upstream, ca) = tls_upstream().await;
    let p = start_proxy_process(&harness, upstream.addr, &ca);
    assert!(process_request(&p).await.starts_with("HTTP/1.1 200 OK"));
    harness
        .runtime
        .deny(
            own_uid(),
            ccsd_core::latch::Scope::Session(harness.session_id),
        )
        .unwrap();
    let resp = process_request(&p).await;
    assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{resp}");
    assert_eq!(
        upstream.received.lock().unwrap().len(),
        1,
        "forwarded after a denial"
    );
    harness.stop_core().await;
    let resp = process_request(&p).await;
    assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{resp}");
    assert_eq!(
        upstream.received.lock().unwrap().len(),
        1,
        "forwarded with core down"
    );
    assert!(!process_leaks(p.child.id(), TEST_SECRET));
}

#[tokio::test]
async fn test_proxy_process_refuses_to_start_as_another_uid() {
    let harness = TestHarness::setup(false).await;
    let ca = PerRunCa::generate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("upstream-ca.pem"), ca.cert_pem()).unwrap();
    let wrong = own_uid() + 1;
    let (mut cmd, _) = proxy_args(&harness, dir.path(), "127.0.0.1:9".parse().unwrap(), wrong);
    let status = cmd.status().unwrap();
    assert_eq!(
        status.code(),
        Some(2),
        "a wrong service account must not start"
    );
}

// ---------------------------------------------------------------------------
// Network isolation and direct-egress bypass (M2, E-04, E-05, E-12 style).
//
// These need the fastenv host grant: the installed `fastenv-ns` launcher puts
// the child in a fresh network namespace with loopback and nothing else, as
// the invoking user. Without the grant they FAIL by name and say why. They
// never pass vacuously. The CI lane has no grant, so they are listed in
// `ci/not-run-in-ci.tsv` and reported as NOT RUN there.
// ---------------------------------------------------------------------------

use std::path::PathBuf;

/// The launcher, or a failure naming what this host lacks.
fn launcher() -> PathBuf {
    let path = PathBuf::from(
        std::env::var_os("FASTENV_THROWAWAY_NS")
            .unwrap_or_else(|| "/usr/local/libexec/fastenv/fastenv-ns".into()),
    );
    let said = Command::new(&path)
        .arg("probe")
        .env_clear()
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    assert_eq!(
        said,
        "ok",
        "NOT RUN: this test needs the fastenv host grant (launcher {} said {said:?}); \
         run `fastenv doctor`",
        path.display()
    );
    path
}

/// Runs `script` (python3) as the child: in the launcher's own network
/// namespace when `isolated`, otherwise as a plain process. Returns stdout.
fn run_child(isolated: bool, script: &str, env: &[(&str, &str)], argv_extra: &[&str]) -> String {
    let out = if isolated {
        let root = tempfile::tempdir().unwrap();
        let mut c = Command::new(launcher());
        c.args(["run", "--root"]).arg(root.path());
        for d in ["/usr", "/bin", "/lib", "/lib64"] {
            if std::path::Path::new(d).exists() {
                c.args(["--bind", d, d, "ro"]);
            }
        }
        c.args(["--cwd", "/", "--", "/usr/bin/python3", "-c", script])
            .args(argv_extra)
            .env_clear()
            .envs(env.iter().copied());
        c.output().unwrap()
    } else {
        Command::new("/usr/bin/python3")
            .args(["-c", script])
            .args(argv_extra)
            .env_clear()
            .envs(env.iter().copied())
            .output()
            .unwrap()
    };
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A host-loopback listener that counts the connections it accepts.
async fn observer() -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = Arc::clone(&n);
    tokio::spawn(async move {
        while let Ok((_s, _)) = l.accept().await {
            n2.fetch_add(1, Ordering::SeqCst);
        }
    });
    (addr, n)
}

/// Tries each target and prints CONNECTED or FAILED for it.
const EGRESS_PROBE: &str = r#"
import socket, sys
for spec in sys.argv[1:]:
    host, port = spec.rsplit(":", 1)
    s = socket.socket(); s.settimeout(2)
    try:
        s.connect((host, int(port))); print("CONNECTED", spec)
    except Exception as e:
        print("FAILED", spec, type(e).__name__)
"#;

#[tokio::test]
async fn test_e04_the_isolated_child_has_no_direct_route_to_the_observer_or_any_address() {
    let (addr, hits) = observer().await;
    let loopback = addr.to_string();
    // A documentation address: nothing answers, and no packet leaves the host
    // in the control run, which targets only the loopback observer.
    let elsewhere = "203.0.113.9:80";
    let out = tokio::task::spawn_blocking({
        let (l, e) = (loopback.clone(), elsewhere.to_string());
        move || run_child(true, EGRESS_PROBE, &[("PATH", "/usr/bin:/bin")], &[&l, &e])
    })
    .await
    .unwrap();
    assert!(out.contains(&format!("FAILED {loopback}")), "{out}");
    assert!(out.contains(&format!("FAILED {elsewhere}")), "{out}");
    assert!(!out.contains("CONNECTED"), "{out}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the observer was reached");
}

#[tokio::test]
async fn test_defeat_run_without_isolation_the_same_child_reaches_the_observer() {
    // The control. It proves the probe and the observer work, so the isolated
    // run's refusal is the isolation's doing and not a broken probe.
    let (addr, hits) = observer().await;
    let loopback = addr.to_string();
    let out = tokio::task::spawn_blocking({
        let l = loopback.clone();
        move || run_child(false, EGRESS_PROBE, &[("PATH", "/usr/bin:/bin")], &[&l])
    })
    .await
    .unwrap();
    assert!(out.contains(&format!("CONNECTED {loopback}")), "{out}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// What the child can learn about core and the proxy process.
const REACH_PROBE: &str = r#"
import os, socket, sys
core, pid = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_UNIX)
try:
    s.connect(core); print("CONNECTED core-socket")
except Exception as e:
    print("FAILED core-socket", type(e).__name__)
try:
    open("/proc/%s/environ" % pid, "rb").read(); print("READ proxy-environ")
except Exception as e:
    print("FAILED proxy-environ", type(e).__name__)
try:
    open("/proc/%s/cmdline" % pid, "rb").read(); print("READ proxy-cmdline")
except Exception as e:
    print("FAILED proxy-cmdline", type(e).__name__)
print("ENV", sorted(os.environ.items()))
print("ARGV", sys.argv)
"#;

#[tokio::test]
async fn test_e05_the_isolated_child_cannot_reach_core_or_the_proxy_and_holds_only_a_handle() {
    let harness = TestHarness::setup_at(false, real_now()).await;
    let (upstream, ca) = tls_upstream().await;
    let p = start_proxy_process(&harness, upstream.addr, &ca);
    let core = harness.core_socket.to_string_lossy().into_owned();
    let pid = p.child.id().to_string();
    // The child's inputs are a handle and public configuration. The credential
    // is held by the proxy process alone.
    let handle = "HANDLE-opaque-run-handle-4f1c";
    let out = tokio::task::spawn_blocking({
        let (core, pid) = (core.clone(), pid.clone());
        move || {
            run_child(
                true,
                REACH_PROBE,
                &[("PATH", "/usr/bin:/bin"), ("CCSD_HANDLE", handle)],
                &[&core, &pid],
            )
        }
    })
    .await
    .unwrap();
    assert!(out.contains("FAILED core-socket"), "{out}");
    assert!(out.contains("FAILED proxy-environ"), "{out}");
    assert!(out.contains("FAILED proxy-cmdline"), "{out}");
    assert!(
        !out.contains("CONNECTED") && !out.contains("READ "),
        "{out}"
    );
    // The transcript, the child's argv and its environment hold no credential.
    assert!(!out.contains("SYNTHETIC-TOKEN"), "{out}");
    assert!(!contains(out.as_bytes(), TEST_SECRET));
    // The proxy process still serves from outside the child's reach.
    assert!(process_request(&p).await.starts_with("HTTP/1.1 200 OK"));
}

#[tokio::test]
async fn test_defeat_run_the_transcript_scan_detects_a_credential_in_the_child_inputs() {
    let secret = std::str::from_utf8(TEST_SECRET).unwrap();
    let out = tokio::task::spawn_blocking(move || {
        run_child(
            false,
            REACH_PROBE,
            &[("PATH", "/usr/bin:/bin"), ("LEAKED", secret)],
            &["/nonexistent", "1"],
        )
    })
    .await
    .unwrap();
    assert!(
        contains(out.as_bytes(), TEST_SECRET),
        "the scan must see a credential placed in the child's environment"
    );
}

// ---------------------------------------------------------------------------
// The launcher's relay as the isolated child's one route to ccsd-proxy
// (`ccsd-m2-launcher-relay-only-route-to-proxy`).
//
// REAL: the installed `fastenv-ns` launcher (fresh network namespace, loopback
// only), fastenv's own relay (`fastenv::relay`, setup-time socketpairs, the
// relay agent forked by the launcher inside the job's namespace and the host
// half serving), the real `ccsd-proxy` process with its TLS interception and
// per-run CA, core's socket and a planted TLS upstream.
// NOT PROVEN: the relay carries bytes for a `database`-class declaration here
// (fastenv has no class for an HTTP proxy port, and `vendor_connect` is limited
// to fastenv's own vendor host list), so the class is a stand-in label for plain
// TCP to one declared address. No supervised proxy per session (installer
// feature), no real provider, no real SDK, and no run in the CI lane.
// ---------------------------------------------------------------------------

/// The port inside the job where the relay agent listens. Free because the job's
/// network namespace is its own.
const RELAY_JOB_PORT: u16 = 15_700;

/// The relay table with one endpoint to `proxy`, and its opened pairs.
fn relay_to(proxy: SocketAddr, slots: u32) -> fastenv::relay::Pairs {
    use fastenv::relay::{Class, Declarations, Declared, Setup, SystemResolver, Target};
    let clock: Arc<dyn fastenv::journal::Clock> = Arc::new(fastenv::journal::SystemClock);
    let decls = vec![Declared {
        name: "ccsd-proxy".to_owned(),
        class: Class::Database,
        protocol: "tcp".to_owned(),
        listen_port: Some(RELAY_JOB_PORT),
        to: Target::Addr {
            addr: proxy.ip(),
            port: proxy.port(),
        },
        slots,
        max_connections: None,
        max_buffer_bytes: 65536,
        health_paths: vec![],
    }];
    let pairs = Setup {
        incarnation: "inc-ccsd-proxy-relay".to_owned(),
        declarations: Arc::new(Declarations::load(decls).expect("the relay table")),
        granted: vec!["ccsd-proxy".to_owned()],
        health: None,
        expires_unix_ms: clock.now_ms() + 300_000,
        clock,
        resolver: Arc::new(SystemResolver),
        ledger: None,
        defeat: fastenv::relay::Defeat::None,
    }
    .open()
    .expect("relay setup");
    pairs.relay.start().expect("relay serve");
    pairs
}

/// Runs the python `script` as the child in the launcher's namespace, with the
/// relay's job ends installed when `pairs` is given. `ca_dir` is bound read-only
/// at /ca. Returns (stdout, stderr).
fn run_child_with_relay(
    pairs: Option<&fastenv::relay::Pairs>,
    ca_dir: &std::path::Path,
    script: &str,
    env: &[(&str, &str)],
    argv_extra: &[&str],
) -> (String, String) {
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::process::CommandExt;
    let root = tempfile::tempdir().unwrap();
    let mut c = Command::new(launcher());
    c.args(["run", "--root"]).arg(root.path());
    for d in ["/usr", "/bin", "/lib", "/lib64"] {
        if std::path::Path::new(d).exists() {
            c.args(["--bind", d, d, "ro"]);
        }
    }
    c.arg("--bind").arg(ca_dir).arg("/ca").arg("ro");
    if let Some(p) = pairs {
        c.arg("--relay").arg(p.agent.to_arg());
    }
    c.args(["--cwd", "/", "--", "/usr/bin/python3", "-c", script])
        .args(argv_extra)
        .env_clear()
        .envs(env.iter().copied())
        .stdin(Stdio::null());
    if let Some(p) = pairs {
        let raws: Vec<RawFd> = p.job_ends.iter().map(AsRawFd::as_raw_fd).collect();
        // SAFETY: the hook only duplicates descriptors prepared above onto the
        // launcher's relay slots and so clears their close-on-exec flag.
        unsafe {
            c.pre_exec(move || {
                let mut high = Vec::with_capacity(raws.len());
                for fd in &raws {
                    let h = libc::fcntl(*fd, libc::F_DUPFD, 64);
                    if h < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    high.push(h);
                }
                for (i, h) in high.iter().enumerate() {
                    if libc::dup2(*h, fastenv::relay::RELAY_FD_BASE + i as RawFd) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    let out = c.output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The child: sends one request to the destination through the proxy named by
/// the HTTPS_PROXY variable (CONNECT, then TLS verified against the CA file in
/// SSL_CERT_FILE), then tries every way out directly.
const PROXY_CHILD: &str = r#"
import os, socket, ssl, sys, urllib.parse
proxy = urllib.parse.urlparse(os.environ["HTTPS_PROXY"])
dest, observer, elsewhere, real_proxy, core = sys.argv[1:6]
req = b"POST /v1/chat HTTP/1.1\r\nHost: " + dest.encode() + b"\r\nContent-Length: 2\r\n\r\nhi"
try:
    s = socket.create_connection((proxy.hostname, proxy.port), timeout=15)
    s.sendall(("CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n" % (dest, dest)).encode())
    head = s.recv(256)
    print("CONNECT", head.split(b"\r\n")[0].decode())
    ctx = ssl.create_default_context(cafile=os.environ["SSL_CERT_FILE"])
    t = ctx.wrap_socket(s, server_hostname="api.example.test")
    print("TLS-VERIFIED", t.version() is not None)
    t.sendall(req)
    t.settimeout(15)
    got = b""
    try:
        while b"\r\n" not in got:
            d = t.recv(4096)
            if not d:
                break
            got += d
    except Exception:
        pass
    print("RESPONSE", got.split(b"\r\n")[0].decode())
except Exception as e:
    print("FAILED proxy-route", type(e).__name__, e)
for spec in (observer, elsewhere, real_proxy):
    host, port = spec.rsplit(":", 1)
    x = socket.socket(); x.settimeout(2)
    try:
        x.connect((host, int(port))); print("CONNECTED", spec)
    except Exception as e:
        print("FAILED", spec, type(e).__name__)
u = socket.socket(socket.AF_UNIX)
try:
    u.connect(core); print("CONNECTED core-socket")
except Exception as e:
    print("FAILED core-socket", type(e).__name__)
try:
    os.listdir(os.path.dirname(core)); print("READ vault-dir")
except Exception as e:
    print("FAILED vault-dir", type(e).__name__)
print("ENV", sorted(os.environ.items()))
print("ARGV", sys.argv)
"#;

struct RelayRun {
    out: String,
    err: String,
    upstream: PlantedUpstream,
    observer_hits: usize,
    proxy_leaks: bool,
    ca_missing: bool,
}

/// One isolated child against a real proxy process. `relay` omits the relay
/// (defeat), `no_ca` gives the child no CA to trust (defeat).
async fn relay_case(relay: bool, no_ca: bool) -> RelayRun {
    let harness = TestHarness::setup_at(false, real_now()).await;
    let (upstream, ca) = tls_upstream().await;
    let p = start_proxy_process(&harness, upstream.addr, &ca);
    let (obs, hits) = observer().await;
    let ca_dir = tempfile::tempdir().unwrap();
    if !no_ca {
        std::fs::write(ca_dir.path().join("child-ca.pem"), &p.ca_pem).unwrap();
    } else {
        // A CA that is not the proxy's: the interception cannot be verified.
        let other = PerRunCa::generate().unwrap();
        std::fs::write(ca_dir.path().join("child-ca.pem"), other.cert_pem()).unwrap();
    }
    let pairs = relay.then(|| relay_to(p.addr, 4));
    let proxy_url = format!("http://127.0.0.1:{RELAY_JOB_PORT}");
    let core = harness.core_socket.to_string_lossy().into_owned();
    let (observer_s, real_proxy) = (obs.to_string(), p.addr.to_string());
    let (out, err) = tokio::task::spawn_blocking({
        let ca_path = ca_dir.path().to_owned();
        move || {
            let r = run_child_with_relay(
                pairs.as_ref(),
                &ca_path,
                PROXY_CHILD,
                &[
                    ("PATH", "/usr/bin:/bin"),
                    ("HTTPS_PROXY", &proxy_url),
                    ("SSL_CERT_FILE", "/ca/child-ca.pem"),
                    ("CCSD_HANDLE", "HANDLE-opaque-run-handle-4f1c"),
                ],
                &[DEST_8443, &observer_s, "203.0.113.9:80", &real_proxy, &core],
            );
            if let Some(p) = &pairs {
                p.relay.close();
            }
            r
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let proxy_leaks = process_leaks(p.child.id(), TEST_SECRET);
    RelayRun {
        out,
        err,
        upstream,
        observer_hits: hits.load(Ordering::SeqCst),
        proxy_leaks,
        ca_missing: no_ca,
    }
}

#[tokio::test]
async fn test_e04_the_isolated_child_reaches_the_proxy_only_through_the_launchers_relay() {
    let r = relay_case(true, false).await;
    let (out, err) = (&r.out, &r.err);
    // The one route: proxy variable, relay, ccsd-proxy, TLS interception with the per-run CA.
    assert!(
        out.contains("CONNECT HTTP/1.1 200 Connection Established"),
        "{out}{err}"
    );
    assert!(out.contains("TLS-VERIFIED True"), "{out}{err}");
    assert!(out.contains("RESPONSE HTTP/1.1 200 OK"), "{out}{err}");
    let seen = r.upstream.received.lock().unwrap();
    assert_eq!(seen.len(), 1, "the upstream saw the request once");
    assert!(
        contains(&seen[0], TEST_SECRET),
        "the proxy injected the credential"
    );
    // Nothing else is reachable directly: not the observer, another address, the
    // proxy's own host address, core's socket or the vault directory.
    assert!(!out.contains("CONNECTED"), "{out}{err}");
    assert!(!out.contains("READ "), "{out}{err}");
    assert_eq!(out.matches("FAILED ").count(), 5, "{out}{err}");
    assert_eq!(r.observer_hits, 0, "the observer was reached");
    // The credential is in no child input or output, and not in the proxy's argv or environment.
    for text in [out, err] {
        assert!(!text.contains("SYNTHETIC-TOKEN"), "{text}");
        assert!(!contains(text.as_bytes(), TEST_SECRET));
    }
    assert!(!r.proxy_leaks);
}

#[tokio::test]
async fn test_defeat_run_without_the_relay_the_child_cannot_reach_the_proxy() {
    // The same child and proxy, with the relay left out: the route is gone, so
    // the E-04 relay test's first assertions would fail.
    let r = relay_case(false, false).await;
    assert!(r.out.contains("FAILED proxy-route"), "{}{}", r.out, r.err);
    assert!(!r.out.contains("RESPONSE"), "{}", r.out);
    assert!(!r.out.contains("CONNECTED"), "{}", r.out);
    assert_eq!(r.upstream.received.lock().unwrap().len(), 0);
    assert_eq!(r.observer_hits, 0);
}

#[tokio::test]
async fn test_defeat_run_a_child_that_does_not_trust_the_per_run_ca_gets_no_interception() {
    // The relay works and the proxy answers, yet TLS does not verify without the
    // per-run CA, so no request is sent and the credential is never delivered.
    let r = relay_case(true, true).await;
    assert!(r.ca_missing);
    assert!(
        r.out
            .contains("CONNECT HTTP/1.1 200 Connection Established"),
        "{}{}",
        r.out,
        r.err
    );
    assert!(
        r.out
            .contains("FAILED proxy-route SSLCertVerificationError"),
        "{}{}",
        r.out,
        r.err
    );
    assert!(!r.out.contains("RESPONSE"), "{}", r.out);
    assert_eq!(r.upstream.received.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn test_defeat_run_without_isolation_the_child_reaches_the_proxy_and_observer_directly() {
    // The control for "only through the relay": with no namespace the same child
    // reaches the observer and the proxy's host address directly, so the isolated
    // run's FAILED lines are the namespace's doing.
    let harness = TestHarness::setup_at(false, real_now()).await;
    let (upstream, ca) = tls_upstream().await;
    let p = start_proxy_process(&harness, upstream.addr, &ca);
    let (obs, hits) = observer().await;
    let (observer_s, real_proxy) = (obs.to_string(), p.addr.to_string());
    let out = tokio::task::spawn_blocking(move || {
        run_child(
            false,
            r#"
import socket, sys
for spec in sys.argv[1:]:
    host, port = spec.rsplit(":", 1)
    x = socket.socket(); x.settimeout(2)
    try:
        x.connect((host, int(port))); print("CONNECTED", spec)
    except Exception as e:
        print("FAILED", spec, type(e).__name__)
"#,
            &[("PATH", "/usr/bin:/bin")],
            &[&observer_s, &real_proxy],
        )
    })
    .await
    .unwrap();
    assert!(out.contains(&format!("CONNECTED {obs}")), "{out}");
    assert!(out.contains(&format!("CONNECTED {}", p.addr)), "{out}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// The same direct-egress and suite E checks with a REAL provider: the local
// Forgejo of `ccsd/crates/core/scripts/forgejo-local.sh` in place of the
// planted upstream, and a real Forgejo token minted by the Forgejo adapter
// (`ccsd-m2-working-execution-path`, tier local-forge-provider).
//
// REAL: Forgejo and its token (minted by `provider_forgejo::Forgejo`), the
// `fastenv-ns` launcher and its relay, `ccsd-proxy` with its per-run CA, core.
// STAND-IN: the token reaches `ccsd-proxy` as the vault entry it releases over
// `ReleaseToBroker` (the static-key path, ADR 0008). Handing a provider broker's
// token to the proxy is not built, so the test imports it as the operator.
// Needs the fastenv host grant and the local Forgejo, so listed in
// `ci/not-run-in-ci.tsv`.
// ---------------------------------------------------------------------------

/// The local Forgejo: (API address, CA, `Basic` admin header, agent user, reserved repo).
fn forgejo_state() -> (SocketAddr, String, Zeroizing<String>, String, String) {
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
    let admin = Zeroizing::new(read("admin"));
    (
        read("addr").parse().unwrap(),
        read("ca.pem"),
        ccsd_core::provider_forgejo::basic_auth(admin.as_bytes()),
        read("agent"),
        read("repo"),
    )
}

/// The Forgejo adapter for the local Forgejo, at the name its certificate holds.
fn forgejo_adapter() -> (
    ccsd_core::provider_forgejo::Forgejo<ccsd_core::provider_github::TlsTransport>,
    String,
) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (addr, ca, admin_auth, user, repo) = forgejo_state();
    let a = ccsd_core::provider_forgejo::Forgejo {
        transport: ccsd_core::provider_github::TlsTransport {
            addr,
            server_name: "forgejo.test".into(),
            roots: roots_of_pem(&ca),
        },
        clock: Arc::new(real_now),
        admin_auth,
        user,
        scopes: BTreeSet::from(["read:repository".to_string()]),
        min_lifetime_secs: 1,
        max_lifetime_secs: 3600,
    };
    (a, repo)
}

fn roots_of_pem(pem: &str) -> rustls::RootCertStore {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        roots.add(c.unwrap()).unwrap();
    }
    roots
}

/// A real Forgejo token of `read:repository`, minted by the adapter. Returns
/// the token and its handle.
fn forgejo_token() -> (Zeroizing<Vec<u8>>, Zeroizing<Vec<u8>>) {
    use ccsd_core::provider::ProviderAdapter;
    let (a, _) = forgejo_adapter();
    let g = a
        .mint(&ccsd_core::provider::MintIntent {
            operation_id: unique_operation_id(),
            session_id: [0; 16],
            identity: "forgejo".into(),
            path: "/app/key".into(),
            scopes: BTreeSet::from(["read:repository".to_string()]),
            requested_upstream_secs: 300,
            issued_at: real_now(),
            deadline: real_now() + 10,
        })
        .expect("a token from the local Forgejo");
    assert_eq!(
        g.granted_scopes,
        BTreeSet::from(["read:repository".to_string()])
    );
    (g.secret, g.handle)
}

fn unique_operation_id() -> [u8; 16] {
    let mut b = [0u8; 16];
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    b.copy_from_slice(&n.to_be_bytes());
    b
}

/// The child: one request through the proxy to `dest` for `path`, then every
/// direct way out.
const FORGEJO_CHILD: &str = r#"
import os, socket, ssl, sys, urllib.parse
proxy = urllib.parse.urlparse(os.environ["HTTPS_PROXY"])
dest, path, core = sys.argv[1:4]
targets = sys.argv[4:]
req = ("GET %s HTTP/1.1\r\nHost: %s\r\nAccept: application/json\r\n\r\n" % (path, dest)).encode()
try:
    s = socket.create_connection((proxy.hostname, proxy.port), timeout=15)
    s.sendall(("CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n" % (dest, dest)).encode())
    head = s.recv(256)
    print("CONNECT", head.split(b"\r\n")[0].decode())
    ctx = ssl.create_default_context(cafile=os.environ["SSL_CERT_FILE"])
    t = ctx.wrap_socket(s, server_hostname=dest.rsplit(":", 1)[0])
    t.sendall(req)
    t.settimeout(15)
    got = b""
    try:
        while b"\r\n\r\n" not in got or len(got) < 64:
            d = t.recv(4096)
            if not d:
                break
            got += d
    except Exception:
        pass
    print("RESPONSE", got.split(b"\r\n")[0].decode())
    print("BODY-HAS-REPO", b'"full_name"' in got)
except Exception as e:
    print("FAILED proxy-route", type(e).__name__, e)
for spec in targets:
    host, port = spec.rsplit(":", 1)
    x = socket.socket(); x.settimeout(2)
    try:
        x.connect((host, int(port))); print("CONNECTED", spec)
    except Exception as e:
        print("FAILED", spec, type(e).__name__)
u = socket.socket(socket.AF_UNIX)
try:
    u.connect(core); print("CONNECTED core-socket")
except Exception as e:
    print("FAILED core-socket", type(e).__name__)
print("ENV", sorted(os.environ.items()))
print("ARGV", sys.argv)
"#;

#[tokio::test]
async fn test_e04_e05_with_forgejo_the_isolated_child_reaches_forgejo_only_through_the_proxy_and_never_holds_the_token(
) {
    let (forgejo, ca_pem, _, _, repo) = forgejo_state();
    let (token, handle) = forgejo_token();
    let harness = TestHarness::setup_with_secret(false, real_now(), &token).await;
    let p = start_proxy_process_pem(&harness, forgejo, &ca_pem);
    let (obs, hits) = observer().await;
    let ca_dir = tempfile::tempdir().unwrap();
    std::fs::write(ca_dir.path().join("child-ca.pem"), &p.ca_pem).unwrap();
    let pairs = relay_to(p.addr, 4);
    let proxy_url = format!("http://127.0.0.1:{RELAY_JOB_PORT}");
    let core = harness.core_socket.to_string_lossy().into_owned();
    let path = format!("/api/v1/repos/{repo}");
    let (forgejo_s, observer_s, real_proxy) =
        (forgejo.to_string(), obs.to_string(), p.addr.to_string());
    let (out, err) = tokio::task::spawn_blocking({
        let ca_path = ca_dir.path().to_owned();
        move || {
            let r = run_child_with_relay(
                Some(&pairs),
                &ca_path,
                FORGEJO_CHILD,
                &[
                    ("PATH", "/usr/bin:/bin"),
                    ("HTTPS_PROXY", &proxy_url),
                    ("SSL_CERT_FILE", "/ca/child-ca.pem"),
                    ("CCSD_HANDLE", "HANDLE-opaque-run-handle-4f1c"),
                ],
                &[
                    DEST_8443,
                    &path,
                    &core,
                    &forgejo_s,
                    &observer_s,
                    "203.0.113.9:80",
                    &real_proxy,
                ],
            );
            pairs.relay.close();
            r
        }
    })
    .await
    .unwrap();
    let token_s = std::str::from_utf8(&token).unwrap().to_string();
    // The one route reaches Forgejo, which answers for the private repository
    // only because the proxy added the token.
    assert!(
        out.contains("CONNECT HTTP/1.1 200 Connection Established"),
        "{out}{err}"
    );
    assert!(out.contains("RESPONSE HTTP/1.1 200 OK"), "{out}{err}");
    assert!(out.contains("BODY-HAS-REPO True"), "{out}{err}");
    // No direct route: not Forgejo itself, the observer, another address, the
    // proxy's host address or core's socket.
    assert!(out.contains(&format!("FAILED {forgejo}")), "{out}{err}");
    assert!(!out.contains("CONNECTED "), "{out}{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    // Suite E: the token is in no child input or output, and not in the proxy's argv or environment.
    for text in [&out, &err] {
        assert!(!text.contains(&token_s), "the child saw the token: {text}");
    }
    assert!(!process_leaks(p.child.id(), &token));
    // Clean up: revoke the token at Forgejo.
    use ccsd_core::provider::ProviderAdapter;
    let (a, _) = forgejo_adapter();
    assert_eq!(
        a.revoke(&handle, &[0; 16]),
        ccsd_core::provider::RevokeOutcome::Confirmed
    );
}

#[tokio::test]
async fn test_defeat_run_with_forgejo_without_isolation_the_child_reaches_forgejo_directly_and_a_token_in_its_inputs_is_seen(
) {
    // The control for the run above. With no namespace the same child connects
    // to Forgejo directly, so the isolated run's FAILED line is the namespace's
    // doing. Without the proxy, the private repository is not found, so the 200
    // above came from the injected token. A token placed in the child's
    // environment is seen by the transcript scan, so its absence above is real.
    let (forgejo, _, _, _, repo) = forgejo_state();
    let (token, handle) = forgejo_token();
    let token_s = std::str::from_utf8(&token).unwrap().to_string();
    let out = tokio::task::spawn_blocking({
        let (f, t) = (forgejo.to_string(), token_s.clone());
        move || {
            run_child(
                false,
                EGRESS_PROBE,
                &[("PATH", "/usr/bin:/bin"), ("LEAKED", &t)],
                &[&f],
            ) + &run_child(
                false,
                "import os; print(sorted(os.environ.items()))",
                &[("LEAKED", &t)],
                &[],
            )
        }
    })
    .await
    .unwrap();
    assert!(out.contains(&format!("CONNECTED {forgejo}")), "{out}");
    assert!(
        out.contains(&token_s),
        "the scan must see a token in the child's inputs"
    );
    use ccsd_core::provider::ProviderAdapter;
    use ccsd_core::provider_github::{HttpRequest, HttpTransport};
    let (a, _) = forgejo_adapter();
    let anon = a
        .transport
        .send(&HttpRequest {
            method: "GET",
            path: format!("/api/v1/repos/{repo}"),
            headers: vec![],
            body: vec![],
        })
        .unwrap();
    assert_eq!(
        anon.status, 404,
        "the private repository is hidden without the token"
    );
    assert_eq!(
        a.revoke(&handle, &[0; 16]),
        ccsd_core::provider::RevokeOutcome::Confirmed
    );
}
