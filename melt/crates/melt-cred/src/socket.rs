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
//! peer not checked                    ->  ERR upstream-refused field=<code> reason=<code>
//! audit store unavailable             ->  ERR audit_unavailable
//! ```
//!
//! A connection may carry many requests. A refusal does not close it. Before each reply the server hands one
//! [`AuditRecord`] (pid, uid, operation, scope or lease id, ttl, outcome) to its [`AuditSink`], and a peer the
//! process gate refuses leaves one `refused-peer` record. A record never carries a secret. The sink may fail, and
//! the server then fails closed (feature `melt-deploy-scheduler-lease-audit-durable-sink`): an ISSUE revokes the
//! lease it just granted and a READ sends no secret, both replying `ERR audit_unavailable`. A REVOKE still takes
//! effect, because refusing it would keep a lease alive.
//!
//! A peer the gate refuses as not admitted gets its connection closed with no reply. A gate that could not check
//! the peer, because the call it makes for that was refused ([`PeerRefusal::Upstream`]), is answered with the one
//! `upstream-refused` line, which carries the two refusal codes and nothing else. The server then closes: it parses
//! no request and runs no lease policy for that peer. When the audit record cannot be written it sends nothing.
//!
//! [`LeasePolicy`]: crate::lease::LeasePolicy

use std::fmt;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use zeroize::Zeroizing;

use crate::lease::{LeaseError, LeaseId, LeaseStore};

// The client half and the line limit live in melt-lease, so a process that only leases need not link melt-cred.
use melt_lease::read_line;
pub use melt_lease::{parse_refusal, wire_code, ClientError, LeaseClient, MAX_LINE};

/// Reads the uid of the process at the other end of a connected Unix stream, from the kernel (`SO_PEERCRED`).
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    peer_cred(stream).map(|(_, uid)| uid)
}

/// Reads the pid and the uid of the process at the other end of a connected Unix stream, from the kernel
/// (`SO_PEERCRED`), as `(pid, uid)`. The pid is the peer's at connect time. Nothing the peer sends changes it.
pub fn peer_cred(stream: &UnixStream) -> io::Result<(u32, u32)> {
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
    Ok((cred.pid as u32, cred.uid))
}

/// Why a [`PeerGate`] refused a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerRefusal {
    /// The peer is not a process this server admits. The connection closes with no reply.
    NotAdmitted,
    /// The gate could not check the peer: the call it makes for that was refused, under these codes. The peer is
    /// told the codes ([`LeaseError::UpstreamRefused`]) and gets nothing else.
    Upstream { field: String, reason: String },
}

/// Decides, from the kernel's `(pid, uid)` of a connecting peer, whether it may talk to this server at all. The
/// server parses no request of a peer it refuses, so no lease policy runs for it.
pub type PeerGate = Arc<dyn Fn(u32, u32) -> Result<(), PeerRefusal> + Send + Sync>;

/// Where the server's log lines go. Infallible: see [`AuditSink`] for a sink the server waits on.
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// The reply to a request whose audit record could not be written.
pub const AUDIT_UNAVAILABLE: &str = "audit_unavailable";

/// One request on the socket, or one refused peer, as the server audits it. It names no secret: the scope, the
/// lease id, the ttl and the outcome only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    /// The peer's pid and uid, from the kernel.
    pub pid: u32,
    pub uid: u32,
    /// `issue`, `read`, `revoke`, `?` for a request that does not parse, or `refused-peer`.
    pub op: &'static str,
    /// The scope an ISSUE asked for.
    pub scope: Option<String>,
    /// The lease an ISSUE granted, or the lease a READ or REVOKE named.
    pub lease: Option<String>,
    /// The ttl an ISSUE asked for, in seconds.
    pub ttl_secs: Option<u64>,
    /// `ok`, or the refusal as it goes on the wire after `ERR ` (`forbidden uid=1000`, `expired`, `refused`,
    /// `upstream-refused field=request reason=grant-expired`).
    pub outcome: String,
}

