//! The client half of the melt-cred lease socket (`melt_cred::socket`): the wire types and a [`LeaseClient`].
//!
//! A process that only leases its secrets links this crate, not melt-cred. melt-cred holds the sealed store, the
//! master keys and the CCSD vault client, and a worker may link none of those (blueprint WORKER-P-001: a worker has
//! no way to get a database, and the vault holds database role passwords). melt-cred re-exports every item here, so
//! the server and the client share one copy of the types and the wire format.
//!
//! Wire format: one request line, one reply line, both ASCII and at most [`MAX_LINE`] bytes, ending in `\n`.
//!
//! ```text
//! ISSUE scope=<scope> ttl=<seconds>   ->  OK lease=<id> expires=<unix seconds>
//! READ lease=<id>                     ->  SECRET <base64url, no padding>
//! REVOKE lease=<id>                   ->  OK
//! any refusal                         ->  ERR <code> [uid=<kernel uid>]   (code from `LeaseError::code`)
//! peer not checked                    ->  ERR upstream-refused field=<code> reason=<code>
//! ```
//!
//! No type here prints a secret. [`Secret`] zeroes its memory on drop and its `Debug` shows only its length.

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use zeroize::Zeroizing;

/// The longest request or reply line, newline included. A secret must fit base64-encoded.
pub const MAX_LINE: usize = 16 * 1024;
/// The longest scope name. A scope is ASCII letters, digits and `._/:-`.
pub const MAX_SCOPE_LEN: usize = 128;
/// The most leases the store tracks at once, live or kept to answer `Expired` and `Revoked`.
pub const MAX_LEASES: usize = 4096;
/// Length of a lease id in bytes before hex encoding.
pub const LEASE_ID_BYTES: usize = 16;

/// A secret handed out under a lease. Zeroed on drop. `Debug` shows the length only.
pub struct Secret(Zeroizing<Vec<u8>>);

impl Secret {
    pub fn new(bytes: Zeroizing<Vec<u8>>) -> Secret {
        Secret(bytes)
    }
    /// The secret bytes. Never log or format the result.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret(<redacted, {} bytes>)", self.0.len())
    }
}

/// An opaque lease handle: hex of [`LEASE_ID_BYTES`] random bytes. It is not a bearer token: a read must also come
/// from the uid the lease was issued to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseId(String);

impl LeaseId {
    /// Parse a handle as sent on the wire. Refuses anything but `2 * LEASE_ID_BYTES` lowercase hex digits.
    pub fn parse(s: &str) -> Result<LeaseId, LeaseError> {
        let ok = s.len() == LEASE_ID_BYTES * 2
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(LeaseId(s.to_string()))
        } else {
            Err(LeaseError::Malformed("lease id".into()))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LeaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the holder learns when a lease is issued. It carries no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseGrant {
    pub id: LeaseId,
    pub scope: String,
    /// Seconds since the Unix epoch, truncated. A read at or after this instant is refused.
    pub expires_at: u64,
}

/// Why a lease request was refused. No variant carries secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// The peer's kernel uid may not lease this scope, or the lease belongs to another uid. Carries the kernel uid.
    Forbidden { uid: u32 },
    /// The lease's ttl has elapsed.
    Expired,
    /// The lease was revoked.
    Revoked,
    /// No such lease, or the store has forgotten it.
    UnknownLease,
    /// The store holds no secret under this scope.
    UnknownScope,
    /// The ttl asked for is zero or longer than the policy allows for this uid and scope.
    TtlRefused,
    /// The store already tracks [`MAX_LEASES`] leases.
    TooManyLeases,
    /// A scope name, lease id or request line is not well formed. Carries which part.
    Malformed(String),
    /// The sealed secret did not open under the store's keys.
    Unseal,
    /// The random source failed.
    Random,
    /// The server could not check the peer, because an authority it asks refused the server's own call. For a
    /// scaled replica's socket that is the provider refusing the scheduler's job token. `field` and `reason` are
    /// the authority's refusal codes, such as `request` and `grant-expired`. No lease was issued.
    UpstreamRefused { field: String, reason: String },
}

/// `code` as it may go on the wire: 1 to 64 of ASCII letters, digits, `-` and `_`. Anything else, such as a
/// sentence or a value, is `unnamed`, so a refusal forwarded from elsewhere carries a code and nothing more.
pub fn wire_code(code: &str) -> &str {
    let ok = !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        code
    } else {
        "unnamed"
    }
}

