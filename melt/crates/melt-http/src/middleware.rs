//! Built-in middleware: request ids and spans (always on, see `Server`), bearer auth, browser session
//! cookies, the origin check, rate limiting.

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anomaly::conventions as conv;
use anomaly::model::SpanRow;
#[cfg(feature = "auth")]
use melt_auth::authenticator::AuthError;
#[cfg(feature = "auth")]
use melt_auth::authenticator::Authenticator;
#[cfg(feature = "auth")]
use melt_auth::authenticator::Denial;
#[cfg(feature = "auth")]
use melt_auth::ratelimit::{Decision, RateLimiter};
#[cfg(feature = "auth")]
use melt_auth::session::{RestrictedAction, SessionCheck, Sessions};
#[cfg(feature = "auth")]
use melt_auth::token::TokenFault;

use crate::{header, own, BoxFuture, Ctx, Handler, Request, Response, TraceContext};
#[cfg(feature = "auth")]
use crate::{refusal, text, Middleware, Next, StatusCode};

/// One finished request, handed to the span observer. Melt's telemetry crate can store it.
#[derive(Debug, Clone)]
pub struct Span {
    pub request_id: String,
    pub trace: TraceContext,
    pub method: String,
    pub path: String,
    /// The matched route pattern, such as `/users/:id`. `None` when no route matched.
    pub route: Option<String>,
    pub status: u16,
    pub duration: std::time::Duration,
    pub peer: Option<std::net::SocketAddr>,
    /// The verified subject, when authentication ran.
    pub sub: Option<String>,
}

/// Response extension that carries the matched route pattern out to the span.
#[derive(Debug, Clone)]
pub(crate) struct RouteTemplate(pub String);

/// Response extension that carries the verified subject out to the span.
#[derive(Debug, Clone)]
pub(crate) struct Subject(pub String);

pub type SpanObserver = Arc<dyn Fn(&Span) + Send + Sync>;

impl Span {
    /// This request as a telemetry row that follows `anomaly::conventions`. `http.route` is the matched pattern,
    /// never the raw path, and the verified subject appears only as `enduser.pseudo.id`. A 5xx response is a failed
    /// span: its exception is the status, and its code location is the caller of this function.
    #[track_caller]
    pub fn to_row(&self, resource: &conv::Resource) -> SpanRow {
        let end = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64);
        let start = end.saturating_sub(self.duration.as_nanos().min(i64::MAX as u128) as i64);
        let failed = self.status >= 500;
        let mut attributes = serde_json::json!({
            conv::HTTP_REQUEST_METHOD: self.method,
            conv::HTTP_ROUTE: self.route.as_deref().unwrap_or(conv::ROUTE_UNMATCHED),
            conv::HTTP_RESPONSE_STATUS_CODE: self.status,
        });
        if let Some(map) = attributes.as_object_mut() {
            if failed || self.sub.is_some() {
                map.extend(resource.error_dimensions(self.sub.as_deref()));
            }
            if failed {
                map.extend(conv::exception(
                    anomaly::code_function!(),
                    "http.server.error",
                    &format!("HTTP {}", self.status),
                ));
            }
        }
        SpanRow {
            trace_id: self.trace.trace_id.clone(),
            span_id: self.trace.span_id.clone(),
            parent_span_id: self.trace.parent_span_id.clone(),
            name: "melt.http.request".to_string(),
            kind: 2,
            start_unix_nano: start,
            end_unix_nano: end,
            status_code: if failed { 2 } else { 1 },
            status_message: failed.then(|| format!("HTTP {}", self.status)),
            attributes,
            resource: resource.to_json(),
            events: serde_json::json!([]),
        }
    }
}

pub(crate) fn new_span_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

fn valid_request_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn new_ctx(headers: &http::HeaderMap, peer: Option<std::net::SocketAddr>) -> Ctx {
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| valid_request_id(s))
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let incoming = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(anomaly::trace::TraceContext::parse);
    let trace = match incoming {
        Some(parent) => TraceContext {
            trace_id: parent.trace_id,
            span_id: new_span_id(),
            parent_span_id: Some(parent.span_id),
            sampled: parent.sampled,
        },
        None => TraceContext {
            trace_id: uuid::Uuid::new_v4().simple().to_string(),
            span_id: new_span_id(),
            parent_span_id: None,
            sampled: true,
        },
    };
    Ctx::new(request_id, trace, peer)
}

