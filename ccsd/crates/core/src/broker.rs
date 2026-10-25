//! The static-key broker's request path (ADR 0008 steps 2 to 4, ADR 0009).
//!
//! Library only, and proven against in-process fixtures. There is no TLS
//! termination, no per-run CA, no socket, no real upstream client and no
//! process isolation here. [`Upstream`] and [`Resolver`] are the seams where
//! those would plug in, and the tests fill them with fakes.
//!
//! For one validated request the broker:
//!
//! 1. asks core to authorize the object (core re-checks session, denial,
//!    liveness, policy epoch, destination and monitored-source health and
//!    journals the use-intent first),
//! 2. resolves the destination and refuses unless every address is public,
//! 3. rebuilds the upstream message from the object alone and injects the
//!    credential in the adapter's declared header,
//! 4. never follows a redirect: a `3xx` goes back to the child as is,
//! 5. reauthorizes an active response stream at least every
//!    [`STREAM_REAUTH_SECS`](crate::runtime::STREAM_REAUTH_SECS) and ends it at
//!    the first refusal,
//! 6. refuses to deliver any response header or chunk that contains the
//!    credential.
//!
//! A real [`Upstream`] must bound every read by the reauthorization interval,
//! or a silent stream cannot be cut. The library cannot interrupt a blocked
//! read. Anything copied by a compromised broker stays valid upstream until
//! rotation (ADR 0008, non-revocable copy exposure).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ccsd_protocol::request::ValidatedRequest;
use zeroize::Zeroizing;

use crate::runtime::{request_hash, BrokerSecret, Clock, Liveness, ProxyRequest, Refusal, Runtime};

/// A resolved and validated destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub host: String,
    pub port: u16,
    pub addr: IpAddr,
}

/// An upstream response head after the transport parsed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
}

pub trait ResponseStream {
    fn head(&self) -> ResponseHead;
    /// The next body chunk, or `None` at the end. A real implementation bounds
    /// the wait by the reauthorization interval.
    fn next_chunk(&mut self) -> Option<Vec<u8>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpstreamError;

pub trait Upstream {
    /// Sends `message` to the validated destination. The transport must
    /// validate the server certificate against `dest.host`.
    fn send(
        &mut self,
        dest: &Destination,
        message: &[u8],
    ) -> Result<Box<dyn ResponseStream>, UpstreamError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolveError;

pub trait Resolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, ResolveError>;
}

/// Why a request was not sent, or why a response was not delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecFault {
    /// Core refused. Nothing was sent.
    Refused(Refusal),
    /// The held secret belongs to another session.
    WrongSession,
    /// The held secret is past its release deadline.
    SecretExpired,
    /// Name resolution failed.
    Resolve,
    /// An address is private, loopback, link-local, metadata, multicast,
    /// reserved or otherwise not public. Nothing was sent.
    AddressNotAllowed,
    /// The credential cannot be placed in a header safely.
    BadCredential,
    /// The transport failed.
    Upstream,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEnd {
    Completed,
    /// Core refused a reauthorization. The stream was cut.
    Terminated(Refusal),
    /// The response contained the credential. The stream was cut and the
    /// offending bytes were not delivered.
    CredentialReflected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exec {
    pub status: u16,
    /// Response headers with hop-by-hop fields removed.
    pub headers: Vec<(String, Vec<u8>)>,
    /// True for a `3xx`. It was returned, not followed.
    pub redirect_not_followed: bool,
    pub end: StreamEnd,
}

/// A broker holding one released secret for one session.
pub struct StaticKeyBroker<'a> {
    rt: &'a Runtime,
    uid: u32,
    secret: BrokerSecret,
    clock: Clock,
}

impl std::fmt::Debug for StaticKeyBroker<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticKeyBroker")
            .field("uid", &self.uid)
            .field("secret", &"<redacted>")
            .finish()
    }
}

const HOP_BY_HOP_RESPONSE: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

impl<'a> StaticKeyBroker<'a> {
    pub fn new(rt: &'a Runtime, uid: u32, secret: BrokerSecret, clock: Clock) -> Self {
        Self {
            rt,
            uid,
            secret,
            clock,
        }
    }

