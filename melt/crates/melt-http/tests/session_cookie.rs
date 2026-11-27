//! Browser sessions over real HTTP: a melt-http server with `session_auth`, a login handler built on
//! `melt_auth::session`, a protected route, logout, and passkey sign-in, against a Postgres revocation store.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use melt_auth::authenticator::{apply as apply_auth, Authenticator, RevocationStore};
use melt_auth::passkey::{apply as apply_passkeys, GrantRequest, PasskeyConfig, Passkeys};
use melt_auth::ratelimit::LoginGuard;
use melt_auth::session::{Sessions, DEFAULT_COOKIE_NAME};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_http::{
    bearer_auth, session_auth, session_auth_with, session_logout, set_session_cookie, text,
    Middleware, Next, Request, Router, Server, SessionAuthOptions, SessionRefusal, StatusCode,
};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::webauthn::{self as soft_authenticator, SoftAuthenticator};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::{start, Running};

const NOW: u64 = 1_800_000_000;
const TTL: u64 = 900;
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

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn set_cookie(&self) -> Option<&str> {
        self.all("set-cookie").first().copied()
    }

    /// The session token the reply set.
    fn session(&self) -> String {
        let c = self.set_cookie().expect("a Set-Cookie");
        c.strip_prefix(&format!("{DEFAULT_COOKIE_NAME}="))
            .expect("the session cookie")
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("chunk size");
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

/// One HTTP/1.1 request on a fresh connection. `host` is the `Host` header the client claims.
async fn call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    cookie: Option<&str>,
    body: &str,
) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let cookie = cookie
        .map(|c| format!("Cookie: {DEFAULT_COOKIE_NAME}={c}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{cookie}Content-Length: {}\r\n\r\n{body}",
        body.len()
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
    let headers: Vec<(String, String)> = lines
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.trim().to_string(), v.trim().to_string())
        })
        .collect();
    let rest = &raw[split + 4..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    let body = if chunked {
        dechunk(rest)
    } else {
        rest.to_vec()
    };
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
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
            let mut app =
                Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                    .unwrap();
            apply_auth(&mut app).unwrap();
            apply_passkeys(&mut app).unwrap();
            apply_audit(
                &mut Connection::connect(&opts(
                    &pg,
                    USER,
                    &pg.password,
                    &pg.name("superfield_audit"),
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

    fn pool(&self) -> Pool {
        Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        )
    }

    fn sessions(&self) -> Arc<Sessions> {
        let clock = self.clock.clone();
        Arc::new(
            Sessions::new(
                Issuer::new(self.key.clone(), "k1"),
                Verifier::new(vec![("k1".into(), *self.key.verifying_key())]),
                RevocationStore::new(self.pool()),
                TTL,
            )
            .unwrap()
            .with_clock(move || clock.load(Ordering::SeqCst)),
        )
    }

    fn passkeys(&self) -> Arc<Passkeys> {
        let clock = self.clock.clone();
        let audit = AuditLog::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("audit_w"),
                    "pw",
                    &self.pg.name("superfield_audit"),
                ),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [6u8; 32])]).unwrap()),
        );
        Arc::new(
            Passkeys::new(
                self.pool(),
                Arc::new(audit),
                LoginGuard::with_defaults(),
                &PasskeyConfig {
                    rp_id: RP_ID.into(),
                    origin: ORIGIN.into(),
                },
            )
            .unwrap()
            .with_clock(move || clock.load(Ordering::SeqCst)),
        )
    }
}

fn query_value(req: &Request, key: &str) -> String {
    req.head
        .uri
        .query()
        .unwrap_or("")
        .split('&')
        .find_map(|p| p.strip_prefix(&format!("{key}=")))
        .unwrap_or("")
        .to_string()
}

/// The app under test. `POST /login` signs in the subject named in the body, as a stand-in for an app's
/// own check. `/passkey/*` signs in with a passkey through the same session path. `GET /me` is protected.
async fn serve(env: &Env) -> (Running, Arc<Sessions>, Arc<std::sync::atomic::AtomicUsize>) {
    serve_with(env, env.passkeys()).await
}