impl LeaseError {
    /// The code sent on the wire.
    pub fn code(&self) -> &'static str {
        match self {
            LeaseError::Forbidden { .. } => "forbidden",
            LeaseError::Expired => "expired",
            LeaseError::Revoked => "revoked",
            LeaseError::UnknownLease => "unknown-lease",
            LeaseError::UnknownScope => "unknown-scope",
            LeaseError::TtlRefused => "ttl-refused",
            LeaseError::TooManyLeases => "too-many-leases",
            LeaseError::Malformed(_) => "malformed",
            LeaseError::Unseal => "unseal",
            LeaseError::Random => "random",
            LeaseError::UpstreamRefused { .. } => "upstream-refused",
        }
    }
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LeaseError::Forbidden { uid } => write!(f, "uid {uid} may not use this lease or scope"),
            LeaseError::Expired => f.write_str("lease expired"),
            LeaseError::Revoked => f.write_str("lease revoked"),
            LeaseError::UnknownLease => f.write_str("unknown lease"),
            LeaseError::UnknownScope => f.write_str("unknown scope"),
            LeaseError::TtlRefused => f.write_str("ttl is zero or longer than the policy allows"),
            LeaseError::TooManyLeases => write!(f, "more than {MAX_LEASES} leases"),
            LeaseError::Malformed(what) => write!(f, "malformed {what}"),
            LeaseError::Unseal => f.write_str("sealed secret did not open"),
            LeaseError::Random => f.write_str("random source failed"),
            LeaseError::UpstreamRefused { field, reason } => write!(
                f,
                "the lease server could not check this process: its own call was refused ({field}: {reason})"
            ),
        }
    }
}

impl std::error::Error for LeaseError {}

/// Check a scope name: 1 to [`MAX_SCOPE_LEN`] bytes of ASCII letters, digits and `._/:-`.
pub fn check_scope(scope: &str) -> Result<(), LeaseError> {
    let ok = !scope.is_empty()
        && scope.len() <= MAX_SCOPE_LEN
        && scope
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/:-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(LeaseError::Malformed("scope".into()))
    }
}

/// Read one line of at most `MAX_LINE` bytes. `None` at a clean end of stream.
pub fn read_line(r: &mut impl BufRead) -> io::Result<Option<Zeroizing<String>>> {
    let mut buf = Zeroizing::new(Vec::new());
    let n = r.take(MAX_LINE as u64).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "line too long or cut",
        ));
    }
    buf.pop();
    let s = std::str::from_utf8(&buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "line is not UTF-8"))?;
    Ok(Some(Zeroizing::new(s.to_string())))
}

