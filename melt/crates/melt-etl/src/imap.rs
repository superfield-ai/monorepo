//! The IMAP source adapter (blueprint IMAP-P-001 to P-007, IMAP-D-001, D-003, D-008, D-009, D-010).
//!
//! The protocol is `async-imap` with `imap-proto`, both bought (`docs/decisions.md`, 2026-10-09, melt-etl buys its
//! IMAP client). The socket is a tokio `TcpStream`, wrapped in `rustls` when TLS is on. melt writes only the layer
//! that maps the ETL `Source` trait onto that client:
//!
//! - Identity is the mailbox UIDVALIDITY. A change is an epoch change (IMAP-P-002).
//! - The cursor is a UID. Only `UID SEARCH` and `UID FETCH` are ever sent, never a sequence number (IMAP-C-001).
//! - The mailbox is opened with `EXAMINE`, which is read-only, and messages are fetched with `BODY.PEEK[]`, so the
//!   adapter cannot change any flag (IMAP-P-005).
//! - Enumeration is bounded by the batch size and by UIDNEXT, never `n:*` (IMAP-D-008).
//! - A message lands as raw bytes and is never parsed, so a malformed message lands like any other (IMAP-C-004).
//! - The Message-ID is never read (IMAP-C-008).
//! - Any I/O failure drops the connection and fails the batch. The next call reconnects and re-examines (IMAP-D-009).
//!
//! `UID SEARCH` and `UID FETCH` are sent with the crate's `run_command` and read with its `read_response`, so the
//! crate still frames and parses every response. melt reads the tagged status itself, because the crate's own
//! `uid_search` and `uid_fetch` drop it: a `NO` would come back as an empty answer, and an empty answer moves the
//! cursor past mail that was never read.
//!
//! `ImapSource::new` builds a plain connection and refuses any host that is not loopback, so a password never crosses
//! a network in the clear. `ImapSource::with_tls` builds implicit TLS (port 993 style, RFC 8314) to any host, trusting
//! only the authority the caller passes as PEM. There are no system roots, no switch that skips verification, and no
//! STARTTLS, so nothing can strip TLS and fall back to plain text. IDLE is a later latency optimisation. Polling is
//! already the authoritative path (IMAP-P-006).
//!
//! The source is blocking, like `melt-pg`. Each `ImapSource` owns a single-threaded tokio runtime and blocks on it, so
//! it must be called from a blocking thread, never from inside an async task.

use crate::source::{Cursor, Fetched, Item, Source, SourceError};
use async_imap::imap_proto::{
    AttributeValue, Capability, MailboxDatum, RequestId, Response, ResponseCode, Status,
};
use melt_core::Redacted;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// The widest a search window may grow. A dense SEARCH answer at ten digit UIDs stays near 45 KB.
const MAX_WINDOW_WIDTH: u64 = 4_096;
/// Bytes one command's responses may add beyond the largest message. A SEARCH answer, the EXAMINE data, and the
/// framing of one FETCH all fit well inside it.
const BUDGET_OVERHEAD: usize = 256 * 1024;
/// UIDs per RFC822.SIZE request. An answer of about 40 bytes each stays far inside the budget overhead.
const SIZE_CHUNK: usize = 1_000;

pub struct ImapConfig {
    /// A label for the account, used in the stream key. Not the login name.
    pub account: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Redacted<String>,
    pub mailbox: String,
    pub timeout: Duration,
    /// Largest message accepted. A bigger one is reported as a bad item and skipped. Sizes are asked for before
    /// bodies, so its body is never fetched.
    pub max_message_bytes: usize,
}

impl ImapConfig {
    /// Refuses what a plain connection cannot do safely: any host that is not loopback.
    pub fn check(&self) -> Result<(), String> {
        let loopback = self.host == "localhost"
            || self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !loopback {
            return Err(format!(
                "host {:?} is not a loopback address, and a plain connection would send the password in the clear. Use ImapSource::with_tls for TLS",
                self.host
            ));
        }
        self.check_fields()
    }

