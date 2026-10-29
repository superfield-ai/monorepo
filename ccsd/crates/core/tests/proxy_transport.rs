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
}

impl TestHarness {
    async fn setup(with_mandatory_source: bool) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let core_socket = dir.path().join("ccsd-core.sock");
        let store_dir = dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();

        let time = Arc::new(AtomicU64::new(1000));
        let t_clone = Arc::clone(&time);
        let clock: Clock = Arc::new(move || t_clone.load(Ordering::SeqCst));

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
            Zeroizing::new(TEST_SECRET.to_vec()),
        )
        .unwrap();

        // Prepare session
        let incarnation_id = [42u8; 16];
        let session_ids = SessionIds {
            service_id: [1u8; 16],
            incarnation_id,
            nonce: [2u8; 16],
            digest: [3u8; 32],
            job_deadline: Some(99999),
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
            observed_at: 1000,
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
        tokio::spawn(daemon.run());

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
        }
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: upstream_roots,
        upstream_addr_override: Some(upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: rustls::RootCertStore::empty(),
        upstream_addr_override: Some(evil_upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: evil_roots,
        upstream_addr_override: Some(evil_upstream.addr),
        max_buffer: 65536,
        defeat_framing: true, // Defeat active!
        defeat_destination: false,
        clock: Some(harness.clock()),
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]), // Only api.example.test allowed
        upstream_ca_roots: rustls::RootCertStore::empty(),
        upstream_addr_override: Some(evil_upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: evil_roots,
        upstream_addr_override: Some(evil_upstream_defeat.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: true, // Defeat destination check!
        clock: Some(harness_defeat.clock()),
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: upstream_roots,
        upstream_addr_override: Some(upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: rustls::RootCertStore::empty(),
        upstream_addr_override: Some(upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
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
        adapter_spec: test_adapter_spec(),
        allowed_destinations: BTreeSet::from([ALLOWED_DEST.into()]),
        upstream_ca_roots: rustls::RootCertStore::empty(), // Does NOT trust upstream!
        upstream_addr_override: Some(untrusted_upstream.addr),
        max_buffer: 65536,
        defeat_framing: false,
        defeat_destination: false,
        clock: Some(harness.clock()),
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