/// Outermost layer: stamps the response with the request id and `traceparent`, and reports the span.
pub(crate) fn observe(inner: Handler, observer: Option<SpanObserver>) -> Handler {
    Arc::new(move |req: Request| -> BoxFuture<Response> {
        let inner = inner.clone();
        let observer = observer.clone();
        let start = Instant::now();
        let method = req.head.method.to_string();
        let path = req.path().to_string();
        let ctx = req.ctx.clone();
        Box::pin(async move {
            let mut res = inner(req).await;
            if let Ok(v) = header::HeaderValue::from_str(&ctx.request_id) {
                res.headers_mut().insert("x-request-id", v);
            }
            if let Ok(v) = header::HeaderValue::from_str(&ctx.trace.traceparent()) {
                res.headers_mut().insert("traceparent", v);
            }
            if let Some(obs) = observer {
                obs(&Span {
                    request_id: ctx.request_id,
                    trace: ctx.trace,
                    method,
                    path,
                    route: res.extensions().get::<RouteTemplate>().map(|r| r.0.clone()),
                    status: res.status().as_u16(),
                    duration: start.elapsed(),
                    peer: ctx.peer,
                    sub: res.extensions().get::<Subject>().map(|s| s.0.clone()),
                });
            }
            res
        })
    })
}

#[cfg(feature = "auth")]
fn unauthorized(refusal_kind: BearerRefusal) -> Response {
    let mut res = refusal(StatusCode::UNAUTHORIZED, "unauthorized");
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        header::HeaderValue::from_static("Bearer"),
    );
    res.extensions_mut().insert(refusal_kind);
    own(res)
}

/// Why [`bearer_auth`] refused a request. It rides on the refusal as a response extension, so an outer layer can
/// record the refusal (an audit row, say) without checking the token a second time. The client never sees it.
#[cfg(feature = "auth")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BearerRefusal {
    /// No `Authorization: Bearer` header. 401.
    Missing,
    /// The token is forged, expired, revoked, of a class this route does not take, or for another environment.
    /// 401, the same answer for each (AUTH-C-032).
    Invalid,
    /// The token is valid but lacks the route's scope. 403.
    MissingScope,
    /// The revocation store could not be reached. 503: the request is denied, never allowed (AUTH-D-009).
    Unavailable,
}

/// Require a valid ES256 bearer token, checked by melt-auth's [`Authenticator`] on every request, off the async
/// workers: signature and expiry, revocation, the twin-versus-production rule, and the class rule (a delegated
/// token is refused here, since it is single use and only `Authenticator::authenticate_delegated` takes it). It is
/// melt-http's one bearer check. Every token failure is the same 401, so a caller cannot tell which check failed
/// (AUTH-C-032). If the revocation store cannot be reached the request gets 503. With `scope`, a token lacking it
/// gets 403. A scope of `*` in the token satisfies any requirement. Each refusal carries a [`BearerRefusal`]
/// response extension.
#[cfg(feature = "auth")]
pub fn bearer_auth(auth: Arc<Authenticator>, scope: Option<&str>) -> Middleware {
    let scope = scope.map(str::to_string);
    Arc::new(move |mut req: Request, next: Next| -> BoxFuture<Response> {
        let Some(token) = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_string)
        else {
            return Box::pin(async { unauthorized(BearerRefusal::Missing) });
        };
        let auth = auth.clone();
        let scope = scope.clone();
        Box::pin(async move {
            let checked =
                tokio::task::spawn_blocking(move || auth.authenticate_claims(&token)).await;
            let claims = match checked {
                Ok(Ok(claims)) => claims,
                Ok(Err(AuthError::StoreUnavailable(_))) | Err(_) => {
                    let mut res = text(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authentication unavailable",
                    );
                    res.extensions_mut().insert(BearerRefusal::Unavailable);
                    return own(res);
                }
                Ok(Err(_)) => return unauthorized(BearerRefusal::Invalid),
            };
            if let Some(need) = &scope {
                if !claims.scopes.iter().any(|s| s == need || s == "*") {
                    let mut res = refusal(StatusCode::FORBIDDEN, "forbidden");
                    res.extensions_mut().insert(BearerRefusal::MissingScope);
                    return own(res);
                }
            }
            let sub = claims.sub.clone();
            req.ctx.claims = Some(claims);
            let mut res = next.run(req).await;
            res.extensions_mut().insert(Subject(sub));
            res
        })
    })
}