    /// The rules for every connection, plain or TLS.
    fn check_fields(&self) -> Result<(), String> {
        if self.host.is_empty() {
            return Err("host must not be empty".into());
        }
        for (what, v) in [
            ("user", &self.user),
            ("password", self.password.expose()),
            ("mailbox", &self.mailbox),
        ] {
            if v.is_empty()
                || v.bytes()
                    .any(|b| b == b'\r' || b == b'\n' || b == 0 || b >= 0x80)
            {
                return Err(format!(
                    "{what} must be non-empty printable ASCII, so it cannot break out of the command line"
                ));
            }
        }
        if self.max_message_bytes == 0
            || self.max_message_bytes > u32::MAX as usize
            || self.timeout.is_zero()
        {
            return Err(
                "max_message_bytes must be between 1 and 4 GiB, and timeout more than zero".into(),
            );
        }
        Ok(())
    }
}

/// How to verify an IMAP server over TLS. Cheap to clone.
#[derive(Clone)]
pub struct ImapTls {
    config: Arc<ClientConfig>,
    /// The name the certificate must match. When unset, the configured host is used.
    server_name: Option<String>,
}

impl ImapTls {
    /// Trust exactly the certificates in `ca_pem`.
    pub fn from_ca_pem(ca_pem: &[u8]) -> Result<ImapTls, String> {
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(ca_pem) {
            let cert = cert.map_err(|e| format!("certificate authority: {e}"))?;
            roots
                .add(cert)
                .map_err(|e| format!("certificate authority: {e}"))?;
        }
        if roots.is_empty() {
            return Err("certificate authority: no certificate found in the PEM".into());
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("certificate authority: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(ImapTls {
            config: Arc::new(config),
            server_name: None,
        })
    }

    /// Match the certificate against `name` instead of the host, for a server reached by IP or an alias.
    pub fn with_server_name(mut self, name: &str) -> ImapTls {
        self.server_name = Some(name.to_string());
        self
    }
}

impl fmt::Debug for ImapTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImapTls {{ server_name: {:?} }}", self.server_name)
    }
}

#[derive(Debug)]
enum ImapError {
    Io(String),
    /// The server said NO or BAD, or sent something this adapter will not accept.
    Protocol(String),
}

/// Server text can hold anything, including message bytes, so it is cut short and never includes the command.
fn trimmed(s: impl fmt::Display) -> String {
    s.to_string().chars().take(200).collect()
}

impl From<std::io::Error> for ImapError {
    fn from(e: std::io::Error) -> Self {
        ImapError::Io(trimmed(e))
    }
}

impl From<async_imap::error::Error> for ImapError {
    fn from(e: async_imap::error::Error) -> Self {
        use async_imap::error::Error;
        match e {
            Error::Io(_) | Error::ConnectionLost => ImapError::Io(trimmed(e)),
            other => ImapError::Protocol(trimmed(other)),
        }
    }
}

impl From<ImapError> for SourceError {
    fn from(e: ImapError) -> Self {
        match e {
            ImapError::Io(m) => SourceError::Unavailable(m),
            ImapError::Protocol(m) => SourceError::Unavailable(format!("protocol: {m}")),
        }
    }
}

/// Any byte stream the client can run over: a plain socket or a TLS one.
trait Io: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug> Io for T {}

/// The socket with a read budget. The budget is refilled before each command, and a server that sends more than it
/// for one command fails the read. The crate's own buffer stops only at 512 MiB.
#[derive(Debug)]
struct Capped {
    inner: Box<dyn Io>,
    left: usize,
    budget: usize,
}

