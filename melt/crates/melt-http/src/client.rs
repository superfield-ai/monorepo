//! HTTP client. Melt buys the protocol: `hyper-util`'s pooled client speaks HTTP/1.1 and
//! HTTP/2, and `hyper-rustls` puts `rustls` under it. Melt writes only the layer above:
//! trust from one explicit authority, W3C trace context and request id propagation, a bearer
//! token, and a deadline for the whole call.
//!
//! Trust is the authorities the caller passes as PEM. There are no system roots and no switch
//! that turns verification off. A client built without trust refuses `https` URLs before it
//! connects, so a missing authority is a clear error, not a handshake failure.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Limited};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use tokio::time::Instant;

use crate::middleware::new_span_id;
use crate::{empty, full, header, Body, Bytes, Ctx, Incoming, Method, TraceContext};

#[derive(Debug)]
pub enum ClientError {
    /// The trust PEM held no usable certificate.
    BadTrust(String),
    /// The URL or a header could not be used.
    BadRequest(String),
    /// An `https` URL on a client built without trust.
    NoTrust,
    /// The deadline passed before the call finished.
    Timeout,
    /// Connect, TLS handshake, or protocol failure.
    Transport(String),
    /// The response body was larger than the caller allowed.
    TooLarge,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::BadTrust(m) => write!(f, "bad trust authority: {m}"),
            ClientError::BadRequest(m) => write!(f, "bad request: {m}"),
            ClientError::NoTrust => write!(f, "https needs a trust authority"),
            ClientError::Timeout => write!(f, "request timed out"),
            ClientError::Transport(m) => write!(f, "transport error: {m}"),
            ClientError::TooLarge => write!(f, "response body too large"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Settings for a `Client`.
pub struct ClientBuilder {
    roots: Option<rustls::RootCertStore>,
    timeout: Duration,
    connect_timeout: Duration,
    bearer: Option<String>,
}

impl ClientBuilder {
    /// Trust the certificate authorities in this PEM for `https`. Nothing else is trusted.
    pub fn trust_pem(mut self, ca_pem: &[u8]) -> Result<ClientBuilder, ClientError> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(ca_pem) {
            let cert = cert.map_err(|e| ClientError::BadTrust(e.to_string()))?;
            roots
                .add(cert)
                .map_err(|e| ClientError::BadTrust(e.to_string()))?;
        }
        if roots.is_empty() {
            return Err(ClientError::BadTrust(
                "no certificate found in the PEM".into(),
            ));
        }
        self.roots = Some(roots);
        Ok(self)
    }

    /// Deadline for a whole call: connect, request, response head, and a body read through
    /// `ClientResponse::bytes`. The default is 30 seconds.
    pub fn timeout(mut self, d: Duration) -> ClientBuilder {
        self.timeout = d;
        self
    }

    /// Deadline for the TCP connect alone. The default is 10 seconds.
    pub fn connect_timeout(mut self, d: Duration) -> ClientBuilder {
        self.connect_timeout = d;
        self
    }

    /// Send `Authorization: Bearer <token>` on every call.
    pub fn bearer(mut self, token: impl Into<String>) -> ClientBuilder {
        self.bearer = Some(token.into());
        self
    }

    pub fn build(self) -> Client {
        let trusted = self.roots.is_some();
        let roots = self.roots.unwrap_or_else(rustls::RootCertStore::empty);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(self.connect_timeout));
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_all_versions()
            .wrap_connector(http);
        let inner =
            hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
        Client {
            inner,
            trusted,
            timeout: self.timeout,
            bearer: self.bearer.map(Arc::from),
        }
    }
}