    /// Runs one request. Body chunks go to `sink`. `live` supplies a fresh
    /// lifecycle observation for each call to core.
    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        session_id: [u8; 16],
        scopes: BTreeSet<String>,
        request: &ValidatedRequest,
        live: &mut dyn FnMut() -> Liveness,
        resolver: &dyn Resolver,
        upstream: &mut dyn Upstream,
        sink: &mut dyn FnMut(&[u8]),
    ) -> Result<Exec, ExecFault> {
        if self.secret.session_id != session_id {
            return Err(ExecFault::WrongSession);
        }
        if (self.clock)() >= self.secret.expires_at {
            return Err(ExecFault::SecretExpired);
        }
        let hash = request_hash(request);
        let mut auth = self
            .rt
            .authorize_proxy_request(
                self.uid,
                session_id,
                ProxyRequest {
                    path: &self.secret.path,
                    scopes,
                    request,
                },
                live(),
            )
            .map_err(ExecFault::Refused)?;
        let out = self.run(
            session_id, request, hash, &mut auth, live, resolver, upstream, sink,
        );
        self.rt.end_proxy_request(self.uid, session_id, hash);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        session_id: [u8; 16],
        request: &ValidatedRequest,
        hash: [u8; 32],
        auth: &mut crate::runtime::ProxyAuthorization,
        live: &mut dyn FnMut() -> Liveness,
        resolver: &dyn Resolver,
        upstream: &mut dyn Upstream,
        sink: &mut dyn FnMut(&[u8]),
    ) -> Result<Exec, ExecFault> {
        // Resolve only after core named the destination, then require every
        // address to be public so one bad record cannot be picked later.
        let addrs = resolver
            .resolve(request.host())
            .map_err(|_| ExecFault::Resolve)?;
        if addrs.is_empty() {
            return Err(ExecFault::Resolve);
        }
        if !addrs.iter().all(|a| is_public_address(*a)) {
            return Err(ExecFault::AddressNotAllowed);
        }
        let dest = Destination {
            host: request.host().to_string(),
            port: request.port(),
            addr: addrs[0],
        };
        let message = Zeroizing::new(
            request
                .reconstruct(self.secret.expose())
                .map_err(|_| ExecFault::BadCredential)?,
        );
        if (self.clock)() >= auth.expires_at {
            return Err(ExecFault::Refused(Refusal::Expired));
        }
        let mut stream = upstream
            .send(&dest, &message)
            .map_err(|_| ExecFault::Upstream)?;
        drop(message);

        let head = stream.head();
        let cred = self.secret.expose();
        let reflected_in_head = head
            .headers
            .iter()
            .any(|(n, v)| contains(v, cred) || contains(n.as_bytes(), cred));
        let headers: Vec<(String, Vec<u8>)> = head
            .headers
            .into_iter()
            .filter(|(n, _)| {
                let n = n.to_ascii_lowercase();
                !HOP_BY_HOP_RESPONSE.contains(&n.as_str())
            })
            .collect();
        let redirect = (300..400).contains(&head.status);
        if reflected_in_head {
            return Ok(Exec {
                status: head.status,
                headers: Vec::new(),
                redirect_not_followed: redirect,
                end: StreamEnd::CredentialReflected,
            });
        }
        let mut tail: Vec<u8> = Vec::new();
        let end = loop {
            if (self.clock)() >= auth.expires_at {
                match self
                    .rt
                    .reauthorize_proxy_stream(self.uid, session_id, hash, live())
                {
                    Ok(a) => *auth = a,
                    Err(e) => break StreamEnd::Terminated(e),
                }
            }
            let Some(chunk) = stream.next_chunk() else {
                break StreamEnd::Completed;
            };
            // A reflection may straddle two chunks.
            let mut window = tail.clone();
            window.extend_from_slice(&chunk);
            if contains(&window, cred) {
                break StreamEnd::CredentialReflected;
            }
            let keep = cred.len().saturating_sub(1).min(window.len());
            tail = window[window.len() - keep..].to_vec();
            // The reauthorization may have refused while this chunk waited.
            if (self.clock)() >= auth.expires_at {
                match self
                    .rt
                    .reauthorize_proxy_stream(self.uid, session_id, hash, live())
                {
                    Ok(a) => *auth = a,
                    Err(e) => break StreamEnd::Terminated(e),
                }
            }
            sink(&chunk);
        };
        Ok(Exec {
            status: head.status,
            headers,
            redirect_not_followed: redirect,
            end,
        })
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Whether an address may be dialed. Everything that is not clearly public is
/// refused: loopback, private, link-local (including cloud metadata),
/// carrier-grade NAT, documentation, benchmarking, multicast, reserved,
/// unspecified, and IPv6 forms that embed or translate an IPv4 address.
pub fn is_public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => public_v4(a),
        IpAddr::V6(a) => public_v6(a),
    }
}

fn public_v4(a: Ipv4Addr) -> bool {
    let [o0, o1, o2, _] = a.octets();
    !(o0 == 0
        || o0 == 10
        || (o0 == 100 && (64..=127).contains(&o1))
        || o0 == 127
        || (o0 == 169 && o1 == 254)
        || (o0 == 172 && (16..=31).contains(&o1))
        || (o0 == 192 && o1 == 0 && o2 == 0)
        || (o0 == 192 && o1 == 0 && o2 == 2)
        || (o0 == 192 && o1 == 88 && o2 == 99)
        || (o0 == 192 && o1 == 168)
        || (o0 == 198 && (o1 == 18 || o1 == 19))
        || (o0 == 198 && o1 == 51 && o2 == 100)
        || (o0 == 203 && o1 == 0 && o2 == 113)
        || o0 >= 224)
}

fn public_v6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    if a.is_unspecified() || a.is_loopback() || a.is_multicast() {
        return false;
    }
    // IPv4-mapped and IPv4-compatible: judge the embedded address.
    if s[..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || s[5] == 0) {
        let o = a.octets();
        return public_v4(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
    }
    // NAT64 well-known prefix 64:ff9b::/96: judge the embedded address.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let o = a.octets();
        return public_v4(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
    }
    let first = s[0];
    !((first & 0xfe00) == 0xfc00            // unique local fc00::/7
        || (first & 0xffc0) == 0xfe80       // link-local fe80::/10
        || (first & 0xffc0) == 0xfec0       // site-local fec0::/10
        || (first == 0x2001 && s[1] == 0x0db8) // documentation
        || (first == 0x2001 && s[1] == 0)   // Teredo
        || first == 0x2002                  // 6to4
        || (first == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0) // discard
        || first < 0x2000) // not global unicast
}
