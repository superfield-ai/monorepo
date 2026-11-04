//! The passkey test helper as an app uses it: a melt-http server with melt-auth passkeys on a real Postgres,
//! registered and signed in over HTTP by `melt_test::webauthn` alone. The client side of every request here
//! comes from that module and a plain TCP socket, nothing else.

use std::sync::Arc;
use std::time::Duration;

use melt_auth::passkey::{apply as apply_passkeys, PasskeyConfig, Passkeys};
use melt_auth::ratelimit::LoginGuard;
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_http::{text, Request, Router, Server, StatusCode};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::webauthn::SoftAuthenticator;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const RP_ID: &str = "example.test";
const ORIGIN: &str = "https://app.example.test";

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

/// A fresh database scope with the passkey and audit schemas applied, and the `Passkeys` service over it.
fn passkeys() -> (Scope, Passkeys) {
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
    let mut app =
        Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap();
    apply_passkeys(&mut app).unwrap();
    apply_audit(
        &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
            .unwrap(),
    )
    .unwrap();
    let audit = AuditLog::new(
        Pool::new(
            opts(&pg, &pg.name("audit_w"), "pw", &pg.name("superfield_audit")),
            2,
        ),
        Arc::new(Kms::new(vec![(1, [6u8; 32])]).unwrap()),
    );
    let pool = Pool::new(
        opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
        4,
    );
    let pk = Passkeys::new(
        pool,
        Arc::new(audit),
        LoginGuard::with_defaults(),
        &PasskeyConfig {
            rp_id: RP_ID.into(),
            origin: ORIGIN.into(),
        },
    )
    .unwrap();
    (pg, pk)
}

fn user_of(req: &Request) -> String {
    req.head
        .uri
        .query()
        .unwrap_or("")
        .split('&')
        .find_map(|p| p.strip_prefix("user="))
        .unwrap_or("")
        .to_string()
}

/// The app under test: begin and finish for registration and for sign-in. A finished sign-in answers 200
/// with the subject the verifier returned, and every refusal answers 401.
fn router(passkeys: Arc<Passkeys>) -> Router {
    let p = passkeys.clone();
    let router = Router::new().post("/register/begin", move |req: Request| {
        let p = p.clone();
        async move {
            let user = user_of(&req);
            match tokio::task::spawn_blocking(move || p.begin_registration(&user))
                .await
                .unwrap()
            {
                Ok(json) => text(StatusCode::OK, &json),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    let p = passkeys.clone();
    let router = router.post("/register/finish", move |req: Request| {
        let p = p.clone();
        async move {
            let user = user_of(&req);
            let body = req.read_body(16 * 1024).await.unwrap();
            match tokio::task::spawn_blocking(move || p.finish_registration(&user, &body))
                .await
                .unwrap()
            {
                Ok(_) => text(StatusCode::OK, "registered"),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    let p = passkeys.clone();
    let router = router.post("/assert/begin", move |req: Request| {
        let p = p.clone();
        async move {
            let user = user_of(&req);
            let ip = req.ctx.peer.map(|a| a.ip().to_string()).unwrap_or_default();
            match tokio::task::spawn_blocking(move || p.begin_assertion(&user, &ip))
                .await
                .unwrap()
            {
                Ok(json) => text(StatusCode::OK, &json),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    let p = passkeys;
    router.post("/assert/finish", move |req: Request| {
        let p = p.clone();
        async move {
            let user = user_of(&req);
            let ip = req.ctx.peer.map(|a| a.ip().to_string()).unwrap_or_default();
            let body = req.read_body(16 * 1024).await.unwrap();
            match tokio::task::spawn_blocking(move || p.finish_assertion(&user, &ip, &body))
                .await
                .unwrap()
            {
                Ok(subject) => text(StatusCode::OK, &subject),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    })
}

struct App {
    addr: std::net::SocketAddr,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    _pg: Scope,
}

impl App {
    async fn start() -> App {
        let (pg, pk) = tokio::task::spawn_blocking(passkeys).await.unwrap();
        let server = Server::new(router(Arc::new(pk)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            server
                .serve(listener, async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });
        App {
            addr,
            stop,
            task,
            _pg: pg,
        }
    }

    /// One `POST` on a fresh HTTP/1.1 connection. Returns the status and the body.
    async fn post(&self, path: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(self.addr).await.unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw))
            .await
            .expect("reply in time")
            .ok();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, rest) = raw.split_once("\r\n\r\n").expect("a reply head");
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let body = if head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            dechunk(rest)
        } else {
            rest.to_string()
        };
        (status, body)
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

fn dechunk(mut raw: &str) -> String {
    let mut out = String::new();
    loop {
        let (size, rest) = raw.split_once("\r\n").expect("chunk size");
        let size = usize::from_str_radix(size.trim(), 16).unwrap();
        if size == 0 {
            return out;
        }
        out.push_str(&rest[..size]);
        raw = &rest[size + 2..];
    }
}

/// Register a passkey for `user` with a new authenticator, through the app's HTTP routes.
async fn register(app: &App, user: &str) -> SoftAuthenticator {
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let (status, options) = app.post(&format!("/register/begin?user={user}"), "").await;
    assert_eq!(status, 200, "{options}");
    let response = a.register(&options);
    let (status, body) = app
        .post(&format!("/register/finish?user={user}"), &response)
        .await;
    assert_eq!(status, 200, "{body}");
    a
}

/// One sign-in ceremony for `user`: begin, answer with `a`, finish. Returns the finish status and body.
async fn sign_in(app: &App, user: &str, a: &mut SoftAuthenticator) -> (u16, String) {
    let (status, options) = app.post(&format!("/assert/begin?user={user}"), "").await;
    assert_eq!(status, 200, "{options}");
    let response = a.assert(&options);
    app.post(&format!("/assert/finish?user={user}"), &response)
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_registers_and_signs_in_over_http_with_only_the_public_helper() {
    let app = App::start().await;
    let mut a = register(&app, "alice").await;
    assert_eq!(
        sign_in(&app, "alice", &mut a).await,
        (200, "alice".to_string()),
        "the helper's assertion signs alice in"
    );
    // A synced passkey keeps its counter at zero, and the helper plays one too.
    let mut b = register(&app, "bob").await;
    b.increment = false;
    assert_eq!(sign_in(&app, "bob", &mut b).await, (200, "bob".to_string()));
    app.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_assertion_signed_by_another_key_gets_no_sign_in() {
    let app = App::start().await;
    let a = register(&app, "alice").await;
    // Same credential id and user handle as alice's passkey, but a key the server never saw.
    let mut other = SoftAuthenticator::new(ORIGIN, RP_ID);
    other.credential_id = a.credential_id.clone();
    other.user_handle = a.user_handle.clone();
    other.counter = a.counter;
    let (status, body) = sign_in(&app, "alice", &mut other).await;
    assert_eq!((status, body.as_str()), (401, "unauthorized"));
    app.stop().await;
}
