//! The API edge on melt-http. It checks the token, validates the path, and forwards to the Git
//! worker over melt-quic. It never touches a repository directory or runs a process.
//!
//! The edge checks scopes only. It passes the verified principal to the worker with every repository
//! call, and the worker decides which tenant's repositories that principal reaches.

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{channel::Channel, BodyExt, Limited};
use melt_auth::authenticator::Authenticator;
use melt_auth::token::{IssueRequest, Issuer, TokenKind};
use melt_data::audit::AuditLog;
use melt_http::{
    bearer_auth, full, header, text, BearerRefusal, BoxError, Method, Middleware, Next, Request,
    Response, Router, StatusCode,
};
use melt_quic::{read_status, Client, Connection, OutCall, TraceContext};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

use crate::discovery;
use crate::pairing;
use crate::release::{self, Release};
use crate::wire::{self, clean_line, read_head, valid_component};

const MAX_REQUEST_BYTES: usize = 100 * 1024 * 1024;

pub struct Link {
    client: Client,
    addr: SocketAddr,
    conn: Mutex<Option<Connection>>,
}

impl Link {
    pub fn new(client: Client, addr: SocketAddr) -> Link {
        Link {
            client,
            addr,
            conn: Mutex::new(None),
        }
    }

    /// Open a call, reconnecting once if the held connection has gone away.
    pub(crate) async fn start(
        &self,
        op: &str,
        trace: &TraceContext,
    ) -> Result<OutCall, melt_quic::Error> {
        let mut slot = self.conn.lock().await;
        if let Some(conn) = slot.as_ref() {
            if let Ok(call) = conn.start(op, trace).await {
                return Ok(call);
            }
        }
        let conn = self.client.connect(self.addr, "platform-worker").await?;
        let call = conn.start(op, trace).await?;
        *slot = Some(conn);
        Ok(call)
    }
}

/// Create a repository.
pub const SCOPE_REPO_CREATE: &str = "repo:create";
/// Clone and fetch.
pub const SCOPE_GIT_READ: &str = "git:read";
/// Push.
pub const SCOPE_GIT_WRITE: &str = "git:write";
/// The operator's deployment calls: submit build provenance statements and production approvals. Only the
/// bootstrap token mints it, and a claimed agent's session never carries it (`deploy_operator.rs`).
pub const SCOPE_DEPLOY_OPERATE: &str = "deploy:operate";
/// The operator's dispatcher step, `POST /v1/requests/<id>/dispatch`. Only the bootstrap token mints it, and a
/// claimed agent's session never carries it (`requests::dispatch`).
pub const SCOPE_DISPATCH_OPERATE: &str = "dispatch:operate";
const ALLOWED_SCOPES: [&str; 5] = [
    SCOPE_REPO_CREATE,
    SCOPE_GIT_READ,
    SCOPE_GIT_WRITE,
    SCOPE_DEPLOY_OPERATE,
    SCOPE_DISPATCH_OPERATE,
];
const DEFAULT_TOKEN_SECS: u64 = 3600;

pub struct Api {
    pub link: Link,
    /// Signs the tokens `POST /v1/tokens` mints.
    pub issuer: Arc<Issuer>,
    /// The public origin pairing URLs are built on, such as `https://app.superfield.co`. No trailing slash.
    pub origin: String,
    /// The signed CLI release from `PLATFORM_CLI_RELEASE_DIR`, already verified. `None` serves 404.
    pub release: Option<Arc<Release>>,
    /// Checks every token the edge takes: the bearer on each request (`auth_layer`), the catalog's bearer, and the
    /// browser-session cookie the billing page needs. The same key signs every token. It checks revocation too,
    /// against melt-auth's `revoked_tokens` table, or against nothing without a database.
    pub authenticator: Arc<Authenticator>,
    /// The push rate cap, per principal.
    pub push_limit: Arc<crate::quota::PushLimiter>,
    /// Records every request the edge refuses. `None` without a database, which records nothing.
    pub audit: Option<Arc<AuditLog>>,
    /// The bootstrap token `auth_layer` admits to `POST /v1/tokens`. `mint_token` checks it again, so a request
    /// that reaches the handler past the layer still mints nothing without it.
    pub bootstrap: String,
    /// Whether `PLATFORM_FORGE_CONFIG` turned the forge on. Off, no forge route exists (`forge_routes.rs`).
    pub forge: bool,
}

/// Write the denied audit row for a request the edge refused. It does nothing without an audit log. The write
/// is bounded, so it never holds the refusal for long.
pub(crate) async fn record_refusal(
    audit: Option<&Arc<AuditLog>>,
    req: &Request,
    status: StatusCode,
    reason: &str,
) {
    let Some(log) = audit else { return };
    let principal = principal_of(req);
    crate::git_audit::edge_refused(
        log,
        req.method().as_str(),
        req.path(),
        req.head.uri.query().unwrap_or(""),
        principal.as_deref(),
        status.as_u16(),
        reason,
    )
    .await;
}

/// The audit reason for a refusal melt-http's bearer check answered.
fn bearer_reason(refusal: BearerRefusal) -> &'static str {
    match refusal {
        BearerRefusal::Missing => "token_missing",
        BearerRefusal::Invalid => "token_invalid_or_expired",
        BearerRefusal::MissingScope => "token_missing_scope",
        BearerRefusal::Unavailable => "authentication_unavailable",
        _ => "token_refused",
    }
}

fn token_matches(candidate: &str, token: &str) -> bool {
    // A different length is refused at once. The length of the token is not a secret.
    bool::from(candidate.as_bytes().ct_eq(token.as_bytes()))
}

fn authorized(req: &Request, token: &str) -> bool {
    req.header("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|candidate| token_matches(candidate, token))
}

/// Add `next` and `guide` to the successful JSON replies of the calls `next::after_edge_success` names (forge prototype
/// plan, owner decision 16). It does nothing while the forge is off, so no reply of the product changes. A reply it
/// cannot read whole, or that is no JSON object, passes as it is.
fn next_steps_layer(forge: bool) -> Middleware {
    Arc::new(move |req: Request, next: Next| {
        if !forge
            || crate::api_catalog::member_operation(req.method().as_str(), req.path()).is_none()
        {
            return next.run(req);
        }
        let (method, path) = (req.method().as_str().to_string(), req.path().to_string());
        // `?with=next` on a list whose documented reply is a bare array (`next::ARRAY_LISTS`).
        let with_next = req
            .head
            .uri
            .query()
            .unwrap_or("")
            .split('&')
            .any(|pair| pair == "with=next");
        Box::pin(async move {
            let res = next.run(req).await;
            let is_json = res
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("application/json"));
            if !res.status().is_success() || !is_json {
                return res;
            }
            let (mut parts, body) = res.into_parts();
            let bytes = match body.collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(_) => {
                    return text(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "the reply could not be read to add its next steps",
                    )
                }
            };
            let doc = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
            // A bare array keeps its documented shape. Its next steps are one call away, and two `Link` headers
            // say where (RFC 8288): the guide, and the same list as an object.
            if doc.as_ref().is_some_and(serde_json::Value::is_array) {
                if let Some(links) = crate::next::array_list_links(&method, &path) {
                    for link in links {
                        if let Ok(value) = http::HeaderValue::from_str(&link) {
                            parts.headers.append(header::LINK, value);
                        }
                    }
                }
            }
            let advised = doc
                .and_then(|doc| crate::next::after_edge_success(&method, &path, &doc, with_next));
            let out = match advised {
                Some(doc) => {
                    parts.headers.remove(header::CONTENT_LENGTH);
                    doc.to_string().into_bytes().into()
                }
                None => bytes,
            };
            http::Response::from_parts(parts, full(out))
        })
    })
}

/// Authentication for the whole edge.
///
/// - `/health`, the discovery document at `/.well-known/superfield-agent.json`, the bootstrap page at `/`,
///   `POST /v1/pairings`, and a pairing page at `/<address>` are open. None of them carries a credential.
/// - `/v1/tokens` takes the bootstrap token and nothing else. That token can mint credentials and can do no
///   other thing: it cannot create a repository or touch Git.
/// - Everything else needs a `melt-auth` ES256 token that melt-http's one bearer check (`bearer_auth`) accepts
///   through the `Authenticator`: not expired, not revoked, not delegated, and not a twin's. A revoked token gets
///   the same 401 as a forged one. A revocation store the edge cannot reach answers 503. The handler then checks
///   its scope.
pub fn auth_layer(
    bootstrap: &str,
    authenticator: Arc<Authenticator>,
    audit: Option<Arc<AuditLog>>,
    forge: bool,
) -> Middleware {
    let bootstrap = bootstrap.to_string();
    let tokens = bearer_auth(authenticator, None);
    // melt-http answers 404 to a path that is not canonical before this layer runs, and its router matches only the
    // canonical path. So `req.path()` here is the string the router matches: `POST /v1/tokens/` or `POST //v1/tokens`
    // never reaches `mint_token` through the ordinary-token arm below (melt/docs/design/http.md, "One path reading").
    Arc::new(move |req: Request, next: Next| match req.path() {
        path if is_open(path) => next.run(req),
        // A forge read or page checks its own caller, because a browser holds a cookie and no bearer.
        _ if forge && crate::forge_routes::checks_its_caller(&req) => next.run(req),
        "/v1/tokens" => {
            if authorized(&req, &bootstrap) {
                next.run(req)
            } else {
                let audit = audit.clone();
                Box::pin(async move {
                    let status = StatusCode::UNAUTHORIZED;
                    record_refusal(audit.as_ref(), &req, status, "bootstrap_token_required").await;
                    text(status, "unauthorized")
                })
            }
        }
        _ => {
            let Some(log) = audit.clone() else {
                return tokens(req, next);
            };
            // The token is checked once, by the bearer check. Its refusal says why, so the audit row needs no
            // second check, and a revoked token is recorded as refused.
            let (method, path) = (req.method().as_str().to_string(), req.path().to_string());
            let query = req.head.uri.query().unwrap_or("").to_string();
            let tokens = tokens.clone();
            Box::pin(async move {
                let res = tokens(req, next).await;
                if let Some(refusal) = res.extensions().get::<BearerRefusal>().copied() {
                    crate::git_audit::edge_refused(
                        &log,
                        &method,
                        &path,
                        &query,
                        None,
                        res.status().as_u16(),
                        bearer_reason(refusal),
                    )
                    .await;
                }
                res
            })
        }
    })
}

/// The issue time for a token the edge signs: the clock rounded up to a whole second. Expiry is counted in whole
/// seconds and checked against the Authenticator's clock, which rounds down. Rounding the issue time down as well would let a
/// token minted late in a second die up to a second early, so a 1-second token could live only milliseconds. Rounded
/// up, every token lives at least its full `ttl_secs` and at most one second more. The issue time is then under a
/// second ahead of the clock, well inside melt-auth's skew allowance.
pub(crate) fn issue_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() + u64::from(d.subsec_nanos() > 0))
        .unwrap_or(0)
}

/// The open routes that write a row: a pairing, a challenge, or the record a challenge or a proof leaves. Each takes
/// no credential, so each is rate limited per source before anything else runs (`quota::OpenRouteRate`, melt-http's
/// `rate_limit_paths`): a burst past the limit answers 429 and writes nothing (`platform/docs/onboarding.md`,
/// section 2). Rows the routes leave are purged once their challenge or pairing expires
/// (`Registry::purge_expired_onboarding`).
pub const RATE_LIMITED_OPEN_ROUTES: &[&str] = &[
    "/v1/pairings",
    "/v1/claims/challenges",
    "/v1/claims",
    "/v1/sessions/challenges",
    "/v1/sessions",
    "/v1/recoveries/challenges",
    "/v1/recoveries",
    "/v1/recovery-keys/challenges",
    "/v1/recovery-keys",
    "/v1/agent-enrollments/challenges",
    "/v1/agent-enrollments",
    "/v1/organization-restores/challenges",
    "/v1/organization-restores",
    "/v1/browser-sessions/challenges",
    "/v1/browser-sessions",
];

