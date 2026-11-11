//! A restricted session (a must-rotate password sign-in) over real HTTP: `session_auth_with` lets it reach only the
//! routes named for a `RestrictedAction`, such as "who am I" and sign-out, and answers it 403 in JSON elsewhere when
//! asked, against a Postgres revocation store.

mod common;

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use melt_auth::authenticator::{apply as apply_auth, RevocationStore};
use melt_auth::session::{is_restricted, RestrictedAction, Sessions, DEFAULT_COOKIE_NAME};
use melt_auth::token::{generate_signing_key, Issuer, Verifier};
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_http::{
    session_auth, session_auth_with, session_logout, text, Middleware, Request, Router, Server,
    SessionAuthOptions, StatusCode,
};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::{start, Running};

const NOW: u64 = 1_800_000_000;

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One HTTP/1.1 request on a fresh connection, with the session cookie when given. The replies here are small and
/// never chunked.
async fn call(addr: std::net::SocketAddr, method: &str, path: &str, cookie: Option<&str>) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let cookie = cookie
        .map(|c| format!("Cookie: {DEFAULT_COOKIE_NAME}={c}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{cookie}Content-Length: 0\r\n\r\n"
    );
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
    let headers = lines
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.trim().to_string(), v.trim().to_string())
        })
        .collect();
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&raw[split + 4..]).into_owned(),
    }
}

struct Env {
    pg: Scope,
    key: p256::ecdsa::SigningKey,
    clock: Arc<AtomicU64>,
}

impl Env {
    async fn new() -> Env {
        tokio::task::spawn_blocking(|| {
            let pg = shared().scope();
            let roles = default_roles_for(&pg.suffix)
                .into_iter()
                .map(|r| (r, Redacted::new("pw".to_string())))
                .collect();
            run(&InitPlan {
                admin: opts(&pg, USER, &pg.password, DATABASE),
                roles,
            })
            .unwrap();
            apply_auth(
                &mut Connection::connect(&opts(
                    &pg,
                    USER,
                    &pg.password,
                    &pg.name("superfield_app"),
                ))
                .unwrap(),
            )
            .unwrap();
            Env {
                pg,
                key: generate_signing_key().unwrap(),
                clock: Arc::new(AtomicU64::new(NOW)),
            }
        })
        .await
        .unwrap()
    }

    fn sessions(&self) -> Arc<Sessions> {
        let clock = self.clock.clone();
        let pool = Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        );
        Arc::new(
            Sessions::new(
                Issuer::new(self.key.clone(), "k1"),
                Verifier::new(vec![("k1".into(), *self.key.verifying_key())]),
                RevocationStore::new(pool),
                900,
            )
            .unwrap()
            .with_clock(move || clock.load(Ordering::SeqCst)),
        )
    }
}

/// The app: `GET /me` is "who am I" and `POST /logout` signs out, both named for a restricted session; `GET /orders`
/// is an ordinary route. `reached` counts the requests `/orders` handled.
async fn serve(sessions: Arc<Sessions>, layer: Middleware) -> (Running, Arc<AtomicUsize>) {
    let reached = Arc::new(AtomicUsize::new(0));
    let router = Router::new().get("/me", |req: Request| async move {
        let c = req.ctx.claims.clone().expect("session_auth sets claims");
        text(
            StatusCode::OK,
            &format!("{}|restricted={}", c.sub, is_restricted(&c)),
        )
    });
    let seen = reached.clone();
    let router = router.get("/orders", move |_req: Request| {
        seen.fetch_add(1, Ordering::SeqCst);
        async { text(StatusCode::OK, "orders") }
    });
    let router = router.post("/logout", session_logout(sessions));
    (start(Server::new(router).layer(layer)).await, reached)
}