/// The web origin given to [`origin_check`] is not one origin: `http://` or `https://`, then a host and an
/// optional port, with no path, query, fragment, user info, or whitespace. A trailing `/` is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidOrigin(pub String);

impl std::fmt::Display for InvalidOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not a web origin: {:?}", self.0)
    }
}

impl std::error::Error for InvalidOrigin {}

/// The configured origin in the form a browser sends: lowercase, no trailing `/`.
fn web_origin(origin: &str) -> Result<String, InvalidOrigin> {
    let bad = || InvalidOrigin(origin.to_string());
    let lower = origin.to_ascii_lowercase();
    let trimmed = lower.strip_suffix('/').unwrap_or(&lower);
    let authority = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(bad)?;
    let clean = !authority.is_empty()
        && authority
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\'));
    if !clean {
        return Err(bad());
    }
    Ok(trimmed.to_string())
}

/// Refuse a cross-origin state-changing request with 403 (`{"error":"forbidden"}`). It is required in front of
/// every route a browser session cookie reaches (`session_auth`), because `SameSite=Strict` treats a sibling
/// subdomain as the same site: a page on `evil.example.test` can post to `app.example.test` with the cookie.
///
/// GET, HEAD, and OPTIONS pass untouched: they must change nothing. Every other method is checked:
///
/// - Each `Origin` header must equal `web_origin` exactly, as a browser serializes it (`Origin: null` is refused).
/// - Each `Sec-Fetch-Site` header must be `same-origin`, or `none` (a request the person started, such as a typed
///   address). `same-site`, `cross-site`, and any other value are refused.
/// - A request with neither header passes. Every browser melt supports sends `Origin` on a request that is not GET or
///   HEAD, and `Sec-Fetch-Site` on every request, so only a non-browser client sends neither, and a non-browser
///   client cannot borrow a person's cookie. Such a client still has to pass the authentication layers behind this
///   one.
///
/// Place it before `session_auth` (the first layer added is the outermost), so a refused request never costs a
/// revocation lookup. `web_origin` is product configuration, such as `https://app.example.test`; the error names a
/// value that is not one origin. See "Origin check" in `docs/design/http.md`.
pub fn origin_check(web_origin_config: &str) -> Result<crate::Middleware, InvalidOrigin> {
    let allowed = Arc::new(web_origin(web_origin_config)?);
    Ok(Arc::new(
        move |req: Request, next: crate::Next| -> BoxFuture<Response> {
            if cross_origin_write(&req.head, &allowed) {
                return Box::pin(async {
                    own(crate::refusal(crate::StatusCode::FORBIDDEN, "forbidden"))
                });
            }
            next.run(req)
        },
    ))
}

/// True when the request changes state and a header says a page on another origin sent it.
fn cross_origin_write(head: &http::request::Parts, allowed: &str) -> bool {
    if matches!(
        head.method,
        http::Method::GET | http::Method::HEAD | http::Method::OPTIONS
    ) {
        return false;
    }
    let foreign_origin = head
        .headers
        .get_all(header::ORIGIN)
        .iter()
        .any(|v| v.as_bytes() != allowed.as_bytes());
    let foreign_fetch = head
        .headers
        .get_all("sec-fetch-site")
        .iter()
        .any(|v| !matches!(v.as_bytes(), b"same-origin" | b"none"));
    foreign_origin || foreign_fetch
}

