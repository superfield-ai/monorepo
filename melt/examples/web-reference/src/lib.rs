//! The Melt reference web app: a static Alpine.js bundle and its API, served by one `melt-http` router on one
//! origin. Blueprint domains: WEB, AUTH, DATA, OBS, SEC.
//!
//! - The bundle is the output of `web/tools/build.ts`. [`dist::Dist`] loads it. Content-hashed assets are
//!   cached for good, the entry page never is, and every page carries a Content-Security-Policy with no
//!   `unsafe-inline` and no `unsafe-eval` ([`App::csp`]). A violation is reported to `/csp-report`.
//! - The API lives under `/api` on the same origin. A session is `melt_auth::session`: a signed user token in
//!   an HttpOnly, Secure, SameSite=Strict cookie, checked against the revocation store on every request. The
//!   app builds no token or cookie of its own.
//! - `GET /api/record` calls one outside service. The credential for that service is stored as a `melt-cred`
//!   envelope. The server opens it for the call and sends the record's public fields only. No secret reaches
//!   the browser.
//! - `GET /api/chord` tells the Chord screen where its Chord server is and gives it a join ticket signed with the
//!   key the Chord server holds ([`chord_ticket`]). The ticket carries the session's role. The Chord server binds
//!   that role, so the browser cannot choose its own.
//! - Browser spans reach the anomaly store through `melt_telemetry::client`, and server spans through the
//!   span observer the caller sets on the `melt_http::Server`.
//!
//! Limits, stated plainly: passwords come from the configuration as plain values and are compared in constant
//! time, because `melt-auth` has no password store and this example does not wire passkeys. A restart ends
//! every session when the signing key is generated at startup.

pub mod chord_ticket;
pub mod dist;
mod form;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chord_ticket::{unix_now, ChordTicketKey};
use dist::Dist;
use melt_auth::authenticator::AuthError;
use melt_auth::ratelimit::{BucketConfig, Decision, RateLimiter};
use melt_auth::session::Sessions;
use melt_auth::token::Claims;
use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_http::{
    clear_session_cookie, full, header, set_session_cookie, Client, Request, Response, Router,
    StatusCode,
};
use melt_telemetry::client::{ClientTelemetry, Session};
use serde_json::{json, Value};

/// The session cookie.
pub const SESSION_COOKIE: &str = "sid";
/// The scope every session holds.
pub const SCOPE: &str = "web-reference:use";
/// Where the browser sends Content-Security-Policy violation reports.
pub const CSP_REPORT_ROUTE: &str = "/csp-report";
const MAX_FORM_BYTES: usize = 4 * 1024;
const MAX_REPORT_BYTES: usize = 8 * 1024;
const MAX_REPORTS: usize = 100;
const MAX_RECORD_BYTES: usize = 64 * 1024;
/// How long a Chord join ticket is good for. The Chord screen joins once, right after it fetches the ticket.
pub const CHORD_TICKET_TTL_SECS: u64 = 120;

/// A person who may sign in.
pub struct User {
    pub name: String,
    pub password: Redacted<String>,
    /// The Chord role this person holds on the Chord screen.
    pub chord_role: String,
}

/// The one outside service the app calls.
pub struct OutsideService {
    /// The base URL, such as `http://127.0.0.1:9000`. `GET {base}/record` returns the record.
    pub base_url: String,
    /// The `melt-cred` envelope that holds the service's bearer credential.
    pub envelope: String,
    /// The key id and context the envelope was written under.
    pub key_id: String,
    pub context: String,
}

pub struct AppConfig {
    pub dist: Dist,
    /// The Chord server's WebSocket address, such as `ws://127.0.0.1:7000/ws`.
    pub chord_ws: String,
    /// The key Chord join tickets are signed with. The Chord server verifies them with the same key.
    pub chord_ticket_key: ChordTicketKey,
    pub chord_session: String,
    pub users: Vec<User>,
    pub kms: Arc<Kms>,
    pub outside: OutsideService,
    /// The tenant of every session, for telemetry.
    pub tenant: String,
    pub telemetry: Arc<ClientTelemetry>,
    /// Browser sessions. Its cookie name must be [`SESSION_COOKIE`].
    pub sessions: Sessions,
}

/// The origin part of a WebSocket address, for `connect-src`.
fn origin_of(ws: &str) -> Result<String, String> {
    let (scheme, rest) = ws
        .split_once("://")
        .ok_or_else(|| format!("{ws}: not a ws:// or wss:// address"))?;
    if scheme != "ws" && scheme != "wss" {
        return Err(format!("{ws}: not a ws:// or wss:// address"));
    }
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err(format!("{ws}: no host"));
    }
    Ok(format!("{scheme}://{host}"))
}

