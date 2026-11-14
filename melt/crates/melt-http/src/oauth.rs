//! The OAuth 2.0 client-credentials token provider (RFC 6749 section 4.4), behind the `oauth` feature.
//!
//! [`ClientCredentials`] posts the grant, form-encoded, to a token URL through [`crate::Client`] only. The default
//! token URL is Microsoft Entra ID's v2.0 endpoint for a tenant ([`entra_token_url`]). The client proves itself with
//! either a client secret or an RFC 7523 client assertion: an RS256 JWT with `aud` the token URL, `iss` and `sub` the
//! client id, a fresh `jti`, `nbf` and `iat` now, `exp` [`ASSERTION_LIFETIME`] later, and an `x5t#S256` header (the
//! base64url SHA-256 of the certificate).
//!
//! Custody. The client secret, or the certificate and its private key as one PEM bundle, lives in melt-cred. The
//! provider reads it through a melt-lease scope at each token fetch: one lease, read once, revoked. It is held as a
//! `melt_lease::Secret`, and the secret, the parsed key and the signed assertion are dropped, zeroed where melt holds
//! the buffer, once the request body is built. A config names only the lease socket and scope, the client id, the
//! OAuth scope and the token URL. No `Debug`, `Display` or error here holds the secret, the key, the assertion or the
//! token. A refusal carries the OAuth `error` code from the RFC 6749 set and the endpoint's correlation and trace ids,
//! never its `error_description`.
//!
//! Trust. The token URL obeys [`crate::check_url`]: `https` with the caller's `trust_pem` or the opt-in
//! `trust_public_roots` (never both), or plain `http` to a loopback host. Transport errors, timeouts, 429 and 5xx are retried with [`crate::retry_delay`] (the doubling
//! backoff and a capped `Retry-After`) up to `max_attempts` tries. A 400 or 401 fails at once with its OAuth code.
//!
//! The access token is cached by [`crate::RefreshingToken`]: until `expires_in` minus the skew, one fetch at a time.
//! Each fetch builds its own client, so a provider shared between runtimes never reuses a pooled connection that
//! belongs to another runtime. See `docs/design/http.md`, "Token providers", and `docs/decisions.md`, 2026-11-13.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use melt_lease::{LeaseClient, Secret};
use ring::rand::SystemRandom;
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::token::{
    AccessToken, Fetch, Fetched, RefreshingToken, TokenError, TokenFuture, TokenProvider,
};
use crate::{check_url, full, header, request, retry_delay, Bytes, Client, ClientError, Method};

/// Microsoft Entra ID's authority, the host of the default token URL.
pub const ENTRA_AUTHORITY: &str = "https://login.microsoftonline.com";
/// The Microsoft Graph application scope.
pub const GRAPH_SCOPE: &str = "https://graph.microsoft.com/.default";
/// The `client_assertion_type` of an RFC 7523 JWT assertion.
pub const ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
/// From `nbf` to `exp` of a client assertion. Within the ten minutes Entra ID accepts.
pub const ASSERTION_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// The ttl a lease read asks for. The read follows at once and the lease is revoked after it.
const LEASE_TTL: Duration = Duration::from_secs(30);
/// The RFC 6749 section 5.2 error codes, and the two section 4.1.2.1 codes servers also send. Any other code reads
/// `other_error`, so an endpoint cannot put arbitrary text into an error.
const OAUTH_ERRORS: &[&str] = &[
    "invalid_request",
    "invalid_client",
    "invalid_grant",
    "unauthorized_client",
    "unsupported_grant_type",
    "invalid_scope",
    "server_error",
    "temporarily_unavailable",
];
/// The longest correlation or trace id kept, the length of a GUID.
const MAX_ID_LEN: usize = 36;

/// The Entra ID v2.0 token URL of `tenant`: `https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token`. The
/// tenant is a GUID or a domain name, so anything but ASCII letters, digits, `.` and `-` is refused.
pub fn entra_token_url(tenant: &str) -> Result<String, String> {
    let ok = !tenant.is_empty()
        && tenant.len() <= 253
        && tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !ok {
        return Err("the tenant must be a GUID or a domain name".into());
    }
    Ok(format!("{ENTRA_AUTHORITY}/{tenant}/oauth2/v2.0/token"))
}

