//! The API edge on melt-http. It checks the token, validates the path, and forwards to the Git
//! worker over melt-quic. It never touches a repository directory or runs a process.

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
    matches!(path, "/" | "/health" | "/v1/pairings" | discovery::PATH)
        || path.strip_prefix('/').is_some_and(pairing::is_address)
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

fn trace_of(req: &Request) -> TraceContext {
    TraceContext::parse(&req.ctx.trace.traceparent()).unwrap_or_else(TraceContext::new_root)
}

pub fn router(api: Arc<Api>) -> Router {
    let (a, b, c, d) = (api.clone(), api.clone(), api.clone(), api.clone());
    let (e, f) = (api.clone(), api);
    // The router takes the first match, so `/:address` comes after every fixed one-segment path.
    Router::new()
        .get("/", |_| async {
            html(StatusCode::OK, pairing::BOOTSTRAP_PAGE.to_string())
        })
        .get("/health", |_| async { text(StatusCode::OK, "") })
        .get(discovery::PATH, discovery::serve)
        .post("/v1/tokens", move |req| mint_token(d.clone(), req))
        .post("/v1/repos", move |req| create_repo(a.clone(), req))
        .post("/v1/pairings", move |req| register_pairing(e.clone(), req))
        .get("/git/*path", move |req| git(b.clone(), req))
        .post("/git/*path", move |req| git(c.clone(), req))
        .get("/:address", move |req| pairing_page(f.clone(), req))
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

/// One call to a pairing op on the worker. Returns its status, address, and expiry.
async fn pairing_call(
    api: &Api,
    op: &str,
    body: &str,
    trace: &TraceContext,
) -> Option<(u16, String, u64)> {
    let mut call = api.link.start(op, trace).await.ok()?;
    call.request().write_all(body.as_bytes()).await.ok()?;
    call.finish_request().ok()?;
    let status = call.status().await.ok()?;
    let reply = call.response().read_to_end(1024).await.ok()?;
    // A refusal carries no address. Only a live answer must parse.
    let reply = String::from_utf8(reply).unwrap_or_default();
    let parsed = reply
        .split_once('\n')
        .and_then(|(a, t)| Some((a.to_string(), t.parse().ok()?)));
    match (status, parsed) {
        (200 | 201, None) => None,
        (_, Some((address, expires_at))) => Some((status, address, expires_at)),
        (_, None) => Some((status, String::new(), 0)),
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
        Some((code @ (200 | 201), address, expires_at)) => json(
            StatusCode::from_u16(code).unwrap_or(StatusCode::OK),
            &serde_json::json!({
                "address": address,
                "pairing_url": format!("{}/{address}", api.origin),
                "expires_at": expires_at,
            }),
        ),
        Some((410, _, _)) => json(
            StatusCode::GONE,
            &serde_json::json!({ "error": "pairing_address_expired" }),
        ),
        Some((400, _, _)) => text(StatusCode::BAD_REQUEST, "public_key is not a P-256 point"),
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
        Some((200, address, expires_at)) => {
            let url = format!("{}/{address}", api.origin);
            let doc = pairing::discovery_for(&api.origin, &address, expires_at);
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
        Some((410, _, _)) => expired(&req),
        Some((404, _, _)) => text(StatusCode::NOT_FOUND, "not found"),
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

async fn create_repo(api: Arc<Api>, req: Request) -> Response {
    if let Some(denied) = require_scope(&req, SCOPE_REPO_CREATE) {
        return denied;
    }
    let trace = trace_of(&req);
    let Ok(collected) = Limited::new(req.body, 4096).collect().await else {
        return text(StatusCode::BAD_REQUEST, "bad body");
    };
    let body = String::from_utf8_lossy(&collected.to_bytes()).into_owned();
    let (Some(owner), Some(name)) = (json_field(&body, "owner"), json_field(&body, "name")) else {
        return text(StatusCode::BAD_REQUEST, "owner and name are required");
    };
    if !valid_component(&owner) || !valid_component(&name) {
        return text(StatusCode::BAD_REQUEST, "invalid owner or name");
    }
    let Ok(mut call) = api.link.start("repo.create", &trace).await else {
        return text(StatusCode::BAD_GATEWAY, "worker unavailable");
    };
    let payload = format!("{owner}\n{name}");
    if call.request().write_all(payload.as_bytes()).await.is_err() || call.finish_request().is_err()
    {
        return text(StatusCode::BAD_GATEWAY, "worker unavailable");
    }
    match call.status().await {
        Ok(201) => {
            let mut res = http::Response::new(full(format!(
                "{{\"git_path\":\"/git/{owner}/{name}.git\"}}"
            )));
            *res.status_mut() = StatusCode::CREATED;
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
            res
        }
        Ok(400) => text(StatusCode::BAD_REQUEST, "invalid owner or name"),
        Ok(409) => text(StatusCode::CONFLICT, "repository exists"),
        _ => text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not create the repository",
        ),
    }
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
    let head = format!("{method}\t/{path}\t{query}\t{content_type}\t{length}\n\n");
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
