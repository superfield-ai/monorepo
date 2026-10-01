//! Tests against real loopback sockets: routing, auth, rate limiting, streaming, TLS, health.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_auth::ratelimit::{BucketConfig, RateLimiter};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_http::{
    bearer_auth, full, rate_limit, stream, text, Router, Server, Span, StatusCode, TlsConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

struct Running {
    addr: std::net::SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

async fn start(server: Server) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .serve(listener, async {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });
    Running {
        addr,
        stop: Some(tx),
        task,
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("chunk size line");
        let size =
            usize::from_str_radix(std::str::from_utf8(&raw[..eol]).unwrap().trim(), 16).unwrap();
        raw = &raw[eol + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

fn parse_reply(raw: &[u8]) -> Reply {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header end");
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.trim().to_string(), v.trim().to_string())
        })
        .collect();
    let body = &raw[split + 4..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    Reply {
        status,
        body: if chunked {
            dechunk(body)
        } else {
            body.to_vec()
        },
        headers,
    }
}

async fn exchange<S: AsyncReadExt + AsyncWriteExt + Unpin>(mut s: S, req: &[u8]) -> Reply {
    s.write_all(req).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw))
        .await
        .expect("reply in time")
        .ok();
    parse_reply(&raw)
}

async fn get(addr: std::net::SocketAddr, path: &str, extra: &str) -> Reply {
    let s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{extra}\r\n");
    exchange(s, req.as_bytes()).await
}

fn app() -> Router {
    Router::new()
        .get("/hello", |_| async { text(StatusCode::OK, "hi") })
        .get("/repos/:name/info/*rest", |req| async move {
            let msg = format!(
                "{}|{}",
                req.param("name").unwrap(),
                req.param("rest").unwrap()
            );
            text(StatusCode::OK, &msg)
        })
        .post("/echo", |req| async move {
            let mut res = http::Response::new(stream(req.body));
            *res.status_mut() = StatusCode::OK;
            res
        })
}

