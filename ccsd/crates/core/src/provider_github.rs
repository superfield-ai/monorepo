//! A GitHub App installation-token adapter behind the provider interface
//! (ADR 0002, "GitHub App installation token").
//!
//! This is a [`ProviderAdapter`], so it runs in a provider broker process and
//! talks to core only through the provider wire (`provider_client.rs`). Core
//! sees the scopes, the provider's own expiry and a digest of the handle. The
//! installation token is the credential and is also the revocation handle
//! (GitHub revokes a token by `DELETE /installation/token` with that token).
//!
//! Honest scope. Built against a fixture GitHub App server only:
//!
//! * The transport is a trait. [`TlsTransport`] speaks HTTP/1.1 over rustls
//!   to one address with a configured root store. No real GitHub host, App key
//!   or installation was used.
//! * The App JWT signer is a trait ([`AppJwtSigner`]). The real RS256 signer is
//!   core's typed operation (ADR 0002 says core signs the App JWT):
//!   `Runtime::sign_app_jwt` in `app_jwt.rs`, reached over core's socket by
//!   `provider_client::CoreAppSigner`. No signer here holds a private key. It
//!   is proven with a test RSA key against the fixture server, not a real App.
//! * GitHub fixes an installation token's lifetime at one hour. The adapter
//!   reports the expiry GitHub returns and never shortens it. A policy that
//!   does not explicitly allow the provider window refuses the issuance in
//!   core, as the ADR requires.
//! * `inspect` reconciliation of an ambiguous mint asks the operation lookup
//!   `GET /ccsd/operations/ID`, where the mint sent `X-CCSD-Operation: ID`.
//!   The FIXTURE server implements that lookup. Real GitHub has no such
//!   endpoint and lists no installation tokens, so against it the answer is a
//!   404 and `inspect` reports unknown. Whether any real provider path can
//!   find a lost token is not proven.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::provider::{
    InspectOutcome, MintIntent, ProviderAdapter, ProviderCapabilities, ProviderError,
    ProviderGrant, RevocationMode, RevokeOutcome, ScopeAssurance,
};
use crate::runtime::Clock;

/// How long one HTTP exchange may take.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// The most response bytes the adapter reads.
const MAX_RESPONSE: usize = 262_144;
/// The header that names the operation a mint belongs to, so `inspect` can find it.
const OPERATION_HEADER: &str = "X-CCSD-Operation";
/// How long an App JWT is valid, at most (GitHub's limit is ten minutes).
const JWT_LIFETIME_SECS: u64 = 540;

/// Why a request produced no response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    /// The request was certainly not sent: nothing could have been created.
    NotSent,
    /// The request may have been received and the answer was lost.
    Ambiguous,
}

pub struct HttpRequest {
    pub method: &'static str,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// One HTTP exchange. Implementations bound it in time and size.
pub trait HttpTransport {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError>;
}

/// Signs the App JWT's signing input with RS256. The real signer is core's
/// typed operation (`provider_client::CoreAppSigner`). The adapter never holds
/// an App private key itself.
pub trait AppJwtSigner {
    fn sign_rs256(&self, signing_input: &[u8]) -> Option<Vec<u8>>;
}

pub struct GithubApp<T, S> {
    pub app_id: u64,
    pub installation_id: u64,
    pub transport: T,
    pub signer: S,
    pub clock: Clock,
    /// Scopes this installation may be asked for, as `permission:level`.
    pub scopes: BTreeSet<String>,
}

/// `contents:read` becomes `("contents", "read")`. Only `read` and `write` are
/// levels an installation token can carry.
fn permission_of(scope: &str) -> Option<(&str, &str)> {
    let (name, level) = scope.split_once(':')?;
    let ok_name = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    (ok_name && matches!(level, "read" | "write")).then_some((name, level))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn b64url(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if c.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        }
        if c.len() > 2 {
            out.push(T[n as usize & 63] as char);
        }
    }
    out
}

/// Seconds since the epoch for `YYYY-MM-DDTHH:MM:SSZ`, the form GitHub returns.
pub fn parse_utc(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    // Days from civil, proleptic Gregorian.
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + se).ok()
}