fn is_open(path: &str) -> bool {
    matches!(
        path,
        "/" | "/health"
            | "/v1/pairings"
            | "/v1/claims/challenges"
            | "/v1/claims"
            | "/v1/sessions/challenges"
            | "/v1/sessions"
            | "/v1/recoveries/challenges"
            | "/v1/recoveries"
            | "/v1/recovery-keys/challenges"
            | "/v1/recovery-keys"
            | "/v1/agent-enrollments/challenges"
            | "/v1/agent-enrollments"
            | "/v1/organization-restores/challenges"
            | "/v1/organization-restores"
            | "/v1/payments/notify"
            | "/v1/browser-sessions/challenges"
            | "/v1/browser-sessions"
            | "/v1/eula/terms"
            // The catalog authenticates each caller itself: a browser holds a cookie and no bearer (`api_catalog.rs`).
            | "/v1/catalog"
            // The guide answers anyone, and reads a caller's own state only behind its session (`guide.rs`).
            | "/v1/guide"
            | "/v1/catalog/check"
            | discovery::PATH
            | release::STABLE_PATH
            | release::SIGNATURE_PATH
            | release::KEY_PATH
    ) || path.strip_prefix('/').is_some_and(pairing::is_address)
        // Each surface route authenticates itself: a member's bearer, a browser's cookie, the owner's proof, or a
        // single-use proof token (`surfaces.rs`).
        || crate::surfaces::is_open_path(path)
        // Each OTLP write authenticates with its incarnation token (`telemetry.rs`).
        || crate::telemetry::is_open_path(path)
        || is_billing_path(path)
        || release::is_artifact_path(path)
}

/// The billing page and the mock provider's page are open: a person opens them from a link. A billing ID is
/// random and carries no credential; a mock session ID names one payment.
fn is_billing_path(path: &str) -> bool {
    if let Some(rest) = path.strip_prefix("/billing/") {
        let id = rest.strip_suffix("/checkout").unwrap_or(rest);
        return pairing::is_address(id);
    }
    path.strip_prefix("/mock-pay/")
        .and_then(|s| s.strip_prefix("mock-session-"))
        .is_some_and(|id| crate::registry::uuid_shape(id).is_some())
}

/// 403 unless the verified token carries `scope`.
pub(crate) async fn require_scope(api: &Api, req: &Request, scope: &str) -> Option<Response> {
    let held = req
        .ctx
        .claims
        .as_ref()
        .is_some_and(|c| c.scopes.iter().any(|s| s == scope || s == "*"));
    if held {
        return None;
    }
    let status = StatusCode::FORBIDDEN;
    record_refusal(
        api.audit.as_ref(),
        req,
        status,
        &format!("missing_scope:{scope}"),
    )
    .await;
    Some(text(status, "forbidden"))
}

/// 403 for a verified token whose subject is not a valid principal name.
async fn no_principal(api: &Api, req: &Request) -> Response {
    let status = StatusCode::FORBIDDEN;
    record_refusal(api.audit.as_ref(), req, status, "no_valid_principal").await;
    text(status, "forbidden")
}

/// The scope a Git request needs. Fetching reads. Pushing writes. Anything else is treated as the stronger of the
/// two for its method, so an unknown path never gets a weaker check.
fn git_scope(method: &Method, rest: &str, query: &str) -> &'static str {
    let service = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("service="))
        .unwrap_or("");
    if rest.ends_with("/git-receive-pack") || service == "git-receive-pack" {
        SCOPE_GIT_WRITE
    } else if rest.ends_with("/git-upload-pack")
        || service == "git-upload-pack"
        || *method == Method::GET
    {
        SCOPE_GIT_READ
    } else {
        SCOPE_GIT_WRITE
    }
}

/// The principal the worker resolves to a tenant: `agent:<agent_id>` for a claimed agent's session, which
/// alone carries `agent:self`, or `dev:<sub>` for a bootstrap-minted development token. The bootstrap path
/// cannot mint `agent:self`, so a development token never speaks for an agent, whatever `sub` it names.
fn principal_of(req: &Request) -> Option<String> {
    let claims = req.ctx.claims.as_ref()?;
    if !valid_component(&claims.sub) {
        return None;
    }
    let agent = claims.scopes.iter().any(|s| s == SCOPE_AGENT_SELF);
    Some(format!(
        "{}:{}",
        if agent { "agent" } else { "dev" },
        claims.sub
    ))
}

fn trace_of(req: &Request) -> TraceContext {
    TraceContext::parse(&req.ctx.trace.traceparent()).unwrap_or_else(TraceContext::new_root)
}

// Plan: forge prototype plan, owner instruction of 23 December 2026: the demo moved from a quick tunnel's address to a
//       fixed name, and the old address still reaches the edge.
// Intent: a caller on a host that is not the public origin learns the origin, and gets no half-working answer. A
//         signed challenge, a pairing URL and the browser's cookie all name the one origin, so nothing an agent or a
//         browser does through another host can finish there.
// Approach: the outermost layer. A request whose `Host` (or HTTP/2 authority) is neither the public origin's host nor
//           loopback is answered `421 wrong_origin` with the origin, the same path at the origin, and the guide's
//           URL: JSON under the `next` rule, or a small page for a browser. `/health` answers on every host, for
//           probes. A request with no host passes. Nothing redirects, because a redirected write would be replayed.
// Status: prototype, compile only, untested.
fn one_origin_layer(origin: &str) -> Middleware {
    let origin = origin.trim_end_matches('/').to_string();
    let public_host = origin
        .split_once("://")
        .map_or(origin.as_str(), |(_, rest)| rest)
        .to_ascii_lowercase();
    Arc::new(move |req: Request, next: Next| {
        let host = req
            .head
            .headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| req.head.uri.authority().map(|a| a.as_str()))
            .map(str::to_ascii_lowercase);
        let Some(host) = host else {
            return next.run(req);
        };
        let name = host
            .strip_prefix('[')
            .and_then(|h| h.split_once(']').map(|(name, _)| name))
            .unwrap_or_else(|| {
                host.rsplit_once(':')
                    .map_or(host.as_str(), |(name, _)| name)
            });
        let local = matches!(name, "127.0.0.1" | "localhost" | "::1");
        if local || host == public_host || req.path() == "/health" {
            return next.run(req);
        }
        let here = format!("{origin}{}", req.path());
        let wants_page = req
            .head
            .headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("text/html"));
        let res = if wants_page {
            html(
                StatusCode::MISDIRECTED_REQUEST,
                format!(
                    "<!doctype html><meta charset=\"utf-8\"><title>Superfield moved</title>\
                     <h1>This address moved</h1>\
                     <p>Superfield now answers at <a href=\"{origin}/\">{origin}</a>. The address you opened no \
                     longer works.</p>\
                     <p>The same page there: <a href=\"{here}\">{here}</a></p>\
                     <p>Your browser's key belongs to the old address and does not move. Open \
                     <a href=\"{origin}/\">{origin}/</a>, copy the pairing URL it shows, and give it to your agent. \
                     The agent connects this browser to your organization with the key it already holds. Nothing \
                     of your organization is lost.</p>"
                ),
            )
        } else {
            let doc = serde_json::json!({
                "error": "wrong_origin",
                "meaning": format!("This server's one public origin is {origin}. The host you called is not it, so nothing is answered here. Your agent key, your organization and its data are unchanged: only the address moved. A session token made through the old address still works at the origin until it expires."),
                "origin": origin,
                "same_call_at": here,
                "guide": format!("{origin}/v1/guide"),
                "next": [
                    { "method": "GET", "path": format!("{origin}/v1/guide"), "summary": "Read the guide at the origin. With your token it shows your progress and the exact next calls. Its section coming_back lists every way back by what you still hold.", "when": "first" },
                    { "method": req.method().as_str(), "path": here, "summary": "Send this same call to the origin. Use the origin for every call, for Git remotes and for every URL you give a person.", "when": "then" },
                    { "method": "POST", "path": format!("{origin}/v1/sessions/challenges"), "summary": "Log in at the origin with the agent key you stored. Do not register again: that makes a new, empty organization.", "when": "your token is refused" },
                ],
            });
            let mut res = http::Response::new(full(doc.to_string()));
            *res.status_mut() = StatusCode::MISDIRECTED_REQUEST;
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
            res
        };
        Box::pin(async move { res })
    })
}

/// Refuse at start a `PLATFORM_PUBLIC_ORIGIN` that `origin_check` would refuse, with a message that names the
/// variable.
pub fn check_public_origin(origin: &str) -> Result<(), String> {
    melt_http::origin_check(origin)
        .map(|_| ())
        .map_err(|e| format!("PLATFORM_PUBLIC_ORIGIN is not one web origin ({e})"))
}

/// The whole HTTP stack the edge runs: the router behind its layers. `main` serves exactly this, and the tests
/// that drive the binary reach it through `main`.
///
/// The first layer is the outermost, so the order is the policy:
///
/// 1. `melt_http::origin_check(PLATFORM_PUBLIC_ORIGIN)`. Platform sets `sf_browser` with `SameSite=Strict`, which a
///    sibling subdomain still satisfies, and three writes accept that cookie as the caller (`POST
///    /billing/:id/checkout`, `POST /v1/catalog`, `POST /v1/catalog/check`). A cross-origin write is refused 403
///    before it costs a rate-limit slot, a revocation lookup, or a handler. A caller that sends neither `Origin` nor
///    `Sec-Fetch-Site` (the CLI, agents) passes and still has to authenticate.
/// 2. `rate_limit_paths`: an open route that writes a row is rate limited per source before anything else runs.
/// 3. `auth_layer`.
///
/// An `origin` that `origin_check` refuses is an error for the caller to report, so the edge does not start
/// (`check_public_origin` says so early, naming the variable).
pub fn server(
    api: Arc<Api>,
    bootstrap: &str,
    authenticator: Arc<Authenticator>,
    audit: Option<Arc<AuditLog>>,
    open_limiter: melt_auth::ratelimit::RateLimiter,
) -> Result<melt_http::Server, melt_http::InvalidOrigin> {
    let origin = melt_http::origin_check(&api.origin)?;
    let forge = api.forge;
    let one_origin = one_origin_layer(&api.origin);
    Ok(melt_http::Server::new(router(api))
        .layer(one_origin)
        .layer(origin)
        .layer(melt_http::rate_limit_paths(
            Arc::new(open_limiter),
            RATE_LIMITED_OPEN_ROUTES,
        ))
        .layer(auth_layer(bootstrap, authenticator, audit, forge))
        .layer(next_steps_layer(forge)))
}

