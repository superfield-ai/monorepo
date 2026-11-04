//! Every refusal melt-http answers itself is `application/json` with body `{"error": "<reason>"}`, so a JSON
//! client parses each one the same way: the bearer and session 401, the router and middleware 403, and the
//! router 404. See "Refusal bodies" in `docs/design/http.md`.

mod common;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use melt_auth::authenticator::RevocationStore;
use melt_auth::session::Sessions;
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_core::Redacted;
use melt_http::{bearer_auth, cookie_roles, session_auth, text, Router, Server, StatusCode};
use melt_pg::{ConnectOptions, Pool};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::start;

struct Reply {
    status: u16,
    content_type: String,
    body: String,
}

/// One request with `Connection: close`. The refusals here are short, so the body is never chunked.
async fn get(addr: std::net::SocketAddr, path: &str, extra: &str) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{extra}\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw))
        .await
        .expect("reply in time")
        .ok();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("head");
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
    let content_type = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default();
    Reply {
        status,
        content_type,
        body: String::from_utf8_lossy(&raw[split + 4..]).into_owned(),
    }
}

/// Assert status, content type, and the parsed `error` field, and that the body holds nothing else.
fn assert_refusal(r: &Reply, status: u16, reason: &str) {
    assert_eq!(r.status, status, "status; body {:?}", r.body);
    assert_eq!(
        r.content_type, "application/json",
        "content type for {status}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&r.body)
        .unwrap_or_else(|e| panic!("{status} body is not JSON ({e}): {:?}", r.body));
    assert_eq!(
        parsed,
        serde_json::json!({ "error": reason }),
        "{status} body"
    );
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn app() -> Router {
    Router::new()
        .get("/open", |_req| async { text(StatusCode::OK, "open") })
        .get("/admin", |_req| async { text(StatusCode::OK, "admin") })
        .require("admin")
}

#[tokio::test]
async fn the_router_404_is_json() {
    let srv = start(Server::new(app())).await;
    assert_refusal(&get(srv.addr, "/nowhere", "").await, 404, "not found");
    srv.stop().await;
}

#[tokio::test]
async fn the_router_403_is_json() {
    let srv = start(Server::new(app()).layer(cookie_roles("roles"))).await;
    assert_refusal(
        &get(srv.addr, "/admin", "Cookie: roles=viewer\r\n").await,
        403,
        "forbidden",
    );
    // The role it needs opens the route, so the 403 was about the role.
    assert_eq!(
        get(srv.addr, "/admin", "Cookie: roles=admin\r\n")
            .await
            .status,
        200
    );
    srv.stop().await;
}

#[tokio::test]
async fn the_bearer_401_and_the_middleware_403_are_json() {
    let issuer = Issuer::new(generate_signing_key().unwrap(), "k1");
    let verifier = Arc::new(Verifier::new(vec![("k1".into(), issuer.verifying_key())]));
    let srv = start(Server::new(app()).layer(bearer_auth(verifier, Some("repo:read")))).await;

    let none = get(srv.addr, "/open", "").await;
    assert_refusal(&none, 401, "unauthorized");
    let garbage = get(srv.addr, "/open", "Authorization: Bearer not-a-token\r\n").await;
    assert_refusal(&garbage, 401, "unauthorized");

    let req = IssueRequest::new(TokenKind::User, "bob", 600, now()).scopes(&["other"]);
    let (no_scope, _) = issuer.issue(&req).unwrap();
    let r = get(
        srv.addr,
        "/open",
        &format!("Authorization: Bearer {no_scope}\r\n"),
    )
    .await;
    assert_refusal(&r, 403, "forbidden");

    let req = IssueRequest::new(TokenKind::User, "alice", 600, now()).scopes(&["repo:read"]);
    let (good, _) = issuer.issue(&req).unwrap();
    let r = get(
        srv.addr,
        "/open",
        &format!("Authorization: Bearer {good}\r\n"),
    )
    .await;
    assert_eq!(
        r.status, 200,
        "a scoped token passes, so the refusals were about the token"
    );
    srv.stop().await;
}

#[tokio::test]
async fn the_session_401_is_json() {
    // A request with no session cookie is refused before the revocation store is asked, so the pool
    // points nowhere and never opens a connection. Forged cookies against a real store are covered in
    // `tests/session_cookie.rs`.
    let key = generate_signing_key().unwrap();
    let pool = Pool::new(
        ConnectOptions {
            host: "127.0.0.1".into(),
            port: 1,
            user: "nobody".into(),
            password: Redacted::new("unused".into()),
            database: "none".into(),
            timeout: Some(Duration::from_secs(1)),
            statement_timeout: None,
        },
        1,
    );
    let issuer = Issuer::new(key.clone(), "k1");
    let verifier = Verifier::new(vec![("k1".into(), issuer.verifying_key())]);
    let sessions =
        Arc::new(Sessions::new(issuer, verifier, RevocationStore::new(pool), 900).unwrap());
    let srv = start(Server::new(app()).layer(session_auth(sessions, &[]))).await;
    assert_refusal(&get(srv.addr, "/open", "").await, 401, "unauthorized");
    srv.stop().await;
}