impl AsyncRead for Capped {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let n = buf.filled().len() - before;
                if n > this.left {
                    return Poll::Ready(Err(std::io::Error::other(format!(
                        "the server sent more than {} bytes for one command",
                        this.budget
                    ))));
                }
                this.left -= n;
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl AsyncWrite for Capped {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// What one `UID FETCH` said about the requested UID.
#[derive(Debug, Default, PartialEq, Eq)]
struct FetchedMessage {
    size: Option<u32>,
    body: Option<Vec<u8>>,
}

struct Session {
    imap: async_imap::Session<Capped>,
    timeout: Duration,
    max_message: usize,
    log: Arc<Mutex<Vec<String>>>,
    uidvalidity: u64,
    uidnext: u64,
}

fn note(log: &Mutex<Vec<String>>, line: &str) {
    let mut log = log.lock().unwrap_or_else(|p| p.into_inner());
    if log.len() == 256 {
        log.remove(0);
    }
    log.push(line.to_string());
}

/// Run `fut` with the per-command deadline.
async fn within<T>(
    timeout: Duration,
    fut: impl Future<Output = Result<T, ImapError>>,
) -> Result<T, ImapError> {
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| ImapError::Io(format!("no answer within {timeout:?}")))?
}

/// The addresses to try. A plain connection needs every one of them to be loopback.
fn addresses(cfg: &ImapConfig, plain: bool) -> Result<Vec<SocketAddr>, ImapError> {
    let addrs: Vec<_> = (cfg.host.as_str(), cfg.port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(ImapError::Io("the host has no address".into()));
    }
    if plain && addrs.iter().any(|addr| !addr.ip().is_loopback()) {
        return Err(ImapError::Protocol(
            "the resolved address is not loopback".into(),
        ));
    }
    Ok(addrs)
}

async fn dial(addrs: Vec<SocketAddr>) -> Result<TcpStream, ImapError> {
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect(addr).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last_error = Some(e),
        }
    }
    Err(ImapError::Io(
        last_error
            .map(trimmed)
            .unwrap_or_else(|| "no address connected".into()),
    ))
}

impl Session {
    async fn connect(
        cfg: &ImapConfig,
        tls: Option<&ImapTls>,
        log: Arc<Mutex<Vec<String>>>,
    ) -> Result<Session, ImapError> {
        let addrs = addresses(cfg, tls.is_none())?;
        let budget = cfg.max_message_bytes.saturating_add(BUDGET_OVERHEAD);
        let tcp = within(cfg.timeout, dial(addrs)).await?;
        // The crate writes a command's tag and text as separate small writes. Without this, Nagle's algorithm holds
        // the second write until the server's delayed ACK, about 40 ms per command.
        tcp.set_nodelay(true)?;
        let inner: Box<dyn Io> = match tls {
            None => Box::new(tcp),
            Some(tls) => {
                let name = tls.server_name.as_deref().unwrap_or(&cfg.host);
                let name = ServerName::try_from(name.to_string()).map_err(|e| {
                    ImapError::Protocol(format!("{name:?} is not a server name: {e}"))
                })?;
                let connector = tokio_rustls::TlsConnector::from(tls.config.clone());
                let stream = within(cfg.timeout, async {
                    connector
                        .connect(name, tcp)
                        .await
                        .map_err(|e| ImapError::Io(format!("TLS: {}", trimmed(e))))
                })
                .await?;
                Box::new(stream)
            }
        };
        let mut client = async_imap::Client::new(Capped {
            inner,
            left: budget,
            budget,
        });
        within(cfg.timeout, async {
            let greeting = client
                .read_response()
                .await
                .map_err(|e| {
                    ImapError::Protocol(format!(
                        "the server's greeting is unreadable: {}",
                        trimmed(e)
                    ))
                })?
                .ok_or_else(|| ImapError::Io("the server closed before its greeting".into()))?;
            match greeting.parsed() {
                // A server that lists LOGINDISABLED in its greeting is refused before the password is sent. One
                // that lists it only in a later CAPABILITY answer refuses the LOGIN itself.
                Response::Data {
                    status: Status::Ok,
                    code: Some(ResponseCode::Capabilities(caps)),
                    ..
                } if caps.iter().any(
                    |c| matches!(c, Capability::Atom(a) if a.eq_ignore_ascii_case("LOGINDISABLED")),
                ) =>
                {
                    Err(ImapError::Protocol(
                        "the server disables LOGIN and this adapter cannot use another method"
                            .into(),
                    ))
                }
                Response::Data {
                    status: Status::Ok, ..
                } => Ok(()),
                Response::Data {
                    status: Status::PreAuth,
                    ..
                } => Err(ImapError::Protocol(
                    "the server's PREAUTH greeting is unsupported".into(),
                )),
                _ => Err(ImapError::Protocol(
                    "the server did not greet with OK".into(),
                )),
            }
        })
        .await?;
        note(&log, "LOGIN [redacted] [redacted]");
        client.get_mut().left = budget;
        let imap = within(cfg.timeout, async {
            client
                .login(&cfg.user, cfg.password.expose())
                .await
                .map_err(|(e, _)| match ImapError::from(e) {
                    ImapError::Protocol(m) => ImapError::Protocol(format!("login refused: {m}")),
                    io => io,
                })
        })
        .await?;
        let mut s = Session {
            imap,
            timeout: cfg.timeout,
            max_message: cfg.max_message_bytes,
            log,
            uidvalidity: 0,
            uidnext: 0,
        };
        s.examine(&cfg.mailbox).await?;
        Ok(s)
    }