pub fn router(api: Arc<Api>) -> Router {
    let (a, b, c, d) = (api.clone(), api.clone(), api.clone(), api.clone());
    let (e, f, g, h) = (api.clone(), api.clone(), api.clone(), api.clone());
    let (i, j, k, l) = (api.clone(), api.clone(), api.clone(), api);
    let release = l.release.clone();
    let (m, n) = (l.clone(), l.clone());
    let (p1, p2, p3, p4, p5) = (l.clone(), l.clone(), l.clone(), l.clone(), l.clone());
    let (c1, c2, c3, c4) = (l.clone(), l.clone(), l.clone(), l.clone());
    let (b1, b2) = (l.clone(), l.clone());
    let (q1, q2) = (l.clone(), l.clone());
    let (s1, s2, s3, s4, s5) = (l.clone(), l.clone(), l.clone(), l.clone(), l.clone());
    let s10 = l.clone();
    let (s11, s12, s13, s15) = (l.clone(), l.clone(), l.clone(), l.clone());
    let (s16, s18, s19) = (l.clone(), l.clone(), l.clone());
    let (s21, s22) = (l.clone(), l.clone());
    let (v1, v2, v3) = (l.clone(), l.clone(), l.clone());
    let (rk1, rk2) = (l.clone(), l.clone());
    let (en1, en2) = (l.clone(), l.clone());
    let (or1, or2) = (l.clone(), l.clone());
    let (pr1, pr2, pr3, pr4) = (l.clone(), l.clone(), l.clone(), l.clone());
    let (pr8, pr9) = (l.clone(), l.clone());
    let (eu1, eu2, eu3, eu4) = (l.clone(), l.clone(), l.clone(), l.clone());
    let (ct1, ct2, ct3) = (l.clone(), l.clone(), l.clone());
    let lt = l.clone();
    let (sf1, sf2, sf3, sf4) = (l.clone(), l.clone(), l.clone(), l.clone());
    let (sf5, sf6, sf7, sf8) = (l.clone(), l.clone(), l.clone(), l.clone());
    let (sf9, sf10, sf11, sf12) = (l.clone(), l.clone(), l.clone(), l.clone());
    let (tl1, tl2, tl3, tl4, tl5) = (l.clone(), l.clone(), l.clone(), l.clone(), l.clone());
    let (tl6, tl7, tl8, tl9, tl10) = (l.clone(), l.clone(), l.clone(), l.clone(), l.clone());
    let (tl11, tl12) = (l.clone(), l.clone());
    let (dr1, dr2, dr3) = (l.clone(), l.clone(), l.clone());
    let (eu6, eu7, eu8, eu9) = (l.clone(), l.clone(), l.clone(), l);
    let (r1, r2, r3, r4) = (release.clone(), release.clone(), release.clone(), release);
    // The router takes the first match, so `/:address` comes after every fixed one-segment path.
    let guide_api = lt.clone();
    let router = Router::new()
        .get("/", |_| async {
            html(StatusCode::OK, pairing::BOOTSTRAP_PAGE.to_string())
        })
        .get("/health", |_| async { text(StatusCode::OK, "") })
        .get(discovery::PATH, discovery::serve)
        .post("/v1/tokens", move |req| mint_token(d.clone(), req))
        .post("/v1/repos", move |req| create_repo(a.clone(), req))
        .get("/v1/repos/:owner/:name/protected-refs", move |req| {
            protected_refs(q1.clone(), req)
        })
        .post("/v1/repos/:owner/:name/protected-refs", move |req| {
            protected_refs(q2.clone(), req)
        })
        .post("/v1/pairings", move |req| register_pairing(e.clone(), req))
        .post("/v1/claims/challenges", move |req| {
            claim_challenge(g.clone(), req)
        })
        .post("/v1/claims", move |req| claim_submit(h.clone(), req))
        .post("/v1/sessions/challenges", move |req| {
            session_challenge(i.clone(), req)
        })
        .post("/v1/sessions", move |req| session_submit(j.clone(), req))
        .get("/v1/me", move |req| me(k.clone(), req))
        .post("/v1/recoveries/challenges", move |req| {
            recovery_challenge(m.clone(), req)
        })
        .post("/v1/recoveries", move |req| recovery_submit(n.clone(), req))
        .post("/v1/recovery-keys/challenges", move |req| {
            recovery_key_challenge(rk1.clone(), req)
        })
        .post("/v1/recovery-keys", move |req| {
            recovery_key_submit(rk2.clone(), req)
        })
        .post("/v1/agent-enrollments/challenges", move |req| {
            agent_enrollment_challenge(en1.clone(), req)
        })
        .post("/v1/agent-enrollments", move |req| {
            agent_enrollment_submit(en2.clone(), req)
        })
        .post("/v1/organization-restores/challenges", move |req| {
            organization_restore_challenge(or1.clone(), req)
        })
        .post("/v1/organization-restores", move |req| {
            organization_restore_submit(or2.clone(), req)
        })
        .post("/v1/browser-sessions/challenges", move |req| {
            browser_challenge(b1.clone(), req)
        })
        .post("/v1/browser-sessions", move |req| {
            browser_session(b2.clone(), req)
        })
        .post("/v1/conversations", move |req| {
            crate::dave::open(v1.clone(), req)
        })
        .get("/v1/conversations/:id", move |req| {
            crate::dave::get(v2.clone(), req)
        })
        .get("/v1/dave/retention", move |req| {
            crate::conversation_retention::get(dr1.clone(), req)
        })
        .post("/v1/dave/retention", move |req| {
            crate::conversation_retention::put(dr2.clone(), req)
        })
        .post("/v1/dave/retention/expire", move |req| {
            crate::conversation_retention::expire_now(dr3.clone(), req)
        })
        .post("/v1/conversations/:id/messages", move |req| {
            crate::dave::message(v3.clone(), req)
        })
        .post("/v1/audits", move |req| {
            crate::requests::submit(s1.clone(), req, crate::requests::Kind::Audit)
        })
        .post("/v1/ci/runs", move |req| {
            crate::requests::submit(s2.clone(), req, crate::requests::Kind::Ci)
        })
        .post("/v1/tasks", move |req| {
            crate::requests::submit(s3.clone(), req, crate::requests::Kind::Task)
        })
        .post("/v1/deployments", move |req| {
            crate::requests::submit(s4.clone(), req, crate::requests::Kind::Deployment)
        })
        .get("/v1/requests/:id", move |req| {
            crate::requests::get(s5.clone(), req)
        })
        .post("/v1/requests/:id/cancel", move |req| {
            crate::requests::cancel(s16.clone(), req)
        })
        // A request's result, artifacts, and usage come only from the dispatcher (`dispatch.rs`). No customer route
        // uploads an artifact, publishes a result, or posts usage (PLAT-N-1).
        .get("/v1/requests/:id/artifacts/:name", move |req| {
            crate::requests::download_artifact(s10.clone(), req)
        })
        .get("/v1/requests/:id/results", move |req| {
            crate::requests::get_results(s11.clone(), req)
        })
        .get("/v1/requests/:id/logs", move |req| {
            crate::requests::get_logs(s12.clone(), req)
        })
        .get("/v1/artifacts/by-digest/:digest", move |req| {
            crate::requests::download_by_digest(s13.clone(), req)
        })
        .post("/v1/requests/retention/cleanup", move |req| {
            crate::requests::cleanup_retention(s15.clone(), req)
        })
        .get("/v1/requests/:id/snapshot", move |req| {
            crate::requests::get_snapshot(s18.clone(), req)
        })
        .get("/v1/requests/:id/snapshot/files/*path", move |req| {
            crate::requests::get_snapshot_file(s19.clone(), req)
        })
        // The operator's step; a customer session is refused (`requests::dispatch`).
        .post("/v1/requests/:id/dispatch", move |req| {
            crate::requests::dispatch(s21.clone(), req)
        })
        .get("/v1/requests/:id/dispatch", move |req| {
            crate::requests::get_dispatch(s22.clone(), req)
        })
        .post("/v1/projects", move |req| {
            crate::projects::create(pr1.clone(), req)
        })
        .get("/v1/projects", move |req| {
            crate::projects::list(pr2.clone(), req)
        })
        .get("/v1/projects/:id", move |req| {
            crate::projects::get(pr3.clone(), req)
        })
        .post("/v1/projects/:id/repos", move |req| {
            crate::projects::attach(pr4.clone(), req)
        })
        .post("/v1/projects/:id/services/:service/enable", move |req| {
            crate::projects::enable(pr8.clone(), req)
        })
        .post("/v1/projects/:id/services/:service/disable", move |req| {
            crate::projects::disable(pr9.clone(), req)
        })
        .get("/v1/eula/terms", move |req| {
            crate::eula::edge_get_terms(eu1.clone(), req)
        })
        .post("/v1/eula/accept", move |req| {
            crate::eula::edge_accept(eu2.clone(), req)
        })
        .post("/v1/eula/withdraw", move |req| {
            crate::eula::edge_withdraw(eu3.clone(), req)
        })
        .get("/v1/eula/rights", move |req| {
            crate::eula::edge_get_rights(eu4.clone(), req)
        })
        .post("/v1/datasets/admit", move |req| {
            crate::eula::edge_admit_dataset(eu6.clone(), req)
        })
        .get("/v1/datasets/:id", move |req| {
            crate::eula::edge_get_dataset(eu7.clone(), req)
        })
        .post("/v1/models/train", move |req| {
            crate::eula::edge_train_model(eu8.clone(), req)
        })
        .get("/v1/models/:id", move |req| {
            crate::eula::edge_get_model(eu9.clone(), req)
        })
        .get("/v1/catalog", move |req| {
            crate::api_catalog::get(ct1.clone(), req)
        })
        .get(crate::guide::PATH, move |req| {
            crate::guide::get(guide_api.clone(), req)
        })
        .post("/v1/catalog", move |req| {
            crate::api_catalog::owner(ct2.clone(), req)
        })
        .post("/v1/catalog/check", move |req| {
            crate::api_catalog::check_route(ct3.clone(), req)
        })
        .post("/v1/surfaces", move |req| {
            crate::surfaces::create(sf1.clone(), req)
        })
        .get("/v1/surfaces", move |req| {
            crate::surfaces::list(sf2.clone(), req)
        })
        .get("/v1/surfaces/catalogs/:audience", move |req| {
            crate::surfaces::catalog(sf12.clone(), req)
        })
        .get("/v1/surfaces/:digest", move |req| {
            crate::surfaces::get(sf3.clone(), req)
        })
        .post("/v1/surfaces/:digest/preview", move |req| {
            crate::surfaces::preview(sf4.clone(), req)
        })
        .get("/v1/surfaces/:digest/preview", move |req| {
            crate::surfaces::preview_page(sf5.clone(), req)
        })
        .post("/v1/surfaces/:digest/preview/action", move |req| {
            crate::surfaces::preview_action(sf6.clone(), req)
        })
        .post("/v1/surfaces/:digest/preview/report", move |req| {
            crate::surfaces::preview_report(sf7.clone(), req)
        })
        .post("/v1/surfaces/:digest/publish", move |req| {
            crate::surfaces::publish(sf8.clone(), req)
        })
        .post("/v1/surfaces/:digest/revoke", move |req| {
            crate::surfaces::revoke(sf9.clone(), req)
        })
        .get("/v1/surfaces/:digest/page", move |req| {
            crate::surfaces::serve(sf10.clone(), req)
        })
        .post("/v1/surfaces/:digest/actions/:name", move |req| {
            crate::surfaces::action(sf11.clone(), req)
        })
        .post("/v1/projects/:id/deployments", move |req| {
            crate::telemetry::enroll(tl1.clone(), req)
        })
        .post(
            "/v1/projects/:id/deployments/:dep/incarnations",
            move |req| crate::telemetry::enroll(tl2.clone(), req),
        )
        .post(
            "/v1/projects/:id/deployments/:dep/incarnations/:inc/revoke",
            move |req| crate::telemetry::revoke(tl3.clone(), req),
        )
        .post("/v1/telemetry/v1/traces", move |req| {
            crate::telemetry::ingest(tl4.clone(), req)
        })
        .post("/v1/telemetry/v1/logs", move |req| {
            crate::telemetry::ingest(tl5.clone(), req)
        })
        .post("/v1/telemetry/v1/metrics", move |req| {
            crate::telemetry::ingest(tl6.clone(), req)
        })
        .get("/v1/projects/:id/telemetry/traces/:trace_id", move |req| {
            crate::telemetry::trace(tl7.clone(), req)
        })
        .get("/v1/projects/:id/telemetry/logs", move |req| {
            crate::telemetry::logs(tl8.clone(), req)
        })
        .get("/v1/projects/:id/telemetry/metrics", move |req| {
            crate::telemetry::metrics(tl9.clone(), req)
        })
        .get("/v1/telemetry/retention", move |req| {
            crate::telemetry::retention_get(tl10.clone(), req)
        })
        .post("/v1/telemetry/retention", move |req| {
            crate::telemetry::retention_put(tl11.clone(), req)
        })
        .post("/v1/telemetry/retention/expire", move |req| {
            crate::telemetry::retention_expire(tl12.clone(), req)
        })
        .get("/billing/:id", move |req| billing_page(p1.clone(), req))
        .post("/billing/:id/checkout", move |req| {
            billing_checkout(p2.clone(), req)
        })
        .post("/v1/billing/eligibility/challenges", move |req| {
            credit(c1.clone(), req, "credit.device_challenge")
        })
        .post("/v1/billing/eligibility", move |req| {
            credit(c2.clone(), req, "credit.decide")
        })
        .post("/v1/billing/advance", move |req| {
            credit(c3.clone(), req, "credit.accept")
        })
        .get("/v1/billing/ledger", move |req| {
            credit(c4.clone(), req, "credit.ledger")
        })
        .post("/v1/payments/notify", move |req| {
            payment_notice(p3.clone(), req)
        })
        .get("/mock-pay/:session", move |req| {
            mock_pay_page(p4.clone(), req)
        })
        .post("/mock-pay/:session", move |req| {
            mock_pay_confirm(p5.clone(), req)
        })
        .get(release::STABLE_PATH, move |_| {
            release_file(r1.clone(), |r| (r.manifest.clone(), "application/json"))
        })
        .get(release::SIGNATURE_PATH, move |_| {
            release_file(r2.clone(), |r| {
                (r.signature.clone(), "application/octet-stream")
            })
        })
        .get(release::KEY_PATH, move |_| {
            release_file(r3.clone(), |r| {
                (
                    r.public_key_pem.clone().into_bytes(),
                    "application/x-pem-file",
                )
            })
        })
        .get("/v1/cli/releases/:version/:file", move |req| {
            release_artifact(r4.clone(), req)
        })
        .get("/git/*path", move |req| git(b.clone(), req))
        .post("/git/*path", move |req| git(c.clone(), req))
        .get("/:address", move |req| pairing_page(f.clone(), req));
    let router = crate::live_traffic::routes(router, &lt);
    let router = crate::deploy_operator::routes(router, &lt);
    // Nothing is added while the forge is off.
    crate::forge_routes::routes(router, &lt)
}

fn bytes_response(status: StatusCode, body: Vec<u8>, content_type: &'static str) -> Response {
    let mut res = http::Response::new(full(body));
    *res.status_mut() = status;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    res
}