impl<T: HttpTransport, S: AppJwtSigner> GithubApp<T, S> {
    /// The App JWT for one call. It is a bearer credential with broader
    /// authority than the installation token, so it is built per call, sent
    /// once and never stored or printed.
    fn app_jwt(&self) -> Option<Zeroizing<String>> {
        let now = (self.clock)();
        let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = b64url(
            json!({
                "iat": now.saturating_sub(60),
                "exp": now + JWT_LIFETIME_SECS,
                "iss": self.app_id,
            })
            .to_string()
            .as_bytes(),
        );
        let input = format!("{header}.{payload}");
        let sig = self.signer.sign_rs256(input.as_bytes())?;
        Some(Zeroizing::new(format!("{input}.{}", b64url(&sig))))
    }

    fn common_headers(auth: &str) -> Vec<(String, String)> {
        vec![
            ("Authorization".into(), format!("Bearer {auth}")),
            ("Accept".into(), "application/vnd.github+json".into()),
            ("X-GitHub-Api-Version".into(), "2022-11-28".into()),
            ("User-Agent".into(), "ccsd-provider-broker".into()),
        ]
    }
}

impl<T: HttpTransport, S: AppJwtSigner> ProviderAdapter for GithubApp<T, S> {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(ProviderCapabilities {
            scopes: self.scopes.clone(),
            // GitHub fixes the lifetime at one hour, so the window is exactly that.
            min_lifetime_secs: 3600,
            max_lifetime_secs: 3600,
            revocation: RevocationMode::Supported,
        })
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        let mut perms = serde_json::Map::new();
        for s in &intent.scopes {
            let (name, level) = permission_of(s).ok_or(ProviderError::NotIssued)?;
            perms.insert(name.to_string(), json!(level));
        }
        if perms.is_empty() {
            return Err(ProviderError::NotIssued);
        }
        let jwt = self.app_jwt().ok_or(ProviderError::NotIssued)?;
        let mut headers = Self::common_headers(&jwt);
        headers.push(("Content-Type".into(), "application/json".into()));
        headers.push((OPERATION_HEADER.into(), hex(&intent.operation_id)));
        let req = HttpRequest {
            method: "POST",
            path: format!("/app/installations/{}/access_tokens", self.installation_id),
            headers,
            body: json!({ "permissions": Value::Object(perms) })
                .to_string()
                .into_bytes(),
        };
        let resp = self.transport.send(&req).map_err(|e| match e {
            TransportError::NotSent => ProviderError::NotIssued,
            TransportError::Ambiguous => ProviderError::Ambiguous,
        })?;
        match resp.status {
            201 => {}
            // A server error may have created a token before it failed.
            500..=599 => return Err(ProviderError::Ambiguous),
            // The request was understood and refused: nothing was issued.
            _ => return Err(ProviderError::NotIssued),
        }
        let body: Value =
            serde_json::from_slice(&resp.body).map_err(|_| ProviderError::Ambiguous)?;
        let token = body["token"].as_str().ok_or(ProviderError::Ambiguous)?;
        let expires = body["expires_at"]
            .as_str()
            .and_then(parse_utc)
            .ok_or(ProviderError::Ambiguous)?;
        // The scopes GitHub says it granted, never the ones that were asked.
        let (granted, assurance) = match body["permissions"].as_object() {
            Some(m) if !m.is_empty() => (
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|l| format!("{k}:{l}")))
                    .collect::<BTreeSet<_>>(),
                ScopeAssurance::Verified,
            ),
            _ => (BTreeSet::new(), ScopeAssurance::Unverified),
        };
        Ok(ProviderGrant {
            secret: Zeroizing::new(token.as_bytes().to_vec()),
            handle: Zeroizing::new(token.as_bytes().to_vec()),
            granted_scopes: granted,
            provider_expires_at: expires,
            scope_assurance: assurance,
        })
    }

    fn inspect(&self, operation_id: &[u8; 16]) -> InspectOutcome {
        // Anything but a clear answer is unknown, never "not issued".
        let Some(jwt) = self.app_jwt() else {
            return InspectOutcome::Unknown;
        };
        let req = HttpRequest {
            method: "GET",
            path: format!("/ccsd/operations/{}", hex(operation_id)),
            headers: Self::common_headers(&jwt),
            body: Vec::new(),
        };
        let Ok(resp) = self.transport.send(&req) else {
            return InspectOutcome::Unknown;
        };
        if resp.status != 200 {
            return InspectOutcome::Unknown;
        }
        let Ok(body) = serde_json::from_slice::<Value>(&resp.body) else {
            return InspectOutcome::Unknown;
        };
        match body["issued"].as_bool() {
            Some(false) => InspectOutcome::NotIssued,
            Some(true) => match (
                body["token"].as_str(),
                body["expires_at"].as_str().and_then(parse_utc),
            ) {
                (Some(token), Some(expires)) => InspectOutcome::Issued {
                    handle: Zeroizing::new(token.as_bytes().to_vec()),
                    provider_expires_at: expires,
                },
                _ => InspectOutcome::Unknown,
            },
            None => InspectOutcome::Unknown,
        }
    }

    fn revoke(&self, handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        let Ok(token) = std::str::from_utf8(handle) else {
            return RevokeOutcome::Failed;
        };
        let req = HttpRequest {
            method: "DELETE",
            path: "/installation/token".into(),
            headers: Self::common_headers(token),
            body: Vec::new(),
        };
        match self.transport.send(&req) {
            // Revoked, or already invalid: either way it cannot be used.
            Ok(r) if r.status == 204 || r.status == 401 => RevokeOutcome::Confirmed,
            Ok(_) => RevokeOutcome::Failed,
            Err(TransportError::NotSent) => RevokeOutcome::Failed,
            Err(TransportError::Ambiguous) => RevokeOutcome::Pending,
        }
    }
}