pub struct App {
    cfg: AppConfig,
    csp: String,
    limiter: RateLimiter,
    reports: Mutex<Vec<String>>,
}

impl App {
    pub fn new(cfg: AppConfig) -> Result<Arc<App>, String> {
        if cfg.users.is_empty() {
            return Err("at least one user is required".into());
        }
        if cfg.sessions.cookie_name() != SESSION_COOKIE {
            return Err(format!("the session cookie must be named {SESSION_COOKIE}"));
        }
        let chord_origin = origin_of(&cfg.chord_ws)?;
        let csp = build_csp(&chord_origin, cfg.dist.inline_script_hashes());
        Ok(Arc::new(App {
            cfg,
            csp,
            limiter: RateLimiter::new(BucketConfig {
                capacity: 5,
                refill_per_sec: 0.2,
                max_keys: 10_000,
            }),
            reports: Mutex::new(Vec::new()),
        }))
    }

    /// The policy every page and API answer carries.
    pub fn csp(&self) -> &str {
        &self.csp
    }

    /// The violation reports the browser has sent, newest last. At most 100 are kept.
    pub fn csp_reports(&self) -> Vec<String> {
        self.reports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// The session the request carries, or nothing. Needs a multi-thread Tokio runtime: the revocation lookup
    /// blocks, and `block_in_place` keeps it off the async workers.
    fn claims(&self, req: &Request) -> Option<Claims> {
        let token = req.cookie(SESSION_COOKIE)?;
        let claims = tokio::task::block_in_place(|| self.cfg.sessions.authenticate(&token)).ok()?;
        claims.scopes.iter().any(|s| s == SCOPE).then_some(claims)
    }

    fn user(&self, claims: &Claims) -> Option<&User> {
        self.cfg.users.iter().find(|u| u.name == claims.sub)
    }

    /// Mount every route on a router.
    pub fn router(self: &Arc<Self>) -> Router {
        let app = self.clone();
        let router = Router::new().get("/", move |req| {
            let app = app.clone();
            async move { app.entry(&req) }
        });

        let app = self.clone();
        let router = router.post("/api/login", move |req| {
            let app = app.clone();
            async move { app.login(req).await }
        });
        let app = self.clone();
        let router = router.post("/api/logout", move |req| {
            let app = app.clone();
            async move { app.logout(&req) }
        });
        let app = self.clone();
        let router = router.get("/api/session", move |req| {
            let app = app.clone();
            async move { app.session(&req) }
        });
        let app = self.clone();
        let router = router.get("/api/chord", move |req| {
            let app = app.clone();
            async move { app.chord(&req) }
        });
        let app = self.clone();
        let router = router.get("/api/record", move |req| {
            let app = app.clone();
            async move { app.record(req).await }
        });
        let app = self.clone();
        let router = router.post(CSP_REPORT_ROUTE, move |req| {
            let app = app.clone();
            async move { app.report(req).await }
        });

        let app = self.clone();
        let resolver = move |req: &Request| {
            let claims = app.claims(req)?;
            Some(Session {
                tenant: app.cfg.tenant.clone(),
                principal: claims.sub,
            })
        };
        let router = self.cfg.telemetry.clone().mount(router, resolver);

        // Assets last: one segment, looked up in the bundle.
        let app = self.clone();
        router.get("/:name", move |req| {
            let app = app.clone();
            async move { app.asset(&req) }
        })
    }

    fn headers(&self, res: &mut Response) {
        let h = res.headers_mut();
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        );
        h.insert(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("no-referrer"),
        );
        if let Ok(v) = header::HeaderValue::from_str(&self.csp) {
            h.insert(header::CONTENT_SECURITY_POLICY, v);
        }
    }