/// What the lease scope holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// The client secret, as UTF-8.
    Secret,
    /// One PEM bundle: the app registration's certificate (the first `CERTIFICATE` block) and its RSA private key
    /// (`PRIVATE KEY`, PKCS#8, or `RSA PRIVATE KEY`, PKCS#1). The provider signs an RS256 client assertion with it.
    Certificate,
}

/// The melt-cred lease socket and the scope the credential is leased under. A worker that is a scaled replica takes
/// the socket from `melt_worker::replica_lease::ReplicaLease`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseScope {
    pub socket: PathBuf,
    pub scope: String,
}

/// The settings of a [`ClientCredentials`]. It holds no secret: only where to lease one.
pub struct ClientCredentialsConfig {
    /// The token endpoint. [`entra_token_url`] gives Entra ID's.
    pub token_url: String,
    pub client_id: String,
    /// The OAuth scope asked for, such as [`GRAPH_SCOPE`].
    pub scope: String,
    pub credential: CredentialKind,
    pub lease: LeaseScope,
    /// The certificate authorities trusted for an `https` token URL, as PEM. There are no operating system roots;
    /// the one exception is the opt-in `trust_public_roots`, which this excludes.
    pub trust_pem: Option<Vec<u8>>,
    /// Trust the Mozilla root set compiled into melt-http for an `https` token URL on a public endpoint such as
    /// Entra ID ([`crate::ClientBuilder::trust_public_roots`]). Off by default. Exclusive with `trust_pem`.
    pub trust_public_roots: bool,
    /// The deadline for one token request, body included.
    pub timeout: Duration,
    /// Tries per fetch, the first included.
    pub max_attempts: u32,
    pub backoff_base: Duration,
    /// The longest wait between two tries, for the doubling backoff and for `Retry-After` alike.
    pub backoff_cap: Duration,
    /// Refresh this long before the token expires. Never below [`crate::MIN_SKEW`].
    pub skew: Duration,
    pub max_response_bytes: usize,
}

impl ClientCredentialsConfig {
    /// Defaults for everything but the token URL, the client id, the OAuth scope, the credential kind and its lease.
    pub fn new(
        token_url: &str,
        client_id: &str,
        scope: &str,
        credential: CredentialKind,
        lease: LeaseScope,
    ) -> ClientCredentialsConfig {
        ClientCredentialsConfig {
            token_url: token_url.into(),
            client_id: client_id.into(),
            scope: scope.into(),
            credential,
            lease,
            trust_pem: None,
            trust_public_roots: false,
            timeout: Duration::from_secs(30),
            max_attempts: 5,
            backoff_base: Duration::from_millis(200),
            backoff_cap: Duration::from_secs(30),
            skew: crate::DEFAULT_SKEW,
            max_response_bytes: 64 * 1024,
        }
    }

    /// Refuses a config the provider cannot run safely. No request is sent and no lease is taken.
    pub fn check(&self) -> Result<(), String> {
        if self.trust_pem.is_some() && self.trust_public_roots {
            return Err(
                "trust_pem and trust_public_roots are exclusive: trust the caller's PEM or the public roots, never both"
                    .into(),
            );
        }
        let trusted = self.trust_pem.is_some() || self.trust_public_roots;
        check_url("the token URL", &self.token_url, trusted)?;
        if self.token_url.contains('#') {
            return Err("the token URL must not have a fragment".into());
        }
        let printable = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic());
        if !printable(&self.client_id) {
            return Err("the client id must be printable ASCII with no space".into());
        }
        if self.scope.trim().is_empty() || self.scope.chars().any(char::is_control) {
            return Err("the OAuth scope must not be empty or hold control characters".into());
        }
        melt_lease::check_scope(&self.lease.scope)
            .map_err(|_| "the lease scope is not a melt-lease scope name".to_string())?;
        if self.lease.socket.as_os_str().is_empty() {
            return Err("the lease socket must not be empty".into());
        }
        if self.timeout.is_zero() {
            return Err("timeout must be more than zero".into());
        }
        if self.max_attempts == 0 {
            return Err("max_attempts must be at least 1".into());
        }
        if self.backoff_cap < self.backoff_base {
            return Err("backoff_cap must not be less than backoff_base".into());
        }
        if self.max_response_bytes == 0 {
            return Err("max_response_bytes must be more than zero".into());
        }
        Ok(())
    }
}

