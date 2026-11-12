//! The origin check in front of browser sessions: a page on a sibling subdomain is the same site to
//! `SameSite=Strict`, so it can send a state-changing request with the session cookie. `origin_check` refuses it
//! with 403 before `session_auth` runs. The session store has no database (`RevocationStore::without_database`):
//! these tests are not about revocation, and `session_cookie.rs` drives that against Postgres.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use melt_auth::authenticator::RevocationStore;
use melt_auth::session::{Sessions, DEFAULT_COOKIE_NAME};
use melt_auth::token::{generate_signing_key, Issuer, Verifier};
use melt_http::{origin_check, session_auth, text, Request, Router, Server, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::{start, Running};

const WEB_ORIGIN: &str = "https://app.example.test";
const SIBLING: &str = "https://evil.example.test";

struct App {
    srv: Running,
    cookie: String,
    reached: Arc<AtomicUsize>,
}

/// A server with `origin_check` (when `checked`) outside `session_auth`, a POST and a GET route that count the
/// requests that reach them, and a valid session cookie.
async fn app(checked: bool) -> App {
    let issuer = Issuer::new(generate_signing_key().unwrap(), "k1");
    let verifier = Verifier::new(vec![("k1".into(), issuer.verifying_key())]);
    let sessions = Arc::new(
        Sessions::new(issuer, verifier, RevocationStore::without_database(), 900).unwrap(),
    );
    let session = sessions.issue("alice", &["orders:write"]).unwrap();
    let reached = Arc::new(AtomicUsize::new(0));
    let (r1, r2) = (reached.clone(), reached.clone());
    let router = Router::new()
        .post("/orders", move |req: Request| {
            let r = r1.clone();
            async move {
                assert!(req.ctx.claims.is_some(), "session_auth ran");
                r.fetch_add(1, Ordering::SeqCst);
                text(StatusCode::OK, "ordered")
            }
        })
        .get("/orders", move |_req: Request| {
            let r = r2.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                text(StatusCode::OK, "orders")
            }
        });
    let mut server = Server::new(router);
    if checked {
        server = server.layer(origin_check(WEB_ORIGIN).unwrap());
    }
    let server = server.layer(session_auth(sessions, &[]));
    App {
        srv: start(server).await,
        cookie: format!("{DEFAULT_COOKIE_NAME}={}", session.token),
        reached,
    }
}

/// One request with the session cookie and `extra` headers, with `Connection: close`. The status code.
async fn send(app: &App, method: &str, extra: &str) -> u16 {
    let mut s = TcpStream::connect(app.srv.addr).await.unwrap();
    let body = if method == "POST" { "{}" } else { "" };
    let req = format!(
        "{method} /orders HTTP/1.1\r\nHost: app.example.test\r\nConnection: close\r\nCookie: {}\r\n{extra}Content-Length: {}\r\n\r\n{body}",
        app.cookie,
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw))
        .await
        .expect("reply in time")
        .ok();
    let head = String::from_utf8_lossy(&raw);
    head.split(' ').nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn a_post_from_a_sibling_subdomain_with_a_valid_session_is_refused_403() {
    let app = app(true).await;
    let status = send(
        &app,
        "POST",
        &format!("Origin: {SIBLING}\r\nSec-Fetch-Site: same-site\r\n"),
    )
    .await;
    assert_eq!(status, 403);
    // The Origin alone is enough, for a browser that sends no Sec-Fetch-Site.
    assert_eq!(
        send(&app, "POST", &format!("Origin: {SIBLING}\r\n")).await,
        403
    );
    assert_eq!(
        app.reached.load(Ordering::SeqCst),
        0,
        "the handler never ran"
    );
    app.srv.stop().await;
}

#[tokio::test]
async fn a_post_from_the_configured_origin_passes() {
    let app = app(true).await;
    let ours = format!("Origin: {WEB_ORIGIN}\r\nSec-Fetch-Site: same-origin\r\n");
    assert_eq!(send(&app, "POST", &ours).await, 200);
    assert_eq!(
        send(&app, "POST", &format!("Origin: {WEB_ORIGIN}\r\n")).await,
        200
    );
    assert_eq!(app.reached.load(Ordering::SeqCst), 2);
    app.srv.stop().await;
}

#[tokio::test]
async fn sec_fetch_site_same_site_or_cross_site_is_refused_without_an_origin() {
    let app = app(true).await;
    for site in ["same-site", "cross-site", "bogus"] {
        let status = send(&app, "POST", &format!("Sec-Fetch-Site: {site}\r\n")).await;
        assert_eq!(status, 403, "{site}");
    }
    // A matching Origin does not excuse a cross-site fetch.
    let mixed = format!("Origin: {WEB_ORIGIN}\r\nSec-Fetch-Site: cross-site\r\n");
    assert_eq!(send(&app, "POST", &mixed).await, 403);
    assert_eq!(send(&app, "POST", "Origin: null\r\n").await, 403);
    assert_eq!(app.reached.load(Ordering::SeqCst), 0);
    app.srv.stop().await;
}

#[tokio::test]
async fn safe_methods_and_requests_with_neither_header_pass() {
    let app = app(true).await;
    let foreign = format!("Origin: {SIBLING}\r\nSec-Fetch-Site: same-site\r\n");
    assert_eq!(send(&app, "GET", &foreign).await, 200, "GET is not checked");
    assert_eq!(
        send(&app, "POST", "").await,
        200,
        "neither header: not a browser"
    );
    assert_eq!(send(&app, "POST", "Sec-Fetch-Site: none\r\n").await, 200);
    assert_eq!(app.reached.load(Ordering::SeqCst), 3);
    app.srv.stop().await;
}

#[test]
fn the_configured_origin_must_be_one_origin() {
    assert!(origin_check("https://App.Example.test/").is_ok());
    assert!(origin_check("http://127.0.0.1:8080").is_ok());
    for bad in [
        "",
        "app.example.test",
        "https://",
        "https://app.example.test/path",
        "https://u@app.example.test",
        "https://app.example.test?x",
        "ftp://app.example.test",
        "https://app example.test",
    ] {
        assert!(origin_check(bad).is_err(), "{bad:?}");
    }
}

/// Defeat run, kept as a test: without the layer, the sibling-subdomain POST with a valid session reaches the
/// handler. This is the attack `origin_check` stops.
#[tokio::test]
async fn defeat_run_without_the_layer_the_sibling_subdomain_post_passes() {
    let app = app(false).await;
    let status = send(
        &app,
        "POST",
        &format!("Origin: {SIBLING}\r\nSec-Fetch-Site: same-site\r\n"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(app.reached.load(Ordering::SeqCst), 1);
    app.srv.stop().await;
}