/// Token-bucket rate limit keyed by the verified subject, or by the client address ([`Ctx::client`]) before
/// authentication. Place it after `bearer_auth` to limit per subject.
#[cfg(feature = "auth")]
pub fn rate_limit(limiter: Arc<RateLimiter>) -> Middleware {
    Arc::new(move |req: Request, next: Next| -> BoxFuture<Response> {
        let key = match (&req.ctx.claims, req.ctx.client) {
            (Some(c), _) => format!("sub:{}", c.sub),
            (None, Some(ip)) => format!("ip:{ip}"),
            (None, None) => "anonymous".to_string(),
        };
        match limiter.check(&key, Instant::now()) {
            Decision::Allowed => next.run(req),
            Decision::Denied { retry_after } => {
                Box::pin(async move { own(too_many_requests(retry_after)) })
            }
        }
    })
}

/// Token-bucket rate limit on the exact paths `paths` only, keyed by the client address ([`Ctx::client`]). Every other path passes
/// untouched and costs no token. It is for open routes that take no credential, such as sign-up or pairing routes
/// that write a row: the key is the source, never a claimed subject, so it can sit before any authentication layer.
/// A request past the limit gets the same 429 with `Retry-After` as [`rate_limit`], and never reaches the handler.
///
/// `paths` are matched exactly against `Request::path`, the canonical path the router matches, so another spelling
/// of a limited route never reaches its handler unlimited (`docs/design/http.md`, "One path reading"). The limits
/// are the product's: melt supplies the layer. Behind a proxy the client address is the peer unless the server names
/// the proxy in [`crate::Server::trusted_proxies`]; until then every client behind it shares one limit.
#[cfg(feature = "auth")]
pub fn rate_limit_paths(limiter: Arc<RateLimiter>, paths: &[&str]) -> Middleware {
    let paths: Arc<Vec<String>> = Arc::new(paths.iter().map(|p| p.to_string()).collect());
    Arc::new(move |req: Request, next: Next| -> BoxFuture<Response> {
        if !paths.iter().any(|p| p == req.path()) {
            return next.run(req);
        }
        let key = match req.ctx.client {
            Some(ip) => format!("ip:{ip}"),
            None => "anonymous".to_string(),
        };
        match limiter.check(&key, Instant::now()) {
            Decision::Allowed => next.run(req),
            Decision::Denied { retry_after } => {
                Box::pin(async move { own(too_many_requests(retry_after)) })
            }
        }
    })
}

/// 429 with `Retry-After` in whole seconds, at least one.
#[cfg(feature = "auth")]
fn too_many_requests(retry_after: std::time::Duration) -> Response {
    let mut res = text(StatusCode::TOO_MANY_REQUESTS, "rate limited");
    let secs = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
    if let Ok(v) = header::HeaderValue::from_str(&secs.max(1).to_string()) {
        res.headers_mut().insert(header::RETRY_AFTER, v);
    }
    res
}

/// Require a browser session cookie (`melt_auth::session`). The token in the cookie is checked for signature,
/// expiry, class, and revocation on every request, off the async workers. A request without a valid,
/// unrevoked `User` session gets 401 and never reaches the handler. If the revocation store cannot be
/// reached the request gets 503: it is denied, never allowed. On success `ctx.claims` holds the session's
/// claims, so a handler sees the subject and scopes. A restricted session (`melt_auth::session::RESTRICTED_SCOPE`)
/// gets 401 on every route, like no session. [`session_auth_with`] can name the routes a restricted session may
/// reach and answer it 403 elsewhere. Each refusal carries a [`SessionRefusal`] response extension.
///
/// `public` lists exact paths that pass without a session, such as the sign-in routes. Health endpoints
/// never reach a layer.
#[cfg(feature = "auth")]
pub fn session_auth(sessions: Arc<Sessions>, public: &[&str]) -> Middleware {
    session_auth_with(sessions, SessionAuthOptions::new().public(public))
}

/// What [`session_auth_with`] does besides requiring a session. The default is [`session_auth`]'s behavior.
#[cfg(feature = "auth")]
#[derive(Debug, Clone, Default)]
pub struct SessionAuthOptions {
    public: Vec<String>,
    restricted: Vec<(String, RestrictedAction)>,
    forbid_restricted: bool,
}

#[cfg(feature = "auth")]
impl SessionAuthOptions {
    pub fn new() -> SessionAuthOptions {
        SessionAuthOptions::default()
    }

