//! HTTP server and client for melt applications, built on `hyper` and `rustls`.
//!
//! Melt buys the protocol (hyper, hyper-util, hyper-rustls, rustls, tokio) and owns the layers
//! above it: a thin router, middleware for request ids, W3C trace context, bearer
//! authentication, and rate limiting, and health endpoints. The client is `hyper-util`'s
//! pooled client with a thin layer that propagates trace context and request ids, attaches a
//! bearer token, and sets a deadline (see `client`). There is no axum and no tower (blueprint ARCH-D-002). Bodies are
//! streamed in both directions, so a handler can pass a request body straight through to a
//! response, as git smart HTTP needs.
//!
//! The `auth` feature, on by default, brings melt-auth: `bearer_auth`, `rate_limit`, `rate_limit_paths`, `session_auth`,
//! `SessionRefusal`, `session_logout`, the session cookie helpers, and `Ctx::claims`. melt-auth keeps its stores in
//! Postgres, so with `default-features = false` the client, server, router, and request-id and span middleware build with no
//! melt-pg in the tree. A database-free worker that only calls out takes it that way (melt/docs/design/http.md).
//!
//! An outbound caller gets its bearer token from a [`TokenProvider`]: [`StaticToken`] for one fixed token, or
//! [`RefreshingToken`] for one that expires. The `oauth` feature, off by default, adds `oauth::ClientCredentials`, an
//! OAuth 2.0 client-credentials grant whose secret or certificate key is read through a melt-lease scope at each
//! fetch and wiped once the request is built (melt/docs/design/http.md, "Token providers").

mod blocking;
mod body;
mod client;
mod cookie;
mod egress;
mod middleware;
mod multipart;
mod proxy;
mod router;
mod send;
mod server;
mod tls;
mod token;

#[cfg(feature = "oauth")]
pub mod oauth;

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

pub use bytes::Bytes;
pub use http::{header, HeaderMap, Method, StatusCode};
pub use hyper::body::Incoming;

pub use blocking::{Dispatch, DispatchError};
pub use body::{read_limited, BodyLimitError};
pub use client::{
    backoff, check_url, is_loopback_host, parse_retry_after, request, retry_delay, Client,
    ClientBuilder, ClientError, ClientResponse,
};
#[cfg(feature = "auth")]
pub use cookie::{clear_session_cookie, set_session_cookie};
pub use cookie::{parse_cookies, SetCookie};
pub use egress::{EgressError, OutsideEgress, OUTSIDE_EGRESS_VAR};
#[cfg(feature = "auth")]
pub use middleware::{
    bearer_auth, rate_limit, rate_limit_paths, session_auth, session_auth_with, session_logout,
    BearerRefusal, SessionAuthOptions, SessionRefusal,
};
pub use middleware::{origin_check, InvalidOrigin, Span, SpanObserver};
pub use multipart::{
    boundary_from_content_type, Multipart, MultipartError, MultipartLimits, PartHead,
};
pub use proxy::{ForwardHeader, InvalidProxy, TrustedProxies};
pub use router::{RouteListing, Router};
#[cfg(debug_assertions)]
#[doc(hidden)]
pub use server::Defeat;
pub use server::{
    Server, ServerError, DEFAULT_H2_SEND_TIMEOUT, DEFAULT_HANDSHAKE_TIMEOUT,
    DEFAULT_HEADER_READ_TIMEOUT, DEFAULT_LINGER_BYTES, DEFAULT_LINGER_TIMEOUT,
    DEFAULT_MAX_PENDING_HANDSHAKES, DEFAULT_SEND_TIMEOUT,
};
pub use tls::{TlsConfig, TlsError};
pub use token::{
    AccessToken, Fetch, FetchFuture, Fetched, RefreshingToken, StaticToken, TokenError,
    TokenFuture, TokenProvider, DEFAULT_SKEW, MIN_SKEW,
};

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
/// A streaming body in either direction.
pub type Body = BoxBody<Bytes, BoxError>;
pub type Response = http::Response<Body>;
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type Handler = Arc<dyn Fn(Request) -> BoxFuture<Response> + Send + Sync>;

/// W3C Trace Context for one request (`traceparent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    /// The span this server created for the request.
    pub span_id: String,
    /// The caller's span, when the request carried a valid `traceparent`.
    pub parent_span_id: Option<String>,
    pub sampled: bool,
}

impl TraceContext {
    pub fn traceparent(&self) -> String {
        format!(
            "00-{}-{}-{}",
            self.trace_id,
            self.span_id,
            if self.sampled { "01" } else { "00" }
        )
    }
}