impl fmt::Debug for ClientCredentialsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentialsConfig")
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id)
            .field("scope", &self.scope)
            .field("credential", &self.credential)
            .field("lease", &self.lease)
            .field("trusted", &self.trust_pem.is_some())
            .field("max_attempts", &self.max_attempts)
            .finish_non_exhaustive()
    }
}

/// An OAuth 2.0 client-credentials [`TokenProvider`]. See the module documentation.
pub struct ClientCredentials {
    cfg: Arc<ClientCredentialsConfig>,
    cache: RefreshingToken,
}

impl fmt::Debug for ClientCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentials")
            .field("cfg", &self.cfg)
            .field("cache", &self.cache)
            .finish()
    }
}

impl ClientCredentials {
    /// A provider for `cfg`. Refuses a config that fails [`ClientCredentialsConfig::check`] or a `trust_pem` that holds
    /// no certificate. No lease is taken and no request is sent until the first `token()` call.
    pub fn new(cfg: ClientCredentialsConfig) -> Result<ClientCredentials, TokenError> {
        cfg.check().map_err(TokenError::Config)?;
        if let Some(pem) = &cfg.trust_pem {
            Client::builder()
                .trust_pem(pem)
                .map_err(|e| TokenError::Config(format!("trust_pem: {e}")))?;
        }
        if cfg.trust_public_roots {
            Client::builder()
                .trust_public_roots()
                .map_err(|e| TokenError::Config(format!("trust_public_roots: {e}")))?;
        }
        let cfg = Arc::new(cfg);
        let shared = cfg.clone();
        let fetch: Fetch = Arc::new(move || {
            let cfg = shared.clone();
            Box::pin(async move { fetch_token(&cfg).await })
        });
        let cache = RefreshingToken::new(format!("client-credentials {}", cfg.client_id), fetch)
            .with_skew(cfg.skew);
        Ok(ClientCredentials { cfg, cache })
    }

    /// Read the time from `clock` for the token cache, for a test.
    pub fn with_clock(
        mut self,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> ClientCredentials {
        self.cache = self.cache.with_clock(clock);
        self
    }
}

impl TokenProvider for ClientCredentials {
    fn token(&self) -> TokenFuture<'_> {
        self.cache.token()
    }

    fn invalidate(&self) {
        self.cache.invalidate()
    }
}

/// One try of the token request, when it did not succeed.
enum Attempt {
    Again {
        why: String,
        retry_after: Option<String>,
    },
    Fatal(TokenError),
}

/// One fetch: lease the credential, build the body, drop the credential, then post with the retry bound.
async fn fetch_token(cfg: &ClientCredentialsConfig) -> Result<Fetched, TokenError> {
    let body = {
        let secret = read_lease(&cfg.lease).await?;
        build_form(cfg, &secret)?
        // `secret` is dropped here, and zeroed (melt_lease::Secret), before any request is sent.
    };
    let mut builder = Client::builder()
        .timeout(cfg.timeout)
        .connect_timeout(cfg.timeout.min(Duration::from_secs(10)));
    if let Some(pem) = &cfg.trust_pem {
        builder = builder
            .trust_pem(pem)
            .map_err(|e| TokenError::Config(format!("trust_pem: {e}")))?;
    }
    if cfg.trust_public_roots {
        builder = builder
            .trust_public_roots()
            .map_err(|e| TokenError::Config(format!("trust_public_roots: {e}")))?;
    }
    let client = builder.build();
    let mut last = String::new();
    for n in 1..=cfg.max_attempts {
        match attempt(&client, cfg, &body).await {
            Ok(got) => return Ok(got),
            Err(Attempt::Fatal(e)) => return Err(e),
            Err(Attempt::Again { why, retry_after }) => {
                last = why;
                if n < cfg.max_attempts {
                    tokio::time::sleep(retry_delay(
                        cfg.backoff_base,
                        cfg.backoff_cap,
                        n,
                        retry_after.as_deref(),
                    ))
                    .await;
                }
            }
        }
    }
    Err(TokenError::Unavailable(format!(
        "the token request failed {} times, the retry bound: {last}",
        cfg.max_attempts
    )))
}