    /// Refill the read budget and log the command. Unsolicited responses from the last command are dropped, since
    /// polling never relies on them.
    fn begin(&mut self, line: &str) {
        note(&self.log, line);
        let budget = self.imap.get_ref().budget;
        self.imap.get_mut().left = budget;
        while self.imap.unsolicited_responses.try_recv().is_ok() {}
    }

    /// Open the mailbox read-only and read its epoch and next UID.
    async fn examine(&mut self, mailbox: &str) -> Result<(), ImapError> {
        self.begin(&format!("EXAMINE \"{mailbox}\""));
        let timeout = self.timeout;
        let mbox = within(timeout, async {
            self.imap.examine(mailbox).await.map_err(ImapError::from)
        })
        .await?;
        self.uidvalidity = mbox
            .uid_validity
            .ok_or_else(|| ImapError::Protocol("the server sent no UIDVALIDITY".into()))?
            .into();
        // UIDs are 32 bit (RFC 3501), and the crate reads UIDNEXT as one, so the window loop below is bounded.
        self.uidnext = mbox
            .uid_next
            .ok_or_else(|| {
                ImapError::Protocol(
                    "the server sent no UIDNEXT, or one beyond the 32 bit UID range".into(),
                )
            })?
            .into();
        Ok(())
    }