/// A pooled HTTP/1.1 and HTTP/2 client. Cloning it shares the pool.
#[derive(Clone)]
pub struct Client {
    inner: hyper_util::client::legacy::Client<HttpsConnector<HttpConnector>, Body>,
    trusted: bool,
    timeout: Duration,
    bearer: Option<Arc<str>>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("trusted", &self.trusted)
            .field("timeout", &self.timeout)
            .field("bearer", &self.bearer.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// A response, with the client span this call made, so the caller can record it.
pub struct ClientResponse {
    pub response: http::Response<Incoming>,
    pub request_id: String,
    /// The client span: its `span_id` is the parent the server saw.
    pub trace: TraceContext,
    deadline: Instant,
}

impl ClientResponse {
    pub fn status(&self) -> http::StatusCode {
        self.response.status()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
    }

    /// Read the whole body, refusing more than `max` bytes, within the call's deadline.
    pub async fn bytes(self, max: usize) -> Result<Bytes, ClientError> {
        let body = Limited::new(self.response.into_body(), max);
        match tokio::time::timeout_at(self.deadline, body.collect()).await {
            Err(_) => Err(ClientError::Timeout),
            Ok(Ok(c)) => Ok(c.to_bytes()),
            Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => Err(ClientError::TooLarge),
            Ok(Err(e)) => Err(ClientError::Transport(e.to_string())),
        }
    }
}

impl Client {
    pub fn builder() -> ClientBuilder {
        ClientBuilder {
            roots: None,
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            bearer: None,
        }
    }

    /// The same client and pool with a different bearer token, for example after a refresh.
    pub fn with_bearer(&self, token: impl Into<String>) -> Client {
        let mut c = self.clone();
        c.bearer = Some(Arc::from(token.into()));
        c
    }

    pub async fn get(&self, url: &str, ctx: Option<&Ctx>) -> Result<ClientResponse, ClientError> {
        self.send(request(Method::GET, url, empty())?, ctx).await
    }

    pub async fn post(
        &self,
        url: &str,
        body: impl Into<Bytes>,
        ctx: Option<&Ctx>,
    ) -> Result<ClientResponse, ClientError> {
        self.send(request(Method::POST, url, full(body))?, ctx)
            .await
    }

    /// Send one request. With `ctx` (the server request this call is made for), the call joins
    /// that trace as a child span and carries the same request id. Without it, the call starts
    /// a new trace and a new request id. Either way this layer sets `traceparent`,
    /// `x-request-id`, and, when the client has a token, `authorization`, replacing any the
    /// caller set.
    pub async fn send(
        &self,
        mut req: http::Request<Body>,
        ctx: Option<&Ctx>,
    ) -> Result<ClientResponse, ClientError> {
        let deadline = Instant::now() + self.timeout;
        match req.uri().scheme_str() {
            Some("http") => {}
            Some("https") if self.trusted => {}
            Some("https") => return Err(ClientError::NoTrust),
            _ => {
                return Err(ClientError::BadRequest(
                    "the URL needs an http or https scheme".into(),
                ))
            }
        }
        let (request_id, trace) = match ctx {
            Some(c) => (
                c.request_id.clone(),
                TraceContext {
                    trace_id: c.trace.trace_id.clone(),
                    span_id: new_span_id(),
                    parent_span_id: Some(c.trace.span_id.clone()),
                    sampled: c.trace.sampled,
                },
            ),
            None => (
                uuid::Uuid::new_v4().to_string(),
                TraceContext {
                    trace_id: uuid::Uuid::new_v4().simple().to_string(),
                    span_id: new_span_id(),
                    parent_span_id: None,
                    sampled: true,
                },
            ),
        };
        let headers = req.headers_mut();
        headers.insert("traceparent", value(&trace.traceparent())?);
        headers.insert("x-request-id", value(&request_id)?);
        if let Some(token) = &self.bearer {
            let mut v = value(&format!("Bearer {token}"))?;
            v.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, v);
        }
        let response = match tokio::time::timeout_at(deadline, self.inner.request(req)).await {
            Err(_) => return Err(ClientError::Timeout),
            Ok(Err(e)) => return Err(ClientError::Transport(chain(&e))),
            Ok(Ok(r)) => r,
        };
        Ok(ClientResponse {
            response,
            request_id,
            trace,
            deadline,
        })
    }
}

/// Build a request for `send`.
pub fn request(method: Method, url: &str, body: Body) -> Result<http::Request<Body>, ClientError> {
    http::Request::builder()
        .method(method)
        .uri(url)
        .body(body)
        .map_err(|e| ClientError::BadRequest(e.to_string()))
}

fn value(s: &str) -> Result<header::HeaderValue, ClientError> {
    header::HeaderValue::from_str(s).map_err(|e| ClientError::BadRequest(e.to_string()))
}

/// Whether `host` (as a URL gives it, IPv6 in brackets or not) is a loopback host.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The outbound trust rule for a URL that a credential or a bearer token is sent to. Plain `http` goes only to a
/// loopback host, so a credential never crosses a network in the clear. `https` needs the caller's PEM authority
/// (`trusted`), since there are no system roots. `what` names the URL in the error.
pub fn check_url(what: &str, url: &str, trusted: bool) -> Result<(), String> {
    if url.is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    let req =
        request(Method::GET, url, empty()).map_err(|_| format!("{what} is not a usable URL"))?;
    let uri = req.uri();
    let Some(host) = uri.host().filter(|h| !h.is_empty()) else {
        return Err(format!("{what} has no host"));
    };
    match uri.scheme_str() {
        Some("https") if trusted => Ok(()),
        Some("https") => Err(format!(
            "{what} is https, so the config needs trust_pem: there are no system roots"
        )),
        Some("http") if is_loopback_host(host) => Ok(()),
        Some("http") => Err(format!(
            "{what} is plain http to {host:?}, which is not loopback, so the bearer token would cross a network in the clear. Use https with trust_pem"
        )),
        _ => Err(format!("{what} needs an http or https scheme")),
    }
}

/// The wait before retry number `retry` (1 is the first retry): `base` doubled each time, never above `cap`.
pub fn backoff(base: Duration, cap: Duration, retry: u32) -> Duration {
    let factor = 1u32
        .checked_shl(retry.saturating_sub(1))
        .unwrap_or(u32::MAX);
    base.saturating_mul(factor).min(cap)
}

/// `Retry-After` in delta seconds. An HTTP date, or anything else, is ignored and the backoff applies.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// The wait before retry number `retry`: the server's `Retry-After` when it gave one, else the backoff. Either way
/// never more than `cap`, so a server cannot park the caller.
pub fn retry_delay(
    base: Duration,
    cap: Duration,
    retry: u32,
    retry_after: Option<&str>,
) -> Duration {
    match retry_after.and_then(parse_retry_after) {
        Some(d) => d.min(cap),
        None => backoff(base, cap, retry),
    }
}

/// hyper-util's error says only "client error (Connect)". The cause says why.
fn chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        out.push_str(": ");
        out.push_str(&c.to_string());
        cur = c.source();
    }
    out
}