    fn page(&self, status: StatusCode, body: melt_http::Bytes) -> Response {
        let mut res = http::Response::new(full(body));
        *res.status_mut() = status;
        let h = res.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/html; charset=utf-8"),
        );
        h.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache"),
        );
        self.headers(&mut res);
        res
    }

    fn json(&self, status: StatusCode, value: &Value) -> Response {
        let mut res = http::Response::new(full(value.to_string()));
        *res.status_mut() = status;
        let h = res.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        h.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        self.headers(&mut res);
        res
    }

    fn problem(&self, status: StatusCode, message: &str) -> Response {
        self.json(status, &json!({ "error": message }))
    }

    /// `GET /`: the app for a signed-in session, the sign-in page for everyone else.
    fn entry(&self, req: &Request) -> Response {
        if self.claims(req).is_some() {
            self.page(StatusCode::OK, self.cfg.dist.index())
        } else {
            self.page(StatusCode::OK, self.cfg.dist.signin(false))
        }
    }

    /// `GET /<name>`: one file of the bundle.
    fn asset(&self, req: &Request) -> Response {
        let Some(asset) = req.param("name").and_then(|n| self.cfg.dist.asset(n)) else {
            return melt_http::text(StatusCode::NOT_FOUND, "not found");
        };
        let mut res = http::Response::new(full(asset.bytes.clone()));
        let h = res.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(asset.content_type),
        );
        h.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static(if asset.immutable {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            }),
        );
        self.headers(&mut res);
        res
    }

    async fn login(&self, req: Request) -> Response {
        // A form post from another site is refused. SameSite=Strict keeps the cookie from crossing sites too.
        if req
            .header("sec-fetch-site")
            .is_some_and(|s| s != "same-origin" && s != "none")
        {
            return self.page(StatusCode::FORBIDDEN, self.cfg.dist.signin(true));
        }
        let Ok(body) = req.read_body(MAX_FORM_BYTES).await else {
            return self.page(StatusCode::PAYLOAD_TOO_LARGE, self.cfg.dist.signin(true));
        };
        let fields = form::parse(&body);
        let (Some(name), Some(password)) = (fields.get("username"), fields.get("password")) else {
            return self.page(StatusCode::BAD_REQUEST, self.cfg.dist.signin(true));
        };
        if let Decision::Denied { retry_after } =
            self.limiter.check(&format!("login:{name}"), Instant::now())
        {
            let mut res = self.page(StatusCode::TOO_MANY_REQUESTS, self.cfg.dist.signin(true));
            let secs = retry_after.as_secs().max(1).to_string();
            if let Ok(v) = header::HeaderValue::from_str(&secs) {
                res.headers_mut().insert(header::RETRY_AFTER, v);
            }
            return res;
        }
        // Every user is compared, so the time does not say which names exist.
        let mut matched = None;
        for u in &self.cfg.users {
            let name_ok = constant_time_eq(u.name.as_bytes(), name.as_bytes());
            let pass_ok = constant_time_eq(u.password.expose().as_bytes(), password.as_bytes());
            if name_ok & pass_ok {
                matched = Some(u);
            }
        }
        let Some(user) = matched else {
            return self.page(StatusCode::UNAUTHORIZED, self.cfg.dist.signin(true));
        };
        let Ok(session) = self.cfg.sessions.issue(&user.name, &[SCOPE]) else {
            return self.page(
                StatusCode::INTERNAL_SERVER_ERROR,
                self.cfg.dist.signin(true),
            );
        };
        let mut res = http::Response::new(melt_http::empty());
        *res.status_mut() = StatusCode::SEE_OTHER;
        let h = res.headers_mut();
        h.insert(header::LOCATION, header::HeaderValue::from_static("/"));
        h.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        set_session_cookie(&mut res, &self.cfg.sessions, &session);
        self.headers(&mut res);
        res
    }

    fn logout(&self, req: &Request) -> Response {
        let Some(claims) = self.claims(req) else {
            return self.problem(StatusCode::UNAUTHORIZED, "a session is required");
        };
        let revoked = tokio::task::block_in_place(|| self.cfg.sessions.revoke(&claims));
        if let Err(AuthError::StoreUnavailable(_)) = revoked {
            return self.problem(StatusCode::SERVICE_UNAVAILABLE, "try again");
        }
        let mut res = http::Response::new(melt_http::empty());
        *res.status_mut() = StatusCode::NO_CONTENT;
        clear_session_cookie(&mut res, &self.cfg.sessions);
        self.headers(&mut res);
        res
    }

    fn session(&self, req: &Request) -> Response {
        let Some((claims, user)) = self.claims(req).and_then(|c| self.user(&c).map(|u| (c, u)))
        else {
            return self.problem(StatusCode::UNAUTHORIZED, "a session is required");
        };
        self.json(
            StatusCode::OK,
            &json!({ "user": claims.sub, "role": user.chord_role }),
        )
    }

    /// `GET /api/chord`: where the Chord server is, and a join ticket for this session. The role is inside the
    /// signed ticket, never a field the browser passes on by itself (SUITE-4).
    fn chord(&self, req: &Request) -> Response {
        let Some((claims, user)) = self.claims(req).and_then(|c| self.user(&c).map(|u| (c, u)))
        else {
            return self.problem(StatusCode::UNAUTHORIZED, "a session is required");
        };
        self.json(
            StatusCode::OK,
            &json!({
                "ws": self.cfg.chord_ws,
                "session": self.cfg.chord_session,
                "actor": claims.sub,
                "ticket": self.cfg.chord_ticket_key.mint(
                    &self.cfg.chord_session,
                    &claims.sub,
                    &user.chord_role,
                    unix_now() + CHORD_TICKET_TTL_SECS,
                ),
            }),
        )
    }

    /// `GET /api/record`: one record from the outside service. The envelope is opened for this call only.
    async fn record(&self, req: Request) -> Response {
        if self.claims(&req).is_none() {
            return self.problem(StatusCode::UNAUTHORIZED, "a session is required");
        }
        let outside = &self.cfg.outside;
        let secret =
            match self
                .cfg
                .kms
                .decrypt(&outside.key_id, &outside.context, &outside.envelope)
            {
                Ok(s) => s,
                Err(_) => {
                    return self.problem(StatusCode::BAD_GATEWAY, "the credential is unusable")
                }
            };
        let Ok(secret) = String::from_utf8(secret.to_vec()) else {
            return self.problem(StatusCode::BAD_GATEWAY, "the credential is unusable");
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .bearer(secret)
            .build();
        let url = format!("{}/record", outside.base_url.trim_end_matches('/'));
        // The call joins the request's trace, so one trace holds the page, this request and the outside call.
        let res = match client.get(&url, Some(&req.ctx)).await {
            Ok(r) if r.status().is_success() => r,
            Ok(_) | Err(_) => {
                return self.problem(StatusCode::BAD_GATEWAY, "the outside service failed")
            }
        };
        let Ok(bytes) = res.bytes(MAX_RECORD_BYTES).await else {
            return self.problem(StatusCode::BAD_GATEWAY, "the outside service failed");
        };
        // Only the public fields go on. Whatever else the service sent stays here.
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
            return self.problem(StatusCode::BAD_GATEWAY, "the outside service sent bad data");
        };
        let field = |name: &str| v.get(name).and_then(Value::as_str);
        let (Some(id), Some(title), Some(status)) = (field("id"), field("title"), field("status"))
        else {
            return self.problem(StatusCode::BAD_GATEWAY, "the outside service sent bad data");
        };
        self.json(
            StatusCode::OK,
            &json!({ "id": id, "title": title, "status": status }),
        )
    }

    async fn report(&self, req: Request) -> Response {
        let body = req.read_body(MAX_REPORT_BYTES).await;
        let mut res = http::Response::new(melt_http::empty());
        match body {
            Ok(b) => {
                let mut reports = self.reports.lock().unwrap_or_else(|p| p.into_inner());
                if reports.len() >= MAX_REPORTS {
                    reports.remove(0);
                }
                reports.push(String::from_utf8_lossy(&b).into_owned());
                *res.status_mut() = StatusCode::NO_CONTENT;
            }
            Err(_) => *res.status_mut() = StatusCode::PAYLOAD_TOO_LARGE,
        }
        res
    }
}

