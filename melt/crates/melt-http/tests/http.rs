//! Tests against real loopback sockets: routing, auth, rate limiting, streaming, TLS, health.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_auth::ratelimit::{BucketConfig, RateLimiter};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_http::{
    bearer_auth, full, rate_limit, stream, text, Router, Server, Span, StatusCode, TlsConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::{make_certs, start};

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

/// The cap the `/limited` route applies to a request body.
const CAP: usize = 16;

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
        .post("/limited", |req| async move {
            match req.read_body(CAP).await {
                Ok(b) => text(StatusCode::OK, &format!("got {}", b.len())),
                Err(e) => e.into_response(),
            }
        })
        .post("/upload", |req| async move {
            let mut mp = match req.multipart(melt_http::MultipartLimits {
                max_body: 4096,
                ..Default::default()
            }) {
                Ok(m) => m,
                Err(e) => return e.into_response(),
            };
            let mut out = String::new();
            loop {
                match mp.next_part().await {
                    Ok(Some(h)) => match mp.bytes().await {
                        Ok(b) => out.push_str(&format!(
                            "{}|{}|{}|{};",
                            h.name,
                            h.filename.unwrap_or_default(),
                            h.content_type.unwrap_or_default(),
                            b.len()
                        )),
                        Err(e) => return e.into_response(),
                    },
                    Ok(None) => break,
                    Err(e) => return e.into_response(),
                }
            }
            text(StatusCode::OK, &out)
        })
        .post("/echo", |req| async move {
            let mut res = http::Response::new(stream(req.body));
            *res.status_mut() = StatusCode::OK;
            res
        })
}

/// Feature `melt-http-one-path-normalization` (MELT-N-1): a middleware and the router read one path. A path that
/// is not canonical gets 404 before any middleware runs, so no middleware decides on one spelling while the router
/// serves another. A canonical path reaches the middleware and the handler as the same string.
#[tokio::test]
async fn middleware_and_router_see_the_same_path_for_odd_paths() {
    let seen_by_layer = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_by_route = Arc::new(Mutex::new(Vec::<String>::new()));
    let (layer_log, route_log) = (seen_by_layer.clone(), seen_by_route.clone());
    let layer: melt_http::Middleware =
        Arc::new(move |req: melt_http::Request, next: melt_http::Next| {
            layer_log.lock().unwrap().push(req.path().to_string());
            next.run(req)
        });
    let router = Router::new().get("/v1/tokens", move |req| {
        route_log.lock().unwrap().push(req.path().to_string());
        async { text(StatusCode::OK, "minted") }
    });
    let srv = start(Server::new(router).layer(layer)).await;
    for odd in [
        "/v1/tokens/",
        "//v1/tokens",
        "/v1//tokens",
        "/v1/./tokens",
        "/v1/x/../tokens",
        "/v1/%2E/tokens",
        "/v1/tokens/..",
    ] {
        let r = get(srv.addr, odd, "").await;
        assert_eq!(r.status, 404, "{odd}: {}", String::from_utf8_lossy(&r.body));
        assert_eq!(r.header("content-type"), Some("application/json"), "{odd}");
    }
    assert!(
        seen_by_layer.lock().unwrap().is_empty(),
        "no middleware read an odd path"
    );
    assert!(
        seen_by_route.lock().unwrap().is_empty(),
        "no handler ran for an odd path"
    );
    let r = get(srv.addr, "/v1/tokens", "").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        *seen_by_layer.lock().unwrap(),
        vec!["/v1/tokens".to_string()]
    );
    assert_eq!(
        *seen_by_route.lock().unwrap(),
        vec!["/v1/tokens".to_string()]
    );
    // The health endpoints answer only their canonical spelling too.
    assert_eq!(get(srv.addr, "/healthz", "").await.status, 200);
    assert_eq!(get(srv.addr, "/healthz/", "").await.status, 404);
    srv.stop().await;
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

// SCOUT(melt-http-bearer-auth-checks-revocation) TEST: `bearer_auth` will take an `Authenticator`. This test and
// `deep_check_answers_200_when_the_check_passes_and_503_when_it_fails` build it from a bare `Verifier` and must change.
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

#[tokio::test]
async fn deep_check_answers_200_when_the_check_passes_and_503_when_it_fails() {
    let key = generate_signing_key().unwrap();
    let issuer = Issuer::new(key, "k1");
    let verifier = Arc::new(Verifier::new(vec![("k1".into(), issuer.verifying_key())]));
    let db_up = Arc::new(AtomicUsize::new(1));
    let flag = db_up.clone();
    let srv = start(
        Server::new(app())
            // SCOUT(melt-http-bearer-auth-checks-revocation) TEST: build bearer_auth from an Authenticator here
            .layer(bearer_auth(verifier, None))
            .ready_when(|| true)
            .deep_check(move || {
                let up = flag.load(Ordering::SeqCst) == 1;
                async move { up }
            }),
    )
    .await;
    // The passing check answers 200 with no credentials, like the other probes.
    assert_eq!(get(srv.addr, "/healthz/deep", "").await.status, 200);
    db_up.store(0, Ordering::SeqCst);
    // A failing check answers 503 and leaves liveness and readiness alone.
    assert_eq!(get(srv.addr, "/healthz/deep", "").await.status, 503);
    assert_eq!(get(srv.addr, "/healthz", "").await.status, 200);
    assert_eq!(get(srv.addr, "/readyz", "").await.status, 200);
    db_up.store(1, Ordering::SeqCst);
    assert_eq!(get(srv.addr, "/healthz/deep", "").await.status, 200);
    srv.stop().await;
}