async fn serve_with(
    env: &Env,
    passkeys: Arc<Passkeys>,
) -> (Running, Arc<Sessions>, Arc<std::sync::atomic::AtomicUsize>) {
    let sessions = env.sessions();
    let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let s = sessions.clone();
    let router = Router::new().post("/login", move |req: Request| {
        let s = s.clone();
        async move {
            let sub = String::from_utf8(req.read_body(256).await.unwrap().to_vec()).unwrap();
            let session = s.issue(&sub, &["orders:read", "orders:write"]).unwrap();
            let mut res = text(StatusCode::OK, "signed in");
            set_session_cookie(&mut res, &s, &session);
            res
        }
    });
    let seen = reached.clone();
    let router = router.get("/me", move |req: Request| {
        seen.fetch_add(1, Ordering::SeqCst);
        async move {
            let c = req.ctx.claims.clone().expect("session_auth sets claims");
            text(StatusCode::OK, &format!("{}|{}", c.sub, c.scopes.join(",")))
        }
    });
    let router = router.post("/logout", session_logout(sessions.clone()));

    // Registering a passkey needs a session: the signed-in person adds one for themselves.
    let p = passkeys.clone();
    let router = router.post("/passkey/register/begin", move |req: Request| {
        let p = p.clone();
        async move {
            let sub = req.ctx.claims.clone().unwrap().sub;
            let out = tokio::task::spawn_blocking(move || p.begin_registration(&sub))
                .await
                .unwrap();
            match out {
                Ok(json) => text(StatusCode::OK, &json),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    let p = passkeys.clone();
    let router = router.post("/passkey/register/finish", move |req: Request| {
        let p = p.clone();
        async move {
            let sub = req.ctx.claims.clone().unwrap().sub;
            let body = req.read_body(16 * 1024).await.unwrap();
            let out = tokio::task::spawn_blocking(move || p.finish_registration(&sub, &body))
                .await
                .unwrap();
            match out {
                Ok(_) => text(StatusCode::OK, "registered"),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    // A first enrollment is public: a provisioned person with no session presents the operator's grant. Begin
    // takes the grant as its body. Finish takes the grant, a newline, then the browser's response.
    let p = passkeys.clone();
    let router = router.post("/passkey/enroll/begin", move |req: Request| {
        let p = p.clone();
        async move {
            let user = query_value(&req, "user");
            let body = req.read_body(256).await.unwrap();
            let grant = String::from_utf8_lossy(&body).into_owned();
            let out = tokio::task::spawn_blocking(move || p.begin_enrollment(&user, Some(&grant)))
                .await
                .unwrap();
            match out {
                Ok(json) => text(StatusCode::OK, &json),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    let p = passkeys.clone();
    let router = router.post("/passkey/enroll/finish", move |req: Request| {
        let p = p.clone();
        async move {
            let user = query_value(&req, "user");
            let body = req.read_body(17 * 1024).await.unwrap();
            let out = tokio::task::spawn_blocking(move || {
                let split = body.iter().position(|b| *b == b'\n').unwrap_or(body.len());
                let grant = String::from_utf8_lossy(&body[..split]).into_owned();
                let response = body.get(split + 1..).unwrap_or(&[]);
                p.finish_enrollment(&user, Some(&grant), response)
            })
            .await
            .unwrap();
            match out {
                Ok(_) => text(StatusCode::OK, "enrolled"),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    // Signing in with a passkey is public, and a success issues the cookie through the same session path.
    let p = passkeys.clone();
    let router = router.post("/passkey/assert/begin", move |req: Request| {
        let p = p.clone();
        async move {
            let user = query_value(&req, "user");
            let ip = req.ctx.client.map(|a| a.to_string()).unwrap_or_default();
            let out = tokio::task::spawn_blocking(move || p.begin_assertion(&user, &ip))
                .await
                .unwrap();
            match out {
                Ok(json) => text(StatusCode::OK, &json),
                Err(_) => text(StatusCode::UNAUTHORIZED, "unauthorized"),
            }
        }
    });
    let (p, s) = (passkeys.clone(), sessions.clone());
    let router = router.post("/passkey/assert/finish", move |req: Request| {
        let (p, s) = (p.clone(), s.clone());
        async move {
            let user = query_value(&req, "user");
            let ip = req.ctx.client.map(|a| a.to_string()).unwrap_or_default();
            let body = req.read_body(16 * 1024).await.unwrap();
            let out = tokio::task::spawn_blocking(move || p.finish_assertion(&user, &ip, &body))
                .await
                .unwrap();
            let Ok(subject) = out else {
                return text(StatusCode::UNAUTHORIZED, "unauthorized");
            };
            let session = s.issue(&subject, &["orders:read"]).unwrap();
            let mut res = text(StatusCode::OK, "signed in");
            set_session_cookie(&mut res, &s, &session);
            res
        }
    });

    let server = Server::new(router).layer(session_auth(
        sessions.clone(),
        &[
            "/login",
            "/passkey/enroll/begin",
            "/passkey/enroll/finish",
            "/passkey/assert/begin",
            "/passkey/assert/finish",
        ],
    ));
    (start(server).await, sessions, reached)
}

async fn login(addr: std::net::SocketAddr, sub: &str) -> Reply {
    call(addr, "POST", "/login", "t", None, sub).await
}

// ---- the cookie session ----

#[tokio::test(flavor = "multi_thread")]
async fn login_sets_a_hardened_session_cookie() {
    let env = Env::new().await;
    let (srv, _, _) = serve(&env).await;
    let r = login(srv.addr, "alice").await;
    assert_eq!(r.status, 200);
    let cookies = r.all("set-cookie");
    assert_eq!(cookies.len(), 1, "{cookies:?}");
    let c = cookies[0];
    assert!(c.starts_with(&format!("{DEFAULT_COOKIE_NAME}=")), "{c}");
    let attrs: Vec<&str> = c.split(';').map(str::trim).skip(1).collect();
    for want in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(attrs.contains(&want), "{c} lacks {want}");
    }
    let max_age: u64 = attrs
        .iter()
        .find_map(|a| a.strip_prefix("Max-Age="))
        .expect("Max-Age")
        .parse()
        .unwrap();
    assert!(max_age > 0 && max_age <= 3600, "{c}");
    assert!(!attrs.iter().any(|a| a.starts_with("Domain")), "{c}");
    assert_eq!(r.all("cache-control"), vec!["no-store"]);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cookie_opens_a_protected_route_with_its_subject_and_scopes() {
    let env = Env::new().await;
    let (srv, _, _) = serve(&env).await;
    let token = login(srv.addr, "alice").await.session();
    let r = call(srv.addr, "GET", "/me", "t", Some(&token), "").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (200, "alice|orders:read,orders:write")
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_forged_and_wrong_cookies_get_401_and_never_reach_the_handler() {
    let env = Env::new().await;
    let (srv, _, reached) = serve(&env).await;
    let good = login(srv.addr, "alice").await.session();

    // Unsigned: a token with its signature cut off, and one with an `alg: none` header.
    let unsigned = good.rsplit_once('.').unwrap().0.to_string() + ".";
    let (_, rest) = good.split_once('.').unwrap();
    let alg_none = format!(
        "{}.{}",
        soft_authenticator::b64(br#"{"alg":"none","kid":"k1","typ":"JWT"}"#),
        rest.rsplit_once('.').unwrap().0
    ) + ".";
    // Signed by another key under the same key id.
    let stranger = Issuer::new(generate_signing_key().unwrap(), "k1");
    let (other_key, _) = stranger
        .issue(&IssueRequest::new(TokenKind::User, "alice", TTL, NOW))
        .unwrap();
    // Tampered: the claims changed after signing.
    let parts: Vec<&str> = good.split('.').collect();
    let mut claims: serde_json::Value =
        serde_json::from_slice(&soft_authenticator::unb64(parts[1])).unwrap();
    claims["sub"] = "mallory".into();
    let tampered = format!(
        "{}.{}.{}",
        parts[0],
        soft_authenticator::b64(claims.to_string().as_bytes()),
        parts[2]
    );
    // A valid signature, but an agent token, not a user session.
    let issuer = Issuer::new(env.key.clone(), "k1");
    let (agent, _) = issuer
        .issue(&IssueRequest::new(TokenKind::Agent, "bot", TTL, NOW))
        .unwrap();

    let none = call(srv.addr, "GET", "/me", "t", None, "").await;
    let content_type = |r: &Reply| {
        r.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    // The session 401 is a JSON refusal (docs/design/http.md, "Refusal bodies").
    assert_eq!(none.status, 401, "no cookie");
    assert_eq!(content_type(&none), "application/json", "no cookie");
    let parsed: serde_json::Value = serde_json::from_str(&none.body).unwrap();
    assert_eq!(parsed["error"], "unauthorized", "no cookie");
    for (name, token) in [
        ("unsigned", unsigned.as_str()),
        ("alg none", alg_none.as_str()),
        ("other key", other_key.as_str()),
        ("tampered", tampered.as_str()),
        ("agent kind", agent.as_str()),
        ("garbage", "not-a-token"),
    ] {
        let r = call(srv.addr, "GET", "/me", "t", Some(token), "").await;
        assert_eq!(r.status, 401, "{name}");
        assert_eq!(content_type(&r), "application/json", "{name}");
        assert_eq!(
            r.body, r#"{"error":"unauthorized"}"#,
            "{name}: every refusal looks the same"
        );
    }
    assert_eq!(reached.load(Ordering::SeqCst), 0, "the handler never ran");

    // The good cookie still works, so the refusals were about the tokens.
    assert_eq!(
        call(srv.addr, "GET", "/me", "t", Some(&good), "")
            .await
            .status,
        200
    );
    assert_eq!(reached.load(Ordering::SeqCst), 1);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_session_gets_401() {
    let env = Env::new().await;
    let (srv, _, reached) = serve(&env).await;
    let token = login(srv.addr, "alice").await.session();
    assert_eq!(
        call(srv.addr, "GET", "/me", "t", Some(&token), "")
            .await
            .status,
        200
    );
    env.clock.store(NOW + TTL + 31, Ordering::SeqCst);
    assert_eq!(
        call(srv.addr, "GET", "/me", "t", Some(&token), "")
            .await
            .status,
        401
    );
    assert_eq!(reached.load(Ordering::SeqCst), 1);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_revokes_the_session_and_clears_the_cookie() {
    let env = Env::new().await;
    let (srv, _, _) = serve(&env).await;
    let token = login(srv.addr, "alice").await.session();
    assert_eq!(
        call(srv.addr, "GET", "/me", "t", Some(&token), "")
            .await
            .status,
        200
    );

    let out = call(srv.addr, "POST", "/logout", "t", Some(&token), "").await;
    assert_eq!(out.status, 204);
    let clear = out.set_cookie().expect("a clearing cookie");
    assert!(
        clear.starts_with(&format!("{DEFAULT_COOKIE_NAME}=;")),
        "{clear}"
    );
    assert!(clear.contains("Max-Age=0"), "{clear}");

    // The old cookie value is refused on the very next request: revocation is checked every time.
    assert_eq!(
        call(srv.addr, "GET", "/me", "t", Some(&token), "")
            .await
            .status,
        401
    );
    // And it is recorded in Postgres, so every process refuses it.
    let rows = tokio::task::spawn_blocking({
        let pool = env.pool();
        move || {
            pool.get(Duration::from_secs(5))
                .unwrap()
                .query("select count(*)::text from revoked_tokens", &[])
                .unwrap()
                .rows[0][0]
                .clone()
        }
    })
    .await
    .unwrap();
    assert_eq!(rows.as_deref(), Some("1"));
    // A second logout with the revoked cookie has no session to end.
    assert_eq!(
        call(srv.addr, "POST", "/logout", "t", Some(&token), "")
            .await
            .status,
        401
    );
    srv.stop().await;
}

// ---- passkey sign-in over HTTP ----

/// Sign alice in by the stand-in login, register a passkey on her session, and sign out.
async fn enroll(addr: std::net::SocketAddr) -> SoftAuthenticator {
    let token = login(addr, "alice").await.session();
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let options = call(
        addr,
        "POST",
        "/passkey/register/begin",
        "t",
        Some(&token),
        "",
    )
    .await;
    assert_eq!(options.status, 200, "{}", options.body);
    let response = a.register(&options.body);
    let done = call(
        addr,
        "POST",
        "/passkey/register/finish",
        "t",
        Some(&token),
        &response,
    )
    .await;
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(
        call(addr, "POST", "/logout", "t", Some(&token), "")
            .await
            .status,
        204
    );
    a
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passkey_assertion_issues_the_session_cookie_through_the_same_login_path() {
    let env = Env::new().await;
    let (srv, _, _) = serve(&env).await;
    let mut a = enroll(srv.addr).await;

    let options = call(
        srv.addr,
        "POST",
        "/passkey/assert/begin?user=alice",
        "t",
        None,
        "",
    )
    .await;
    assert_eq!(options.status, 200, "{}", options.body);
    let response = a.assert(&options.body);
    let signed_in = call(
        srv.addr,
        "POST",
        "/passkey/assert/finish?user=alice",
        "t",
        None,
        &response,
    )
    .await;
    assert_eq!(signed_in.status, 200, "{}", signed_in.body);
    let cookie = signed_in.set_cookie().expect("a session cookie");
    for want in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(cookie.contains(want), "{cookie}");
    }
    let me = call(srv.addr, "GET", "/me", "t", Some(&signed_in.session()), "").await;
    assert_eq!((me.status, me.body.as_str()), (200, "alice|orders:read"));

    // The same response again is a replay: no second cookie.
    let again = call(
        srv.addr,
        "POST",
        "/passkey/assert/finish?user=alice",
        "t",
        None,
        &response,
    )
    .await;
    assert_eq!(again.status, 401);
    assert!(again.set_cookie().is_none());
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passkey_assertion_from_another_origin_issues_no_cookie() {
    let env = Env::new().await;
    let (srv, _, _) = serve(&env).await;
    let mut a = enroll(srv.addr).await;
    a.origin = "https://evil.example".into();
    let options = call(
        srv.addr,
        "POST",
        "/passkey/assert/begin?user=alice",
        "t",
        None,
        "",
    )
    .await;
    let r = call(
        srv.addr,
        "POST",
        "/passkey/assert/finish?user=alice",
        "t",
        None,
        &a.assert(&options.body),
    )
    .await;
    assert_eq!(r.status, 401);
    assert!(r.set_cookie().is_none());
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forged_host_header_does_not_change_the_relying_party_or_the_origin() {
    let env = Env::new().await;
    let (srv, _, _) = serve(&env).await;
    let mut a = enroll(srv.addr).await;

    // A phishing host sends its own Host header. The server's options still name the configured RP id.
    let options = call(
        srv.addr,
        "POST",
        "/passkey/assert/begin?user=alice",
        "evil.example",
        None,
        "",
    )
    .await;
    assert_eq!(options.status, 200);
    let parsed: serde_json::Value = serde_json::from_str(&options.body).unwrap();
    assert_eq!(parsed["rpId"], RP_ID);

    // The browser on the phishing host signs for that host and origin. It is refused, with no cookie.
    a.rp_id = "evil.example".into();
    a.origin = "https://evil.example".into();
    let r = call(
        srv.addr,
        "POST",
        "/passkey/assert/finish?user=alice",
        "evil.example",
        None,
        &a.assert(&options.body),
    )
    .await;
    assert_eq!(r.status, 401);
    assert!(r.set_cookie().is_none());
    srv.stop().await;
}

// ---- first enrollment over HTTP ----

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_grant_enrolls_a_first_passkey_over_http_and_it_signs_in() {
    let env = Env::new().await;
    let passkeys = env.passkeys();
    let (srv, _, _) = serve_with(&env, passkeys.clone()).await;
    // The operator path issues the grant. The person has no session and no passkey.
    let grant = tokio::task::spawn_blocking({
        let p = passkeys.clone();
        move || {
            p.issue_enrollment_grant(&GrantRequest {
                subject: "alice",
                operator: "operator-1",
                ttl_secs: 600,
                allow_existing: false,
            })
            .unwrap()
            .expose()
            .to_string()
        }
    })
    .await
    .unwrap();

    // With no grant, or another subject's grant, the enroll routes refuse.
    let none = call(
        srv.addr,
        "POST",
        "/passkey/enroll/begin?user=alice",
        "t",
        None,
        "",
    )
    .await;
    assert_eq!(none.status, 401);
    let other = call(
        srv.addr,
        "POST",
        "/passkey/enroll/begin?user=bob",
        "t",
        None,
        &grant,
    )
    .await;
    assert_eq!(other.status, 401);

    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let options = call(
        srv.addr,
        "POST",
        "/passkey/enroll/begin?user=alice",
        "t",
        None,
        &grant,
    )
    .await;
    assert_eq!(options.status, 200, "{}", options.body);
    let response = a.register(&options.body);
    let done = call(
        srv.addr,
        "POST",
        "/passkey/enroll/finish?user=alice",
        "t",
        None,
        &format!("{grant}\n{response}"),
    )
    .await;
    assert_eq!(done.status, 200, "{}", done.body);

    // The grant worked once: a second enrollment with it is refused.
    let again = call(
        srv.addr,
        "POST",
        "/passkey/enroll/begin?user=alice",
        "t",
        None,
        &grant,
    )
    .await;
    assert_eq!(again.status, 401);

    // The enrolled passkey signs in and gets the session cookie.
    let options = call(
        srv.addr,
        "POST",
        "/passkey/assert/begin?user=alice",
        "t",
        None,
        "",
    )
    .await;
    assert_eq!(options.status, 200, "{}", options.body);
    let signed_in = call(
        srv.addr,
        "POST",
        "/passkey/assert/finish?user=alice",
        "t",
        None,
        &a.assert(&options.body),
    )
    .await;
    assert_eq!(signed_in.status, 200, "{}", signed_in.body);
    let me = call(srv.addr, "GET", "/me", "t", Some(&signed_in.session()), "").await;
    assert_eq!((me.status, me.body.as_str()), (200, "alice|orders:read"));
    srv.stop().await;
}

/// One bare HTTP/1.1 GET with an `Authorization: Bearer` header. The status code only.
async fn bearer_get(addr: std::net::SocketAddr, path: &str, token: &str) -> u16 {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw))
        .await
        .expect("reply in time")
        .ok();
    String::from_utf8_lossy(&raw)
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

/// `bearer_auth` checks revocation on every request: a token that worked answers the same 401 as a forged one once
/// it is revoked, and the handler never runs for it. A revocation store it cannot reach answers 503, never 200.
/// Defeat: check the token with the bare `Verifier` again in `bearer_auth` and the revoked token answers 200.
#[tokio::test]
async fn a_revoked_bearer_token_gets_the_same_401() {
    let env = Env::new().await;
    let verifier = || Verifier::new(vec![("k1".into(), *env.key.verifying_key())]);
    let auth = Arc::new(
        Authenticator::new(verifier(), RevocationStore::new(env.pool()))
            .with_cache_ttl(Duration::ZERO)
            .with_clock(move || NOW),
    );
    let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = reached.clone();
    let router = Router::new().get("/orders", move |_req: Request| {
        seen.fetch_add(1, Ordering::SeqCst);
        async { text(StatusCode::OK, "orders") }
    });
    let srv = start(Server::new(router).layer(bearer_auth(auth.clone(), None))).await;
    let issuer = Issuer::new(env.key.clone(), "k1");
    let (token, claims) = issuer
        .issue(&IssueRequest::new(TokenKind::Agent, "agent-1", 600, NOW).scopes(&["orders:read"]))
        .unwrap();
    assert_eq!(bearer_get(srv.addr, "/orders", &token).await, 200);
    let a = auth.clone();
    tokio::task::spawn_blocking(move || a.revoke(&claims, "test"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bearer_get(srv.addr, "/orders", &token).await, 401);
    assert_eq!(bearer_get(srv.addr, "/orders", "abc.def.ghi").await, 401);
    assert_eq!(reached.load(Ordering::SeqCst), 1);
    srv.stop().await;

    // The revocation store refuses the connection: the request is denied with 503.
    let down = Arc::new(
        Authenticator::new(
            verifier(),
            RevocationStore::new(Pool::new(
                opts(
                    &env.pg,
                    &env.pg.name("app_rw"),
                    "not-the-password",
                    &env.pg.name("superfield_app"),
                ),
                1,
            )),
        )
        .with_clock(move || NOW),
    );
    let (fresh, _) = issuer
        .issue(&IssueRequest::new(TokenKind::Agent, "agent-1", 600, NOW))
        .unwrap();
    let router = Router::new().get("/orders", |_req: Request| async {
        text(StatusCode::OK, "orders")
    });
    let srv = start(Server::new(router).layer(bearer_auth(down, None))).await;
    assert_eq!(bearer_get(srv.addr, "/orders", &fresh).await, 503);
    srv.stop().await;
}

// ---- why session_auth refused ----

type Seen = Arc<std::sync::Mutex<Vec<Option<SessionRefusal>>>>;

/// An app's outer layer: it notes the [`SessionRefusal`] on each answer, which no client sees.
fn note_refusals(seen: Seen) -> Middleware {
    Arc::new(move |req: Request, next: Next| {
        let seen = seen.clone();
        Box::pin(async move {
            let res = next.run(req).await;
            let why = res.extensions().get::<SessionRefusal>().copied();
            seen.lock().unwrap().push(why);
            res
        })
    })
}

/// `GET /me` behind `session_auth_with(sessions, options)`, with the noting layer outside it.
async fn serve_noting(sessions: Arc<Sessions>, options: SessionAuthOptions) -> (Running, Seen) {
    let seen = Seen::default();
    let router = Router::new().get("/me", |_req: Request| async { text(StatusCode::OK, "me") });
    let server = Server::new(router)
        .layer(note_refusals(seen.clone()))
        .layer(session_auth_with(sessions, options));
    (start(server).await, seen)
}

const UNAUTHORIZED_BODY: &str = r#"{"error":"unauthorized"}"#;

/// Send `token` to `/me` and require the answer `status` and `body`, the extension `want`, and neither a `Debug`
/// nor a `Display` text of it that holds the token or one of its parts.
async fn refused_as(
    srv: &Running,
    seen: &Seen,
    token: Option<&str>,
    (status, body): (u16, &str),
    want: SessionRefusal,
) {
    let r = call(srv.addr, "GET", "/me", "t", token, "").await;
    assert_eq!((r.status, r.body.as_str()), (status, body), "{want:?}");
    let got = seen
        .lock()
        .unwrap()
        .pop()
        .expect("the layer saw the answer");
    assert_eq!(got, Some(want), "token {token:?}");
    let got = got.unwrap();
    let printed = format!("{got:?}\n{got:#?}\n{got}");
    for part in token.into_iter().flat_map(|t| t.split('.').chain([t])) {
        assert!(
            part.is_empty() || !printed.contains(part),
            "{want:?} prints part of the token"
        );
    }
}

/// A session server on the environment's own keys and clock, and each token refused as `want` with the plain 401.
async fn each_gets_401_as(env: &Env, tokens: &[&str], want: SessionRefusal) {
    let (srv, seen) = serve_noting(env.sessions(), SessionAuthOptions::new()).await;
    for token in tokens {
        refused_as(&srv, &seen, Some(token), (401, UNAUTHORIZED_BODY), want).await;
    }
    srv.stop().await;
}

fn signed(key: &p256::ecdsa::SigningKey, kid: &str, req: &IssueRequest) -> String {
    Issuer::new(key.clone(), kid).issue(req).unwrap().0
}

fn user_request() -> IssueRequest<'static> {
    IssueRequest::new(TokenKind::User, "alice", TTL, NOW)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_with_no_cookie_is_refused_as_missing() {
    let env = Env::new().await;
    let (srv, seen) = serve_noting(env.sessions(), SessionAuthOptions::new()).await;
    refused_as(
        &srv,
        &seen,
        None,
        (401, UNAUTHORIZED_BODY),
        SessionRefusal::Missing,
    )
    .await;
    // An accepted request carries no refusal.
    let good = env.sessions().issue("alice", &[]).unwrap().token;
    let r = call(srv.addr, "GET", "/me", "t", Some(&good), "").await;
    assert_eq!(r.status, 200);
    assert_eq!(seen.lock().unwrap().pop(), Some(None));
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_token_is_refused_as_malformed() {
    let env = Env::new().await;
    let good = signed(&env.key, "k1", &user_request());
    let (head, rest) = good.split_once('.').unwrap();
    let (claims, signature) = rest.split_once('.').unwrap();
    let alg_none = soft_authenticator::b64(br#"{"alg":"none","kid":"k1","typ":"JWT"}"#);
    let alg_none = format!("{alg_none}.{claims}.{signature}");
    let no_signature = format!("{head}.{claims}.");
    // Rightly signed, but issued further ahead of this server's clock than the allowed skew.
    let ahead = signed(
        &env.key,
        "k1",
        &IssueRequest::new(TokenKind::User, "alice", TTL, NOW + 3600),
    );
    each_gets_401_as(
        &env,
        &["not-a-token", &alg_none, &no_signature, &ahead],
        SessionRefusal::Malformed,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_signature_is_refused_as_bad_signature() {
    let env = Env::new().await;
    // Another key under the same key id.
    let other_key = signed(&generate_signing_key().unwrap(), "k1", &user_request());
    // The claims changed after signing.
    let good = signed(&env.key, "k1", &user_request());
    let parts: Vec<&str> = good.split('.').collect();
    let mut claims: serde_json::Value =
        serde_json::from_slice(&soft_authenticator::unb64(parts[1])).unwrap();
    claims["sub"] = "mallory".into();
    let claims = soft_authenticator::b64(claims.to_string().as_bytes());
    let tampered = format!("{}.{claims}.{}", parts[0], parts[2]);
    each_gets_401_as(&env, &[&other_key, &tampered], SessionRefusal::BadSignature).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_id_the_server_does_not_hold_is_refused_as_unknown_key() {
    let env = Env::new().await;
    let token = signed(&env.key, "k2", &user_request());
    each_gets_401_as(&env, &[&token], SessionRefusal::UnknownKey).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_past_its_expiry_is_refused_as_expired() {
    let env = Env::new().await;
    let token = signed(&env.key, "k1", &user_request());
    env.clock.store(NOW + TTL, Ordering::SeqCst);
    each_gets_401_as(&env, &[&token], SessionRefusal::Expired).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signed_out_session_is_refused_as_revoked() {
    let env = Env::new().await;
    let sessions = env.sessions();
    let session = sessions.issue("alice", &[]).unwrap();
    tokio::task::spawn_blocking(move || sessions.revoke(&session.claims))
        .await
        .unwrap()
        .unwrap();
    each_gets_401_as(&env, &[&session.token], SessionRefusal::Revoked).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_genuine_token_that_is_no_session_is_refused_as_not_a_session() {
    let env = Env::new().await;
    let agent = signed(
        &env.key,
        "k1",
        &IssueRequest::new(TokenKind::Agent, "bot", TTL, NOW),
    );
    let delegated = signed(
        &env.key,
        "k1",
        &IssueRequest::new(TokenKind::Delegated, "worker", 600, NOW).bound_to("task", "alice"),
    );
    let twin = signed(&env.key, "k1", &user_request().in_twin("t1"));
    each_gets_401_as(
        &env,
        &[&agent, &delegated, &twin],
        SessionRefusal::NotASession,
    )
    .await;
}

/// The restricted session keeps both its answers: 401 by default, 403 with `forbid_restricted`.
#[tokio::test(flavor = "multi_thread")]
async fn a_restricted_session_on_an_ordinary_route_is_refused_as_restricted() {
    let env = Env::new().await;
    let token = env.sessions().issue_restricted("alice").unwrap().token;
    each_gets_401_as(&env, &[&token], SessionRefusal::Restricted).await;

    let options = SessionAuthOptions::new().forbid_restricted();
    let (srv, seen) = serve_noting(env.sessions(), options).await;
    refused_as(
        &srv,
        &seen,
        Some(&token),
        (403, r#"{"error":"password change required"}"#),
        SessionRefusal::Restricted,
    )
    .await;
    srv.stop().await;
}

/// A revocation store that refuses the connection denies the request with the same 503 as before.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_revocation_store_is_refused_as_unavailable() {
    let env = Env::new().await;
    let down = Pool::new(
        opts(
            &env.pg,
            &env.pg.name("app_rw"),
            "not-the-password",
            &env.pg.name("superfield_app"),
        ),
        1,
    );
    let sessions = Arc::new(
        Sessions::new(
            Issuer::new(env.key.clone(), "k1"),
            Verifier::new(vec![("k1".into(), *env.key.verifying_key())]),
            RevocationStore::new(down),
            TTL,
        )
        .unwrap()
        .with_clock(|| NOW),
    );
    let token = signed(&env.key, "k1", &user_request());
    let (srv, seen) = serve_noting(sessions, SessionAuthOptions::new()).await;
    refused_as(
        &srv,
        &seen,
        Some(&token),
        (503, "authentication unavailable"),
        SessionRefusal::Unavailable,
    )
    .await;
    srv.stop().await;
}