#[tokio::test]
async fn routes_params_404_and_405() {
    let srv = start(Server::new(app())).await;
    let r = get(srv.addr, "/hello", "").await;
    assert_eq!((r.status, r.body.as_slice()), (200, b"hi".as_slice()));
    let r = get(srv.addr, "/repos/alpha/info/refs/heads", "").await;
    assert_eq!(r.body, b"alpha|refs/heads");
    assert_eq!(get(srv.addr, "/nope", "").await.status, 404);
    let s = TcpStream::connect(srv.addr).await.unwrap();
    let r = exchange(
        s,
        b"POST /hello HTTP/1.1\r\nHost: t\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 405);
    srv.stop().await;
}

#[tokio::test]
async fn health_endpoints_bypass_auth_and_report_readiness() {
    let key = generate_signing_key().unwrap();
    let issuer = Issuer::new(key, "k1");
    let verifier = Arc::new(Verifier::new(vec![("k1".into(), issuer.verifying_key())]));
    let ready = Arc::new(AtomicUsize::new(0));
    let flag = ready.clone();
    let srv = start(
        Server::new(app())
            .layer(bearer_auth(verifier, None))
            .ready_when(move || flag.load(Ordering::SeqCst) == 1),
    )
    .await;
    assert_eq!(get(srv.addr, "/healthz", "").await.status, 200);
    assert_eq!(get(srv.addr, "/readyz", "").await.status, 503);
    ready.store(1, Ordering::SeqCst);
    assert_eq!(get(srv.addr, "/readyz", "").await.status, 200);
    srv.stop().await;
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn bearer_auth_accepts_valid_and_refuses_everything_else_the_same_way() {
    let issuer = Issuer::new(generate_signing_key().unwrap(), "k1");
    let other = Issuer::new(generate_signing_key().unwrap(), "k1");
    let verifier = Arc::new(Verifier::new(vec![("k1".into(), issuer.verifying_key())]));
    let spans: Arc<Mutex<Vec<Span>>> = Arc::default();
    let sink = spans.clone();
    let srv = start(
        Server::new(app())
            .layer(bearer_auth(verifier, Some("repo:read")))
            .on_span(Arc::new(move |s| sink.lock().unwrap().push(s.clone()))),
    )
    .await;

    let good = IssueRequest::new(TokenKind::User, "alice", 600, now()).scopes(&["repo:read"]);
    let (tok, _) = issuer.issue(&good).unwrap();
    let r = get(
        srv.addr,
        "/hello",
        &format!("Authorization: Bearer {tok}\r\n"),
    )
    .await;
    assert_eq!(r.status, 200);

    let no_scope = IssueRequest::new(TokenKind::User, "bob", 600, now()).scopes(&["other"]);
    let (tok2, _) = issuer.issue(&no_scope).unwrap();
    let r = get(
        srv.addr,
        "/hello",
        &format!("Authorization: Bearer {tok2}\r\n"),
    )
    .await;
    assert_eq!(r.status, 403);

    let (forged, _) = other.issue(&good).unwrap();
    let missing = get(srv.addr, "/hello", "").await;
    let garbage = get(srv.addr, "/hello", "Authorization: Bearer abc.def.ghi\r\n").await;
    let wrong_key = get(
        srv.addr,
        "/hello",
        &format!("Authorization: Bearer {forged}\r\n"),
    )
    .await;
    for r in [&missing, &garbage, &wrong_key] {
        assert_eq!(r.status, 401);
        assert_eq!(r.header("www-authenticate"), Some("Bearer"));
    }
    assert_eq!(missing.body, garbage.body);
    assert_eq!(garbage.body, wrong_key.body);

    let seen = spans.lock().unwrap().clone();
    let authed = seen.iter().find(|s| s.status == 200).expect("a 200 span");
    assert_eq!(authed.sub.as_deref(), Some("alice"));
    assert_eq!(authed.path, "/hello");
    srv.stop().await;
}

#[tokio::test]
async fn rate_limit_returns_429_with_retry_after() {
    let limiter = Arc::new(RateLimiter::new(BucketConfig {
        capacity: 2,
        refill_per_sec: 0.1,
        max_keys: 100,
    }));
    let srv = start(Server::new(app()).layer(rate_limit(limiter))).await;
    assert_eq!(get(srv.addr, "/hello", "").await.status, 200);
    assert_eq!(get(srv.addr, "/hello", "").await.status, 200);
    let r = get(srv.addr, "/hello", "").await;
    assert_eq!(r.status, 429);
    assert!(r.header("retry-after").unwrap().parse::<u64>().unwrap() >= 1);
    srv.stop().await;
}

#[tokio::test]
async fn request_id_and_traceparent_are_propagated_and_generated() {
    let srv = start(Server::new(app())).await;
    let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let r = get(
        srv.addr,
        "/hello",
        &format!("x-request-id: req-42\r\ntraceparent: {tp}\r\n"),
    )
    .await;
    assert_eq!(r.header("x-request-id"), Some("req-42"));
    let out = r.header("traceparent").unwrap();
    assert!(out.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"));
    assert!(
        !out.contains("00f067aa0ba902b7"),
        "the server makes its own span id"
    );
    assert!(out.ends_with("-01"));

    let r = get(
        srv.addr,
        "/hello",
        "x-request-id: bad id with spaces\r\ntraceparent: junk\r\n",
    )
    .await;
    let id = r.header("x-request-id").unwrap();
    assert_eq!(id.len(), 36, "an invalid id is replaced by a uuid");
    assert_eq!(r.header("traceparent").unwrap().len(), 55);
    srv.stop().await;
}

#[tokio::test]
async fn large_bodies_stream_through_without_buffering() {
    let srv = start(Server::new(app())).await;
    let total: usize = 32 * 1024 * 1024;
    let mut s = TcpStream::connect(srv.addr).await.unwrap();
    let head = format!(
        "POST /echo HTTP/1.1\r\nHost: t\r\nConnection: close\r\nContent-Length: {total}\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let (mut rd, mut wr) = s.into_split();
    let writer = tokio::spawn(async move {
        let block = vec![0xA5u8; 64 * 1024];
        for _ in 0..(total / block.len()) {
            wr.write_all(&block).await.unwrap();
        }
        wr
    });
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), rd.read_to_end(&mut raw))
        .await
        .expect("echo finished")
        .unwrap();
    let _wr = writer.await.unwrap();
    let reply = parse_reply(&raw);
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body.len(), total);
    assert!(reply.body.iter().all(|b| *b == 0xA5));
    srv.stop().await;
}

fn openssl(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A real authority that signs a leaf for 127.0.0.1, so rustls accepts it as a trust anchor.
fn make_certs() -> (tempdir::Dir, Vec<u8>, Vec<u8>, Vec<u8>) {
    let dir = tempdir::Dir::new();
    let p = dir.path();
    openssl(
        p,
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "2",
            "-subj",
            "/CN=melt-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ],
    );
    openssl(
        p,
        &[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "leaf.key",
            "-out",
            "leaf.csr",
            "-subj",
            "/CN=localhost",
        ],
    );
    std::fs::write(
        p.join("ext.cnf"),
        "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
    )
    .unwrap();
    openssl(
        p,
        &[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "leaf.pem",
            "-days",
            "2",
            "-extfile",
            "ext.cnf",
        ],
    );
    let read = |n: &str| std::fs::read(p.join(n)).unwrap();
    let (leaf, key, ca) = (read("leaf.pem"), read("leaf.key"), read("ca.pem"));
    (dir, leaf, key, ca)
}

mod tempdir {
    pub struct Dir(std::path::PathBuf);
    impl Dir {
        pub fn new() -> Dir {
            let p = std::env::temp_dir().join(format!("melt-http-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
        pub fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn client_config(ca_pem: &[u8], alpn: &[&[u8]]) -> Arc<rustls::ClientConfig> {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_slice_iter(ca_pem) {
        roots.add(c.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
    Arc::new(cfg)
}

#[tokio::test]
async fn tls_terminates_in_the_crate_and_plain_text_is_refused() {
    let (_dir, leaf, key, ca) = make_certs();
    let tls = TlsConfig::from_pem(&leaf, &key).unwrap();
    let srv = start(Server::new(app()).tls(tls)).await;

    let connector = tokio_rustls::TlsConnector::from(client_config(&ca, &[b"http/1.1"]));
    let tcp = TcpStream::connect(srv.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let tls_stream = connector
        .connect(name, tcp)
        .await
        .expect("handshake with the test authority");
    assert_eq!(
        tls_stream.get_ref().1.alpn_protocol(),
        Some(b"http/1.1".as_slice())
    );
    let r = exchange(
        tls_stream,
        b"GET /hello HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!((r.status, r.body.as_slice()), (200, b"hi".as_slice()));

    // A client that trusts a different authority is refused at the handshake.
    let (_d2, _l2, _k2, other_ca) = make_certs();
    let bad = tokio_rustls::TlsConnector::from(client_config(&other_ca, &[b"http/1.1"]));
    let tcp = TcpStream::connect(srv.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    assert!(bad.connect(name, tcp).await.is_err());

    // Plain HTTP to a TLS port gets no HTTP answer.
    let mut plain = TcpStream::connect(srv.addr).await.unwrap();
    plain
        .write_all(b"GET /hello HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), plain.read_to_end(&mut raw)).await;
    assert!(!raw.starts_with(b"HTTP/"), "no plain-text HTTP answer");
    srv.stop().await;
}

#[tokio::test]
async fn tls_negotiates_h2() {
    let (_dir, leaf, key, ca) = make_certs();
    let srv = start(Server::new(app()).tls(TlsConfig::from_pem(&leaf, &key).unwrap())).await;
    let connector = tokio_rustls::TlsConnector::from(client_config(&ca, &[b"h2", b"http/1.1"]));
    let tcp = TcpStream::connect(srv.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let s = connector.connect(name, tcp).await.unwrap();
    assert_eq!(s.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    srv.stop().await;
}

#[test]
fn bad_pem_is_rejected() {
    assert!(TlsConfig::from_pem(b"", b"").is_err());
    assert!(TlsConfig::from_pem(b"not pem", b"not pem").is_err());
    let _ = full("unused");
}