fn named() -> SessionAuthOptions {
    SessionAuthOptions::new()
        .restricted_route("/me", RestrictedAction::ReadOwnIdentity)
        .restricted_route("/logout", RestrictedAction::SignOut)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restricted_session_reads_its_identity_and_signs_out_on_its_named_routes() {
    let env = Env::new().await;
    let sessions = env.sessions();
    let (srv, reached) = serve(
        sessions.clone(),
        session_auth_with(sessions.clone(), named()),
    )
    .await;
    let restricted = sessions.issue_restricted("alice").unwrap().token;

    let me = call(srv.addr, "GET", "/me", Some(&restricted)).await;
    assert_eq!(me.status, 200, "{}", me.body);
    assert_eq!(me.body, "alice|restricted=true");

    // The ordinary route still refuses it, with the same 401 as no session, and its handler never runs.
    assert_eq!(
        call(srv.addr, "GET", "/orders", Some(&restricted))
            .await
            .status,
        401
    );
    assert_eq!(reached.load(Ordering::SeqCst), 0);

    let out = call(srv.addr, "POST", "/logout", Some(&restricted)).await;
    assert_eq!(out.status, 204, "{}", out.body);
    assert!(out
        .header("set-cookie")
        .is_some_and(|c| c.contains("Max-Age=0")));
    // Signed out: the cookie is revoked, on the named routes too.
    assert_eq!(
        call(srv.addr, "GET", "/me", Some(&restricted)).await.status,
        401
    );

    // A full session reaches every route, the named ones included.
    let full = sessions.issue("bob", &[]).unwrap().token;
    let me = call(srv.addr, "GET", "/me", Some(&full)).await;
    assert_eq!(me.body, "bob|restricted=false");
    assert_eq!(
        call(srv.addr, "GET", "/orders", Some(&full)).await.status,
        200
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn forbid_restricted_answers_403_json_to_a_valid_restricted_session_and_401_to_the_rest() {
    let env = Env::new().await;
    let sessions = env.sessions();
    let (srv, reached) = serve(
        sessions.clone(),
        session_auth_with(sessions.clone(), named().forbid_restricted()),
    )
    .await;
    let restricted = sessions.issue_restricted("alice").unwrap();

    let r = call(srv.addr, "GET", "/orders", Some(&restricted.token)).await;
    assert_eq!(r.status, 403);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&r.body).unwrap(),
        serde_json::json!({"error": "password change required"})
    );
    assert_eq!(reached.load(Ordering::SeqCst), 0);
    // The named routes still serve it.
    assert_eq!(
        call(srv.addr, "GET", "/me", Some(&restricted.token))
            .await
            .status,
        200
    );

    // No session, a forged one, and a revoked restricted one are all 401, never 403: the 403 says only that a valid,
    // unrevoked restricted session asked.
    assert_eq!(call(srv.addr, "GET", "/orders", None).await.status, 401);
    assert_eq!(
        call(srv.addr, "GET", "/orders", Some("forged.token.value"))
            .await
            .status,
        401
    );
    let s = sessions.clone();
    let claims = restricted.claims.clone();
    tokio::task::spawn_blocking(move || s.revoke(&claims).unwrap())
        .await
        .unwrap();
    assert_eq!(
        call(srv.addr, "GET", "/orders", Some(&restricted.token))
            .await
            .status,
        401
    );
    assert_eq!(reached.load(Ordering::SeqCst), 0);
    srv.stop().await;
}

/// Feature `melt-http-one-path-normalization`: `/orders/` and `/me/` are not canonical, so the one path rule answers
/// 404 before the session layer reads them, with or without a session, and no handler runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_canonical_path_is_refused_before_session_auth() {
    let env = Env::new().await;
    let sessions = env.sessions();
    let restricted = sessions.issue_restricted("alice").unwrap().token;
    let (srv, reached) = serve(
        sessions.clone(),
        session_auth_with(sessions.clone(), named()),
    )
    .await;
    for path in ["/orders/", "/me/", "//me", "/./me"] {
        for cookie in [Some(restricted.as_str()), None] {
            let r = call(srv.addr, "GET", path, cookie).await;
            assert_eq!(r.status, 404, "{path}: {}", r.body);
        }
    }
    assert_eq!(reached.load(Ordering::SeqCst), 0);
    srv.stop().await;
}

/// The defeat run of feature `melt-auth-password-routes-consumer-gaps`: let `session_auth_with` accept a restricted
/// session on a route it does not name, or let plain `session_auth` accept one, and this test fails.
#[tokio::test(flavor = "multi_thread")]
async fn defeat_run_a_restricted_session_reaching_an_ordinary_route_is_refused() {
    let env = Env::new().await;
    let sessions = env.sessions();
    let restricted = sessions.issue_restricted("alice").unwrap().token;
    for (layer, want) in [
        (session_auth(sessions.clone(), &[]), 401),
        (session_auth_with(sessions.clone(), named()), 401),
        (
            session_auth_with(sessions.clone(), named().forbid_restricted()),
            403,
        ),
    ] {
        let (srv, reached) = serve(sessions.clone(), layer).await;
        for path in ["/orders", "/ME"] {
            let r = call(srv.addr, "GET", path, Some(&restricted)).await;
            assert_eq!(r.status, want, "{path}: {}", r.body);
        }
        assert_eq!(reached.load(Ordering::SeqCst), 0);
        srv.stop().await;
    }
    // Plain session_auth refuses it on the named paths too: only session_auth_with names a route.
    let (srv, _) = serve(sessions.clone(), session_auth(sessions.clone(), &[])).await;
    assert_eq!(
        call(srv.addr, "GET", "/me", Some(&restricted)).await.status,
        401
    );
    srv.stop().await;
}