    /// Exact paths that pass without a session, such as the sign-in routes.
    pub fn public(mut self, paths: &[&str]) -> SessionAuthOptions {
        self.public.extend(paths.iter().map(|p| p.to_string()));
        self
    }

    /// The exact path `path` does `action`, so a restricted session reaches it too, with its claims in `ctx.claims`
    /// (`melt_auth::session::is_restricted` is true for them). The handler must act on `claims.sub` only and only as
    /// `action` allows, as `melt_auth::session::Sessions::authenticate_for` says. A full session reaches it as
    /// always. A route signs out a restricted session with [`session_logout`] under `RestrictedAction::SignOut`.
    pub fn restricted_route(mut self, path: &str, action: RestrictedAction) -> SessionAuthOptions {
        self.restricted.push((path.to_string(), action));
        self
    }

    /// Answer a valid, unrevoked restricted session on any other route 403 in JSON
    /// (`{"error":"password change required"}`) instead of 401, so an app can tell the person to change the
    /// password first. It is the same single check: no second revocation lookup. A revoked, expired, or forged
    /// session still gets 401.
    pub fn forbid_restricted(mut self) -> SessionAuthOptions {
        self.forbid_restricted = true;
        self
    }
}

/// [`session_auth`] with [`SessionAuthOptions`]. Each request checks its cookie once (`Sessions::check`). A full
/// session reaches every route. A restricted session reaches only the routes named with
/// [`SessionAuthOptions::restricted_route`]. Anywhere else it gets 401, or 403 with
/// [`SessionAuthOptions::forbid_restricted`], and never reaches the handler. Each refusal carries a
/// [`SessionRefusal`] response extension.
#[cfg(feature = "auth")]
pub fn session_auth_with(sessions: Arc<Sessions>, options: SessionAuthOptions) -> Middleware {
    let options = Arc::new(options);
    Arc::new(move |mut req: Request, next: Next| -> BoxFuture<Response> {
        // This and the restricted-route check below compare `req.path()` exactly. It is the canonical path the
        // router matches, so a public or restricted entry means that route.
        if options.public.iter().any(|p| p == req.path()) {
            return next.run(req);
        }
        let Some(token) = req.cookie(sessions.cookie_name()) else {
            return Box::pin(async { refused(session_unauthorized(), SessionRefusal::Missing) });
        };
        let sessions = sessions.clone();
        let options = options.clone();
        Box::pin(async move {
            let checked =
                tokio::task::spawn_blocking(move || sessions.check_explained(&token)).await;
            let claims = match checked {
                Ok(Ok(SessionCheck::Full(claims))) => claims,
                Ok(Ok(SessionCheck::Restricted(claims))) => {
                    let named = options.restricted.iter().any(|(p, _)| p == req.path());
                    if named {
                        claims
                    } else if options.forbid_restricted {
                        return refused(restricted_forbidden(), SessionRefusal::Restricted);
                    } else {
                        return refused(session_unauthorized(), SessionRefusal::Restricted);
                    }
                }
                Ok(Err(denial)) => match SessionRefusal::from_denial(&denial) {
                    SessionRefusal::Unavailable => return unavailable(),
                    why => return refused(session_unauthorized(), why),
                },
                Err(_) => return unavailable(),
            };
            let sub = claims.sub.clone();
            req.ctx.claims = Some(claims);
            let mut res = next.run(req).await;
            res.extensions_mut().insert(Subject(sub));
            res
        })
    })
}

/// Why [`session_auth`] or [`session_auth_with`] refused a request. It rides on the refusal as a response
/// extension, so an outer layer can log the reason without checking the cookie again. The client never sees it: the
/// status and body do not say which cause it was (AUTH-C-032). No variant holds the token or any secret.
#[cfg(feature = "auth")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionRefusal {
    /// No session cookie. 401.
    Missing,
    /// The cookie's value is not a readable token, or its signed claims break the token rules, such as an issue
    /// time too far ahead of this server's clock (`melt_auth::token::TokenFault::Malformed`). 401.
    Malformed,
    /// The signature does not verify. 401.
    BadSignature,
    /// The token names a key id this server does not hold. 401.
    UnknownKey,
    /// The token is past its expiry. 401.
    Expired,
    /// The token was revoked, for example by a sign-out. 401.
    Revoked,
    /// A genuine token that is not a session here: not a `User` token, or for another environment. 401.
    NotASession,
    /// A valid restricted session on a route it may not reach. 401, or 403 with
    /// [`SessionAuthOptions::forbid_restricted`].
    Restricted,
    /// The revocation store could not be reached, or the check did not finish. 503: the request is denied, never
    /// allowed (AUTH-D-009).
    Unavailable,
}