/// One of the release's small files, byte for byte, or 404 when no release is configured.
async fn release_file(
    release: Option<Arc<Release>>,
    pick: impl Fn(&Release) -> (Vec<u8>, &'static str),
) -> Response {
    match release {
        Some(r) => {
            let (body, content_type) = pick(&r);
            bytes_response(StatusCode::OK, body, content_type)
        }
        None => text(StatusCode::NOT_FOUND, "no CLI release is configured"),
    }
}

/// `GET /v1/cli/releases/<version>/<file>`: an artifact the release manifest names.
async fn release_artifact(release: Option<Arc<Release>>, req: Request) -> Response {
    let (Some(r), Some(version), Some(file)) = (release, req.param("version"), req.param("file"))
    else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let Some(artifact) = r.artifact(version, file) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    match tokio::fs::read(&artifact.path).await {
        Ok(bytes) => bytes_response(StatusCode::OK, bytes, "application/octet-stream"),
        Err(_) => text(StatusCode::INTERNAL_SERVER_ERROR, "artifact unavailable"),
    }
}

/// Pages a person sees: never cached, never framed, and scripts only from the page itself.
fn html(status: StatusCode, body: String) -> Response {
    let mut res = http::Response::new(full(body));
    *res.status_mut() = status;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    h.insert(
        header::HeaderName::from_static("content-security-policy"),
        header::HeaderValue::from_static(
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    h.insert(
        header::HeaderName::from_static("referrer-policy"),
        header::HeaderValue::from_static("no-referrer"),
    );
    res
}

fn json(status: StatusCode, value: &serde_json::Value) -> Response {
    // A refusal says what the agent can do next (`next.rs`, owner decision 16). Only while the forge is on.
    let advised = crate::next::advise(status.as_u16(), value);
    let value = advised.as_ref().unwrap_or(value);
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
    res
}

fn wants_json(req: &Request) -> bool {
    req.header("accept")
        .is_some_and(|a| a.contains("application/json"))
}

fn wants_markdown(req: &Request) -> bool {
    req.header("accept")
        .is_some_and(|a| a.contains("text/markdown"))
}

fn markdown(status: StatusCode, body: &str) -> Response {
    let mut res = text(status, body);
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

/// A pairing URL whose address expired unclaimed or was revoked by a recovery: `410`, and never a dead end. The
/// agent view says what happened and carries the coming-back guide. The page sends the person to `/` for a new URL.
fn gone(api: &Api, req: &Request, address: &str, state: pairing::AddressState) -> Response {
    let (code, message, page) = match state {
        pairing::AddressState::Revoked => (
            "pairing_address_revoked",
            "This pairing address was revoked by a recovery. Its organization is untouched and now uses another browser. Open the Superfield home page again in this browser to get a new address, then connect it with coming_back.guide.",
            "This browser's pairing address was revoked by a recovery. Its organization is untouched.",
        ),
        _ => (
            "pairing_address_expired",
            "This pairing address expired before anyone claimed it. Nothing was lost. Open the Superfield home page again to get a new one.",
            "This pairing address expired before an agent used it. Nothing was lost.",
        ),
    };
    if wants_json(req) {
        json(
            StatusCode::GONE,
            &serde_json::json!({
                "error": code,
                "message": message,
                "new_pairing_url_from": format!("{}/", api.origin),
                "coming_back": pairing::coming_back(&api.origin, address, state),
            }),
        )
    } else if wants_markdown(req) {
        markdown(
            StatusCode::GONE,
            &pairing::coming_back_guide(&api.origin, address, state),
        )
    } else {
        html(
            StatusCode::GONE,
            format!("<!doctype html><meta charset=\"utf-8\"><title>Superfield</title><style>body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 40rem; margin: 4rem auto; padding: 0 1rem; }}</style><p>{page}</p><p><a href=\"/\">Get a new pairing URL for this browser</a>, then hand it to your agent. It can connect this browser to the organization you already have.</p>"),
        )
    }
}

/// One call to any worker op with one JSON record. Returns its status and body.
async fn worker_call<T: Serialize>(
    api: &Api,
    op: &str,
    body: &T,
    trace: &TraceContext,
) -> Option<(u16, String)> {
    let mut call = api.link.start(op, trace).await.ok()?;
    call.request()
        .write_all(wire::to_body(body).as_bytes())
        .await
        .ok()?;
    call.finish_request().ok()?;
    let status = call.status().await.ok()?;
    let reply = call.response().read_to_end(65536).await.ok()?;
    Some((status, String::from_utf8(reply).ok()?))
}

/// The scope that marks a claimed agent's session. It reads `GET /v1/me`. The session also carries the three
/// repository scopes, which the worker confines to the agent's own tenant on every request.
pub const SCOPE_AGENT_SELF: &str = "agent:self";
const SESSION_SCOPES: [&str; 4] = [
    SCOPE_AGENT_SELF,
    SCOPE_REPO_CREATE,
    SCOPE_GIT_READ,
    SCOPE_GIT_WRITE,
];
const SESSION_SECS: u64 = 3600;

/// `{"public_key": ".."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyBody {
    public_key: String,
}

/// `{"pairing_address": "..", "public_key": ".."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddressKeyBody {
    pairing_address: String,
    public_key: String,
}

/// `{"pairing_address": "..", "public_key": "..", "recovery_public_key": ".."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimChallengeBody {
    pairing_address: String,
    public_key: String,
    recovery_public_key: String,
}

/// `{"claim_id": "..", "public_key": "..", "signature": "..", "recovery_proof": {"challenge_id", "public_key",
/// "signature"}}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimProofBody {
    claim_id: String,
    public_key: String,
    signature: String,
    recovery_proof: wire::RecoveryKeySubmitRequest,
}

/// `{"challenge_id": "..", "public_key": "..", "signature": ".."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChallengeProofBody {
    challenge_id: String,
    public_key: String,
    signature: String,
}

/// `{"owner": "..", "name": ".."}`. `owner` may be absent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoBody {
    owner: Option<String>,
    name: String,
}

/// `{"ref": "refs/heads/release"}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectBody {
    #[serde(rename = "ref")]
    name: String,
}

/// `{"sub": "..", "scopes": [".."], "ttl_secs": n}`. `ttl_secs` may be absent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenBody {
    sub: String,
    scopes: Vec<String>,
    ttl_secs: Option<u64>,
}

/// A JSON body read by serde_json. `Err(None)` when the body is not JSON. `Err(Some(()))` when it is JSON of
/// another shape: a missing field, an unknown field, or a value of the wrong type.
async fn read_json<T: DeserializeOwned>(req: Request, limit: usize) -> Result<T, Option<()>> {
    let collected = Limited::new(req.body, limit)
        .collect()
        .await
        .map_err(|_| None)?;
    let doc: serde_json::Value = serde_json::from_slice(&collected.to_bytes()).map_err(|_| None)?;
    serde_json::from_value(doc).map_err(|_| Some(()))
}

/// [`read_json`] for the claim routes. The error is the code a refusal names: `body_must_be_json` when
/// the body is not JSON, or `shape` when it is JSON of another shape.
async fn json_body<T: DeserializeOwned>(
    req: Request,
    shape: &'static str,
) -> Result<T, &'static str> {
    read_json(req, 4096).await.map_err(|e| match e {
        None => "body_must_be_json",
        Some(()) => shape,
    })
}

/// A worker answer of the shape `T`.
fn reply<T: DeserializeOwned>(body: &str) -> Option<T> {
    wire::parse(body.as_bytes())
}

/// A claim operation's refusal. An answer that is not one reads as a refusal with no reason.
fn refusal(body: &str) -> wire::Refusal {
    reply(body).unwrap_or_default()
}

/// A `{"challenge_id", "public_key", "signature"}` body, as the worker's proof record.
async fn challenge_proof(req: Request) -> Result<wire::Proof, &'static str> {
    let body: ChallengeProofBody =
        json_body(req, "challenge_id_public_key_and_signature_required").await?;
    Ok(wire::Proof {
        id: body.challenge_id,
        public_key: body.public_key,
        signature: body.signature,
    })
}

fn error(status: StatusCode, code: &str) -> Response {
    json(status, &serde_json::json!({ "error": code }))
}

fn worker_down() -> Response {
    error(StatusCode::BAD_GATEWAY, "worker_unavailable")
}

/// What a signer needs: the challenge bytes and the prefix its signature covers.
fn challenge_reply(id_name: &str, body: &str) -> Response {
    let Some(c) = reply::<wire::Challenge>(body) else {
        return worker_down();
    };
    json(
        StatusCode::CREATED,
        &serde_json::json!({
            id_name: c.id,
            "expires_at": c.expires_at,
            "message": c.message,
            "signature": {
                "algorithm": "ES256",
                "encoding": "64-byte r || s, low S, base64url",
                "covers": "domain followed by the decoded message",
                "domain": base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, melt_cred::ccsd::SIGN_DOMAIN),
            },
        }),
    )
}

fn issue_session(api: &Api, agent_id: &str, status: StatusCode) -> Response {
    match session_doc(api, agent_id) {
        Some(doc) => json(status, &doc),
        None => error(StatusCode::INTERNAL_SERVER_ERROR, "session_unavailable"),
    }
}

/// A new agent session: `{"principal": {"agent_id"}, "session": {"token", "expires_at", "scopes"}}`.
fn session_doc(api: &Api, agent_id: &str) -> Option<serde_json::Value> {
    let now = issue_secs();
    let issue =
        IssueRequest::new(TokenKind::Agent, agent_id, SESSION_SECS, now).scopes(&SESSION_SCOPES);
    let (token, claims) = api.issuer.issue(&issue).ok()?;
    Some(serde_json::json!({
        "principal": { "agent_id": agent_id },
        "session": { "token": token, "expires_at": claims.exp, "scopes": claims.scopes },
    }))
}