/// Per-request state that middleware fills in and handlers read.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub request_id: String,
    pub trace: TraceContext,
    /// The TCP peer. Behind a reverse proxy this is the proxy.
    pub peer: Option<SocketAddr>,
    /// The client's address: the peer, unless the peer is one of the server's [`TrustedProxies`], in which case the
    /// right-most untrusted address in the forwarding header. Key per-client limits on this, such as melt-auth's
    /// login guard `ip` argument (`docs/design/http.md`, "Client address").
    pub client: Option<IpAddr>,
    /// Set by `bearer_auth` or `session_auth` after the token verifies. Present with the `auth` feature.
    #[cfg(feature = "auth")]
    pub claims: Option<melt_auth::token::Claims>,
    pub params: Vec<(String, String)>,
}

impl Ctx {
    /// A context with no caller identity: no claims and no route parameters. The client address is the peer's. Client callers that
    /// build a `Ctx` for an outgoing request use this, so they compile with the `auth` feature on or off.
    pub fn new(request_id: String, trace: TraceContext, peer: Option<SocketAddr>) -> Self {
        Ctx {
            request_id,
            trace,
            peer,
            client: peer.map(|p| p.ip()),
            #[cfg(feature = "auth")]
            claims: None,
            params: Vec::new(),
        }
    }
}

pub struct Request {
    pub head: http::request::Parts,
    pub body: Incoming,
    pub ctx: Ctx,
}

impl Request {
    /// A path parameter from the matched route, such as `:repo` or `*rest`.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.ctx
            .params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The request path. The server refuses every path that is not canonical ([`is_canonical_path`]) before any
    /// middleware runs, so every middleware and the router read this same string (`docs/design/http.md`, "One path
    /// reading"). [`Server::forward_prefix`] is the one exception: it lets layers read dot-free paths under its
    /// prefix, and the router never matches those that are not canonical.
    pub fn path(&self) -> &str {
        self.head.uri.path()
    }

    pub fn method(&self) -> &Method {
        &self.head.method
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// Read the whole body, refusing more than `cap` bytes. Return the error's
    /// `into_response()` to answer 413.
    pub async fn read_body(self, cap: usize) -> Result<Bytes, BodyLimitError> {
        read_limited(self.body, cap).await
    }

    /// Open the body as `multipart/form-data`, using the request's `Content-Type` boundary.
    pub fn multipart(self, limits: MultipartLimits) -> Result<Multipart, MultipartError> {
        let ct = self.header("content-type").map(str::to_owned);
        Multipart::from_content_type(self.body, ct.as_deref(), limits)
    }
}

/// Response extension on a refusal melt-http writes before a handler runs, so
/// [`Server::own_answer_headers`] reaches it and no handler's answer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OwnAnswer;

pub(crate) fn own(mut res: Response) -> Response {
    res.extensions_mut().insert(OwnAnswer);
    res
}

/// The rest of the chain, as seen from one middleware.
pub struct Next(pub(crate) Handler);

impl Next {
    pub fn run(self, req: Request) -> BoxFuture<Response> {
        (self.0)(req)
    }
}

/// A middleware wraps the rest of the chain. It may answer without calling `next`.
pub type Middleware = Arc<dyn Fn(Request, Next) -> BoxFuture<Response> + Send + Sync>;

pub fn full(data: impl Into<Bytes>) -> Body {
    Full::new(data.into())
        .map_err(|never| match never {})
        .boxed()
}

pub fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed()
}

/// Forward a request body unchanged as a response body, without buffering it.
pub fn stream(body: Incoming) -> Body {
    body.map_err(|e| Box::new(e) as BoxError).boxed()
}

/// A refusal melt-http answers itself (401, 403, 404): `application/json` with body `{"error": "<reason>"}`,
/// so a JSON client parses every refusal the same way. See `docs/design/http.md`.
pub fn refusal(status: StatusCode, reason: &str) -> Response {
    let body = serde_json::json!({ "error": reason }).to_string();
    let mut res = http::Response::new(full(body));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    res
}

/// Whether `path` is in melt-http's one canonical form: `/`, or `/` followed by segments joined by single `/`, with
/// no empty segment (so no trailing slash and no `//`) and no dot segment (`.`, `..`, or either percent-encoded).
/// The server answers 404 to any other path before the health endpoints, any middleware, or the router read it, unless
/// [`Server::forward_prefix`] admits it to the layers, and the router matches only a canonical path. So no middleware decides on one spelling of a path while the router
/// serves another (`docs/design/http.md`, "One path reading").
pub fn is_canonical_path(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    rest.split('/')
        .all(|seg| !seg.is_empty() && !is_dot_segment(seg))
}

/// Whether `path` is under a [`Server::forward_prefix`] and holds no dot segment. Empty segments are allowed.
pub(crate) fn is_forwardable_path(path: &str, prefix: &str) -> bool {
    path.starts_with(prefix) && !path.split('/').any(is_dot_segment)
}

fn is_dot_segment(seg: &str) -> bool {
    let decoded = seg.to_ascii_lowercase().replace("%2e", ".");
    decoded == "." || decoded == ".."
}

pub fn text(status: StatusCode, msg: &str) -> Response {
    let mut res = http::Response::new(full(msg.to_string()));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}