/// One lease on the scope, read once and revoked, on a blocking thread. Nothing is written to disk.
async fn read_lease(lease: &LeaseScope) -> Result<Secret, TokenError> {
    let lease = lease.clone();
    tokio::task::spawn_blocking(move || read_scope(&lease))
        .await
        .map_err(|_| TokenError::Credential("the lease read did not finish".into()))?
}

fn read_scope(lease: &LeaseScope) -> Result<Secret, TokenError> {
    let mut c = LeaseClient::connect(&lease.socket).map_err(|e| {
        TokenError::Credential(format!("lease socket {}: {e}", lease.socket.display()))
    })?;
    let grant = c
        .issue(&lease.scope, LEASE_TTL)
        .map_err(|e| TokenError::Credential(format!("lease on {}: {e}", lease.scope)))?;
    let secret = c
        .read(&grant.id)
        .map_err(|e| TokenError::Credential(format!("lease read on {}: {e}", lease.scope)));
    // Revoked whether or not the read succeeded. A failed revoke leaves a lease that expires within LEASE_TTL.
    let _ = c.revoke(&grant.id);
    secret
}

/// `application/x-www-form-urlencoded` of one value: unreserved bytes as they are, space as `+`, the rest `%XX`.
fn form_encode(out: &mut String, value: &[u8]) {
    for &b in value {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 15) as usize] as char);
            }
        }
    }
}

/// The grant's form body. The buffer is sized once up front, so it never reallocates and leaves no unzeroed copy of
/// the secret or the assertion behind.
fn build_form(
    cfg: &ClientCredentialsConfig,
    secret: &Secret,
) -> Result<Zeroizing<Vec<u8>>, TokenError> {
    let assertion = match cfg.credential {
        CredentialKind::Secret => None,
        CredentialKind::Certificate => Some(sign_assertion(cfg, secret)?),
    };
    let mut fields: Vec<(&str, &[u8])> = vec![
        ("grant_type", b"client_credentials"),
        ("client_id", cfg.client_id.as_bytes()),
        ("scope", cfg.scope.as_bytes()),
    ];
    match &assertion {
        None => {
            if std::str::from_utf8(secret.expose()).is_err() {
                return Err(TokenError::Credential(
                    "the leased client secret is not UTF-8".into(),
                ));
            }
            fields.push(("client_secret", secret.expose()));
        }
        Some(a) => {
            fields.push(("client_assertion_type", ASSERTION_TYPE.as_bytes()));
            fields.push(("client_assertion", a.as_bytes()));
        }
    }
    let cap: usize = fields.iter().map(|(k, v)| k.len() + 2 + 3 * v.len()).sum();
    let mut out = Zeroizing::new(String::with_capacity(cap));
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        form_encode(&mut out, v);
    }
    let bytes = std::mem::take(&mut *out).into_bytes();
    Ok(Zeroizing::new(bytes))
}