/// The policy for every response. Scripts and styles come from this origin only. The page may connect to this
/// origin and to the Chord server. Inline scripts are allowed only by the hashes the build published.
fn build_csp(chord_origin: &str, inline_script_hashes: &[String]) -> String {
    let mut script = String::from("'self'");
    for h in inline_script_hashes {
        script.push(' ');
        script.push_str(h);
    }
    format!(
        "default-src 'none'; script-src {script}; style-src 'self'; img-src 'self' data:; font-src 'self'; \
         connect-src 'self' {chord_origin}; form-action 'self'; base-uri 'none'; object-src 'none'; \
         frame-ancestors 'none'; report-uri {CSP_REPORT_ROUTE}"
    )
}

/// Equal bytes, in time that depends on the length only.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_has_no_unsafe_directive() {
        let csp = build_csp("ws://127.0.0.1:7000", &[]);
        assert!(!csp.contains("unsafe-inline") && !csp.contains("unsafe-eval"));
        assert!(csp.contains("connect-src 'self' ws://127.0.0.1:7000;"));
    }

    #[test]
    fn inline_script_hashes_join_the_script_source() {
        let csp = build_csp("ws://h:1", &["'sha256-abc'".to_string()]);
        assert!(csp.contains("script-src 'self' 'sha256-abc';"), "{csp}");
    }

    #[test]
    fn origin_of_keeps_scheme_and_host() {
        assert_eq!(
            origin_of("ws://127.0.0.1:7/ws").unwrap(),
            "ws://127.0.0.1:7"
        );
        assert!(origin_of("http://x/ws").is_err());
        assert!(origin_of("ws://").is_err());
    }

    #[test]
    fn constant_time_eq_compares_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