#[tokio::test]
async fn deep_path_falls_through_to_the_router_when_no_check_is_registered() {
    let srv = start(Server::new(app())).await;
    assert_eq!(get(srv.addr, "/healthz/deep", "").await.status, 404);
    srv.stop().await;
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

// SCOUT(melt-http-bearer-auth-checks-revocation) TEST: build `bearer_auth` from an `Authenticator` here, and add a
// revoked-token case that gets the same 401 (proposed `bearer_auth_refuses_a_revoked_token_the_same_way`).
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

async fn post(addr: std::net::SocketAddr, path: &str, headers: &str, body: &[u8]) -> Reply {
    let s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(body);
    exchange(s, &req).await
}

#[tokio::test]
async fn bounded_body_reader_answers_413_over_the_cap() {
    let srv = start(Server::new(app())).await;
    let ok = post(srv.addr, "/limited", "", &[b'a'; CAP]).await;
    assert_eq!((ok.status, ok.body.as_slice()), (200, b"got 16".as_slice()));
    let big = post(srv.addr, "/limited", "", &[b'a'; CAP + 1]).await;
    assert_eq!(big.status, 413);
    // A chunked body declares no length, so the cap is enforced as bytes arrive.
    let s = TcpStream::connect(srv.addr).await.unwrap();
    let chunked = b"POST /limited HTTP/1.1\r\nHost: t\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n8\r\naaaaaaaa\r\n8\r\naaaaaaaa\r\n1\r\na\r\n0\r\n\r\n";
    assert_eq!(exchange(s, chunked).await.status, 413);
    srv.stop().await;
}

// SCOUT(melt-http-bearer-auth-checks-revocation) TEST: this test grants a role from `Cookie: roles=...`. Replace it
// with `a_forged_cookie_roles_cookie_gains_no_role`: a forged roles cookie never opens a permission-tagged route.
#[tokio::test]
async fn wrong_role_gets_403_and_the_handler_never_runs() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let router = Router::new()
        .post("/policy", move |_| {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                text(StatusCode::OK, "changed")
            }
        })
        .require("policy:edit")
        .get("/open", |_| async { text(StatusCode::OK, "open") });
    let srv = start(Server::new(router).layer(melt_http::cookie_roles("roles"))).await;
    let post = |extra: &'static str| async move {
        let s = TcpStream::connect(srv.addr).await.unwrap();
        let req = format!(
            "POST /policy HTTP/1.1\r\nHost: t\r\nConnection: close\r\nContent-Length: 0\r\n{extra}\r\n"
        );
        exchange(s, req.as_bytes()).await
    };
    assert_eq!(post("").await.status, 403);
    assert_eq!(post("Cookie: roles=viewer,auditor\r\n").await.status, 403);
    assert_eq!(post("Cookie: other=policy:edit\r\n").await.status, 403);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let ok = post("Cookie: x=1; roles=viewer,policy:edit\r\n").await;
    assert_eq!(
        (ok.status, ok.body.as_slice()),
        (200, b"changed".as_slice())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(get(srv.addr, "/open", "").await.status, 200);
    srv.stop().await;
}

#[tokio::test]
async fn multipart_upload_over_http_and_oversize_is_413() {
    let srv = start(Server::new(app())).await;
    let ct = "Content-Type: multipart/form-data; boundary=XyZ\r\n";
    let body = b"--XyZ\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nhello\r\n--XyZ\r\nContent-Disposition: form-data; name=\"f\"; filename=\"t.csv\"\r\nContent-Type: text/csv\r\n\r\n1,2\r\n--XyZ--\r\n";
    let r = post(srv.addr, "/upload", ct, body).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"a|||5;f|t.csv|text/csv|3;");
    let mut big = body[..body.len() - 9].to_vec();
    big.extend(std::iter::repeat_n(b'x', 5000));
    assert_eq!(post(srv.addr, "/upload", ct, &big).await.status, 413);
    assert_eq!(post(srv.addr, "/upload", "", body).await.status, 400);
    srv.stop().await;
}

#[tokio::test]
async fn set_cookie_is_hardened_and_round_trips_over_the_wire() {
    use melt_http::{parse_cookies, SetCookie};
    let router = Router::new()
        .get("/switch/:role", |req| async move {
            let mut res = text(StatusCode::OK, "switched");
            SetCookie::new("roles", req.param("role").unwrap())
                .unwrap()
                .apply(&mut res);
            res
        })
        .get("/whoami", |req| async move {
            text(StatusCode::OK, &req.cookie("roles").unwrap_or_default())
        });
    let srv = start(Server::new(router)).await;
    let r = get(srv.addr, "/switch/editor", "").await;
    let sc = r.header("set-cookie").expect("set-cookie");
    assert_eq!(
        sc,
        "roles=editor; Path=/; HttpOnly; Secure; SameSite=Strict"
    );
    let pair = sc.split(';').next().unwrap();
    let r = get(srv.addr, "/whoami", &format!("Cookie: a=b; {pair}\r\n")).await;
    assert_eq!(r.body, b"editor");

    assert_eq!(
        parse_cookies("a=1; b=\"two\"; junk; =x; c=3=4"),
        vec![
            ("a".into(), "1".into()),
            ("b".into(), "two".into()),
            ("c".into(), "3=4".into())
        ]
    );
    assert!(SetCookie::new("r", "x; Domain=evil").is_none());
    assert!(SetCookie::new("r", "a\r\nSet-Cookie: b=c").is_none());
    assert!(SetCookie::new("a=b", "x").is_none());
    assert!(SetCookie::clear("roles")
        .unwrap()
        .to_header_value()
        .ends_with("Max-Age=0"));
    srv.stop().await;
}