#[cfg(feature = "auth")]
impl SessionRefusal {
    fn from_denial(denial: &Denial) -> SessionRefusal {
        match (&denial.error, denial.fault) {
            (AuthError::StoreUnavailable(_), _) => SessionRefusal::Unavailable,
            (_, Some(TokenFault::Malformed)) => SessionRefusal::Malformed,
            (_, Some(TokenFault::BadSignature)) => SessionRefusal::BadSignature,
            (_, Some(TokenFault::UnknownKey)) => SessionRefusal::UnknownKey,
            (_, Some(TokenFault::Expired)) | (AuthError::Expired, None) => SessionRefusal::Expired,
            (AuthError::Revoked, None) => SessionRefusal::Revoked,
            (AuthError::Unauthenticated | AuthError::Replayed | AuthError::Forbidden(_), None) => {
                SessionRefusal::NotASession
            }
        }
    }
}

/// A fixed phrase per cause, fit for a log line.
#[cfg(feature = "auth")]
impl std::fmt::Display for SessionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SessionRefusal::Missing => "no session cookie",
            SessionRefusal::Malformed => "malformed session token",
            SessionRefusal::BadSignature => "bad session token signature",
            SessionRefusal::UnknownKey => "unknown session signing key",
            SessionRefusal::Expired => "session expired",
            SessionRefusal::Revoked => "session revoked",
            SessionRefusal::NotASession => "token is not a session here",
            SessionRefusal::Restricted => "restricted session on this route",
            SessionRefusal::Unavailable => "session check unavailable",
        })
    }
}

#[cfg(feature = "auth")]
fn refused(mut res: Response, why: SessionRefusal) -> Response {
    res.extensions_mut().insert(why);
    own(res)
}

#[cfg(feature = "auth")]
fn unavailable() -> Response {
    refused(
        text(
            StatusCode::SERVICE_UNAVAILABLE,
            "authentication unavailable",
        ),
        SessionRefusal::Unavailable,
    )
}

#[cfg(feature = "auth")]
fn restricted_forbidden() -> Response {
    refusal(StatusCode::FORBIDDEN, "password change required")
}

#[cfg(feature = "auth")]
fn session_unauthorized() -> Response {
    refusal(StatusCode::UNAUTHORIZED, "unauthorized")
}

/// A sign-out handler for a route behind [`session_auth`]: it revokes the session the request carries and
/// answers 204 with a cookie that clears it. Behind [`session_auth_with`], name its path with
/// `restricted_route(path, RestrictedAction::SignOut)` and a restricted session can sign out too. A request with no session gets 401. If the revocation cannot
/// be recorded the answer is 503 and the cookie is kept, so the person can try again.
#[cfg(feature = "auth")]
pub fn session_logout(
    sessions: Arc<Sessions>,
) -> impl Fn(Request) -> BoxFuture<Response> + Send + Sync + 'static {
    move |req: Request| -> BoxFuture<Response> {
        let sessions = sessions.clone();
        Box::pin(async move {
            let Some(claims) = req.ctx.claims.clone() else {
                return session_unauthorized();
            };
            let s = sessions.clone();
            match tokio::task::spawn_blocking(move || s.revoke(&claims)).await {
                Ok(Ok(())) => {}
                _ => return text(StatusCode::SERVICE_UNAVAILABLE, "try again"),
            }
            let mut res = http::Response::new(crate::empty());
            *res.status_mut() = StatusCode::NO_CONTENT;
            crate::cookie::clear_session_cookie(&mut res, &sessions);
            res
        })
    }
}