/// Why a client call failed.
#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    /// The server refused. The error is typed, so a caller can tell `Expired` from `Revoked`.
    Refused(LeaseError),
    /// The reply did not follow the wire format.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "melt-cred socket: {e}"),
            ClientError::Refused(e) => write!(f, "melt-cred refused: {e}"),
            ClientError::Protocol(what) => write!(f, "melt-cred protocol: {what}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}

/// Parse an `ERR` reply back into the typed refusal.
pub fn parse_refusal(rest: &str) -> LeaseError {
    let mut words = rest.split_ascii_whitespace();
    let code = words.next().unwrap_or("");
    let value = |key: &str| {
        rest.split_ascii_whitespace()
            .find_map(|w| w.strip_prefix(key))
    };
    let uid = words
        .find_map(|w| w.strip_prefix("uid="))
        .and_then(|u| u.parse().ok());
    match code {
        "forbidden" => LeaseError::Forbidden {
            uid: uid.unwrap_or(u32::MAX),
        },
        "expired" => LeaseError::Expired,
        "revoked" => LeaseError::Revoked,
        "unknown-lease" => LeaseError::UnknownLease,
        "unknown-scope" => LeaseError::UnknownScope,
        "ttl-refused" => LeaseError::TtlRefused,
        "too-many-leases" => LeaseError::TooManyLeases,
        "unseal" => LeaseError::Unseal,
        "random" => LeaseError::Random,
        "upstream-refused" => LeaseError::UpstreamRefused {
            field: wire_code(value("field=").unwrap_or("")).to_owned(),
            reason: wire_code(value("reason=").unwrap_or("")).to_owned(),
        },
        other => LeaseError::Malformed(other.to_string()),
    }
}

/// A client of the melt-cred socket. The server knows it by its process uid.
pub struct LeaseClient {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl fmt::Debug for LeaseClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LeaseClient")
    }
}

impl LeaseClient {
    pub fn connect(path: &Path) -> Result<LeaseClient, ClientError> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        Ok(LeaseClient {
            writer: stream.try_clone()?,
            reader: BufReader::new(stream),
        })
    }

    /// Send one raw request line and return the reply line. For tests of the wire format.
    pub fn request_line(&mut self, line: &str) -> Result<Zeroizing<String>, ClientError> {
        if line.contains('\n') || line.len() >= MAX_LINE {
            return Err(ClientError::Protocol("request line".into()));
        }
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        read_line(&mut self.reader)?
            .ok_or_else(|| ClientError::Protocol("connection closed".into()))
    }

    fn call(&mut self, line: &str) -> Result<Zeroizing<String>, ClientError> {
        let reply = self.request_line(line)?;
        if let Some(rest) = reply.strip_prefix("ERR ") {
            return Err(ClientError::Refused(parse_refusal(rest)));
        }
        Ok(reply)
    }

    pub fn issue(&mut self, scope: &str, ttl: Duration) -> Result<LeaseGrant, ClientError> {
        check_scope(scope).map_err(ClientError::Refused)?;
        let reply = self.call(&format!("ISSUE scope={scope} ttl={}", ttl.as_secs()))?;
        let bad = || ClientError::Protocol("issue reply".into());
        let mut words = reply.split_ascii_whitespace();
        if words.next() != Some("OK") {
            return Err(bad());
        }
        let id = words
            .next()
            .and_then(|w| w.strip_prefix("lease="))
            .ok_or_else(bad)?;
        let expires_at = words
            .next()
            .and_then(|w| w.strip_prefix("expires="))
            .and_then(|e| e.parse().ok())
            .ok_or_else(bad)?;
        Ok(LeaseGrant {
            id: LeaseId::parse(id).map_err(|_| bad())?,
            scope: scope.to_string(),
            expires_at,
        })
    }

    pub fn read(&mut self, lease: &LeaseId) -> Result<Secret, ClientError> {
        let reply = self.call(&format!("READ lease={lease}"))?;
        let b64 = reply
            .strip_prefix("SECRET ")
            .ok_or_else(|| ClientError::Protocol("read reply".into()))?;
        let mut out = Zeroizing::new(Vec::new());
        URL_SAFE_NO_PAD
            .decode_vec(b64, &mut out)
            .map_err(|_| ClientError::Protocol("secret encoding".into()))?;
        Ok(Secret::new(out))
    }

    pub fn revoke(&mut self, lease: &LeaseId) -> Result<(), ClientError> {
        let reply = self.call(&format!("REVOKE lease={lease}"))?;
        if reply.as_str() == "OK" {
            Ok(())
        } else {
            Err(ClientError::Protocol("revoke reply".into()))
        }
    }
}