// ---- HTTPS transport -------------------------------------------------------------

/// HTTP/1.1 over rustls to one address, validating the server certificate for
/// `server_name` against `roots`. One request per connection.
pub struct TlsTransport {
    pub addr: SocketAddr,
    pub server_name: String,
    pub roots: rustls::RootCertStore,
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let n = usize::from_str_radix(std::str::from_utf8(&b[..eol]).ok()?.split(';').next()?, 16)
            .ok()?;
        b = &b[eol + 2..];
        if n == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(..n)?);
        b = b.get(n + 2..)?;
    }
}

impl HttpTransport for TlsTransport {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let tcp = TcpStream::connect_timeout(&self.addr, HTTP_TIMEOUT)
            .map_err(|_| TransportError::NotSent)?;
        let _ = tcp.set_read_timeout(Some(HTTP_TIMEOUT));
        let _ = tcp.set_write_timeout(Some(HTTP_TIMEOUT));
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(self.roots.clone())
            .with_no_client_auth();
        let name =
            ServerName::try_from(self.server_name.clone()).map_err(|_| TransportError::NotSent)?;
        let conn = rustls::ClientConnection::new(Arc::new(cfg), name)
            .map_err(|_| TransportError::NotSent)?;
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            req.method,
            req.path,
            self.server_name,
            req.body.len()
        );
        for (k, v) in &req.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        // A failed handshake or write sent no request body that could act.
        tls.write_all(head.as_bytes())
            .and_then(|_| tls.write_all(&req.body))
            .and_then(|_| tls.flush())
            .map_err(|_| TransportError::NotSent)?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tls.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() > MAX_RESPONSE {
                        return Err(TransportError::Ambiguous);
                    }
                }
                // An unclean close after the response is still a response.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
                Err(_) => return Err(TransportError::Ambiguous),
            }
        }
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut resp = httparse::Response::new(&mut headers);
        let head_len = match resp.parse(&raw) {
            Ok(httparse::Status::Complete(n)) => n,
            _ => return Err(TransportError::Ambiguous),
        };
        let status = resp.code.ok_or(TransportError::Ambiguous)?;
        let chunked = resp.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("transfer-encoding")
                && h.value
                    .windows(7)
                    .any(|w| w.eq_ignore_ascii_case(b"chunked"))
        });
        let rest = &raw[head_len..];
        let body = if chunked {
            dechunk(rest).ok_or(TransportError::Ambiguous)?
        } else {
            rest.to_vec()
        };
        Ok(HttpResponse { status, body })
    }
}

#[cfg(test)]
#[path = "provider_github_tests.rs"]
mod provider_github_tests;