/// The RFC 7523 client assertion, signed RS256 with the leased key. The parsed key and the ring key pair are dropped
/// before this returns.
fn sign_assertion(
    cfg: &ClientCredentialsConfig,
    secret: &Secret,
) -> Result<Zeroizing<String>, TokenError> {
    let pem = secret.expose();
    let cert = CertificateDer::pem_slice_iter(pem)
        .next()
        .and_then(Result::ok)
        .ok_or_else(|| {
            TokenError::Credential("the leased certificate bundle holds no certificate".into())
        })?;
    let thumbprint = URL_SAFE_NO_PAD.encode(Sha256::digest(cert.as_ref()));
    let pair = {
        let key = PrivateKeyDer::from_pem_slice(pem).map_err(|_| {
            TokenError::Credential("the leased certificate bundle holds no private key".into())
        })?;
        let pair = match &key {
            PrivateKeyDer::Pkcs8(k) => RsaKeyPair::from_pkcs8(k.secret_pkcs8_der()),
            PrivateKeyDer::Pkcs1(k) => RsaKeyPair::from_der(k.secret_pkcs1_der()),
            _ => {
                return Err(TokenError::Credential(
                    "the leased private key is not an RSA key".into(),
                ))
            }
        };
        pair.map_err(|_| TokenError::Credential("the leased RSA private key does not load".into()))?
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| TokenError::Credential("the system clock is before 1970".into()))?
        .as_secs();
    let head = serde_json::json!({"alg": "RS256", "typ": "JWT", "x5t#S256": thumbprint});
    let claims = serde_json::json!({
        "aud": cfg.token_url,
        "iss": cfg.client_id,
        "sub": cfg.client_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "nbf": now,
        "iat": now,
        "exp": now + ASSERTION_LIFETIME.as_secs(),
    });
    let head = URL_SAFE_NO_PAD.encode(head.to_string());
    let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
    let sig_len = pair.public().modulus_len();
    let mut out = Zeroizing::new(String::with_capacity(
        head.len() + claims.len() + 2 + sig_len.div_ceil(3) * 4,
    ));
    out.push_str(&head);
    out.push('.');
    out.push_str(&claims);
    let mut sig = vec![0u8; sig_len];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        out.as_bytes(),
        &mut sig,
    )
    .map_err(|_| TokenError::Credential("signing the client assertion failed".into()))?;
    drop(pair);
    out.push('.');
    out.push_str(&URL_SAFE_NO_PAD.encode(&sig));
    Ok(out)
}

fn send_error(e: ClientError) -> Attempt {
    match e {
        ClientError::Timeout | ClientError::Transport(_) => Attempt::Again {
            why: e.to_string(),
            retry_after: None,
        },
        ClientError::TooLarge => Attempt::Fatal(TokenError::Unavailable(
            "the token response is over max_response_bytes".into(),
        )),
        other => Attempt::Fatal(TokenError::Config(other.to_string())),
    }
}

async fn attempt(
    client: &Client,
    cfg: &ClientCredentialsConfig,
    body: &[u8],
) -> Result<Fetched, Attempt> {
    let mut req = request(
        Method::POST,
        &cfg.token_url,
        full(Bytes::copy_from_slice(body)),
    )
    .map_err(|e| Attempt::Fatal(TokenError::Config(e.to_string())))?;
    let headers = req.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    headers.insert(
        header::ACCEPT,
        header::HeaderValue::from_static("application/json"),
    );
    let resp = client.send(req, None).await.map_err(send_error)?;
    let status = resp.status().as_u16();
    let retry_after = resp.header("retry-after").map(str::to_owned);
    let body = resp
        .bytes(cfg.max_response_bytes)
        .await
        .map_err(send_error)?;
    if status == 429 || (500..600).contains(&status) {
        return Err(Attempt::Again {
            why: format!("HTTP {status}"),
            retry_after,
        });
    }
    if status == 400 || status == 401 {
        return Err(Attempt::Fatal(refusal(status, &body)));
    }
    if !(200..300).contains(&status) {
        return Err(Attempt::Fatal(TokenError::Unavailable(format!(
            "HTTP {status}, which is not retried"
        ))));
    }
    parse_token(&body).map_err(Attempt::Fatal)
}

fn parse_token(body: &[u8]) -> Result<Fetched, TokenError> {
    let v: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| TokenError::Unavailable("the token response is not JSON".into()))?;
    let token = v
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| TokenError::Unavailable("the token response has no access_token".into()))?;
    if let Some(kind) = v.get("token_type") {
        if !kind
            .as_str()
            .is_some_and(|k| k.eq_ignore_ascii_case("bearer"))
        {
            return Err(TokenError::Unavailable(
                "the token response's token_type is not Bearer".into(),
            ));
        }
    }
    let expires_in = match v.get("expires_in") {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
    .ok_or_else(|| TokenError::Unavailable("the token response has no usable expires_in".into()))?;
    Ok(Fetched {
        token: AccessToken::new(token),
        expires_in: Duration::from_secs(expires_in),
    })
}