    /// Send one UID command and hand each untagged response to `each`. A tagged NO or BAD is an error, never an
    /// empty answer.
    async fn uid_command(
        &mut self,
        command: &str,
        mut each: impl FnMut(&Response<'_>) -> Result<(), ImapError>,
    ) -> Result<(), ImapError> {
        self.begin(command);
        let timeout = self.timeout;
        within(timeout, async {
            let tag: RequestId = self.imap.run_command(command).await?;
            loop {
                let resp = self
                    .imap
                    .read_response()
                    .await?
                    .ok_or_else(|| ImapError::Io("the server closed the connection".into()))?;
                match resp.parsed() {
                    Response::Done {
                        tag: done,
                        status,
                        information,
                        ..
                    } if *done == tag => {
                        return match status {
                            Status::Ok => Ok(()),
                            other => Err(ImapError::Protocol(format!(
                                "{other:?}: {}",
                                trimmed(information.as_deref().unwrap_or(""))
                            ))),
                        };
                    }
                    other => each(other)?,
                }
            }
        })
        .await
    }

    async fn uid_search(&mut self, lo: u64, hi: u64) -> Result<Vec<u64>, ImapError> {
        let mut uids = Vec::new();
        self.uid_command(&format!("UID SEARCH UID {lo}:{hi}"), |r| {
            if let Response::MailboxData(MailboxDatum::Search(found)) = r {
                for &uid in found {
                    let uid = u64::from(uid);
                    // A server that returns UIDs outside the range asked for is broken. Trusting it could move the cursor wrongly.
                    if uid < lo || uid > hi {
                        return Err(ImapError::Protocol(
                            "SEARCH returned a UID outside the range asked for".into(),
                        ));
                    }
                    uids.push(uid);
                }
            }
            Ok(())
        })
        .await?;
        uids.sort_unstable();
        uids.dedup();
        Ok(uids)
    }

    /// Up to `limit` UIDs after `after`, ascending, found in bounded windows below UIDNEXT. A window starts as wide as
    /// the batch and doubles each time one comes back empty, so a mailbox with a long run of expunged UIDs is crossed
    /// in a few requests. It never stops at a gap: an empty answer means nothing is left below UIDNEXT.
    async fn uids_after(&mut self, after: u64, limit: usize) -> Result<Vec<u64>, ImapError> {
        let top = self.uidnext.saturating_sub(1);
        let mut lo = after.saturating_add(1);
        let mut width = (limit as u64).clamp(1, MAX_WINDOW_WIDTH);
        let mut found = Vec::new();
        // Each nonempty window adds at least one UID. Empty windows grow to MAX_WINDOW_WIDTH;
        // traversing the entire sparse 32-bit UID space can still take about a million searches.
        loop {
            if lo > top || found.len() >= limit {
                found.truncate(limit);
                return Ok(found);
            }
            let hi = top.min(lo.saturating_add(width).saturating_sub(1));
            let hits = self.uid_search(lo, hi).await?;
            if hits.is_empty() {
                width = width.saturating_mul(2).min(MAX_WINDOW_WIDTH);
            }
            found.extend(hits);
            lo = hi + 1;
        }
    }

    /// The RFC822.SIZE of each listed UID the server still has. `uids` is ascending. It is asked for in chunks, so
    /// one answer stays well inside the read budget.
    async fn sizes(&mut self, uids: &[u64]) -> Result<HashMap<u64, u32>, ImapError> {
        let mut sizes = HashMap::new();
        for chunk in uids.chunks(SIZE_CHUNK) {
            let set: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let command = format!("UID FETCH {} (UID RFC822.SIZE)", set.join(","));
            self.uid_command(&command, |r| {
                if let Response::Fetch(_, attrs) = r {
                    let uid = attrs.iter().find_map(|a| match a {
                        AttributeValue::Uid(u) => Some(u64::from(*u)),
                        _ => None,
                    });
                    let size = attrs.iter().find_map(|a| match a {
                        AttributeValue::Rfc822Size(n) => Some(*n),
                        _ => None,
                    });
                    if let (Some(uid), Some(size)) = (uid, size) {
                        if chunk.binary_search(&uid).is_ok() {
                            sizes.insert(uid, size);
                        }
                    }
                }
                Ok(())
            })
            .await?;
        }
        Ok(sizes)
    }

    /// The whole of one message. Nothing for a UID the server no longer has (expunged since the search).
    async fn fetch(&mut self, uid: u64) -> Result<Option<FetchedMessage>, ImapError> {
        let mut saw = None::<FetchedMessage>;
        self.uid_command(&format!("UID FETCH {uid} (UID BODY.PEEK[])"), |r| {
            if let Response::Fetch(_, attrs) = r {
                read_fetch(attrs, uid, &mut saw);
            }
            Ok(())
        })
        .await?;
        Ok(saw)
    }
}

/// Fold one FETCH response into what is known about `uid`. A response for another UID, or one with no UID, is an
/// unsolicited update and is ignored. A FLAGS update for the same UID does not hide the body.
fn read_fetch(attrs: &[AttributeValue<'_>], uid: u64, saw: &mut Option<FetchedMessage>) {
    if !attrs
        .iter()
        .any(|a| matches!(a, AttributeValue::Uid(u) if u64::from(*u) == uid))
    {
        return;
    }
    let seen = saw.get_or_insert_with(FetchedMessage::default);
    for a in attrs {
        match a {
            AttributeValue::Rfc822Size(n) => seen.size = Some(*n),
            AttributeValue::BodySection {
                section: None,
                data: Some(data),
                ..
            }
            | AttributeValue::Rfc822(Some(data)) => seen.body = Some(data.to_vec()),
            _ => {}
        }
    }
}

/// What a FETCH outcome becomes: the item, a bad item, or an error for a body the server would not give.
fn classify(
    m: FetchedMessage,
    max_message: usize,
    id: String,
    cursor: Cursor,
) -> Result<Fetched, ImapError> {
    let size = m.size.map(|n| n as usize);
    let over = size
        .into_iter()
        .chain(m.body.as_ref().map(Vec::len))
        .find(|n| *n > max_message);
    if let Some(n) = over {
        return Ok(Fetched::Bad {
            id,
            cursor,
            reason: format!("the message is {n} bytes, over the limit"),
            raw: None,
        });
    }
    match m.body {
        Some(payload) => Ok(Fetched::Ok(Item {
            id,
            cursor,
            payload,
        })),
        None => Err(ImapError::Protocol(
            "FETCH omitted the requested body, or returned NIL".into(),
        )),
    }
}

pub struct ImapSource {
    cfg: ImapConfig,
    tls: Option<ImapTls>,
    // Declared before the runtime, so the socket is dropped while the runtime still exists.
    session: Option<Session>,
    identity: Option<String>,
    log: Arc<Mutex<Vec<String>>>,
    rt: tokio::runtime::Runtime,
}

impl ImapSource {
    /// A plain connection. The host must be loopback.
    pub fn new(cfg: ImapConfig) -> Result<ImapSource, String> {
        cfg.check()?;
        ImapSource::build(cfg, None)
    }

    /// Implicit TLS to any host. The server's certificate must chain to `tls` and match the host, or the name set
    /// with `ImapTls::with_server_name`. The handshake finishes before the password is sent.
    pub fn with_tls(cfg: ImapConfig, tls: ImapTls) -> Result<ImapSource, String> {
        cfg.check_fields()?;
        ImapSource::build(cfg, Some(tls))
    }

    fn build(cfg: ImapConfig, tls: Option<ImapTls>) -> Result<ImapSource, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| format!("the IMAP runtime did not start: {e}"))?;
        Ok(ImapSource {
            cfg,
            tls,
            session: None,
            identity: None,
            log: Arc::default(),
            rt,
        })
    }