impl fmt::Display for AuditRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.op == "refused-peer" {
            if self.outcome.starts_with("upstream-refused ") {
                return write!(
                    f,
                    "refused peer pid={} uid={}: it could not be checked: {}",
                    self.pid, self.uid, self.outcome
                );
            }
            return write!(
                f,
                "refused peer pid={} uid={}: not this socket's process",
                self.pid, self.uid
            );
        }
        write!(f, "melt-cred lease uid={} op={}", self.uid, self.op)?;
        if let Some(s) = &self.scope {
            write!(f, " scope={s}")?;
        }
        if let Some(l) = &self.lease {
            write!(f, " lease={l}")?;
        }
        write!(f, " outcome={}", self.outcome)
    }
}

/// Where the server's audit records go. The server calls it before each reply and fails closed on `Err`.
pub type AuditSink = Arc<dyn Fn(&AuditRecord) -> io::Result<()> + Send + Sync>;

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
    audit: AuditSink,
    gate: Option<PeerGate>,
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
            audit: Arc::new(|r: &AuditRecord| {
                eprintln!("{r}");
                Ok(())
            }),
            gate: None,
        })
    }

    /// Admit only a peer the gate accepts, by the pid and uid the kernel reports. This is in addition to the
    /// store's per-uid policy: a peer with the right uid and the wrong process is refused.
    pub fn with_peer_gate(mut self, gate: PeerGate) -> LeaseServer {
        self.gate = Some(gate);
        self
    }

    /// Send each audit record, as one log line, to `log` instead of stderr. The line cannot fail.
    pub fn with_log(self, log: LogSink) -> LeaseServer {
        self.with_audit(Arc::new(move |r: &AuditRecord| {
            log(&r.to_string());
            Ok(())
        }))
    }

    /// Send each audit record to `audit`. A record it refuses fails the request closed (see the module docs).
    pub fn with_audit(mut self, audit: AuditSink) -> LeaseServer {
        self.audit = audit;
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
            let audit = self.audit.clone();
            let timeout = self.opts.io_timeout;
            let gate = self.gate.clone();
            let count = active.clone();
            let spawned = std::thread::Builder::new()
                .name("melt-cred-conn".into())
                .spawn(move || {
                    let _ = serve_connection(stream, &store, &audit, timeout, gate.as_ref());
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
        LeaseError::UpstreamRefused { field, reason } => format!(
            "ERR {} field={} reason={}\n",
            e.code(),
            wire_code(field),
            wire_code(reason)
        ),
        other => format!("ERR {}\n", other.code()),
    }
}

fn serve_connection(
    stream: UnixStream,
    store: &LeaseStore,
    audit: &AuditSink,
    timeout: Duration,
    gate: Option<&PeerGate>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    // The identity of this connection, from the kernel. Nothing the peer sends changes it.
    let (pid, uid) = peer_cred(&stream)?;
    let record = |op: &'static str,
                  scope: Option<String>,
                  lease: Option<String>,
                  ttl_secs: Option<u64>,
                  reply: &str| AuditRecord {
        pid,
        uid,
        op,
        scope,
        lease,
        ttl_secs,
        outcome: reply
            .strip_prefix("ERR ")
            .map_or("ok", |rest| rest.trim_end())
            .to_string(),
    };
    if let Some(gate) = gate {
        match gate(pid, uid) {
            Ok(()) => {}
            Err(PeerRefusal::NotAdmitted) => {
                // The connection closes either way, so a failed record changes nothing the peer sees.
                let _ = audit(&record("refused-peer", None, None, None, "ERR refused"));
                return Ok(());
            }
            Err(PeerRefusal::Upstream { field, reason }) => {
                let reply = err_line(&LeaseError::UpstreamRefused { field, reason });
                // An unrecorded refusal says nothing: the socket fails closed.
                if audit(&record("refused-peer", None, None, None, &reply)).is_ok() {
                    answer_and_close(stream, &reply, timeout)?;
                }
                return Ok(());
            }
        }
    }
    let unavailable = || Zeroizing::new(format!("ERR {AUDIT_UNAVAILABLE}\n"));
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    while let Some(line) = read_line(&mut reader)? {
        let reply = match parse_request(&line) {
            Err(e) => {
                let reply = err_line(&e);
                match audit(&record("?", None, None, None, &reply)) {
                    Ok(()) => Zeroizing::new(reply),
                    Err(_) => unavailable(),
                }
            }
            Ok(Request::Issue { scope, ttl }) => match store.issue(uid, &scope, ttl) {
                Ok(g) => {
                    let reply = format!("OK lease={} expires={}\n", g.id, g.expires_at);
                    let r = record(
                        "issue",
                        Some(scope),
                        Some(g.id.to_string()),
                        Some(ttl.as_secs()),
                        &reply,
                    );
                    match audit(&r) {
                        Ok(()) => Zeroizing::new(reply),
                        Err(_) => {
                            // An unaudited lease must not outlive this reply.
                            let _ = store.revoke(uid, &g.id);
                            unavailable()
                        }
                    }
                }
                Err(e) => {
                    let reply = err_line(&e);
                    let r = record("issue", Some(scope), None, Some(ttl.as_secs()), &reply);
                    match audit(&r) {
                        Ok(()) => Zeroizing::new(reply),
                        Err(_) => unavailable(),
                    }
                }
            },
            Ok(Request::Read { lease }) => {
                let read = store.read(uid, &lease);
                let reply = match &read {
                    Ok(_) => "OK".to_string(),
                    Err(e) => err_line(e),
                };
                match (
                    audit(&record("read", None, Some(lease.to_string()), None, &reply)),
                    read,
                ) {
                    (Err(_), _) => unavailable(),
                    (Ok(()), Ok(secret)) => {
                        let mut s = Zeroizing::new(String::from("SECRET "));
                        URL_SAFE_NO_PAD.encode_string(secret.expose(), &mut s);
                        s.push('\n');
                        s
                    }
                    (Ok(()), Err(_)) => Zeroizing::new(reply),
                }
            }
            Ok(Request::Revoke { lease }) => {
                // The revoke takes effect before the record: a failed record must not keep a lease alive.
                let reply = match store.revoke(uid, &lease) {
                    Ok(()) => "OK\n".to_string(),
                    Err(e) => err_line(&e),
                };
                let _ = audit(&record(
                    "revoke",
                    None,
                    Some(lease.to_string()),
                    None,
                    &reply,
                ));
                Zeroizing::new(reply)
            }
        };
        writer.write_all(reply.as_bytes())?;
        writer.flush()?;
    }
    Ok(())
}

/// Send `reply` to a peer that is not served, and close so that the reply arrives. Closing a Unix stream with
/// unread input resets the peer, which then reads `Connection reset by peer` in place of the reply. What the peer
/// sends is therefore read and discarded, unparsed, until it closes, for at most `timeout` and [`MAX_LINE`] bytes.
fn answer_and_close(mut stream: UnixStream, reply: &str, timeout: Duration) -> io::Result<()> {
    stream.write_all(reply.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let until = Instant::now() + timeout;
    let mut sink = [0u8; 512];
    let mut left = MAX_LINE;
    while left > 0 {
        let Some(wait) = until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        stream.set_read_timeout(Some(wait))?;
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => left = left.saturating_sub(n),
        }
    }
    Ok(())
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

    /// A peer whose pid the gate refuses gets nothing even with the right uid, and the same peer is served once the
    /// gate admits its pid. Defeat run: with no gate the right uid is served (the shared-uid limit).
    #[test]
    fn a_peer_outside_the_bound_process_is_refused_even_with_the_right_uid() {
        use crate::kms::{Kms, KEY_LEN};
        use crate::lease::{LeasePolicy, LeaseStore, ManualClock};
        use std::sync::atomic::{AtomicU32, Ordering};
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = tempfile::Builder::new()
            .prefix("mcg")
            .tempdir_in(
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join("tmp"))
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(std::env::temp_dir),
            )
            .unwrap();
        let mk = |gate: Option<PeerGate>, name: &str| {
            let kms = Kms::new(vec![(1, [7u8; KEY_LEN])]).unwrap();
            let policy = LeasePolicy::new().allow(uid, "s", Duration::from_secs(60));
            let store = Arc::new(LeaseStore::new(
                kms,
                policy,
                Arc::new(ManualClock::starting_at(Duration::from_secs(1_800_000_000))),
            ));
            store.put("s", b"gate-canary").unwrap();
            let mut srv =
                LeaseServer::bind(&dir.path().join(name), store, ServerOptions::default())
                    .unwrap()
                    .with_log(Arc::new(|_: &str| {}));
            if let Some(g) = gate {
                srv = srv.with_peer_gate(g);
            }
            srv.spawn().unwrap()
        };
        let bound = Arc::new(AtomicU32::new(1));
        let b = bound.clone();
        let gated = mk(
            Some(Arc::new(move |pid, _| {
                if pid == b.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(PeerRefusal::NotAdmitted)
                }
            })),
            "g.sock",
        );
        let read = |path: &Path| -> Result<Vec<u8>, String> {
            let mut c = LeaseClient::connect(path).map_err(|e| e.to_string())?;
            let g = c
                .issue("s", Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
            c.read(&g.id)
                .map(|s| s.expose().to_vec())
                .map_err(|e| e.to_string())
        };
        assert!(
            read(gated.path()).is_err(),
            "pid 1 is bound; this process is not"
        );
        bound.store(std::process::id(), Ordering::SeqCst);
        assert_eq!(read(gated.path()).unwrap(), b"gate-canary");
        let open = mk(None, "o.sock");
        assert_eq!(read(open.path()).unwrap(), b"gate-canary");
    }

    /// A gate that could not check the peer tells it the two codes, whether the peer writes before or after the
    /// server closes, and records them. Nothing but a code goes on the wire, and an unrecorded refusal says nothing.
    #[test]
    fn a_peer_the_gate_could_not_check_is_told_the_refusal_codes_and_nothing_else() {
        use crate::kms::{Kms, KEY_LEN};
        use crate::lease::{LeasePolicy, LeaseStore, ManualClock};
        use std::sync::Mutex;
        let dir = tempfile::Builder::new()
            .prefix("mcu")
            .tempdir_in(
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join("tmp"))
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(std::env::temp_dir),
            )
            .unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let mk = |reason: &'static str, name: &str, recorded: bool| {
            let kms = Kms::new(vec![(1, [7u8; KEY_LEN])]).unwrap();
            let store = Arc::new(LeaseStore::new(
                kms,
                LeasePolicy::new(),
                Arc::new(ManualClock::starting_at(Duration::from_secs(1_800_000_000))),
            ));
            let log = seen.clone();
            LeaseServer::bind(&dir.path().join(name), store, ServerOptions::default())
                .unwrap()
                .with_audit(Arc::new(move |r: &AuditRecord| {
                    log.lock().unwrap().push(r.to_string());
                    if recorded {
                        Ok(())
                    } else {
                        Err(io::Error::other("no audit store"))
                    }
                }))
                .with_peer_gate(Arc::new(move |_, _| {
                    Err(PeerRefusal::Upstream {
                        field: "token".into(),
                        reason: reason.into(),
                    })
                }))
                .spawn()
                .unwrap()
        };
        let ask = |path: &Path, pause: Duration| {
            let mut c = LeaseClient::connect(path).unwrap();
            std::thread::sleep(pause);
            c.issue("s", Duration::from_secs(5))
        };
        let coded = mk("grant-expired", "u.sock", true);
        for pause in [Duration::ZERO, Duration::from_millis(200)] {
            match ask(coded.path(), pause) {
                Err(ClientError::Refused(LeaseError::UpstreamRefused { field, reason })) => {
                    assert_eq!(
                        (field.as_str(), reason.as_str()),
                        ("token", "grant-expired")
                    );
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(
            seen.lock().unwrap().iter().all(|l| l.ends_with(
                "it could not be checked: upstream-refused field=token reason=grant-expired"
            )),
            "{seen:?}"
        );
        let prose = mk("secret hunter2 was\nrefused", "p.sock", true);
        match ask(prose.path(), Duration::ZERO) {
            Err(ClientError::Refused(LeaseError::UpstreamRefused { reason, .. })) => {
                assert_eq!(reason, "unnamed");
            }
            other => panic!("{other:?}"),
        }
        let unrecorded = mk("grant-expired", "n.sock", false);
        let got = ask(unrecorded.path(), Duration::ZERO);
        assert!(
            !matches!(got, Ok(_) | Err(ClientError::Refused(_))),
            "{got:?}"
        );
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
            LeaseError::UpstreamRefused {
                field: "token".into(),
                reason: "grant-expired".into(),
            },
        ] {
            let line = err_line(&e);
            assert_eq!(
                parse_refusal(line.trim_end().strip_prefix("ERR ").unwrap()),
                e
            );
        }
    }
}
