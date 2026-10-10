//! The API edge on melt-http. It checks the token, validates the path, and forwards to the Git
//! worker over melt-quic. It never touches a repository directory or runs a process.
//!
//! The edge checks scopes only. It passes the verified principal to the worker with every repository
//! call, and the worker decides which tenant's repositories that principal reaches.

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{channel::Channel, BodyExt, Limited};
use melt_auth::token::{IssueRequest, Issuer, TokenKind, Verifier};
use melt_http::{
    bearer_auth, full, header, text, BoxError, Method, Middleware, Next, Request, Response, Router,
    StatusCode,
};
use melt_quic::{read_status, Client, Connection, OutCall, TraceContext};
use tokio::sync::Mutex;

use crate::discovery;
use crate::pairing;
use crate::release::{self, Release};
use crate::wire::{clean_line, read_head, valid_component};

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
    async fn start(&self, op: &str, trace: &TraceContext) -> Result<OutCall, melt_quic::Error> {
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
const ALLOWED_SCOPES: [&str; 3] = [SCOPE_REPO_CREATE, SCOPE_GIT_READ, SCOPE_GIT_WRITE];
const DEFAULT_TOKEN_SECS: u64 = 3600;

pub struct Api {
    pub link: Link,
    /// Signs the tokens `POST /v1/tokens` mints.
    pub issuer: Arc<Issuer>,
    /// The public origin pairing URLs are built on, such as `https://app.superfield.co`. No trailing slash.
    pub origin: String,
    /// The signed CLI release from `PLATFORM_CLI_RELEASE_DIR`, already verified. `None` serves 404.
    pub release: Option<Arc<Release>>,
    /// Checks the browser-session cookie the billing page needs. The same key signs every token.
    pub verifier: Arc<Verifier>,
}

fn token_matches(candidate: &str, token: &str) -> bool {
    // Both inputs are secret-sized. Compare every byte before deciding.
    let mut difference = candidate.len() ^ token.len();
    for (a, b) in candidate.bytes().zip(token.bytes()) {
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

fn authorized(req: &Request, token: &str) -> bool {
    req.header("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|candidate| token_matches(candidate, token))
}

/// Authentication for the whole edge.
///
/// - `/health`, the discovery document at `/.well-known/superfield-agent.json`, the bootstrap page at `/`,
///   `POST /v1/pairings`, and a pairing page at `/<address>` are open. None of them carries a credential.
/// - `/v1/tokens` takes the bootstrap token and nothing else. That token can mint credentials and can do no
///   other thing: it cannot create a repository or touch Git.
/// - Everything else needs a `melt-auth` ES256 token that has not expired. The handler then checks its scope.
pub fn auth_layer(bootstrap: &str, verifier: Arc<Verifier>) -> Middleware {
    let bootstrap = bootstrap.to_string();
    let tokens = bearer_auth(verifier, None);
    Arc::new(move |req: Request, next: Next| match req.path() {
        path if is_open(path) => next.run(req),
        "/v1/tokens" => {
            if authorized(&req, &bootstrap) {
                next.run(req)
            } else {
                Box::pin(async { text(StatusCode::UNAUTHORIZED, "unauthorized") })
            }
        }
        _ => tokens(req, next),
    })
}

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
            | "/v1/payments/notify"
            | "/v1/browser-sessions/challenges"
            | "/v1/browser-sessions"
            | discovery::PATH
            | release::STABLE_PATH
            | release::SIGNATURE_PATH
            | release::KEY_PATH
    ) || path.strip_prefix('/').is_some_and(pairing::is_address)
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
fn require_scope(req: &Request, scope: &str) -> Option<Response> {
    let held = req
        .ctx
        .claims
        .as_ref()
        .is_some_and(|c| c.scopes.iter().any(|s| s == scope || s == "*"));
    (!held).then(|| text(StatusCode::FORBIDDEN, "forbidden"))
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

pub fn router(api: Arc<Api>) -> Router {
    let (a, b, c, d) = (api.clone(), api.clone(), api.clone(), api.clone());
    let (e, f, g, h) = (api.clone(), api.clone(), api.clone(), api.clone());
    let (i, j, k, l) = (api.clone(), api.clone(), api.clone(), api);
    let release = l.release.clone();
    let (m, n) = (l.clone(), l.clone());
    let (p1, p2, p3, p4, p5) = (l.clone(), l.clone(), l.clone(), l.clone(), l.clone());
    let (b1, b2) = (l.clone(), l.clone());
    let (q1, q2) = (l.clone(), l);
    let (r1, r2, r3, r4) = (release.clone(), release.clone(), release.clone(), release);
    // The router takes the first match, so `/:address` comes after every fixed one-segment path.
    Router::new()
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
        .post("/v1/browser-sessions/challenges", move |req| {
            browser_challenge(b1.clone(), req)
        })
        .post("/v1/browser-sessions", move |req| {
            browser_session(b2.clone(), req)
        })
        .get("/billing/:id", move |req| billing_page(p1.clone(), req))
        .post("/billing/:id/checkout", move |req| {
            billing_checkout(p2.clone(), req)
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
        .get("/:address", move |req| pairing_page(f.clone(), req))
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

fn expired(req: &Request) -> Response {
    if wants_json(req) {
        json(
            StatusCode::GONE,
            &serde_json::json!({
                "error": "pairing_address_expired",
                "message": "This pairing address has expired. Open the Superfield home page again to get a new one.",
            }),
        )
    } else {
        html(
            StatusCode::GONE,
            "<!doctype html><title>Superfield</title><p>This pairing address has expired. Open the home page again to get a new one.</p>".into(),
        )
    }
}

fn revoked(req: &Request) -> Response {
    if wants_json(req) {
        json(
            StatusCode::GONE,
            &serde_json::json!({
                "error": "pairing_address_revoked",
                "message": "This pairing address was revoked by a recovery. Open the Superfield home page again to get a new one.",
            }),
        )
    } else {
        html(
            StatusCode::GONE,
            "<!doctype html><title>Superfield</title><p>This pairing address was revoked by a recovery. Open the home page again to get a new one.</p>".into(),
        )
    }
}

/// One call to any worker op. Returns its status and body.
async fn worker_call(
    api: &Api,
    op: &str,
    body: &str,
    trace: &TraceContext,
) -> Option<(u16, String)> {
    let mut call = api.link.start(op, trace).await.ok()?;
    call.request().write_all(body.as_bytes()).await.ok()?;
    call.finish_request().ok()?;
    let status = call.status().await.ok()?;
    let reply = call.response().read_to_end(4096).await.ok()?;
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

async fn json_body(req: Request) -> Option<serde_json::Value> {
    let collected = Limited::new(req.body, 4096).collect().await.ok()?;
    serde_json::from_slice(&collected.to_bytes()).ok()
}

fn field<'a>(doc: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    doc.get(name)?.as_str().filter(|v| !v.contains('\n'))
}

fn error(status: StatusCode, code: &str) -> Response {
    json(status, &serde_json::json!({ "error": code }))
}

fn worker_down() -> Response {
    error(StatusCode::BAD_GATEWAY, "worker_unavailable")
}

/// What a signer needs: the challenge bytes and the prefix its signature covers.
fn challenge_reply(id_name: &str, reply: &str) -> Response {
    let mut parts = reply.split('\n');
    let (Some(id), Some(exp), Some(message)) = (parts.next(), parts.next(), parts.next()) else {
        return worker_down();
    };
    json(
        StatusCode::CREATED,
        &serde_json::json!({
            id_name: id,
            "expires_at": exp.parse::<u64>().unwrap_or(0),
            "message": message,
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
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let issue =
        IssueRequest::new(TokenKind::Agent, agent_id, SESSION_SECS, now).scopes(&SESSION_SCOPES);
    match api.issuer.issue(&issue) {
        Ok((token, claims)) => json(
            status,
            &serde_json::json!({
                "principal": { "agent_id": agent_id },
                "session": { "token": token, "expires_at": claims.exp, "scopes": claims.scopes },
            }),
        ),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "session_unavailable"),
    }
}

/// `POST /v1/claims/challenges` with `{"pairing_address": "..", "public_key": ".."}`.
async fn claim_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let (Some(address), Some(key)) = (field(&doc, "pairing_address"), field(&doc, "public_key"))
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "pairing_address_and_public_key_required",
        );
    };
    let body = format!("{}\n{address}\n{key}", api.origin);
    match worker_call(&api, "claim.challenge", &body, &trace).await {
        Some((201, reply)) => challenge_reply("claim_id", &reply),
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

/// `POST /v1/claims` with `{"claim_id": "..", "public_key": "..", "signature": ".."}`. The first valid claim
/// binds the address and gets a session. A repeat names the principal and gets no credential.
async fn claim_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let (Some(id), Some(key), Some(sig)) = (
        field(&doc, "claim_id"),
        field(&doc, "public_key"),
        field(&doc, "signature"),
    ) else {
        return error(
            StatusCode::BAD_REQUEST,
            "claim_id_public_key_and_signature_required",
        );
    };
    match worker_call(&api, "claim.submit", &format!("{id}\n{key}\n{sig}"), &trace).await {
        Some((201, agent)) => issue_session(&api, &agent, StatusCode::CREATED),
        Some((409, reply)) if reply.starts_with("replay") => {
            let agent = reply.split_once('\n').map(|(_, a)| a);
            json(
                StatusCode::CONFLICT,
                &serde_json::json!({ "error": "claim_already_completed", "agent_id": agent }),
            )
        }
        Some((409, _)) => error(StatusCode::CONFLICT, "conflicting_key"),
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => error(StatusCode::GONE, "expired"),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/sessions/challenges` with `{"public_key": ".."}`, for an agent that has claimed before.
async fn session_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let Some(key) = field(&doc, "public_key") else {
        return error(StatusCode::BAD_REQUEST, "public_key_required");
    };
    match worker_call(
        &api,
        "session.challenge",
        &format!("{}\n{key}", api.origin),
        &trace,
    )
    .await
    {
        Some((201, reply)) => challenge_reply("challenge_id", &reply),
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_agent"),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/sessions` with `{"challenge_id": "..", "public_key": "..", "signature": ".."}`.
async fn session_submit(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let (Some(id), Some(key), Some(sig)) = (
        field(&doc, "challenge_id"),
        field(&doc, "public_key"),
        field(&doc, "signature"),
    ) else {
        return error(
            StatusCode::BAD_REQUEST,
            "challenge_id_public_key_and_signature_required",
        );
    };
    match worker_call(
        &api,
        "session.submit",
        &format!("{id}\n{key}\n{sig}"),
        &trace,
    )
    .await
    {
        Some((200, agent)) => issue_session(&api, &agent, StatusCode::CREATED),
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => error(StatusCode::GONE, "expired"),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `POST /v1/recoveries/challenges` with `{"public_key": "..", "pairing_address": ".."}`. The key must be an
/// enrolled agent's, and the address a live, unclaimed one from a new browser.
async fn recovery_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let (Some(address), Some(key)) = (field(&doc, "pairing_address"), field(&doc, "public_key"))
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "pairing_address_and_public_key_required",
        );
    };
    let body = format!("{}\n{address}\n{key}", api.origin);
    match worker_call(&api, "recovery.challenge", &body, &trace).await {
        Some((201, reply)) => challenge_reply("challenge_id", &reply),
        Some((404, reply)) if reply == "agent" => error(StatusCode::NOT_FOUND, "unknown_agent"),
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
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let (Some(id), Some(key), Some(sig)) = (
        field(&doc, "challenge_id"),
        field(&doc, "public_key"),
        field(&doc, "signature"),
    ) else {
        return error(
            StatusCode::BAD_REQUEST,
            "challenge_id_public_key_and_signature_required",
        );
    };
    let outcome = |reply: &str| {
        let p: Vec<&str> = reply.split('\n').collect();
        match p.as_slice() {
            [agent, new, old] => Some(serde_json::json!({
                "principal": { "agent_id": agent },
                "pairing_address": new,
                "revoked_address": old,
            })),
            _ => None,
        }
    };
    match worker_call(
        &api,
        "recovery.submit",
        &format!("{id}\n{key}\n{sig}"),
        &trace,
    )
    .await
    {
        Some((200, reply)) => match outcome(&reply) {
            Some(doc) => json(StatusCode::OK, &doc),
            None => worker_down(),
        },
        Some((409, reply)) if reply.starts_with("replay") => {
            let mut doc = reply
                .split_once('\n')
                .and_then(|(_, rest)| outcome(rest))
                .unwrap_or_else(|| serde_json::json!({}));
            doc["error"] = "recovery_already_completed".into();
            json(StatusCode::CONFLICT, &doc)
        }
        Some((409, _)) => error(StatusCode::CONFLICT, "pairing_address_claimed"),
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_agent"),
        Some((401, _)) => error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => error(StatusCode::GONE, "expired"),
        Some((400, _)) => error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => worker_down(),
    }
}

/// `GET /v1/me`: the principal behind an agent session.
async fn me(api: Arc<Api>, req: Request) -> Response {
    if let Some(denied) = require_scope(&req, SCOPE_AGENT_SELF) {
        return denied;
    }
    let Some(sub) = req.ctx.claims.as_ref().map(|c| c.sub.clone()) else {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    match worker_call(&api, "agent.get", &sub, &trace_of(&req)).await {
        Some((200, reply)) => {
            let p: Vec<&str> = reply.split('\n').collect();
            let [id, address, key, created, tenant] = p.as_slice() else {
                return worker_down();
            };
            json(
                StatusCode::OK,
                &serde_json::json!({
                    "agent_id": id,
                    "pairing_address": address,
                    "public_key": key,
                    "claimed_at": created,
                    "tenant_id": (!tenant.is_empty()).then_some(tenant),
                }),
            )
        }
        Some((404, _)) => error(StatusCode::NOT_FOUND, "unknown_agent"),
        _ => worker_down(),
    }
}

/// The third line of a pairing answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flag {
    /// A live address on a server that takes claims.
    Claims,
    /// A refused address that a recovery revoked.
    Revoked,
    None,
}

/// One call to a pairing op on the worker. Returns its status, address, expiry, and flag.
async fn pairing_call(
    api: &Api,
    op: &str,
    body: &str,
    trace: &TraceContext,
) -> Option<(u16, String, u64, Flag)> {
    let mut call = api.link.start(op, trace).await.ok()?;
    call.request().write_all(body.as_bytes()).await.ok()?;
    call.finish_request().ok()?;
    let status = call.status().await.ok()?;
    let reply = call.response().read_to_end(1024).await.ok()?;
    // A refusal carries no address. Only a live answer must parse.
    let reply = String::from_utf8(reply).unwrap_or_default();
    let mut lines = reply.split('\n');
    let address = lines.next().unwrap_or("").to_string();
    let expires_at = lines.next().and_then(|t| t.parse::<u64>().ok());
    let flag = match lines.next() {
        Some("claims") => Flag::Claims,
        Some("revoked") => Flag::Revoked,
        _ => Flag::None,
    };
    match (status, expires_at) {
        (200 | 201, None) => None,
        (_, Some(t)) => Some((status, address, t, flag)),
        (_, None) => Some((status, String::new(), 0, flag)),
    }
}

/// `POST /v1/pairings` with `{"public_key": "<base64url SEC1 P-256 point>"}`. Answers the pairing URL. The same
/// key always gets the same address; an expired one answers 410 and the browser makes a new key.
async fn register_pairing(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Ok(collected) = Limited::new(req.body, 1024).collect().await else {
        return text(StatusCode::BAD_REQUEST, "bad body");
    };
    let body = String::from_utf8_lossy(&collected.to_bytes()).into_owned();
    let Some(key) = json_field(&body, "public_key") else {
        return text(StatusCode::BAD_REQUEST, "public_key is required");
    };
    match pairing_call(&api, "pairing.register", &key, &trace).await {
        Some((code @ (200 | 201), address, expires_at, _)) => json(
            StatusCode::from_u16(code).unwrap_or(StatusCode::OK),
            &serde_json::json!({
                "address": address,
                "pairing_url": format!("{}/{address}", api.origin),
                "expires_at": expires_at,
            }),
        ),
        Some((410, _, _, Flag::Revoked)) => json(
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
    match pairing_call(&api, "pairing.lookup", &address, &trace_of(&req)).await {
        Some((200, address, expires_at, flag)) => {
            let claims = flag == Flag::Claims;
            let url = format!("{}/{address}", api.origin);
            let doc = pairing::discovery_for(
                &api.origin,
                &address,
                expires_at,
                claims,
                api.release.as_deref(),
            );
            let mut res = if wants_json(&req) {
                json(StatusCode::OK, &doc)
            } else {
                html(StatusCode::OK, pairing::pairing_page(&url, &doc))
            };
            res.headers_mut().insert(
                header::LINK,
                header::HeaderValue::from_static(
                    "</.well-known/superfield-agent.json>; rel=\"describedby\"; type=\"application/json\"",
                ),
            );
            res
        }
        Some((410, _, _, Flag::Revoked)) => revoked(&req),
        Some((410, ..)) => expired(&req),
        Some((404, ..)) => text(StatusCode::NOT_FOUND, "not found"),
        _ => text(StatusCode::BAD_GATEWAY, "pairing unavailable"),
    }
}

/// Pull a quoted string field out of the small `{"owner":"..","name":".."}` body. Values are
/// validated as path components afterwards, so escapes are not supported and are refused.
fn json_field(body: &str, field: &str) -> Option<String> {
    let key = format!("\"{field}\"");
    let after = &body[body.find(&key)? + key.len()..];
    let after = after.trim_start().strip_prefix(':')?.trim_start();
    let value = after.strip_prefix('"')?;
    let end = value.find('"')?;
    let value = &value[..end];
    (!value.contains('\\')).then(|| value.to_string())
}

/// `POST /v1/tokens` with `{"sub": "agent-1", "scopes": ["git:read"], "ttl_secs": 3600}`. Only the bootstrap token
/// reaches this. It mints an agent token, capped by `melt-auth` at 24 hours.
async fn mint_token(api: Arc<Api>, req: Request) -> Response {
    let Ok(collected) = Limited::new(req.body, 4096).collect().await else {
        return text(StatusCode::BAD_REQUEST, "bad body");
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&collected.to_bytes()) else {
        return text(StatusCode::BAD_REQUEST, "the body must be JSON");
    };
    let Some(sub) = doc
        .get("sub")
        .and_then(|v| v.as_str())
        .filter(|s| valid_component(s))
    else {
        return text(
            StatusCode::BAD_REQUEST,
            "sub must be 1 to 64 safe characters",
        );
    };
    let Some(scopes) = doc.get("scopes").and_then(|v| v.as_array()).and_then(|a| {
        a.iter()
            .map(|s| s.as_str().filter(|s| ALLOWED_SCOPES.contains(s)))
            .collect::<Option<Vec<&str>>>()
    }) else {
        return text(
            StatusCode::BAD_REQUEST,
            "scopes must be a list of repo:create, git:read, git:write",
        );
    };
    if scopes.is_empty() {
        return text(StatusCode::BAD_REQUEST, "a token needs at least one scope");
    }
    let ttl = match doc.get("ttl_secs") {
        None => DEFAULT_TOKEN_SECS,
        Some(v) => match v.as_u64() {
            Some(t) => t,
            None => return text(StatusCode::BAD_REQUEST, "ttl_secs must be a whole number"),
        },
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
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
    if let Some(denied) = require_scope(&req, SCOPE_REPO_CREATE) {
        return denied;
    }
    let Some(principal) = principal_of(&req) else {
        return text(StatusCode::FORBIDDEN, "forbidden");
    };
    let trace = trace_of(&req);
    let Ok(collected) = Limited::new(req.body, 4096).collect().await else {
        return text(StatusCode::BAD_REQUEST, "bad body");
    };
    let body = String::from_utf8_lossy(&collected.to_bytes()).into_owned();
    let Some(name) = json_field(&body, "name") else {
        return text(StatusCode::BAD_REQUEST, "name is required");
    };
    let owner = json_field(&body, "owner").unwrap_or_default();
    if !valid_component(&name) || !(owner.is_empty() || valid_component(&owner)) {
        return text(StatusCode::BAD_REQUEST, "invalid owner or name");
    }
    let payload = format!("{principal}\n{owner}\n{name}");
    match worker_call(&api, "repo.create", &payload, &trace).await {
        Some((201, owner)) if valid_component(&owner) => json(
            StatusCode::CREATED,
            &serde_json::json!({
                "owner": owner,
                "name": name,
                "git_path": format!("/git/{owner}/{name}.git"),
            }),
        ),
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
    if let Some(denied) = require_scope(&req, scope) {
        return denied;
    }
    let Some(principal) = principal_of(&req) else {
        return text(StatusCode::FORBIDDEN, "forbidden");
    };
    let (owner, name) = (
        req.param("owner").unwrap_or("").to_string(),
        req.param("name").unwrap_or("").to_string(),
    );
    if !valid_component(&owner) || !valid_component(&name) {
        return error(StatusCode::NOT_FOUND, "not_found");
    }
    let trace = trace_of(&req);
    let (op, payload) = if protect {
        let Some(doc) = json_body(req).await else {
            return error(StatusCode::BAD_REQUEST, "bad_body");
        };
        let Some(wanted) = field(&doc, "ref") else {
            return error(StatusCode::BAD_REQUEST, "ref_required");
        };
        if !wanted.starts_with("refs/") || wanted.len() > 255 || !clean_line(wanted) {
            return error(StatusCode::BAD_REQUEST, "invalid_ref");
        }
        (
            "refs.protect",
            format!("{principal}\n{owner}\n{name}\n{wanted}"),
        )
    } else {
        ("refs.list", format!("{principal}\n{owner}\n{name}"))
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
    let body = reply.map(|(_, b)| b).unwrap_or_default();
    let mut refs = body.lines().map(str::to_string);
    let default_ref = refs.next().unwrap_or_default();
    let named_refs: Vec<String> = refs.collect();
    json(
        status,
        &serde_json::json!({
            "owner": owner,
            "name": name,
            "default_ref": default_ref,
            "named_refs": named_refs,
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
    if let Some(denied) = require_scope(&req, git_scope(req.method(), &path, &query)) {
        return denied;
    }
    let Some(principal) = principal_of(&req) else {
        return text(StatusCode::FORBIDDEN, "forbidden");
    };
    let content_type = req.header("content-type").unwrap_or("").to_string();
    let length = req.header("content-length").unwrap_or("").to_string();
    let method = req.method().to_string();
    let fields = [&query, &content_type, &length];
    if fields.iter().any(|f| !clean_line(f) || f.contains('\t')) {
        return text(StatusCode::BAD_REQUEST, "bad request");
    }
    let trace = trace_of(&req);
    let Ok(call) = api.link.start("git.backend", &trace).await else {
        return text(StatusCode::BAD_GATEWAY, "worker unavailable");
    };
    let (mut send, mut recv) = call.into_streams();
    let head = format!("{method}\t/{path}\t{query}\t{content_type}\t{length}\t{principal}\n\n");
    let mut body = req.body;
    // The request streams to the worker while the response streams back.
    tokio::spawn(async move {
        if send.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        let mut total = 0usize;
        while let Some(Ok(frame)) = body.frame().await {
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
    for line in headers.lines() {
        if let Some((name, value)) = line.split_once(": ") {
            if let (Ok(n), Ok(v)) = (
                header::HeaderName::from_bytes(name.as_bytes()),
                header::HeaderValue::from_str(value),
            ) {
                res.headers_mut().insert(n, v);
            }
        }
    }
    res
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
                Err(_) if code == 404 => error(status, "unknown"),
                Err(_) if code == 503 => error(status, "payments_unavailable"),
                Err(_) => json(
                    status,
                    &serde_json::json!({ "error": "refused", "message": body }),
                ),
            }
        }
        None => worker_down(),
    }
}

/// `GET /billing/<id>`: what is owed, and one form that pays it plus any new prepaid balance.
async fn billing_page(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(id) = req.param("id").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    // Nothing about the page's principal is read until the browser has a session.
    let Some((address, scopes)) = browser_of(&api, &req) else {
        return refused_page(StatusCode::UNAUTHORIZED);
    };
    let page = match worker_call(
        &api,
        "billing.page",
        &format!("{id}\n{address}\n{scopes}"),
        &trace,
    )
    .await
    {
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
    let Some((address, scopes)) = browser_of(&api, &req) else {
        return error(StatusCode::UNAUTHORIZED, "browser_session_required");
    };
    let Some(body) = read_text(req, 1024).await else {
        return error(StatusCode::BAD_REQUEST, "body_too_large");
    };
    let body = body.replace('\n', " ");
    let reply = worker_call(
        &api,
        "billing.checkout",
        &format!("{}\n{id}\n{address}\n{scopes}\n{body}", api.origin),
        &trace,
    )
    .await;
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
    worker_json(worker_call(&api, "payments.settle", body.trim(), &trace).await)
}

/// `GET /mock-pay/<session>`: the mock provider's own payment page.
async fn mock_pay_page(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(session) = req.param("session").map(str::to_string) else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let doc = match worker_call(&api, "mockpay.show", &session, &trace).await {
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
    worker_json(worker_call(&api, "mockpay.confirm", &session, &trace).await)
}

// ---- Browser sessions: a browser proves possession of its installation key ----

/// The cookie that carries a browser session.
pub const BROWSER_COOKIE: &str = "sf_browser";
/// How long a browser session lasts. The role is checked again on every request regardless.
const BROWSER_SESSION_SECS: u64 = 900;

/// The browser session on a request: the browser's pairing address and the roles it was granted, comma
/// separated. `None` without a valid cookie. The worker checks the role again against the database.
fn browser_of(api: &Api, req: &Request) -> Option<(String, String)> {
    let cookies = req.header("cookie")?;
    let token = cookies
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == BROWSER_COOKIE)
        .map(|(_, v)| v.trim())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let claims = api.verifier.verify(token, now).ok()?;
    let address = claims.sub.strip_prefix("browser:")?;
    if !pairing::is_address(address) {
        return None;
    }
    let scopes: Vec<&str> = claims
        .scopes
        .iter()
        .map(String::as_str)
        .filter(|s| s.starts_with("billing:") && !s.contains([',', '\n']))
        .collect();
    Some((address.to_string(), scopes.join(",")))
}

/// `POST /v1/browser-sessions/challenges` with `{"public_key": ".."}`, the browser's installation key.
async fn browser_challenge(api: Arc<Api>, req: Request) -> Response {
    let trace = trace_of(&req);
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let Some(key) = field(&doc, "public_key") else {
        return error(StatusCode::BAD_REQUEST, "public_key_required");
    };
    let body = format!("{}\n{key}", api.origin);
    match worker_call(&api, "browser.challenge", &body, &trace).await {
        Some((201, reply)) => {
            let mut parts = reply.split('\n');
            let (Some(id), Some(exp), Some(message)) = (parts.next(), parts.next(), parts.next())
            else {
                return worker_down();
            };
            json(
                StatusCode::CREATED,
                &serde_json::json!({
                    "challenge_id": id,
                    "expires_at": exp.parse::<u64>().unwrap_or(0),
                    "message": message,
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
    let Some(doc) = json_body(req).await else {
        return error(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let (Some(id), Some(key), Some(sig)) = (
        field(&doc, "challenge_id"),
        field(&doc, "public_key"),
        field(&doc, "signature"),
    ) else {
        return error(
            StatusCode::BAD_REQUEST,
            "challenge_id_public_key_and_signature_required",
        );
    };
    let reply = worker_call(
        &api,
        "browser.submit",
        &format!("{id}\n{key}\n{sig}"),
        &trace,
    )
    .await;
    let (address, tenant) = match reply {
        Some((200, r)) => match r.split_once('\n') {
            Some((a, g)) => (a.to_string(), g.to_string()),
            None => return worker_down(),
        },
        Some((403, _)) => return error(StatusCode::FORBIDDEN, "no_role"),
        Some((401, _)) => return error(StatusCode::UNAUTHORIZED, "proof_of_possession_failed"),
        Some((410, _)) => return error(StatusCode::GONE, "expired"),
        Some((400, _)) => return error(StatusCode::BAD_REQUEST, "invalid_public_key_or_signature"),
        Some((503, _)) => return error(StatusCode::SERVICE_UNAVAILABLE, "claims_unavailable"),
        _ => return worker_down(),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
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
    html(
        status,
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
<p id="status">{line}</p>
<button id="prove" type="button">Prove this browser</button>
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
    if (!pair) {{ status.textContent = "This browser has no Superfield key. Open this page in the browser you paired with."; return; }}
    var publicKey = b64url(await crypto.subtle.exportKey("raw", pair.publicKey));
    var c = await post("/v1/browser-sessions/challenges", {{ public_key: publicKey }});
    if (!c.ok) {{ status.textContent = "This browser cannot open this billing page. Open it in the browser you paired with."; return; }}
    c = await c.json();
    var sig = await crypto.subtle.sign({{ name: "ECDSA", hash: "SHA-256" }}, pair.privateKey, unb64url(c.message));
    var s = await post("/v1/browser-sessions", {{ challenge_id: c.challenge_id, public_key: publicKey, signature: b64url(lowS(sig)) }});
    if (s.ok) {{ location.reload(); }} else {{ status.textContent = "This browser does not hold the billing role. Open this page in the browser you paired with."; }}
  }}
  document.getElementById("prove").addEventListener("click", function () {{ prove().catch(function (e) {{ document.getElementById("status").textContent = e.message; }}); }});
  if ({auto}) {{ prove().catch(function (e) {{ document.getElementById("status").textContent = e.message; }}); }}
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

    #[test]
    fn json_fields_are_read_and_escapes_refused() {
        let body = r#"{"owner":"acme", "name": "blank"}"#;
        assert_eq!(json_field(body, "owner").as_deref(), Some("acme"));
        assert_eq!(json_field(body, "name").as_deref(), Some("blank"));
        assert_eq!(json_field(body, "other"), None);
        assert_eq!(json_field(r#"{"owner":"a\"b"}"#, "owner"), None);
    }
}