    /// Every command sent so far, with the login redacted. For the tests that prove only UID commands are used.
    pub fn command_log(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Run one unit of work on a session that has just examined the mailbox. A live session re-examines and a dead
    /// one reconnects. Any failure drops the session, so the next call starts on a fresh connection.
    fn with_session<T>(
        &mut self,
        work: impl for<'s> FnOnce(
            &'s mut Session,
        ) -> Pin<Box<dyn Future<Output = Result<T, ImapError>> + 's>>,
    ) -> Result<T, SourceError> {
        let ImapSource {
            cfg,
            tls,
            session,
            log,
            rt,
            ..
        } = self;
        let result = rt.block_on(async {
            let reuse = match session.as_mut() {
                Some(s) => s.examine(&cfg.mailbox).await.is_ok(),
                None => false,
            };
            if !reuse {
                *session = None;
                *session = Some(Session::connect(cfg, tls.as_ref(), log.clone()).await?);
            }
            work(session.as_mut().expect("just set")).await
        });
        if result.is_err() {
            *session = None;
        }
        result.map_err(SourceError::from)
    }

    fn check_epoch(&self, validity: &str) -> Result<(), SourceError> {
        match self.identity.as_deref() {
            Some(known) if known != validity => Err(SourceError::Contract(format!(
                "UIDVALIDITY changed from {known} to {validity} during the run"
            ))),
            _ => Ok(()),
        }
    }
}

impl Source for ImapSource {
    fn key(&self) -> String {
        format!(
            "imap:{}:{}",
            crate::config::escape_component(&self.cfg.account),
            crate::config::escape_component(&self.cfg.mailbox)
        )
    }