/// `POST /v1/claims/challenges` with `{"pairing_address": "..", "public_key": "..", "recovery_public_key": ".."}`.
/// The answer is the agent's challenge and, under `recovery_challenge`, the recovery key's challenge for the same
/// claim (`platform/docs/onboarding.md`, "Recovery-key protocol and provisioning").
async fn claim_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: ClaimChallengeBody = match json_body(
        req,
        "pairing_address_public_key_and_recovery_public_key_required",
    )
    .await
    {
        Ok(b) => b,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let body = wire::ClaimChallengeRequest {
        origin: api.origin.clone(),
        pairing_address: body.pairing_address,
        public_key: body.public_key,
        recovery_public_key: body.recovery_public_key,
    };
    match worker_call(&api, "claim.challenge", &body, &trace).await {
        Some((201, reply)) => claim_challenge_reply(&reply),
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_pairing_address"),
        Some((410, _)) => error(StatusCode::GONE, "pairing_address_expired"),
        Some((409, _)) => error(StatusCode::CONFLICT, "pairing_address_claimed"),
        // A malformed recovery key, or the agent key itself. Whether it is an agent's key is answered at
        // `POST /v1/claims`, so this route answers an enrolled key and an unknown one alike.
        Some((400, reply)) if refusal(&reply).reason == "invalid_recovery_public_key" => {
            error(StatusCode::BAD_REQUEST, "invalid_recovery_public_key")
        }
        Some((400, _)) => error(
            StatusCode::BAD_REQUEST,
            "invalid_pairing_address_or_public_key",
        ),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// The claim challenge, as [`challenge_reply`] gives it, plus the recovery key's challenge.
fn claim_challenge_reply(body: &str) -> Response {
    let Some(c) = reply::<wire::ClaimChallenge>(body) else {
        return worker_down();
    };
    json(
        StatusCode::CREATED,
        &serde_json::json!({
            "claim_id": c.id,
            "expires_at": c.expires_at,
            "message": c.message,
            "signature": {
                "algorithm": "ES256",
                "encoding": "64-byte r || s, low S, base64url",
                "covers": "domain followed by the decoded message",
                "domain": base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, melt_cred::ccsd::SIGN_DOMAIN),
            },
            "recovery_challenge": {
                "challenge_id": c.recovery_challenge.id,
                "expires_at": c.recovery_challenge.expires_at,
                "message": c.recovery_challenge.message,
            },
        }),
    )
}

/// `POST /v1/claims` with `{"claim_id": "..", "public_key": "..", "signature": "..", "recovery_proof": {..}}`.
/// The first valid claim binds the address, creates the tenant with its recovery key, and gets a session. A
/// claim without the recovery key's proof is refused and creates nothing. A repeat names the principal and
/// gets no credential.
async fn claim_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: ClaimProofBody = match json_body(
        req,
        "claim_id_public_key_signature_and_recovery_proof_required",
    )
    .await
    {
        Ok(b) => b,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let proof = wire::ClaimProof {
        id: body.claim_id,
        public_key: body.public_key,
        signature: body.signature,
        recovery_proof: body.recovery_proof,
    };
    match worker_call(&api, "claim.submit", &proof, &trace).await {
        Some((201, body)) => match reply::<wire::AgentRef>(&body) {
            Some(r) => issue_session(&api, &r.agent_id, StatusCode::CREATED),
            None => worker_down(),
        },
        Some((409, body)) if refusal(&body).reason == "replay" => json(
            StatusCode::CONFLICT,
            &serde_json::json!({ "error": "claim_already_completed", "agent_id": refusal(&body).agent_id }),
        ),
        Some((409, _)) => error(StatusCode::CONFLICT, "conflicting_key"),
        Some((401, body)) if refusal(&body).reason == "recovery_proof_mismatch" => {
            error(StatusCode::UNAUTHORIZED, "recovery_proof_mismatch")
        }
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => error(StatusCode::GONE, "expired"),
        // Both proofs held, and the recovery key is an agent's key. Only the holder of both keys learns it.
        Some((400, body)) if refusal(&body).reason == "invalid_recovery_public_key" => {
            error(StatusCode::BAD_REQUEST, "invalid_recovery_public_key")
        }
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/sessions/challenges` with `{"public_key": ".."}`, for an agent that has claimed before. Any
/// well-formed key gets a challenge, enrolled or not: `POST /v1/sessions` decides, after the proof.
async fn session_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: KeyBody = match json_body(req, "public_key_required").await {
        Ok(b) => b,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let body = wire::KeyChallenge {
        origin: api.origin.clone(),
        public_key: body.public_key,
    };
    match worker_call(&api, "session.challenge", &body, &trace).await {
        Some((201, reply)) => challenge_reply("challenge_id", &reply),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/sessions` with `{"challenge_id": "..", "public_key": "..", "signature": ".."}`.
async fn session_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let proof = match challenge_proof(req).await {
        Ok(p) => p,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    match worker_call(&api, "session.submit", &proof, &trace).await {
        Some((200, body)) => match reply::<wire::AgentRef>(&body) {
            Some(r) => issue_session(&api, &r.agent_id, StatusCode::CREATED),
            None => worker_down(),
        },
        Some((403, _)) => error(StatusCode::FORBIDDEN, "agent_has_no_tenant"),
        // The proof held, and no live agent holds the key. Only the key's holder learns it.
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_agent"),
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => error(StatusCode::GONE, "expired"),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/recoveries/challenges` with `{"public_key": "..", "pairing_address": ".."}`. The address must be a
/// live, unclaimed one from a new browser. Any well-formed key gets a challenge, enrolled or not, but only an
/// enrolled agent's can complete a recovery.
async fn recovery_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: AddressKeyBody = match json_body(req, "pairing_address_and_public_key_required").await
    {
        Ok(b) => b,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let body = wire::AddressChallenge {
        origin: api.origin.clone(),
        pairing_address: body.pairing_address,
        public_key: body.public_key,
    };
    match worker_call(&api, "recovery.challenge", &body, &trace).await {
        Some((201, reply)) => challenge_reply("challenge_id", &reply),
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_pairing_address"),
        Some((410, _)) => error(StatusCode::GONE, "pairing_address_expired"),
        Some((409, _)) => error(StatusCode::CONFLICT, "pairing_address_claimed"),
        Some((400, _)) => error(
            StatusCode::BAD_REQUEST,
            "invalid_pairing_address_or_public_key",
        ),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/recoveries` with `{"challenge_id": "..", "public_key": "..", "signature": ".."}`. Moves the agent
/// to the new address and revokes its old one. A repeat names the recorded outcome and changes nothing.
async fn recovery_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let proof = match challenge_proof(req).await {
        Ok(p) => p,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let outcome = |r: wire::Recovered| {
        serde_json::json!({
            "principal": { "agent_id": r.agent_id },
            "pairing_address": r.pairing_address,
            "revoked_address": r.revoked_address,
        })
    };
    match worker_call(&api, "recovery.submit", &proof, &trace).await {
        Some((200, reply)) => match self::reply::<wire::Recovered>(&reply) {
            Some(r) => json(StatusCode::OK, &outcome(r)),
            None => worker_down(),
        },
        Some((409, reply)) if refusal(&reply).reason == "replay" => {
            let mut doc = refusal(&reply)
                .recovered
                .map(outcome)
                .unwrap_or_else(|| serde_json::json!({}));
            doc["error"] = "recovery_already_completed".into();
            json(StatusCode::CONFLICT, &doc)
        }
        Some((409, _)) => error(StatusCode::CONFLICT, "pairing_address_claimed"),
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => error(StatusCode::GONE, "expired"),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryKeyChallengeBody {
    tenant_id: String,
    action: String,
    public_key: String,
    #[serde(default)]
    target_public_key: Option<String>,
}

/// `POST /v1/recovery-keys/challenges`
async fn recovery_key_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: RecoveryKeyChallengeBody =
        match json_body(req, "recovery_key_challenge_body_invalid").await {
            Ok(b) => b,
            Err(code) => return error(StatusCode::BAD_REQUEST, code),
        };
    let ask = wire::RecoveryKeyChallengeRequest {
        origin: api.origin.clone(),
        tenant_id: body.tenant_id,
        action: body.action,
        public_key: body.public_key,
        target_public_key: body.target_public_key,
    };
    match worker_call(&api, "recovery_key.challenge", &ask, &trace).await {
        Some((201, reply)) => challenge_reply("challenge_id", &reply),
        // An unknown tenant, and a key that is not the tenant's active recovery key, get this one refusal.
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "key_mismatch"),
        Some((400, reply)) => {
            let r = refusal(&reply).reason;
            error(
                StatusCode::BAD_REQUEST,
                if r.is_empty() {
                    "invalid_recovery_key_request"
                } else {
                    &r
                },
            )
        }
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/recovery-keys`
async fn recovery_key_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let proof = match challenge_proof(req).await {
        Ok(p) => p,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let ask = wire::RecoveryKeySubmitRequest {
        challenge_id: proof.id,
        public_key: proof.public_key,
        signature: proof.signature,
    };
    match worker_call(&api, "recovery_key.submit", &ask, &trace).await {
        Some((status @ (200 | 201), reply)) => {
            match self::reply::<wire::RecoveryKeyResult>(&reply) {
                Some(r) => json(
                    if status == 201 {
                        StatusCode::CREATED
                    } else {
                        StatusCode::OK
                    },
                    &serde_json::to_value(r).unwrap_or_default(),
                ),
                None => worker_down(),
            }
        }
        Some((409, reply)) if refusal(&reply).reason == "replay" => {
            error(StatusCode::CONFLICT, "challenge_already_used")
        }
        Some((401, reply)) if refusal(&reply).reason == "key_superseded" => {
            error(StatusCode::UNAUTHORIZED, "recovery_key_superseded")
        }
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => error(StatusCode::GONE, "expired"),
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_challenge"),
        // A rotation to a key that became an agent's after its challenge was issued.
        Some((400, reply)) if refusal(&reply).reason == "invalid_target_public_key" => {
            error(StatusCode::BAD_REQUEST, "invalid_target_public_key")
        }
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_proof"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// A worker refusal as this edge's error: the worker's reason, or `fallback` when it gave none.
fn refused(status: u16, reply: &str, fallback: &str) -> Response {
    let reason = refusal(reply).reason;
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    error(code, if reason.is_empty() { fallback } else { &reason })
}

/// `{"tenant_id": "..", "pairing_address": "..", "public_key": ".."}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentChallengeBody {
    tenant_id: String,
    pairing_address: String,
    public_key: String,
}

/// `POST /v1/agent-enrollments/challenges`: a new agent's single-use challenge to join a tenant and bind a
/// pairing address (`platform/docs/onboarding.md`, "Organization recovery and ownership"). Open: it grants
/// nothing alone.
async fn agent_enrollment_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: EnrollmentChallengeBody =
        match json_body(req, "tenant_id_pairing_address_and_public_key_required").await {
            Ok(b) => b,
            Err(code) => return error(StatusCode::BAD_REQUEST, code),
        };
    let ask = wire::AgentEnrollmentChallengeRequest {
        origin: api.origin.clone(),
        tenant_id: body.tenant_id,
        pairing_address: body.pairing_address,
        public_key: body.public_key,
    };
    match worker_call(&api, "agent_enrollment.challenge", &ask, &trace).await {
        Some((201, reply)) => challenge_reply("challenge_id", &reply),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        Some((status @ (400 | 404 | 409 | 410), reply)) => {
            refused(status, &reply, "invalid_enrollment_request")
        }
        _ => worker_down(),
    }
}

/// `POST /v1/agent-enrollments`: the owner's recovery-key approval and the new agent's proof. On success the
/// new agent gets a session, as a claim does. A bearer token on this request counts for nothing.
async fn agent_enrollment_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: wire::AgentEnrollmentSubmitRequest =
        match json_body(req, "tenant_id_owner_proof_and_agent_proof_required").await {
            Ok(b) => b,
            Err(code) => return error(StatusCode::BAD_REQUEST, code),
        };
    match worker_call(&api, "agent_enrollment.submit", &body, &trace).await {
        Some((201, reply)) => match self::reply::<wire::AgentRef>(&reply) {
            Some(r) => issue_session(&api, &r.agent_id, StatusCode::CREATED),
            None => worker_down(),
        },
        Some((409, reply)) if refusal(&reply).reason == "replay" => {
            error(StatusCode::CONFLICT, "challenge_already_used")
        }
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        Some((status @ (400 | 401 | 404 | 409 | 410), reply)) => {
            refused(status, &reply, "proof_of_possession_failed")
        }
        _ => worker_down(),
    }
}

/// `POST /v1/organization-restores/challenges` with `{"tenant_id", "pairing_address", "public_key"}`: the
/// replacement agent's single-use challenge, after every agent key of the tenant is lost
/// (`platform/docs/onboarding.md`, "Recovery after losing every agent key"). Open: it grants nothing alone.
async fn organization_restore_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: EnrollmentChallengeBody =
        match json_body(req, "tenant_id_pairing_address_and_public_key_required").await {
            Ok(b) => b,
            Err(code) => return error(StatusCode::BAD_REQUEST, code),
        };
    let ask = wire::AgentEnrollmentChallengeRequest {
        origin: api.origin.clone(),
        tenant_id: body.tenant_id,
        pairing_address: body.pairing_address,
        public_key: body.public_key,
    };
    match worker_call(&api, "organization_restore.challenge", &ask, &trace).await {
        Some((201, reply)) => challenge_reply("challenge_id", &reply),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        Some((status @ (400 | 404 | 409 | 410), reply)) => {
            refused(status, &reply, "invalid_restore_request")
        }
        _ => worker_down(),
    }
}

/// `POST /v1/organization-restores`: the owner's `restore` approval, signed by the tenant's active recovery key,
/// and the replacement agent's proof. On success the new agent gets a session, and the answer names the agents
/// and pairing addresses the restoration retired. Only these two proofs count: a bearer token, a cookie, or any
/// field the body does not define counts for nothing.
async fn organization_restore_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: wire::AgentEnrollmentSubmitRequest =
        match json_body(req, "tenant_id_owner_proof_and_agent_proof_required").await {
            Ok(b) => b,
            Err(code) => return error(StatusCode::BAD_REQUEST, code),
        };
    match worker_call(&api, "organization_restore.submit", &body, &trace).await {
        Some((201, reply)) => match self::reply::<wire::Restored>(&reply) {
            Some(r) => match session_doc(&api, &r.agent_id) {
                Some(mut doc) => {
                    doc["tenant_id"] = r.tenant_id.into();
                    doc["retired_agents"] = r.retired_agents.into();
                    doc["revoked_addresses"] = r.revoked_addresses.into();
                    json(StatusCode::CREATED, &doc)
                }
                None => error(StatusCode::INTERNAL_SERVER_ERROR, "session_unavailable"),
            },
            None => worker_down(),
        },
        Some((409, reply)) if refusal(&reply).reason == "replay" => {
            error(StatusCode::CONFLICT, "challenge_already_used")
        }
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        Some((status @ (400 | 401 | 404 | 409 | 410), reply)) => {
            refused(status, &reply, "proof_of_possession_failed")
        }
        _ => worker_down(),
    }
}

/// `GET /v1/me`: the principal behind an agent session.
async fn me(api: Arc<Api>, req: Request) -> Response {
    if let Some(denied) = require_scope(&api, &req, SCOPE_AGENT_SELF).await {
        return denied;
    }
    let Some(sub) = req.ctx.claims.as_ref().map(|c| c.sub.clone()) else {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let ask = wire::AgentRef { agent_id: sub };
    match worker_call(&api, "agent.get", &ask, &trace_of(&req)).await {
        Some((200, body)) => match reply::<wire::Agent>(&body) {
            // The worker's record carries exactly the fields this route answers.
            Some(agent) => json(
                StatusCode::OK,
                &serde_json::to_value(agent).unwrap_or_default(),
            ),
            None => worker_down(),
        },
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_agent"),
        _ => worker_down(),
    }
}

/// One call to a pairing op on the worker. Returns its status and the pairing state.
async fn pairing_call<T: Serialize>(
    api: &Api,
    op: &str,
    body: &T,
    trace: &TraceContext,
) -> Option<(u16, wire::PairingState)> {
    let mut call = api.link.start(op, trace).await.ok()?;
    call.request()
        .write_all(wire::to_body(body).as_bytes())
        .await
        .ok()?;
    call.finish_request().ok()?;
    let status = call.status().await.ok()?;
    let body = call.response().read_to_end(1024).await.ok()?;
    // A refusal may carry no state. Only a live answer must parse.
    match (status, wire::parse::<wire::PairingState>(&body)) {
        (200 | 201, None) => None,
        (_, Some(state)) => Some((status, state)),
        (_, None) => Some((status, wire::PairingState::default())),
    }
}

/// `POST /v1/pairings` with `{"public_key": "<base64url SEC1 P-256 point>"}`. Answers the pairing URL. The same
/// key always gets the same address; an expired one answers 410 and the browser makes a new key.
async fn register_pairing(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let key = match read_json::<KeyBody>(req, 1024).await {
        Ok(body) => body.public_key,
        Err(None) => return text(StatusCode::BAD_REQUEST, "the body must be JSON"),
        Err(Some(())) => return text(StatusCode::BAD_REQUEST, "the body is one public_key"),
    };
    let ask = wire::PairingKey { public_key: key };
    match pairing_call(&api, "pairing.register", &ask, &trace).await {
        Some((code @ (200 | 201), state)) => json(
            StatusCode::from_u16(code).unwrap_or(StatusCode::OK),
            &serde_json::json!({
                "address": state.address,
                "pairing_url": format!("{}/{}", api.origin, state.address),
                "expires_at": state.expires_at,
            }),
        ),
        Some((410, state)) if state.revoked => json(
            StatusCode::GONE,
            &serde_json::json!({ "error": "pairing_address_revoked" }),
        ),
        Some((410, ..)) => json(
            StatusCode::GONE,
            &serde_json::json!({ "error": "pairing_address_expired" }),
        ),
        Some((400, ..)) => text(StatusCode::BAD_REQUEST, "public_key is not a P-256 point"),
        _ => text(StatusCode::BAD_GATEWAY, "pairing unavailable"),
    }
}

/// `GET /<address>`: the pairing page, or with `Accept: application/json` the per-pairing discovery document.
async fn pairing_page(api: Arc<Api>, req: Request) -> Response {
    let Some(address) = req.param("address").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    if !pairing::is_address(&address) {
        return text(StatusCode::NOT_FOUND, "not found");
    }
    let ask = wire::PairingAddress { address };
    match pairing_call(&api, "pairing.lookup", &ask, &trace_of(&req)).await {
        Some((200, state)) => {
            let (address, expires_at, claims) = (state.address, state.expires_at, state.claims);
            let claimed = state.claimed;
            let url = format!("{}/{address}", api.origin);
            let doc = pairing::discovery_for(
                &api.origin,
                &address,
                expires_at,
                claims,
                claimed,
                api.release.as_deref(),
                api.forge,
            );
            let mut res = if wants_json(&req) {
                json(StatusCode::OK, &doc)
            } else if let (true, Some(back)) =
                (wants_markdown(&req), doc["coming_back"]["guide"].as_str())
            {
                // The agent view as text (deduced: canon names the JSON negotiation only). It holds no credential.
                // An unclaimed address gets the registration guide first, then the ways back. A claimed one gets
                // the ways back only.
                let body = match doc["registration"]["guide"].as_str() {
                    Some(register) => format!("{register}\n\n---\n\n{back}"),
                    None => back.to_string(),
                };
                markdown(StatusCode::OK, &body)
            } else {
                html(StatusCode::OK, pairing::pairing_page(&url, &doc, claimed))
            };
            res.headers_mut().insert(
                header::LINK,
                header::HeaderValue::from_static(
                    "</.well-known/superfield-agent.json>; rel=\"describedby\"; type=\"application/json\"",
                ),
            );
            res
        }
        Some((410, state)) if state.revoked => {
            gone(&api, &req, &ask.address, pairing::AddressState::Revoked)
        }
        Some((410, ..)) => gone(&api, &req, &ask.address, pairing::AddressState::Expired),
        Some((404, ..)) => text(StatusCode::NOT_FOUND, "not found"),
        _ => text(StatusCode::BAD_GATEWAY, "pairing unavailable"),
    }
}

/// `POST /v1/tokens` with `{"sub": "agent-1", "scopes": ["git:read"], "ttl_secs": 3600}`. Only the bootstrap token
/// reaches this. It mints an agent token, capped by `melt-auth` at 24 hours. It checks the bootstrap token itself
/// too, as defence in depth: a caller that reached it some other way gets 401 and nothing is minted.
async fn mint_token(api: Arc<Api>, req: Request) -> Response {
    if !authorized(&req, &api.bootstrap) {
        let status = StatusCode::UNAUTHORIZED;
        record_refusal(api.audit.as_ref(), &req, status, "bootstrap_token_required").await;
        return text(status, "unauthorized");
    }
    let doc = match read_json::<TokenBody>(req, 4096).await {
        Ok(doc) => doc,
        Err(None) => return text(StatusCode::BAD_REQUEST, "the body must be JSON"),
        Err(Some(())) => {
            return text(
                StatusCode::BAD_REQUEST,
                "the body is sub, a list of scopes, and an optional whole number ttl_secs",
            )
        }
    };
    let sub = doc.sub.as_str();
    if !valid_component(sub) {
        return text(
            StatusCode::BAD_REQUEST,
            "sub must be 1 to 64 safe characters",
        );
    }
    let Some(scopes) = doc
        .scopes
        .iter()
        .map(|s| ALLOWED_SCOPES.contains(&s.as_str()).then_some(s.as_str()))
        .collect::<Option<Vec<&str>>>()
    else {
        return text(
            StatusCode::BAD_REQUEST,
            "scopes must be a list of repo:create, git:read, git:write, deploy:operate, dispatch:operate",
        );
    };
    if scopes.is_empty() {
        return text(StatusCode::BAD_REQUEST, "a token needs at least one scope");
    }
    let ttl = doc.ttl_secs.unwrap_or(DEFAULT_TOKEN_SECS);
    let now = issue_secs();
    let issue = IssueRequest::new(TokenKind::Agent, sub, ttl, now).scopes(&scopes);
    match api.issuer.issue(&issue) {
        Ok((token, claims)) => {
            let body = serde_json::json!({ "token": token, "expires_at": claims.exp, "scopes": claims.scopes });
            let mut res = http::Response::new(full(body.to_string()));
            *res.status_mut() = StatusCode::CREATED;
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
            res
        }
        Err(e) => text(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

/// `POST /v1/repos` with `{"owner": "..", "name": ".."}`. A claimed agent may omit `owner`: the worker supplies
/// its tenant ID. An owner outside the caller's space answers 404, the same whether or not it exists.
async fn create_repo(api: Arc<Api>, req: Request) -> Response {
    if let Some(denied) = require_scope(&api, &req, SCOPE_REPO_CREATE).await {
        return denied;
    }
    let Some(principal) = principal_of(&req) else {
        return no_principal(&api, &req).await;
    };
    let trace = trace_of(&req);
    let (owner, name) = match read_json::<RepoBody>(req, 4096).await {
        Ok(body) => (body.owner.unwrap_or_default(), body.name),
        Err(None) => return text(StatusCode::BAD_REQUEST, "the body must be JSON"),
        Err(Some(())) => {
            return text(
                StatusCode::BAD_REQUEST,
                "the body is a name and an optional owner",
            )
        }
    };
    if !valid_component(&name) || !(owner.is_empty() || valid_component(&owner)) {
        return text(StatusCode::BAD_REQUEST, "invalid owner or name");
    }
    let payload = wire::RepoCreate {
        principal,
        owner: owner.clone(),
        name: name.clone(),
    };
    let created = |body: &str| reply::<wire::RepoCreated>(body).map(|r| r.owner);
    match worker_call(&api, "repo.create", &payload, &trace).await {
        Some((201, body)) if created(&body).is_some_and(|o| valid_component(&o)) => {
            let owner = created(&body).unwrap_or_default();
            json(
                StatusCode::CREATED,
                &serde_json::json!({
                    "owner": owner,
                    "name": name,
                    "git_path": format!("/git/{owner}/{name}.git"),
                }),
            )
        }
        Some((400, _)) if owner.is_empty() => text(StatusCode::BAD_REQUEST, "owner is required"),
        Some((400, _)) => text(StatusCode::BAD_REQUEST, "invalid owner or name"),
        Some((404, _)) => text(StatusCode::NOT_FOUND, "not found"),
        Some((409, _)) => text(StatusCode::CONFLICT, "repository exists"),
        Some(_) => text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not create the repository",
        ),
        None => text(StatusCode::BAD_GATEWAY, "worker unavailable"),
    }
}

/// `GET /v1/repos/<owner>/<name>/protected-refs` lists a repository's protected refs. It needs `git:read`.
/// `POST` with `{"ref": "refs/heads/release"}` protects one more. It needs `git:write`, and answers 201 when it
/// added the ref and 200 when it was protected already. No call removes a protected ref. Both answer
/// `{"default_ref": "refs/heads/main", "named_refs": [..]}`. A repository outside the caller's space answers
/// 404, the same as one that does not exist. The worker enforces the refs on every push.
async fn protected_refs(api: Arc<Api>, req: Request) -> Response {
    let protect = req.method() == Method::POST;
    let scope = if protect {
        SCOPE_GIT_WRITE
    } else {
        SCOPE_GIT_READ
    };
    if let Some(denied) = require_scope(&api, &req, scope).await {
        return denied;
    }
    let Some(principal) = principal_of(&req) else {
        return no_principal(&api, &req).await;
    };
    let (owner, name) = (
        req.param("owner").unwrap_or("").to_string(),
        req.param("name").unwrap_or("").to_string(),
    );
    if !valid_component(&owner) || !valid_component(&name) {
        return error(StatusCode::NOT_FOUND, "not_found");
    }
    let trace = trace_of(&req);
    let ref_name = if protect {
        let wanted = match read_json::<ProtectBody>(req, 4096).await {
            Ok(body) => body.name,
            Err(None) => return error(StatusCode::BAD_REQUEST, "bad_body"),
            Err(Some(())) => return error(StatusCode::BAD_REQUEST, "ref_required"),
        };
        if !wanted.starts_with("refs/") || wanted.len() > 255 || !clean_line(&wanted) {
            return error(StatusCode::BAD_REQUEST, "invalid_ref");
        }
        Some(wanted)
    } else {
        None
    };
    let op = if protect { "refs.protect" } else { "refs.list" };
    let payload = wire::RefsRequest {
        principal,
        owner: owner.clone(),
        name: name.clone(),
        ref_name,
    };
    let reply = worker_call(&api, op, &payload, &trace).await;
    let status = match reply.as_ref().map(|(s, _)| *s) {
        Some(200) => StatusCode::OK,
        Some(201) => StatusCode::CREATED,
        Some(400) => return error(StatusCode::BAD_REQUEST, "invalid_ref"),
        Some(404) => return error(StatusCode::NOT_FOUND, "not_found"),
        Some(409) => return error(StatusCode::CONFLICT, "too_many_protected_refs"),
        Some(501) => {
            return error(
                StatusCode::NOT_IMPLEMENTED,
                "protected_refs_need_a_database",
            )
        }
        Some(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "protected_refs_failed"),
        None => return worker_down(),
    };
    let Some(answer) = reply.and_then(|(_, b)| self::reply::<wire::RefsAnswer>(&b)) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "protected_refs_failed");
    };
    json(
        status,
        &serde_json::json!({
            "owner": owner,
            "name": name,
            "default_ref": answer.default_ref,
            "named_refs": answer.named_refs,
        }),
    )
}

async fn git(api: Arc<Api>, req: Request) -> Response {
    let Some(path) = req.param("path").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let mut parts = path.splitn(3, '/');
    let (owner, repo_git) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let Some(repo) = repo_git.strip_suffix(".git") else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    if parts.next().is_none() || !valid_component(owner) || !valid_component(repo) {
        return text(StatusCode::NOT_FOUND, "not found");
    }
    if req.method() != Method::GET && req.method() != Method::POST {
        return text(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let query = req.head.uri.query().unwrap_or("").to_string();
    if let Some(denied) = require_scope(&api, &req, git_scope(req.method(), &path, &query)).await {
        return denied;
    }
    let Some(principal) = principal_of(&req) else {
        return no_principal(&api, &req).await;
    };
    if let Some(refused) = push_rate_refusal(&api, &req, &path, &principal).await {
        return refused;
    }
    let content_type = req.header("content-type").unwrap_or("").to_string();
    let length = req.header("content-length").unwrap_or("").to_string();
    let content_encoding = req.header("content-encoding").unwrap_or("").to_string();
    let git_protocol = req.header("git-protocol").unwrap_or("").to_string();
    let method = req.method().to_string();
    let fields = [
        &query,
        &content_type,
        &length,
        &content_encoding,
        &git_protocol,
    ];
    if fields.iter().any(|f| !clean_line(f)) {
        return text(StatusCode::BAD_REQUEST, "bad request");
    }
    let trace = trace_of(&req);
    let Ok(call) = api.link.start("git.backend", &trace).await else {
        return text(StatusCode::BAD_GATEWAY, "worker unavailable");
    };
    let (mut send, mut recv) = call.into_streams();
    let head = wire::to_body(&wire::GitRequest {
        method,
        path: format!("/{path}"),
        query,
        content_type,
        content_length: length,
        content_encoding,
        git_protocol,
        principal,
    }) + "\n\n";
    let mut body = req.body;
    // The request streams to the worker while the response streams back.
    tokio::spawn(async move {
        if send.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        let mut total = 0usize;
        while let Some(frame) = body.frame().await {
            // When the client breaks off mid-body, the edge resets the stream. The worker must never
            // take a cut request for a whole one.
            let Ok(frame) = frame else {
                let _ = send.reset(1u32.into());
                return;
            };
            if let Ok(data) = frame.into_data() {
                total += data.len();
                if total > MAX_REQUEST_BYTES {
                    let _ = send.reset(2u32.into());
                    return;
                }
                if send.write_all(&data).await.is_err() {
                    return;
                }
            }
        }
        let _ = send.finish();
    });

    let Ok(status) = read_status(&mut recv).await else {
        return text(StatusCode::BAD_GATEWAY, "worker failed");
    };
    let Ok((headers, rest)) = read_head(&mut recv).await else {
        return text(StatusCode::BAD_GATEWAY, "worker failed");
    };
    let Some(headers) = wire::parse::<wire::GitHeaders>(headers.as_bytes()) else {
        return text(StatusCode::BAD_GATEWAY, "worker failed");
    };
    let (mut tx, channel) = Channel::<Bytes, BoxError>::new(8);
    tokio::spawn(async move {
        if !rest.is_empty() && tx.send_data(rest).await.is_err() {
            return;
        }
        loop {
            match recv.read_chunk(64 * 1024, true).await {
                Ok(Some(chunk)) => {
                    if tx.send_data(chunk.bytes).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(e) => {
                    tx.abort(Box::new(e));
                    return;
                }
            }
        }
    });
    let mut res = http::Response::new(channel.boxed());
    *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (name, value) in headers.headers {
        if let (Ok(n), Ok(v)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            header::HeaderValue::from_str(&value),
        ) {
            res.headers_mut().insert(n, v);
        }
    }
    res
}

/// 429 with `Retry-After` when this push is over its tenant's push rate cap. A push is one
/// `POST .../git-receive-pack`. The edge refuses it before the worker carries it out.
async fn push_rate_refusal(
    api: &Api,
    req: &Request,
    path: &str,
    principal: &str,
) -> Option<Response> {
    if req.method() != Method::POST || !path.ends_with("/git-receive-pack") {
        return None;
    }
    let key = push_rate_key(api, principal, &trace_of(req)).await;
    let (secs, message) = api.push_limit.check(&key)?;
    let mut res = text(StatusCode::TOO_MANY_REQUESTS, &message);
    if let Ok(v) = header::HeaderValue::from_str(&secs.to_string()) {
        res.headers_mut().insert(header::RETRY_AFTER, v);
    }
    Some(res)
}

/// What a push is counted under (`platform/docs/architecture.md`, "Git quotas"): an agent's tenant, so every
/// agent of one tenant shares one budget. A development token, or an agent with no tenant yet, counts alone. When
/// the worker cannot name the tenant, the push counts under its principal, and the worker refuses it anyway.
async fn push_rate_key(api: &Api, principal: &str, trace: &TraceContext) -> String {
    if let Some(agent_id) = principal.strip_prefix("agent:") {
        let ask = wire::AgentRef {
            agent_id: agent_id.to_string(),
        };
        if let Some((200, body)) = worker_call(api, "agent.get", &ask, trace).await {
            if let Some(tenant) = reply::<wire::Agent>(&body).and_then(|a| a.tenant_id) {
                return format!("tenant:{tenant}");
            }
        }
    }
    principal.to_string()
}

// ---- Checkout: the billing page and the mock payment provider ----

/// Minor units as a decimal amount, for people. Every currency Platform prices in today has two decimals.
fn money(minor: u64, currency: &str) -> String {
    format!("{}.{:02} {currency}", minor / 100, minor % 100)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn read_text(req: Request, limit: usize) -> Option<String> {
    let collected = Limited::new(req.body, limit).collect().await.ok()?;
    String::from_utf8(collected.to_bytes().to_vec()).ok()
}

fn worker_json(status: Option<(u16, String)>) -> Response {
    match status {
        Some((code, body)) => {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
            match serde_json::from_str::<serde_json::Value>(&body) {
                Ok(doc) => json(status, &doc),
                Err(_) => worker_down(),
            }
        }
        None => worker_down(),
    }
}

/// The advance's agent routes (`credit.rs`): the device challenge, the anti-Sybil decision, acceptance, and
/// the ledger view. Each needs an agent session. The worker answers JSON, passed through with its status.
async fn credit(api: Arc<Api>, req: Request, op: &'static str) -> Response {
    if let Some(denied) = require_scope(&api, &req, SCOPE_AGENT_SELF).await {
        return denied;
    }
    let Some(sub) = req.ctx.claims.as_ref().map(|c| c.sub.clone()) else {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let trace = trace_of(&req);
    let Some(body) = read_text(req, 4096).await else {
        return error(StatusCode::BAD_REQUEST, "body_too_large");
    };
    let ask = wire::Credit {
        origin: api.origin.clone(),
        agent: sub,
        request: body,
    };
    worker_json(worker_call(&api, op, &ask, &trace).await)
}

/// `GET /billing/<id>`: what is owed, and one form that pays it plus any new prepaid balance.
async fn billing_page(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(id) = req.param("id").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    // Nothing about the page's principal is read until the browser has a session.
    let Some((address, scopes)) = browser_of(&api, &req).await else {
        return refused_page(StatusCode::UNAUTHORIZED);
    };
    let ask = wire::BillingPage {
        billing_id: id,
        address,
        scopes,
    };
    let page = match worker_call(&api, "billing.page", &ask, &trace).await {
        Some((200, body)) => serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default(),
        Some((403, _)) => return refused_page(StatusCode::FORBIDDEN),
        Some((404, _)) => return text(StatusCode::NOT_FOUND, "not found"),
        Some((503, _)) => {
            return text(
                StatusCode::SERVICE_UNAVAILABLE,
                "billing needs the database",
            )
        }
        _ => return worker_down(),
    };
    let currency = escape(page["currency"].as_str().unwrap_or(""));
    let owed = money(page["owed_minor"].as_u64().unwrap_or(0), &currency);
    // Pre-alpha only (`pre_alpha.rs`): the balance, and the grant named as what it is.
    let pre_alpha = match page["pre_alpha_grant"]["granted_minor"].as_u64() {
        Some(granted) => format!(
            "<p>Balance: <strong id=\"balance\">{}</strong></p>\n<p id=\"pre-alpha\">Pre-alpha grant: {} of fake credits are part of this balance. They are not money: never invoiced, never refundable, never paid out.</p>",
            money(page["balance_minor"].as_i64().unwrap_or(0).max(0) as u64, &currency),
            money(granted, &currency),
        ),
        None => String::new(),
    };
    html(
        StatusCode::OK,
        format!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Superfield billing</title>
<style>body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 40rem; margin: 4rem auto; padding: 0 1rem; }}</style>
</head>
<body>
<h1>Pay as you go</h1>
<p>Amount owed: <strong id="owed">{owed}</strong></p>
{pre_alpha}
<p>One payment covers what is owed plus any prepaid balance you add. There is no subscription.</p>
<label>Add prepaid balance ({currency}) <input id="prepaid" type="number" min="0" step="0.01" value="0"></label>
<button id="pay" type="button">Pay</button>
<p id="status"></p>
<script>
document.getElementById("pay").addEventListener("click", async function () {{
  var prepaid = Math.round(parseFloat(document.getElementById("prepaid").value || "0") * 100);
  var res = await fetch(location.pathname + "/checkout", {{
    method: "POST", headers: {{ "Content-Type": "application/json" }},
    body: JSON.stringify({{ prepaid_minor: prepaid }})
  }});
  var body = await res.json();
  if (res.ok) {{ location.assign(body.pay_url); }} else {{ document.getElementById("status").textContent = body.message || body.error; }}
}});
</script>
</body>
</html>
"#
        ),
    )
}

/// `POST /billing/<id>/checkout` with `{"prepaid_minor": n}`: open one payment for the amount owed plus `n`.
async fn billing_checkout(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(id) = req.param("id").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let Some((address, scopes)) = browser_of(&api, &req).await else {
        return error(StatusCode::UNAUTHORIZED, "browser_session_required");
    };
    let Some(body) = read_text(req, 1024).await else {
        return error(StatusCode::BAD_REQUEST, "body_too_large");
    };
    let ask = wire::Checkout {
        origin: api.origin.clone(),
        billing_id: id,
        address,
        scopes,
        request: body,
    };
    let reply = worker_call(&api, "billing.checkout", &ask, &trace).await;
    match reply {
        Some((403, _)) => error(StatusCode::FORBIDDEN, "no_billing_role"),
        other => worker_json(other),
    }
}

/// `POST /v1/payments/notify`: the provider's settlement notice. It is verified, then applied once.
async fn payment_notice(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(body) = read_text(req, 4096).await else {
        return error(StatusCode::BAD_REQUEST, "body_too_large");
    };
    let notice = wire::Settle {
        notice: body.trim().to_string(),
    };
    worker_json(worker_call(&api, "payments.settle", &notice, &trace).await)
}

/// `GET /mock-pay/<session>`: the mock provider's own payment page.
async fn mock_pay_page(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(session) = req.param("session").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let ask = wire::MockSession {
        session_id: session,
    };
    let doc = match worker_call(&api, "mockpay.show", &ask, &trace).await {
        Some((200, body)) => serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default(),
        Some((404, _)) => return text(StatusCode::NOT_FOUND, "not found"),
        _ => return worker_down(),
    };
    let amount = money(
        doc["amount_minor"].as_u64().unwrap_or(0),
        &escape(doc["currency"].as_str().unwrap_or("")),
    );
    html(
        StatusCode::OK,
        format!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>Mock payment</title>
<style>body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 40rem; margin: 4rem auto; padding: 0 1rem; }}</style>
</head>
<body>
<p>Mock payment provider. No money moves.</p>
<p>Pay <strong>{amount}</strong> once.</p>
<button id="pay" type="button">Confirm payment</button>
<p id="status"></p>
<script>
document.getElementById("pay").addEventListener("click", async function () {{
  var res = await fetch(location.pathname, {{ method: "POST" }});
  var body = await res.json();
  document.getElementById("status").textContent = res.ok ? "Paid." : (body.message || body.error);
}});
</script>
</body>
</html>
"#
        ),
    )
}

/// `POST /mock-pay/<session>`: the mock's confirmation step. The mock settles and delivers its notice.
async fn mock_pay_confirm(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(session) = req.param("session").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let ask = wire::MockSession {
        session_id: session,
    };
    worker_json(worker_call(&api, "mockpay.confirm", &ask, &trace).await)
}

// ---- Browser sessions: a browser proves possession of its installation key ----

/// The cookie that carries a browser session.
pub const BROWSER_COOKIE: &str = "sf_browser";
/// How long a browser session lasts. The role is checked again on every request regardless.
const BROWSER_SESSION_SECS: u64 = 900;

/// The browser session on a request: the browser's pairing address and the roles it was granted. `None`
/// without a valid cookie, and for a revoked one or when the revocation store cannot be reached. The worker checks
/// the role again against the database.
pub(crate) async fn browser_of(api: &Api, req: &Request) -> Option<(String, Vec<String>)> {
    let cookies = req.header("cookie")?;
    let token = cookies
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == BROWSER_COOKIE)
        .map(|(_, v)| v.trim().to_string())?;
    let auth = api.authenticator.clone();
    let claims = tokio::task::spawn_blocking(move || auth.authenticate_claims(&token))
        .await
        .ok()?
        .ok()?;
    let address = claims.sub.strip_prefix("browser:")?;
    if !pairing::is_address(address) {
        return None;
    }
    let scopes = claims
        .scopes
        .iter()
        .filter(|s| s.starts_with("billing:"))
        .cloned()
        .collect();
    Some((address.to_string(), scopes))
}

/// `POST /v1/browser-sessions/challenges` with `{"public_key": ".."}`, the browser's installation key.
async fn browser_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let body: KeyBody = match json_body(req, "public_key_required").await {
        Ok(b) => b,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let body = wire::KeyChallenge {
        origin: api.origin.clone(),
        public_key: body.public_key,
    };
    match worker_call(&api, "browser.challenge", &body, &trace).await {
        Some((201, reply)) => {
            let Some(c) = self::reply::<wire::Challenge>(&reply) else {
                return worker_down();
            };
            json(
                StatusCode::CREATED,
                &serde_json::json!({
                    "challenge_id": c.id,
                    "expires_at": c.expires_at,
                    "message": c.message,
                    "signature": {
                        "algorithm": "ES256",
                        "encoding": "64-byte r || s, low S, base64url",
                        "covers": "the decoded message, with no domain prefix",
                    },
                }),
            )
        }
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_pairing_address"),
        Some((410, _)) => error(StatusCode::GONE, "pairing_address_revoked"),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/browser-sessions` with `{"challenge_id", "public_key", "signature"}`. A browser that holds a
/// role gets a short-lived session cookie naming its key and that role.
async fn browser_session(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let proof = match challenge_proof(req).await {
        Ok(p) => p,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let reply = worker_call(&api, "browser.submit", &proof, &trace).await;
    let (address, tenant) = match reply {
        Some((200, r)) => match self::reply::<wire::BrowserRole>(&r) {
            Some(role) => (role.pairing_address, role.tenant_id),
            None => return worker_down(),
        },
        Some((403, _)) => return error(StatusCode::FORBIDDEN, "no_role"),
        Some((401, _)) => return error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => return error(StatusCode::GONE, "expired"),
        Some((400, _)) => return error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => return error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => return worker_down(),
    };
    let now = issue_secs();
    let sub = format!("browser:{address}");
    let role = format!("billing:{tenant}");
    let roles = [role.as_str()];
    let issue = IssueRequest::new(TokenKind::User, &sub, BROWSER_SESSION_SECS, now).scopes(&roles);
    let Ok((token, claims)) = api.issuer.issue(&issue) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "session_unavailable");
    };
    let secure = if api.origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let mut res = json(
        StatusCode::CREATED,
        &serde_json::json!({ "roles": claims.scopes, "expires_at": claims.exp }),
    );
    if let Ok(v) = header::HeaderValue::from_str(&format!(
        "{BROWSER_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={BROWSER_SESSION_SECS}{secure}"
    )) {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

/// The billing page without a role: no amount, no principal. Its script proves possession of this
/// browser's installation key, which the bootstrap page keeps in IndexedDB, and reloads once it holds a
/// session. WebCrypto does not normalize S, so the script does before it submits.
fn refused_page(status: StatusCode) -> Response {
    let line = if status == StatusCode::FORBIDDEN {
        "This browser does not hold the billing role for this page. Open it in the browser you paired with."
    } else {
        "Checking that this is the browser you paired with."
    };
    let auto = status == StatusCode::UNAUTHORIZED;
    proof_page(
        status,
        &ProofPage {
            title: "Superfield billing",
            line,
            button: "\n<button id=\"prove\" type=\"button\">Prove this browser</button>",
            refused: "This browser cannot open this billing page. Open it in the browser you paired with.",
            no_role: "This browser does not hold the billing role. Open this page in the browser you paired with.",
            listen: "\n  document.getElementById(\"prove\").addEventListener(\"click\", function () { prove().catch(function (e) { document.getElementById(\"status\").textContent = e.message; }); });",
            auto,
            reconnect: false,
        },
    )
}

// Plan: platform-forge-project-reader-role (forge plan §4.8; owner decision 6)
// Intent: a person who opens a forge page proves which paired browser this is, and does nothing else.
// Approach: the billing page's proof, with no button: the script proves the installation key by itself and reloads.
// Status: implemented, compile only, untested. It is served in place of a forge page and is not one. The session it
//         makes is the one the billing page uses. The project reader role is checked on each request.
/// The answer to a forge page opened with no live browser session (401) or by a browser that is no reader of the
/// project (403). Owner decision 19 (23 December 2026): it is never a dead end. A browser that cannot read the page
/// is shown its own pairing URL, a copy button and one prompt for the agent. The URL is the fingerprint of the key
/// this browser already holds, so the page reveals nothing and weakens no proof.
pub(crate) fn forge_proof_page(status: StatusCode) -> Response {
    let auto = status == StatusCode::UNAUTHORIZED;
    let refused = "This browser is not connected to an organization that can read this project.";
    proof_page(
        status,
        &ProofPage {
            title: "Superfield",
            line: if auto {
                "Checking which organization this browser is connected to."
            } else {
                refused
            },
            button: "",
            refused,
            no_role: refused,
            listen: "",
            auto,
            reconnect: true,
        },
    )
}

/// The words and the controls of one proof page. Every field is text of this file and is not escaped.
struct ProofPage {
    title: &'static str,
    line: &'static str,
    button: &'static str,
    /// Shown when the browser gets no challenge.
    refused: &'static str,
    /// Shown when its proof makes no session.
    no_role: &'static str,
    listen: &'static str,
    /// Prove at once, without a click.
    auto: bool,
    /// When the browser may not read the page, show its own pairing URL and the prompt for the agent.
    reconnect: bool,
}

/// A page whose script proves this browser's installation key and reloads once it holds a session.
fn proof_page(status: StatusCode, page: &ProofPage) -> Response {
    let ProofPage {
        title,
        line,
        button,
        refused,
        no_role,
        listen,
        auto,
        reconnect,
    } = page;
    // The prompt the pairing page shows, with the URL left open for the script. It has no quote and no backslash.
    let prompt = pairing::prompt("__URL__");
    html(
        status,
        format!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>{title}</title>
<style>body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 40rem; margin: 4rem auto; padding: 0 1rem; }}</style>
</head>
<body>
<p id="status">{line}</p>{button}
<script>
(function () {{
  var N = BigInt("0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
  function b64url(buf) {{
    var s = "", b = new Uint8Array(buf);
    for (var i = 0; i < b.length; i++) s += String.fromCharCode(b[i]);
    return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }}
  function unb64url(t) {{
    var s = atob(t.replace(/-/g, "+").replace(/_/g, "/")), b = new Uint8Array(s.length);
    for (var i = 0; i < s.length; i++) b[i] = s.charCodeAt(i);
    return b;
  }}
  function lowS(sig) {{
    var b = new Uint8Array(sig), s = 0n;
    for (var i = 32; i < 64; i++) s = (s << 8n) | BigInt(b[i]);
    if (s > N / 2n) {{
      s = N - s;
      for (var j = 63; j >= 32; j--) {{ b[j] = Number(s & 0xffn); s >>= 8n; }}
    }}
    return b;
  }}
  function key() {{
    return new Promise(function (ok, fail) {{
      var r = indexedDB.open("superfield", 1);
      r.onupgradeneeded = function () {{ r.result.createObjectStore("installation"); }};
      r.onerror = function () {{ fail(r.error); }};
      r.onsuccess = function () {{
        var t = r.result.transaction("installation", "readonly"), g = t.objectStore("installation").get("key");
        g.onsuccess = function () {{ ok(g.result); }};
        g.onerror = function () {{ fail(g.error); }};
      }};
    }});
  }}
  async function post(path, body) {{
    return fetch(path, {{ method: "POST", credentials: "same-origin",
      headers: {{ "Content-Type": "application/json" }}, body: JSON.stringify(body) }});
  }}
  async function prove() {{
    var status = document.getElementById("status");
    var pair = await key();
    if (!pair) {{ return offer(null, "This browser has no Superfield key yet."); }}
    var publicKey = b64url(await crypto.subtle.exportKey("raw", pair.publicKey));
    var c = await post("/v1/browser-sessions/challenges", {{ public_key: publicKey }});
    if (!c.ok) {{ return offer(publicKey, "{refused}"); }}
    c = await c.json();
    var sig = await crypto.subtle.sign({{ name: "ECDSA", hash: "SHA-256" }}, pair.privateKey, unb64url(c.message));
    var s = await post("/v1/browser-sessions", {{ challenge_id: c.challenge_id, public_key: publicKey, signature: b64url(lowS(sig)) }});
    if (s.ok) {{ location.reload(); }} else {{ return offer(publicKey, "{no_role}"); }}
  }}
  function add(tag, text) {{
    var e = document.createElement(tag);
    e.textContent = text;
    document.body.appendChild(e);
    return e;
  }}
  function home(text) {{
    var a = add("p", "").appendChild(document.createElement("a"));
    a.href = "/"; a.textContent = text;
  }}
  // This browser may not read the page. Show the way on: its own pairing URL and one prompt for the agent.
  async function offer(publicKey, why) {{
    document.getElementById("status").textContent = why;
    if (!{reconnect}) return;
    if (!publicKey) {{ home("Get this browser's pairing URL, then hand it to your agent."); return; }}
    var r = await fetch("/v1/pairings", {{ method: "POST", headers: {{ "Content-Type": "application/json", "Accept": "application/json" }}, body: JSON.stringify({{ public_key: publicKey }}) }});
    if (r.status === 410) {{
      add("p", "This browser's pairing address was revoked or has expired. Its organization is untouched.");
      home("Get a new pairing URL for this browser, then hand it to your agent.");
      return;
    }}
    if (!r.ok) {{ add("p", "Pairing is unavailable right now (" + r.status + "). Reload this page in a moment."); return; }}
    var url = (await r.json()).pairing_url;
    add("p", "Hand this URL to your agent to connect it. An agent that holds your organization's agent key or recovery key connects this browser to it. This is this browser's own pairing URL:");
    add("p", "").appendChild(document.createElement("code")).textContent = url;
    var t = add("textarea", "");
    t.readOnly = true; t.style.cssText = "width:100%;min-height:8rem;font:14px/1.4 ui-monospace,monospace";
    t.value = "{prompt}".replace("__URL__", url) + " When this browser is connected, I will reload " + location.href;
    add("button", "Copy").addEventListener("click", function () {{
      t.select();
      if (navigator.clipboard) {{ navigator.clipboard.writeText(t.value); }} else {{ document.execCommand("copy"); }}
    }});
    add("p", "If this browser is already connected to another organization, its address cannot move. Open this page in the browser you paired with, or in a new browser profile or private window, and hand that URL to your agent.");
    add("p", "Then reload this page.");
  }}
  async function own() {{
    var pair = await key();
    return offer(pair ? b64url(await crypto.subtle.exportKey("raw", pair.publicKey)) : null, "{refused}");
  }}{listen}
  var fail = function (e) {{ document.getElementById("status").textContent = e.message; }};
  if ({auto}) {{ prove().catch(fail); }} else if ({reconnect}) {{ own().catch(fail); }}
}})();
</script>
</body>
</html>
"#
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_requires_exact_value() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abcd", "abc"));
        assert!(!token_matches("abd", "abc"));
        assert!(!token_matches("", "abc"));
    }

    /// The grants a claim or an enrollment records are exactly the scopes the session carries.
    #[test]
    fn recorded_member_grants_are_the_session_scopes() {
        assert_eq!(wire::MEMBER_GRANTS, SESSION_SCOPES);
    }
}

#[cfg(test)]
mod origin_tests {
    use super::check_public_origin;

    #[test]
    fn a_public_origin_that_origin_check_refuses_is_refused_at_start_naming_the_variable() {
        for bad in [
            "http://host/path",
            "https://user@host",
            "https://",
            "http://a b",
        ] {
            let err = check_public_origin(bad).unwrap_err();
            assert!(err.contains("PLATFORM_PUBLIC_ORIGIN"), "{bad}: {err}");
        }
        for good in ["http://127.0.0.1:8080", "https://app.example.test"] {
            assert!(check_public_origin(good).is_ok(), "{good}");
        }
    }
}
