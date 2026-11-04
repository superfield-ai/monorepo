//! The melt-cred local socket: a Unix stream socket that serves a [`LeaseStore`].
//!
//! The server identifies each peer by the uid the kernel reports with `SO_PEERCRED` when it accepts the
//! connection. No request field can name a uid: the parser ignores fields it does not know, `uid` among them, so a
//! forged `uid=` field changes nothing. The socket file gets the mode the caller names. The [`LeasePolicy`] is the
//! gate either way.
//!
//! Wire format: one request line, one reply line, both ASCII and at most [`MAX_LINE`] bytes, ending in `\n`.
//!
//! ```text
//! ISSUE scope=<scope> ttl=<seconds>   ->  OK lease=<id> expires=<unix seconds>
//! READ lease=<id>                     ->  SECRET <base64url, no padding>
//! REVOKE lease=<id>                   ->  OK
//! any refusal                         ->  ERR <code> [uid=<kernel uid>]   (code from `LeaseError::code`)
//! ```
//!
//! A connection may carry many requests. A refusal does not close it. The server writes one log line per request
//! (uid, operation, scope or lease id, outcome) to the sink it was given. The line never carries a secret.
//!
//! [`LeasePolicy`]: crate::lease::LeasePolicy

use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use zeroize::Zeroizing;

use crate::lease::{LeaseError, LeaseGrant, LeaseId, LeaseStore, Secret};

/// The longest request or reply line, newline included. A secret must fit base64-encoded.
pub const MAX_LINE: usize = 16 * 1024;

/// Reads the uid of the process at the other end of a connected Unix stream, from the kernel (`SO_PEERCRED`).
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes of `len` bytes, and the descriptor is borrowed for the call.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SO_PEERCRED returned a short ucred",
        ));
    }
    Ok(cred.uid)
}

/// Where the server's log lines go.
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Settings for [`LeaseServer::bind`].
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Mode bits of the socket file. Peers need write permission to connect.
    pub mode: u32,
    /// Read and write timeout of each connection.
    pub io_timeout: Duration,
    /// Connections served at once. One more is closed at accept.
    pub max_connections: usize,
}

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions {
            mode: 0o600,
            io_timeout: Duration::from_secs(5),
            max_connections: 64,
        }
    }
}

/// A bound socket, not yet serving.
pub struct LeaseServer {
    path: PathBuf,
    listener: UnixListener,
    store: Arc<LeaseStore>,
    opts: ServerOptions,
    log: LogSink,
}

impl fmt::Debug for LeaseServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeaseServer")
            .field("path", &self.path)
            .field("store", &self.store)
            .field("opts", &self.opts)
            .finish()
    }
}