    fn identity(&mut self) -> Result<String, SourceError> {
        // A new connection each time, so the epoch is read fresh at the start of a run.
        self.session = None;
        let id = self.with_session(|s| Box::pin(async move { Ok(s.uidvalidity.to_string()) }))?;
        self.identity = Some(id.clone());
        Ok(id)
    }

    fn fetch_after(&mut self, after: Cursor, limit: usize) -> Result<Vec<Fetched>, SourceError> {
        let after_uid = u64::try_from(after.position).unwrap_or(0);
        let known = self.identity.clone();
        let (validity, fetched) = self.with_session(move |s| {
            Box::pin(async move {
                let validity = s.uidvalidity.to_string();
                if known.as_deref().is_some_and(|k| k != validity) {
                    // The epoch check happens below, outside the session. Fetch nothing under the new epoch.
                    return Ok((validity, Vec::new()));
                }
                let uids = s.uids_after(after_uid, limit).await?;
                let sizes = s.sizes(&uids).await?;
                let mut out = Vec::new();
                for uid in uids {
                    let id = format!("{validity}:{uid}");
                    let cursor = Cursor::new(uid as i64, 0);
                    let size = sizes.get(&uid).copied();
                    // A message over the limit is never fetched. One the server no longer has gives nothing to
                    // land, and the next search will not list it.
                    let message = if size.is_some_and(|n| n as usize > s.max_message) {
                        Some(FetchedMessage { size, body: None })
                    } else {
                        s.fetch(uid).await?.map(|m| FetchedMessage {
                            size: size.or(m.size),
                            body: m.body,
                        })
                    };
                    if let Some(m) = message {
                        out.push(classify(m, s.max_message, id, cursor)?);
                    }
                }
                Ok((validity, out))
            })
        })?;
        self.check_epoch(&validity)?;
        Ok(fetched)
    }

