//! HTTP client. Melt buys the protocol: `hyper-util`'s pooled client speaks HTTP/1.1 and
//! HTTP/2, and `hyper-rustls` puts `rustls` under it. Melt writes only the layer above:
//! trust from one explicit authority, W3C trace context and request id propagation, a bearer
//! token, and a deadline for the whole call.
//!
//! Trust is the authorities the caller passes as PEM, or, opted into with
//! `ClientBuilder::trust_public_roots`, the Mozilla root set compiled in from the `webpki-roots`
//! crate for a public endpoint (melt/docs/decisions.md, 2026-11-13, the amendment of 2026-10-09).
//! A client trusts one or the other, never both. There are no operating system roots and no
//! switch that turns verification off. A client built without trust refuses `https` URLs before
//! it connects, so a missing authority is a clear error, not a handshake failure.
//!
//! A client with an outside egress map (`ClientBuilder::outside_egress`, or `MELT_OUTSIDE_EGRESS` in the
//! environment) connects a declared outside host through its loopback relay port and refuses any other non-loopback
//! host before it resolves or connects (see `crate::egress`).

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

use crate::egress::{Egress, EgressConnector, OutsideEgress, Refusal, OUTSIDE_EGRESS_VAR};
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
    /// The client has an outside egress map and this non-loopback `host:port` is not in it. Nothing was resolved
    /// or connected. It names the host and port only, never the URL's path or query.
    EgressNotDeclared { host: String, port: u16 },
    /// `MELT_OUTSIDE_EGRESS` does not parse, so this client sends nothing. It names the variable and the entry.
    Egress(String),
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
            ClientError::EgressNotDeclared { host, port } => write!(
                f,
                "{host}:{port} is not a declared outside egress host ({OUTSIDE_EGRESS_VAR}), so nothing was sent"
            ),
            ClientError::Egress(m) => write!(f, "outside egress refused: {m}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Where a client's `https` trust comes from: nothing, the caller's PEM, or the public roots.
enum Trust {
    None,
    Pem(rustls::RootCertStore),
    Public,
}

/// The error for a second trust source: a client trusts the caller's PEM or the public roots, never both.
fn both_trust() -> ClientError {
    ClientError::BadTrust(
        "trust_pem and trust_public_roots are exclusive: a client trusts the caller's PEM or the public roots, never both"
            .into(),
    )
}

/// The Mozilla root set compiled in from `webpki-roots`, for a client built with `trust_public_roots`.
fn public_roots() -> rustls::RootCertStore {
    rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

/// Settings for a `Client`.
pub struct ClientBuilder {
    trust: Trust,
    timeout: Duration,
    connect_timeout: Duration,
    bearer: Option<String>,
    egress: Option<OutsideEgress>,
}

impl ClientBuilder {
    /// Trust the certificate authorities in this PEM for `https`. Nothing else is trusted. After
    /// `trust_public_roots` it returns `ClientError::BadTrust`.
    pub fn trust_pem(mut self, ca_pem: &[u8]) -> Result<ClientBuilder, ClientError> {
        if !matches!(self.trust, Trust::None) {
            return Err(both_trust());
        }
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
        self.trust = Trust::Pem(roots);
        Ok(self)
    }

    /// Trust the Mozilla root set compiled in from the `webpki-roots` crate for `https`, for a
    /// public endpoint. Never an operating system store. Opt-in: a client without it or
    /// `trust_pem` still refuses `https`. After `trust_pem` it returns `ClientError::BadTrust`,
    /// so a link that trusts one private authority is never widened to the public set.
    pub fn trust_public_roots(mut self) -> Result<ClientBuilder, ClientError> {
        if !matches!(self.trust, Trust::None) {
            return Err(both_trust());
        }
        self.trust = Trust::Public;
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

    /// Connect each declared outside `host:port` through its relay listen port on `127.0.0.1`, keep the TLS name
    /// and the `Host` header the real host's, send a loopback host as before, and refuse any other host with
    /// `ClientError::EgressNotDeclared` before any DNS lookup or connect. Without this call, `build` reads
    /// `MELT_OUTSIDE_EGRESS` from the environment (melt/docs/design/http.md, "Client").
    pub fn outside_egress(mut self, map: OutsideEgress) -> ClientBuilder {
        self.egress = Some(map);
        self
    }

    /// Build the client. With no `outside_egress` call it takes `MELT_OUTSIDE_EGRESS` from the environment; unset,
    /// the client connects to each URL's own host. A variable that does not parse makes every `send` fail with
    /// `ClientError::Egress`, never a fallback to a direct connect.
    pub fn build(self) -> Client {
        let trusted = !matches!(self.trust, Trust::None);
        let roots = match self.trust {
            Trust::None => rustls::RootCertStore::empty(),
            Trust::Pem(roots) => roots,
            Trust::Public => public_roots(),
        };
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(self.connect_timeout));
        let egress: Egress = match self.egress {
            Some(map) => Some(Arc::new(Ok(map))),
            None => OutsideEgress::from_env().transpose().map(Arc::new),
        };
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_all_versions()
            .wrap_connector(EgressConnector {
                inner: http,
                egress,
            });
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
    inner: hyper_util::client::legacy::Client<HttpsConnector<EgressConnector>, Body>,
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
            trust: Trust::None,
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            bearer: None,
            egress: None,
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
            Ok(Err(e)) => {
                return Err(refusal(&e).unwrap_or_else(|| ClientError::Transport(chain(&e))))
            }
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
/// loopback host, so a credential never crosses a network in the clear. `https` needs trust (`trusted`): the caller's
/// PEM authority or the opt-in public roots, since there are no operating system roots. `what` names the URL in the
/// error.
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
            "{what} is https, so the config needs trust_pem or trust_public_roots: nothing is trusted by default"
        )),
        Some("http") if is_loopback_host(host) => Ok(()),
        Some("http") => Err(format!(
            "{what} is plain http to {host:?}, which is not loopback, so the bearer token would cross a network in the clear. Use https with trust_pem or trust_public_roots"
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

/// The outside egress refusal the connector returned, if that is why the request failed. It happened before any
/// DNS lookup or connect.
fn refusal(e: &(dyn std::error::Error + 'static)) -> Option<ClientError> {
    let mut cur = Some(e);
    while let Some(c) = cur {
        if let Some(r) = c.downcast_ref::<Refusal>() {
            return Some(match r {
                Refusal::NotDeclared { host, port } => ClientError::EgressNotDeclared {
                    host: host.clone(),
                    port: *port,
                },
                Refusal::Malformed(m) => ClientError::Egress(m.to_string()),
            });
        }
        cur = c.source();
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;

    fn subjects(store: &rustls::RootCertStore) -> Vec<Vec<u8>> {
        store
            .roots
            .iter()
            .map(|r| r.subject.as_ref().to_vec())
            .collect()
    }

    /// The DER of an RDN sequence's CN value appears inside the subject, so a byte search finds the name.
    fn holds(store: &rustls::RootCertStore, cn: &str) -> bool {
        subjects(store)
            .iter()
            .any(|s| s.windows(cn.len()).any(|w| w == cn.as_bytes()))
    }

    #[test]
    fn trust_public_roots_loads_the_bundled_mozilla_roots() {
        let b = Client::builder()
            .trust_public_roots()
            .expect("public roots");
        let store = match b.trust {
            Trust::Public => public_roots(),
            _ => panic!("trust_public_roots must select the public roots"),
        };
        assert_eq!(store.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert!(store.len() > 100, "only {} anchors", store.len());
        assert!(holds(&store, "ISRG Root X1"), "ISRG Root X1 missing");
        assert!(holds(&store, "GTS Root R4"), "GTS Root R4 missing");
    }

    /// A self-signed authority from openssl, as the integration tests' make_certs does, so `trust_pem` accepts it.
    fn test_ca() -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("melt-http-unit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-days",
                "2",
                "-subj",
                "/CN=melt-unit-ca",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign",
            ])
            .current_dir(&dir)
            .output()
            .expect("openssl runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let pem = std::fs::read(dir.join("ca.pem")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        pem
    }

    fn is_both(r: Result<ClientBuilder, ClientError>) -> bool {
        matches!(r, Err(ClientError::BadTrust(m)) if m.contains("trust_pem") && m.contains("trust_public_roots"))
    }

    #[test]
    fn trust_pem_after_trust_public_roots_is_refused() {
        let b = Client::builder()
            .trust_public_roots()
            .expect("public roots");
        assert!(is_both(b.trust_pem(&test_ca())));
    }

    #[test]
    fn trust_public_roots_after_trust_pem_is_refused() {
        let b = Client::builder().trust_pem(&test_ca()).expect("test ca");
        assert!(is_both(b.trust_public_roots()));
    }

    #[test]
    fn check_url_names_both_trust_options_for_https() {
        let e = check_url("the url", "https://api.example.com/v1", false).unwrap_err();
        assert!(
            e.contains("trust_pem") && e.contains("trust_public_roots"),
            "{e}"
        );
        assert!(check_url("the url", "https://api.example.com/v1", true).is_ok());
        assert!(check_url("the url", "http://api.example.com/v1", true).is_err());
        assert!(check_url("the url", "http://127.0.0.1:8080/v1", false).is_ok());
    }
}