/// A 400 or 401 from the token endpoint. Keeps the OAuth code (from the RFC set) and the endpoint's ids only.
fn refusal(status: u16, body: &[u8]) -> TokenError {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let code = v
        .get("error")
        .and_then(serde_json::Value::as_str)
        .and_then(|c| OAUTH_ERRORS.iter().copied().find(|k| *k == c))
        .unwrap_or("other_error");
    TokenError::Refused {
        status,
        code: code.to_string(),
        correlation_id: safe_id(v.get("correlation_id")),
        trace_id: safe_id(v.get("trace_id")),
    }
}

/// An endpoint id kept only when it is hex and dashes, at most a GUID long.
fn safe_id(v: Option<&serde_json::Value>) -> Option<String> {
    let s = v?.as_str()?;
    let ok = !s.is_empty()
        && s.len() <= MAX_ID_LEN
        && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    ok.then(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_takes_public_roots_alone_and_refuses_both_trust_options() {
        let cfg = || {
            ClientCredentialsConfig::new(
                &entra_token_url("contoso.onmicrosoft.com").unwrap(),
                "11111111-2222-3333-4444-555555555555",
                GRAPH_SCOPE,
                CredentialKind::Secret,
                LeaseScope {
                    socket: PathBuf::from("/nonexistent/lease.sock"),
                    scope: "graph-secret".into(),
                },
            )
        };
        let untrusted = cfg().check().unwrap_err();
        assert!(untrusted.contains("trust_public_roots"), "{untrusted}");
        let public = ClientCredentialsConfig {
            trust_public_roots: true,
            ..cfg()
        };
        assert_eq!(public.check(), Ok(()));
        let both = ClientCredentialsConfig {
            trust_pem: Some(b"pem".to_vec()),
            trust_public_roots: true,
            ..cfg()
        };
        let e = both.check().unwrap_err();
        assert!(
            e.contains("trust_pem") && e.contains("trust_public_roots"),
            "{e}"
        );
    }

    #[test]
    fn the_entra_url_takes_a_tenant_and_refuses_anything_else() {
        assert_eq!(
            entra_token_url("contoso.onmicrosoft.com").unwrap(),
            "https://login.microsoftonline.com/contoso.onmicrosoft.com/oauth2/v2.0/token"
        );
        assert!(entra_token_url("11111111-2222-3333-4444-555555555555").is_ok());
        for bad in ["", "a/b", "evil.com?x=", "a b", "x#y"] {
            assert!(entra_token_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn form_encoding_escapes_every_reserved_byte() {
        let mut out = String::new();
        form_encode(&mut out, b"a b&c=d+e/f%g~h.i_j-k*");
        assert_eq!(out, "a+b%26c%3Dd%2Be%2Ff%25g%7Eh.i_j-k*");
    }

    #[test]
    fn a_refusal_keeps_only_the_rfc_code_and_hex_ids() {
        let body = br#"{"error":"invalid_client","error_description":"AADSTS7000215 secret-CANARY","correlation_id":"0b1c2d3e-0000-4000-8000-123456789abc","trace_id":"not hex at all"}"#;
        match refusal(401, body) {
            TokenError::Refused {
                status,
                code,
                correlation_id,
                trace_id,
            } => {
                assert_eq!(status, 401);
                assert_eq!(code, "invalid_client");
                assert_eq!(
                    correlation_id.as_deref(),
                    Some("0b1c2d3e-0000-4000-8000-123456789abc")
                );
                assert_eq!(trace_id, None);
            }
            other => panic!("{other:?}"),
        }
        let odd = refusal(400, br#"{"error":"secret-CANARY"}"#);
        assert!(!odd.to_string().contains("CANARY"), "{odd}");
        assert!(odd.to_string().contains("other_error"));
    }

    #[test]
    fn a_token_response_needs_a_bearer_token_and_a_lifetime() {
        let ok = parse_token(br#"{"token_type":"Bearer","expires_in":3599,"access_token":"t"}"#)
            .unwrap();
        assert_eq!(ok.expires_in, Duration::from_secs(3599));
        assert!(parse_token(br#"{"expires_in":"60","access_token":"t"}"#).is_ok());
        for bad in [
            &br#"{"expires_in":60}"#[..],
            br#"{"access_token":"t"}"#,
            br#"{"token_type":"mac","expires_in":60,"access_token":"t"}"#,
            b"nope",
        ] {
            assert!(parse_token(bad).is_err());
        }
    }
}