    fn enumerate_after(
        &mut self,
        after: Cursor,
        limit: usize,
    ) -> Result<Vec<(String, Cursor)>, SourceError> {
        let after_uid = u64::try_from(after.position).unwrap_or(0);
        self.with_session(move |s| {
            Box::pin(async move {
                let validity = s.uidvalidity.to_string();
                Ok(s.uids_after(after_uid, limit)
                    .await?
                    .into_iter()
                    .map(|uid| (format!("{validity}:{uid}"), Cursor::new(uid as i64, 0)))
                    .collect())
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn cfg() -> ImapConfig {
        ImapConfig {
            account: "acct".into(),
            host: "127.0.0.1".into(),
            port: 1,
            user: "u".into(),
            password: Redacted::new("p".into()),
            mailbox: "INBOX".into(),
            timeout: Duration::from_secs(5),
            max_message_bytes: 1 << 20,
        }
    }

    #[test]
    fn a_plain_connection_accepts_only_loopback_hosts() {
        for ok in ["127.0.0.1", "127.9.9.9", "::1", "localhost"] {
            let mut c = cfg();
            c.host = ok.into();
            assert_eq!(c.check(), Ok(()), "{ok}");
        }
        for bad in [
            "mail.example.com",
            "10.0.0.5",
            "8.8.8.8",
            "",
            "127.0.0.1.evil.com",
        ] {
            let mut c = cfg();
            c.host = bad.into();
            assert!(c.check().unwrap_err().contains("TLS"), "{bad}");
        }
    }

    #[test]
    fn a_trust_pem_without_a_certificate_is_refused() {
        assert!(ImapTls::from_ca_pem(b"")
            .unwrap_err()
            .contains("no certificate"));
        assert!(ImapTls::from_ca_pem(
            b"-----BEGIN CERTIFICATE-----\nnope\n-----END CERTIFICATE-----\n"
        )
        .is_err());
    }

    #[test]
    fn credentials_and_mailbox_cannot_carry_line_breaks_or_be_empty() {
        for (label, edit) in [
            (
                "user newline",
                (|c: &mut ImapConfig| c.user = "a\r\nb".into()) as fn(&mut ImapConfig),
            ),
            ("user empty", |c| c.user.clear()),
            ("password newline", |c| {
                c.password = Redacted::new("x\ny".into())
            }),
            ("password nul", |c| {
                c.password = Redacted::new("x\0y".into())
            }),
            ("mailbox newline", |c| {
                c.mailbox = "INBOX\r\nA1 LOGOUT".into()
            }),
            ("mailbox non-ascii", |c| c.mailbox = "Entwürfe".into()),
            ("zero limit", |c| c.max_message_bytes = 0),
            ("zero timeout", |c| c.timeout = Duration::ZERO),
        ] {
            let mut c = cfg();
            edit(&mut c);
            assert!(c.check().is_err(), "{label}");
        }
    }

    fn body(data: &[u8]) -> AttributeValue<'_> {
        AttributeValue::BodySection {
            section: None,
            index: Some(0),
            data: Some(Cow::Borrowed(data)),
        }
    }

    #[test]
    fn a_fetch_is_read_only_for_the_requested_uid() {
        let mut saw = None;
        read_fetch(&[AttributeValue::Uid(999), body(b"stray")], 9, &mut saw);
        read_fetch(&[body(b"no uid")], 9, &mut saw);
        assert_eq!(saw, None, "other UIDs are unsolicited");
        read_fetch(
            &[
                AttributeValue::Uid(9),
                AttributeValue::Flags(vec!["\\Seen".into()]),
            ],
            9,
            &mut saw,
        );
        assert_eq!(saw, Some(FetchedMessage::default()));
        read_fetch(
            &[
                body(b"mail"),
                AttributeValue::Rfc822Size(4),
                AttributeValue::Uid(9),
            ],
            9,
            &mut saw,
        );
        assert_eq!(
            saw,
            Some(FetchedMessage {
                size: Some(4),
                body: Some(b"mail".to_vec())
            })
        );
    }

    #[test]
    fn a_fetch_outcome_is_an_item_a_bad_item_or_an_error() {
        let c = Cursor::new(9, 0);
        let ok = classify(
            FetchedMessage {
                size: Some(4),
                body: Some(b"mail".to_vec()),
            },
            4,
            "e:9".into(),
            c,
        )
        .unwrap();
        assert!(matches!(ok, Fetched::Ok(Item { ref payload, .. }) if payload == b"mail"));
        let big = classify(
            FetchedMessage {
                size: Some(5),
                body: Some(b"mail".to_vec()),
            },
            4,
            "e:9".into(),
            c,
        )
        .unwrap();
        assert!(
            matches!(big, Fetched::Bad { ref reason, raw: None, .. } if reason.contains("5 bytes"))
        );
        let unsized_but_big = classify(
            FetchedMessage {
                size: None,
                body: Some(b"mail!".to_vec()),
            },
            4,
            "e:9".into(),
            c,
        )
        .unwrap();
        assert!(matches!(unsized_but_big, Fetched::Bad { .. }));
        assert!(classify(
            FetchedMessage {
                size: Some(3),
                body: None
            },
            4,
            "e:9".into(),
            c
        )
        .is_err());
    }

    #[test]
    fn a_failed_connection_is_unavailable_not_a_panic() {
        let mut s = ImapSource::new(cfg()).unwrap();
        assert!(matches!(s.identity(), Err(SourceError::Unavailable(_))));
        assert!(matches!(
            s.fetch_after(Cursor::START, 10),
            Err(SourceError::Unavailable(_))
        ));
        assert_eq!(s.key(), "imap:acct:INBOX");
        let mut first = cfg();
        first.account = "a:b".into();
        first.mailbox = "c".into();
        let mut second = cfg();
        second.account = "a".into();
        second.mailbox = "b:c".into();
        assert_ne!(
            ImapSource::new(first).unwrap().key(),
            ImapSource::new(second).unwrap().key()
        );
    }
}