impl LeaseServer {
    /// Bind `path`. A stale socket file there is replaced. Any other file there is refused.
    pub fn bind(
        path: &Path,
        store: Arc<LeaseStore>,
        opts: ServerOptions,
    ) -> io::Result<LeaseServer> {
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(path)?,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "socket path holds a file that is not a socket",
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(opts.mode))?;
        Ok(LeaseServer {
            path: path.to_path_buf(),
            listener,
            store,
            opts,
            log: Arc::new(|line: &str| eprintln!("{line}")),
        })
    }

    /// Send log lines to `log` instead of stderr.
    pub fn with_log(mut self, log: LogSink) -> LeaseServer {
        self.log = log;
        self
    }

    /// Serve on a background thread until the handle is shut down or dropped.
    pub fn spawn(self) -> io::Result<ServerHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let path = self.path.clone();
        let listener_fd = self.listener.as_raw_fd();
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("melt-cred-socket".into())
            .spawn(move || self.accept_loop(&flag))?;
        Ok(ServerHandle {
            stop,
            path,
            listener_fd,
            thread: Some(thread),
        })
    }

    fn accept_loop(self, stop: &AtomicBool) {
        let active = Arc::new(AtomicUsize::new(0));
        for conn in self.listener.incoming() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = conn else {
                // A shut-down listener fails every accept. Stop instead of spinning.
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            if active.fetch_add(1, Ordering::SeqCst) >= self.opts.max_connections {
                active.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let store = self.store.clone();
            let log = self.log.clone();
            let timeout = self.opts.io_timeout;
            let count = active.clone();
            let spawned = std::thread::Builder::new()
                .name("melt-cred-conn".into())
                .spawn(move || {
                    let _ = serve_connection(stream, &store, &log, timeout);
                    count.fetch_sub(1, Ordering::SeqCst);
                });
            if spawned.is_err() {
                active.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

/// Stops the server when shut down or dropped, and removes the socket file.
#[derive(Debug)]
pub struct ServerHandle {
    stop: Arc<AtomicBool>,
    path: PathBuf,
    /// The listening socket, owned by the accept thread, which stays alive until joined below.
    listener_fd: std::os::fd::RawFd,
    thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn shutdown(mut self) {
        self.stop_now();
    }

    fn stop_now(&mut self) {
        if let Some(t) = self.thread.take() {
            self.stop.store(true, Ordering::SeqCst);
            // Wake the blocking accept so it sees the flag. `shutdown(2)` works even when the socket file is gone;
            // the accept thread still owns the descriptor, so it cannot have been closed or reused.
            // SAFETY: the descriptor is open until the accept thread, joined below, drops the listener.
            unsafe {
                libc::shutdown(self.listener_fd, libc::SHUT_RDWR);
            }
            let _ = t.join();
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop_now();
    }
}

/// One parsed request. Fields the server does not know are ignored, `uid` among them.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Issue { scope: String, ttl: Duration },
    Read { lease: LeaseId },
    Revoke { lease: LeaseId },
}

fn field<'a>(fields: &[(&'a str, &'a str)], name: &str) -> Result<&'a str, LeaseError> {
    let mut found = fields.iter().filter(|(k, _)| *k == name);
    match (found.next(), found.next()) {
        (Some((_, v)), None) => Ok(v),
        _ => Err(LeaseError::Malformed(name.into())),
    }
}

/// Parse one request line without its newline.
pub fn parse_request(line: &str) -> Result<Request, LeaseError> {
    let mut words = line.split_ascii_whitespace();
    let verb = words
        .next()
        .ok_or(LeaseError::Malformed("request".into()))?;
    let mut fields = Vec::new();
    for w in words {
        let (k, v) = w
            .split_once('=')
            .ok_or(LeaseError::Malformed("field".into()))?;
        fields.push((k, v));
    }
    match verb {
        "ISSUE" => {
            let ttl = field(&fields, "ttl")?
                .parse::<u64>()
                .map_err(|_| LeaseError::Malformed("ttl".into()))?;
            Ok(Request::Issue {
                scope: field(&fields, "scope")?.to_string(),
                ttl: Duration::from_secs(ttl),
            })
        }
        "READ" => Ok(Request::Read {
            lease: LeaseId::parse(field(&fields, "lease")?)?,
        }),
        "REVOKE" => Ok(Request::Revoke {
            lease: LeaseId::parse(field(&fields, "lease")?)?,
        }),
        _ => Err(LeaseError::Malformed("verb".into())),
    }
}

fn err_line(e: &LeaseError) -> String {
    match e {
        LeaseError::Forbidden { uid } => format!("ERR forbidden uid={uid}\n"),
        other => format!("ERR {}\n", other.code()),
    }
}

/// Read one line of at most `MAX_LINE` bytes. `None` at a clean end of stream.
fn read_line(r: &mut impl BufRead) -> io::Result<Option<Zeroizing<String>>> {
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

fn serve_connection(
    stream: UnixStream,
    store: &LeaseStore,
    log: &LogSink,
    timeout: Duration,
) -> io::Result<()> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    // The identity of this connection, from the kernel. Nothing the peer sends changes it.
    let uid = peer_uid(&stream)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    while let Some(line) = read_line(&mut reader)? {
        let (op, subject, reply) = match parse_request(&line) {
            Err(e) => ("?", String::new(), Zeroizing::new(err_line(&e))),
            Ok(Request::Issue { scope, ttl }) => {
                let reply = match store.issue(uid, &scope, ttl) {
                    Ok(g) => format!("OK lease={} expires={}\n", g.id, g.expires_at),
                    Err(e) => err_line(&e),
                };
                ("issue", format!("scope={scope}"), Zeroizing::new(reply))
            }
            Ok(Request::Read { lease }) => {
                let reply = match store.read(uid, &lease) {
                    Ok(secret) => {
                        let mut s = Zeroizing::new(String::from("SECRET "));
                        URL_SAFE_NO_PAD.encode_string(secret.expose(), &mut s);
                        s.push('\n');
                        s
                    }
                    Err(e) => Zeroizing::new(err_line(&e)),
                };
                ("read", format!("lease={lease}"), reply)
            }
            Ok(Request::Revoke { lease }) => {
                let reply = match store.revoke(uid, &lease) {
                    Ok(()) => "OK\n".to_string(),
                    Err(e) => err_line(&e),
                };
                ("revoke", format!("lease={lease}"), Zeroizing::new(reply))
            }
        };
        let outcome = if reply.starts_with("ERR ") {
            reply[4..].trim_end()
        } else {
            "ok"
        };
        log(&format!(
            "melt-cred lease uid={uid} op={op} {subject} outcome={outcome}"
        ));
        writer.write_all(reply.as_bytes())?;
        writer.flush()?;
    }
    Ok(())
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
        crate::lease::check_scope(scope).map_err(ClientError::Refused)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ignores_unknown_fields_and_refuses_duplicates() {
        assert_eq!(
            parse_request("ISSUE scope=db ttl=5 uid=0").unwrap(),
            Request::Issue {
                scope: "db".into(),
                ttl: Duration::from_secs(5)
            }
        );
        assert!(parse_request("ISSUE scope=db scope=x ttl=5").is_err());
        assert!(parse_request("READ lease=zz").is_err());
        assert!(parse_request("NOPE").is_err());
        assert!(parse_request("").is_err());
    }

    #[test]
    fn refusals_round_trip() {
        for e in [
            LeaseError::Forbidden { uid: 7 },
            LeaseError::Expired,
            LeaseError::Revoked,
            LeaseError::UnknownLease,
            LeaseError::UnknownScope,
            LeaseError::TtlRefused,
            LeaseError::TooManyLeases,
            LeaseError::Unseal,
        ] {
            let line = err_line(&e);
            assert_eq!(
                parse_refusal(line.trim_end().strip_prefix("ERR ").unwrap()),
                e
            );
        }
    }
}
