//! The Postgres static-key broker (ADR 0008 broker role, ADR 0013).
//!
//! Owner decisions, 6 November 2026: "passwords always come from credential
//! managers. ccsd is our inhouse one." and "ideally we always use brokers."
//! This is that broker for a Postgres role password. The workload connects to
//! a local Unix socket with no password. The broker authenticates to Postgres
//! itself with SCRAM-SHA-256 and then relays the session.
//!
//! For each workload connection the broker:
//!
//! 1. reads the workload's kernel UID from the socket (`SO_PEERCRED`),
//! 2. reads one startup packet, answers `N` to an SSL or GSS request, and
//!    refuses a role, a database or a startup parameter it was not configured
//!    for, and every replication connection,
//! 3. asks core to authorize the connection ([`Authority::connect`]). Core
//!    checks the session, denial, liveness, the peer UID and typed policy, and
//!    journals the use-intent before it opens the password. An answer of
//!    `StaleLiveness` means the call reached core's checks too late, as when
//!    it waited for core's state lock. The broker asks again, with a new
//!    observation, up to [`CONNECT_LATE_RETRIES`] times, and starts no new
//!    try once the handshake deadline is reached. Every other refusal is
//!    final,
//! 4. connects to the upstream, over verified TLS when [`UpstreamTls`] is
//!    configured, runs SCRAM-SHA-256 (or SCRAM-SHA-256-PLUS over TLS) through
//!    the bought `postgres-protocol` codec, requires the server's SCRAM proof,
//!    refuses cleartext, MD5 and every other method, and drops the password as
//!    soon as the exchange is done,
//! 5. reads the upstream's startup messages up to `ReadyForQuery`, records
//!    the connection's `BackendKeyData` under the workload that owns it, and
//!    hands the workload the same process ID with a secret the broker mints,
//! 6. sends the workload `AuthenticationOk` and relays bytes both ways,
//!    reauthorizing with core every half of the grant's window
//!    ([`crate::runtime::BACKSTOP_REAUTH_SECS`]), as a backstop: core pushes the
//!    end of a revoked, expired or denied connection on a channel the broker
//!    subscribes to ([`Authority::push_channel`]), and the relay closes it at
//!    once. Bytes keep moving while a reauthorization is in flight. A call core did not
//!    answer, or answered `StaleLiveness`, is tried again inside the current
//!    authorization window. The broker closes both sides when the window
//!    ends with no successful reauthorization, or at once on any other
//!    refusal, and tells the workload why with a `FATAL` `ErrorResponse`.
//!
//! A `CancelRequest` arrives on a new workload connection with the minted
//! key. The broker forwards it upstream, with the upstream's real key, only
//! when the key names a live connection of this broker instance and the
//! cancelling process has the kernel UID of the workload that opened it. A
//! key alone is never enough, and the workload never sees the real secret.
//! Every other cancel is closed with no reply, as Postgres does.
//!
//! The workload never receives the password: not in a file, the environment,
//! argv or any message. The broker never writes it anywhere. The codec keeps
//! its own copy of the password and the salted password inside
//! `ScramSha256` until that value is dropped right after the exchange, and it
//! does not zeroize them. The `BrokerSecret` itself is zeroized on drop.
//!
//! Two authorities decide connections. [`WireCore`] is the production one:
//! the `ccsd-pg-broker` process (`src/programs/ccsd_pg_broker.rs`), running as the
//! configured broker UID, asks core over core's socket with wire types 61 to
//! 64. Core takes the broker's identity from the socket's kernel peer UID and
//! refuses any peer that is not the configured broker UID, so only that
//! process ever receives the password. [`InProcessCore`] calls a [`Runtime`]
//! in the same process, for the library tests.
//!
//! TLS to the upstream ([`UpstreamTls`]) uses rustls with the configured
//! trusted roots and server name, never an unverified certificate. The broker
//! asks for TLS with an `SSLRequest` and refuses an upstream that answers
//! anything but `S`: there is no fallback to plaintext. A non-loopback
//! upstream is refused at bind unless TLS is configured. Over TLS the broker
//! uses SCRAM-SHA-256-PLUS with `tls-server-end-point` channel binding when
//! the server offers it, and refuses the server that does not when
//! [`ChannelBindingMode::Require`] is set.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::sasl::SCRAM_SHA_256_PLUS;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::message::backend::Message;
use postgres_protocol::message::frontend;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::time::{timeout_at, Instant};

use crate::accept::AcceptRetry;
use crate::runtime::{
    db_connect_hash, BrokerSecret, DbConnect, DbGrant, Liveness, ProxyAuthorization, Runtime,
};

/// Protocol 3.0 in a startup packet.
const PROTOCOL_3_0: i32 = 0x0003_0000;
const SSL_REQUEST: i32 = 80_877_103;
const GSSENC_REQUEST: i32 = 80_877_104;
const CANCEL_REQUEST: i32 = 80_877_102;
/// Postgres's own cap on a startup packet.
const MAX_STARTUP: usize = 10_000;
/// Most bytes buffered from the upstream during authentication.
const MAX_AUTH_BUFFER: usize = 64 * 1024;
/// Most SSL or GSS requests answered before the startup packet.
const MAX_NEGOTIATIONS: usize = 2;
/// The body of a protocol 3.0 `CancelRequest` after its length: the code,
/// the process ID and the secret.
const CANCEL_BODY: usize = 12;

/// Startup parameters the broker passes on, compared without case. Every
/// other parameter, `options` and `replication` included, is refused, so a
/// workload cannot start a replication session or set server options at
/// connection time.
pub const PASSTHROUGH_PARAMS: &[&str] = &[
    "application_name",
    "client_encoding",
    "datestyle",
    "extra_float_digits",
    "idle_in_transaction_session_timeout",
    "intervalstyle",
    "lock_timeout",
    "search_path",
    "standard_conforming_strings",
    "statement_timeout",
    "timezone",
];

/// Why an authority gave no grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Declined {
    /// Core refused, with this refusal code ([`crate::runtime::Refusal::code`]).
    Refused(u16),
    /// Core could not be reached, or its reply was not the expected one. The
    /// phase names the step of the call that failed, for the broker's log.
    Unavailable(CallPhase),
}

/// The step of one call to core that failed, so a log line can say whether
/// core was unreachable, slow to answer, or answered something unexpected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallPhase {
    /// Connecting to core's socket, or setting its timeouts.
    Connect,
    /// Drawing the request ID or writing the request.
    Send,
    /// Reading the reply: core did not answer within the call timeout, or
    /// closed the socket.
    Reply,
    /// The reply was not a frame, or answered another request.
    Decode,
    /// The reply was a frame, but not the grant or refusal this call expects.
    Unexpected,
    /// The blocking task that made the call was lost (a panic, or a runtime
    /// shutting down).
    Task,
}

impl Declined {
    /// The code the workload's error message names. `0` is an unreachable core.
    pub fn code(&self) -> u16 {
        match self {
            Declined::Refused(c) => *c,
            Declined::Unavailable(_) => 0,
        }
    }
}

/// Maps any error of one call step to [`Declined::Unavailable`] at `phase`.
fn failed<E>(phase: CallPhase) -> impl FnOnce(E) -> Declined {
    move |_| Declined::Unavailable(phase)
}

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Declined::Refused(c) => write!(f, "refused by core (refusal {c})"),
            Declined::Unavailable(p) => write!(f, "core unavailable ({p:?})"),
        }
    }
}

/// Who decides each connection. In production this is core over its socket
/// ([`WireCore`]); [`InProcessCore`] calls a [`Runtime`] directly.
pub trait Authority: Send + Sync + 'static {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined>;
    fn reauthorize(&self, connection_hash: [u8; 32]) -> Result<ProxyAuthorization, Declined>;
    fn end(&self, connection_hash: [u8; 32]);
    /// Runs the push channel of ADR 0013 step 5: reports each connection core
    /// says to close to `revoked` until `stop` is set or the channel breaks,
    /// then returns. The broker calls it again after a pause, so a channel
    /// that drops costs only the backstop poll. `false` means this authority
    /// has no channel, and it is not asked again.
    fn push_channel(&self, _revoked: &Revocations, _stop: &AtomicBool) -> bool {
        false
    }
}

/// What core's push channel tells the relays of one broker instance: a
/// connection to close at once, by its hash. A relay registers its hash
/// before asking core to authorize it, so a push that races the grant is
/// kept for it.
#[derive(Default)]
pub struct Revocations {
    open: Mutex<HashMap<[u8; 32], Arc<Revoked>>>,
}

/// One registered connection's mark: the refusal code core pushed, or none.
#[derive(Default)]
pub(crate) struct Revoked {
    code: std::sync::atomic::AtomicU32,
    wake: tokio::sync::Notify,
}

const NOT_REVOKED: u32 = u32::MAX;

impl Revoked {
    fn new() -> Revoked {
        Revoked {
            code: std::sync::atomic::AtomicU32::new(NOT_REVOKED),
            wake: tokio::sync::Notify::new(),
        }
    }

    /// The code core pushed for this connection, if it did.
    fn code(&self) -> Option<u16> {
        match self.code.load(Ordering::Acquire) {
            NOT_REVOKED => None,
            c => Some(c as u16),
        }
    }
}

impl Revocations {
    /// Core says close `hash`. A hash no relay holds is ignored.
    pub fn revoke(&self, hash: [u8; 32], code: u16) {
        let open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = open.get(&hash) {
            r.code.store(u32::from(code), Ordering::Release);
            r.wake.notify_one();
        }
    }

    fn register(self: &Arc<Self>, hash: [u8; 32]) -> Registration {
        let revoked = Arc::new(Revoked::new());
        self.open
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(hash, Arc::clone(&revoked));
        Registration {
            all: Arc::clone(self),
            hash,
            revoked,
        }
    }
}

/// A connection's place in [`Revocations`], removed on drop.
pub(crate) struct Registration {
    all: Arc<Revocations>,
    hash: [u8; 32],
    revoked: Arc<Revoked>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.all
            .open
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.hash);
    }
}

/// A lifecycle observation for each call to core.
pub type LiveFn = Arc<dyn Fn() -> Liveness + Send + Sync>;

/// The broker's authority when core runs in the same process.
pub struct InProcessCore {
    pub rt: Arc<Runtime>,
    pub broker_uid: u32,
    pub session_id: [u8; 16],
    pub live: LiveFn,
}

impl Authority for InProcessCore {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined> {
        self.rt
            .authorize_db_connection(self.broker_uid, self.session_id, c, (self.live)())
            .map_err(|r| Declined::Refused(r.code()))
    }

    fn reauthorize(&self, connection_hash: [u8; 32]) -> Result<ProxyAuthorization, Declined> {
        self.rt
            .reauthorize_db_connection(
                self.broker_uid,
                self.session_id,
                connection_hash,
                (self.live)(),
            )
            .map_err(|r| Declined::Refused(r.code()))
    }

    fn end(&self, connection_hash: [u8; 32]) {
        self.rt
            .end_db_connection(self.broker_uid, self.session_id, connection_hash);
    }

    fn push_channel(&self, revoked: &Revocations, stop: &AtomicBool) -> bool {
        // Core is in this process: the same sweep the daemon pushes from.
        while !stop.load(Ordering::Acquire) {
            match self
                .rt
                .db_connections_to_cut(self.broker_uid, self.session_id)
            {
                Ok(cut) => cut.into_iter().for_each(|(h, c)| revoked.revoke(h, c)),
                Err(_) => return true,
            }
            std::thread::sleep(Duration::from_millis(crate::runtime::REVOKE_PUSH_SWEEP_MS));
        }
        true
    }
}

/// The broker's authority when core is another process: one request frame
/// per call over core's Unix socket (wire types 61 to 64). Core identifies
/// this process by its kernel UID, so nothing here claims to be a broker.
/// Liveness is this process's observation: the configured incarnation, seen
/// now by the system clock.
#[derive(Debug, Clone)]
pub struct WireCore {
    /// Core's socket.
    pub socket: PathBuf,
    pub session_id: [u8; 16],
    pub incarnation_id: [u8; 16],
    /// Bounds the connect, the write and the reply of one call.
    pub timeout: Duration,
}

impl WireCore {
    fn live_now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Sends one request and reads its reply. The reply's encoded bytes are
    /// zeroized once decoded, because a grant carries the password.
    fn call(&self, message: ccsd_protocol::Message) -> Result<ccsd_protocol::Message, Declined> {
        let (op, started) = (message.message_type(), std::time::Instant::now());
        let out = self.exchange(message);
        crate::bound_timing::record("broker-call", op, started, out.is_ok());
        out
    }

    fn exchange(
        &self,
        message: ccsd_protocol::Message,
    ) -> Result<ccsd_protocol::Message, Declined> {
        use std::io::{Read, Write};
        let mut s = std::os::unix::net::UnixStream::connect(&self.socket)
            .map_err(failed(CallPhase::Connect))?;
        s.set_read_timeout(Some(self.timeout))
            .and_then(|_| s.set_write_timeout(Some(self.timeout)))
            .map_err(failed(CallPhase::Connect))?;
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).map_err(failed(CallPhase::Send))?;
        let frame = ccsd_protocol::Frame {
            request_id,
            message,
        };
        s.write_all(&frame.encode())
            .map_err(failed(CallPhase::Send))?;
        let mut prefix = [0u8; ccsd_protocol::LENGTH_PREFIX_LEN];
        s.read_exact(&mut prefix)
            .map_err(failed(CallPhase::Reply))?;
        let len = ccsd_protocol::check_length(prefix).map_err(failed(CallPhase::Decode))?;
        let mut payload = zeroize::Zeroizing::new(vec![0u8; len]);
        s.read_exact(&mut payload)
            .map_err(failed(CallPhase::Reply))?;
        let reply =
            ccsd_protocol::Frame::decode_payload(&payload).map_err(failed(CallPhase::Decode))?;
        if reply.request_id != request_id {
            return Err(Declined::Unavailable(CallPhase::Decode));
        }
        Ok(reply.message)
    }
}

impl Authority for WireCore {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined> {
        use ccsd_protocol::Message;
        let hash = db_connect_hash(&c);
        let reply = self.call(Message::AuthorizeDbConnection {
            session_id: self.session_id,
            path: c.path.to_string(),
            destination: c.destination.to_string(),
            database: c.database.to_string(),
            role: c.role.to_string(),
            scopes: c.scopes.iter().cloned().collect(),
            client_uid: c.client_uid,
            connection_id: c.connection_id,
            incarnation_id: self.incarnation_id,
            observed_at: self.live_now(),
        })?;
        match reply {
            Message::DbConnectionAuthorized {
                session_id,
                connection_hash,
                authorized_at,
                expires_at,
                policy_epoch,
                version,
                secret,
            } if session_id == self.session_id && connection_hash == hash => {
                let value = zeroize::Zeroizing::new(secret.expose().to_vec());
                drop(secret);
                Ok(DbGrant {
                    auth: ProxyAuthorization {
                        session_id,
                        request_hash: connection_hash,
                        authorized_at,
                        expires_at,
                        policy_epoch,
                    },
                    secret: BrokerSecret::new(
                        session_id,
                        c.path.to_string(),
                        version,
                        expires_at,
                        value,
                    ),
                })
            }
            Message::RuntimeRefused { code, .. } => Err(Declined::Refused(code)),
            _ => Err(Declined::Unavailable(CallPhase::Unexpected)),
        }
    }

    fn reauthorize(&self, connection_hash: [u8; 32]) -> Result<ProxyAuthorization, Declined> {
        use ccsd_protocol::Message;
        let reply = self.call(Message::ReauthorizeDbConnection {
            session_id: self.session_id,
            connection_hash,
            incarnation_id: self.incarnation_id,
            observed_at: self.live_now(),
        })?;
        match reply {
            Message::ProxyRequestAuthorized {
                session_id,
                request_hash,
                authorized_at,
                expires_at,
                policy_epoch,
            } if session_id == self.session_id && request_hash == connection_hash => {
                Ok(ProxyAuthorization {
                    session_id,
                    request_hash,
                    authorized_at,
                    expires_at,
                    policy_epoch,
                })
            }
            Message::RuntimeRefused { code, .. } => Err(Declined::Refused(code)),
            _ => Err(Declined::Unavailable(CallPhase::Unexpected)),
        }
    }

    fn end(&self, connection_hash: [u8; 32]) {
        let _ = self.call(ccsd_protocol::Message::EndDbConnection {
            session_id: self.session_id,
            connection_hash,
        });
    }

    fn push_channel(&self, revoked: &Revocations, stop: &AtomicBool) -> bool {
        // Any failure ends this try. The broker asks again after a pause and
        // the backstop reauthorization runs meanwhile.
        let _ = self.listen(revoked, stop);
        true
    }
}

impl WireCore {
    /// One subscription: connects, subscribes for this session, then reads
    /// pushed frames until the channel ends or `stop` is set. Core's socket
    /// is the only peer, and it names the broker by the kernel UID, so a
    /// frame here is core's.
    fn listen(&self, revoked: &Revocations, stop: &AtomicBool) -> Result<(), ()> {
        use ccsd_protocol::Message;
        use std::io::Write;
        let mut s = std::os::unix::net::UnixStream::connect(&self.socket).map_err(|_| ())?;
        s.set_write_timeout(Some(self.timeout)).map_err(|_| ())?;
        s.set_read_timeout(Some(self.timeout)).map_err(|_| ())?;
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).map_err(|_| ())?;
        let subscribe = ccsd_protocol::Frame {
            request_id,
            message: Message::SubscribeDbRevokes {
                session_id: self.session_id,
            },
        };
        s.write_all(&subscribe.encode()).map_err(|_| ())?;
        let ack = read_push_frame(&mut s, stop, true)?;
        if ack.request_id != request_id || !matches!(ack.message, Message::ControlOk) {
            return Err(());
        }
        // Wake often enough to see `stop`. A timeout between frames is not
        // an error.
        s.set_read_timeout(Some(PUSH_POLL)).map_err(|_| ())?;
        loop {
            let frame = read_push_frame(&mut s, stop, false)?;
            match frame.message {
                Message::DbConnectionRevoked {
                    session_id,
                    connection_hash,
                    code,
                } if session_id == self.session_id => revoked.revoke(connection_hash, code),
                _ => return Err(()),
            }
        }
    }
}

/// How often a waiting push channel looks at its stop flag.
const PUSH_POLL: Duration = Duration::from_millis(500);
/// How long the broker waits before it subscribes again.
const PUSH_RESUBSCRIBE: Duration = Duration::from_millis(500);

/// Reads one frame. Between frames a read timeout is a wait (unless
/// `first`, where it is the reply's deadline); inside a frame the same
/// timeout, repeated, ends the channel.
fn read_push_frame(
    s: &mut std::os::unix::net::UnixStream,
    stop: &AtomicBool,
    first: bool,
) -> Result<ccsd_protocol::Frame, ()> {
    use std::io::Read;
    let mut prefix = [0u8; ccsd_protocol::LENGTH_PREFIX_LEN];
    let mut have = 0;
    while have < prefix.len() {
        match s.read(&mut prefix[have..]) {
            Ok(0) => return Err(()),
            Ok(n) => have += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) && !first =>
            {
                if stop.load(Ordering::Acquire) {
                    return Err(());
                }
                if have > 0 {
                    // A frame began and stalled for a whole wait.
                    return Err(());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(()),
        }
    }
    let len = ccsd_protocol::check_length(prefix).map_err(|_| ())?;
    let mut payload = vec![0u8; len];
    s.read_exact(&mut payload).map_err(|_| ())?;
    ccsd_protocol::Frame::decode_payload(&payload).map_err(|_| ())
}

/// One broker instance: one provider identity, one session, one role.
#[derive(Debug, Clone)]
pub struct PgBrokerConfig {
    /// The directory of the workload's endpoint. Only the workload's
    /// container should see it.
    pub socket_dir: PathBuf,
    /// The number in the socket's name, `.s.PGSQL.<n>`, as libpq derives it
    /// from `host=<dir> port=<n>`. No TCP port is opened.
    pub socket_number: u16,
    /// The Postgres server. A non-loopback address needs `upstream_tls`.
    pub upstream: std::net::SocketAddr,
    /// Verified TLS to the upstream. `None` speaks plaintext, which
    /// [`PgBroker::bind`] allows only to a loopback address.
    pub upstream_tls: Option<UpstreamTls>,
    /// The vault path of the role password.
    pub path: String,
    pub database: String,
    pub role: String,
    pub scopes: BTreeSet<String>,
    /// The longest a workload's startup plus the upstream handshake may take.
    pub handshake_timeout: Duration,
    /// The vault entry is `<login>:<password>` and the broker logs in upstream
    /// as `<login>`, not as `role` (ADR 0014 section 3, rotation by a
    /// blue/green pair). The workload still names `role`.
    pub login_from_secret: bool,
}

impl PgBrokerConfig {
    /// Where the workload connects.
    pub fn socket_path(&self) -> PathBuf {
        self.socket_dir
            .join(format!(".s.PGSQL.{}", self.socket_number))
    }

    /// The `host:port` policy must name.
    pub fn destination(&self) -> String {
        self.upstream.to_string()
    }
}

/// Whether the broker insists on SCRAM-SHA-256-PLUS over TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelBindingMode {
    /// Bind when the server offers SCRAM-SHA-256-PLUS. When it does not, use
    /// SCRAM-SHA-256 and tell the server the client supports binding (`y`),
    /// so a server that does offer it refuses a stripped offer.
    Prefer,
    /// Refuse a server that does not offer SCRAM-SHA-256-PLUS.
    Require,
}

/// Verified TLS to the upstream: rustls with only the configured trusted
/// roots, the configured server name checked against the certificate, and
/// no way to accept an unverified certificate.
#[derive(Clone)]
pub struct UpstreamTls {
    connector: tokio_rustls::TlsConnector,
    server_name: ServerName<'static>,
    channel_binding: ChannelBindingMode,
    /// Test-only: send a wrong channel-binding hash, to prove the server
    /// checks it.
    #[cfg(test)]
    corrupt_binding: bool,
}

impl std::fmt::Debug for UpstreamTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamTls")
            .field("server_name", &self.server_name)
            .field("channel_binding", &self.channel_binding)
            .finish_non_exhaustive()
    }
}

/// The ALPN name Postgres 17 defines for its TLS connections.
const ALPN_POSTGRESQL: &[u8] = b"postgresql";

impl UpstreamTls {
    /// TLS that trusts only `roots` and requires a certificate valid for
    /// `server_name` (a DNS name or an IP address). Refuses an empty root
    /// store and a name that is neither.
    pub fn new(
        roots: rustls::RootCertStore,
        server_name: &str,
        channel_binding: ChannelBindingMode,
    ) -> io::Result<UpstreamTls> {
        let (builder, name) = Self::start(&roots, server_name)?;
        let config = builder.with_root_certificates(roots).with_no_client_auth();
        Ok(Self::finish(config, name, channel_binding))
    }

    /// Test-only defeat: the same chain checks, with a certificate for any
    /// name accepted.
    #[cfg(test)]
    pub(crate) fn defeat_name_check(
        roots: rustls::RootCertStore,
        server_name: &str,
        channel_binding: ChannelBindingMode,
    ) -> io::Result<UpstreamTls> {
        let (builder, name) = Self::start(&roots, server_name)?;
        let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(defeat::AnyName(inner)))
            .with_no_client_auth();
        Ok(Self::finish(config, name, channel_binding))
    }

    /// Test-only: send a wrong channel-binding hash.
    #[cfg(test)]
    pub(crate) fn corrupt_binding(mut self) -> UpstreamTls {
        self.corrupt_binding = true;
        self
    }

    /// Checks the roots and the name, and starts a config with rustls's safe
    /// protocol versions over the `ring` provider.
    fn start(
        roots: &rustls::RootCertStore,
        server_name: &str,
    ) -> io::Result<(
        rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>,
        ServerName<'static>,
    )> {
        let invalid = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);
        if roots.is_empty() {
            return Err(invalid(
                "upstream TLS needs at least one trusted root".into(),
            ));
        }
        let name = ServerName::try_from(server_name.to_string())
            .map_err(|_| invalid(format!("invalid upstream TLS server name {server_name:?}")))?;
        let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| invalid(e.to_string()))?;
        Ok((builder, name))
    }

    fn finish(
        mut config: rustls::ClientConfig,
        server_name: ServerName<'static>,
        channel_binding: ChannelBindingMode,
    ) -> UpstreamTls {
        config.alpn_protocols = vec![ALPN_POSTGRESQL.to_vec()];
        UpstreamTls {
            connector: tokio_rustls::TlsConnector::from(Arc::new(config)),
            server_name,
            channel_binding,
            #[cfg(test)]
            corrupt_binding: false,
        }
    }

    pub fn channel_binding(&self) -> ChannelBindingMode {
        self.channel_binding
    }
}

/// The test-only verifier of the defeat run: rustls's own chain checks, with
/// a name mismatch ignored. No other build has it.
#[cfg(test)]
mod defeat {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{CertificateError, DigitallySignedStruct, Error, SignatureScheme};

    #[derive(Debug)]
    pub(super) struct AnyName(pub(super) std::sync::Arc<rustls::client::WebPkiServerVerifier>);

    impl ServerCertVerifier for AnyName {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            intermediates: &[CertificateDer<'_>],
            server_name: &ServerName<'_>,
            ocsp: &[u8],
            now: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            match self
                .0
                .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
            {
                Err(Error::InvalidCertificate(
                    CertificateError::NotValidForName
                    | CertificateError::NotValidForNameContext { .. },
                )) => Ok(ServerCertVerified::assertion()),
                other => other,
            }
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls12_signature(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls13_signature(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_verify_schemes()
        }
    }
}

/// The RFC 5929 `tls-server-end-point` value of a server certificate: its
/// hash with the hash of its own signature algorithm, SHA-256 in place of MD5
/// and SHA-1. `None` for an algorithm with no such hash (Ed25519, for one),
/// which Postgres cannot bind either.
pub fn tls_server_end_point(cert: &[u8]) -> Option<Vec<u8>> {
    use sha2::Digest;
    use x509_parser::signature_algorithm::SignatureAlgorithm;
    let (_, c) = x509_parser::parse_x509_certificate(cert).ok()?;
    let alg = &c.signature_algorithm;
    let mut oid = alg.algorithm.to_id_string();
    if oid == "1.2.840.113549.1.1.10" {
        // RSASSA-PSS names its hash in its parameters.
        match SignatureAlgorithm::try_from(alg).ok()? {
            SignatureAlgorithm::RSASSA_PSS(p) => oid = p.hash_algorithm_oid().to_id_string(),
            _ => return None,
        }
    }
    match oid.as_str() {
        // MD5 and SHA-1 signatures, and SHA-1 and SHA-256 hashes.
        "1.2.840.113549.1.1.4"
        | "1.2.840.113549.1.1.5"
        | "1.2.840.10045.4.1"
        | "1.2.840.10040.4.3"
        | "1.3.14.3.2.26"
        | "1.2.840.113549.1.1.11"
        | "1.2.840.10045.4.3.2"
        | "2.16.840.1.101.3.4.2.1" => Some(sha2::Sha256::digest(cert).to_vec()),
        "1.2.840.113549.1.1.12" | "1.2.840.10045.4.3.3" | "2.16.840.1.101.3.4.2.2" => {
            Some(sha2::Sha384::digest(cert).to_vec())
        }
        "1.2.840.113549.1.1.13" | "1.2.840.10045.4.3.4" | "2.16.840.1.101.3.4.2.3" => {
            Some(sha2::Sha512::digest(cert).to_vec())
        }
        _ => None,
    }
}

/// The byte stream to the upstream: a TCP socket, or TLS over one.
pub(crate) trait UpStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> UpStream for T {}

/// What authentication needs to know about an upstream reached over TLS.
pub(crate) struct TlsBinding {
    pub(crate) mode: ChannelBindingMode,
    /// The server certificate's `tls-server-end-point` hash, if it has one.
    pub(crate) end_point: Option<Vec<u8>>,
}

fn tls_failed(what: &str) -> Refused {
    refused("08006", format!("ccsd broker: upstream TLS failed: {what}"))
}

/// Connects to the upstream. With `tls`, sends an `SSLRequest`, refuses any
/// answer but `S`, and completes a verified handshake: no plaintext
/// fallback, and no byte the server sent before the handshake is ever read
/// as Postgres data.
pub(crate) async fn open_upstream(
    addr: std::net::SocketAddr,
    tls: Option<&UpstreamTls>,
    deadline: Instant,
) -> Result<(Box<dyn UpStream>, Option<TlsBinding>), Refused> {
    let unreachable = || refused("08006", "ccsd broker: upstream unreachable");
    let mut tcp = match timeout_at(deadline, TcpStream::connect(addr)).await {
        Ok(Ok(s)) => s,
        _ => return Err(unreachable()),
    };
    let Some(tls) = tls else {
        return Ok((Box::new(tcp), None));
    };
    let mut request = [0u8; 8];
    request[..4].copy_from_slice(&8u32.to_be_bytes());
    request[4..].copy_from_slice(&SSL_REQUEST.to_be_bytes());
    if !matches!(
        timeout_at(deadline, tcp.write_all(&request)).await,
        Ok(Ok(()))
    ) {
        return Err(unreachable());
    }
    let mut answer = [0u8; 1];
    match timeout_at(deadline, tcp.read_exact(&mut answer)).await {
        Ok(Ok(_)) if answer[0] == b'S' => {}
        Ok(Ok(_)) => return Err(tls_failed("the server refused TLS")),
        _ => return Err(tls_failed("no answer to the TLS request")),
    }
    let stream = match timeout_at(
        deadline,
        tls.connector.connect(tls.server_name.clone(), tcp),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(tls_failed(&e.to_string())),
        Err(_) => return Err(tls_failed("handshake timed out")),
    };
    let end_point = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .and_then(|c| tls_server_end_point(c));
    #[cfg(test)]
    let end_point = end_point.map(|mut h| {
        if tls.corrupt_binding {
            h[0] ^= 0xff;
        }
        h
    });
    Ok((
        Box::new(stream),
        Some(TlsBinding {
            mode: tls.channel_binding,
            end_point,
        }),
    ))
}

/// Who opened a relayed connection: the broker instance and the workload's
/// kernel UID. A cancel must come from the same owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    instance: [u8; 16],
    uid: u32,
}

/// The upstream's own cancel key for one relayed connection.
#[derive(Debug, Clone)]
struct CancelTarget {
    owner: Owner,
    upstream: std::net::SocketAddr,
    /// A cancel goes over the same verified TLS as its connection.
    tls: Option<UpstreamTls>,
    secret: i32,
}

/// The cancel keys of every live relayed connection, by the key the
/// workload was given: the upstream's process ID and a secret the broker
/// minted. An entry lives exactly as long as its connection. One table may
/// be shared by several broker instances in one process. Each entry names
/// its owner, so sharing never lets one workload cancel another's query.
#[derive(Default)]
pub struct CancelKeys {
    live: Mutex<HashMap<(i32, i32), CancelTarget>>,
}

impl CancelKeys {
    pub fn new() -> Arc<CancelKeys> {
        Arc::new(CancelKeys::default())
    }

    /// Records the upstream's key and returns the minted secret the workload
    /// gets in its place, or `None` if no random secret could be drawn.
    fn register(&self, pid: i32, target: CancelTarget) -> Option<i32> {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            let mut raw = [0u8; 4];
            getrandom::fill(&mut raw).ok()?;
            let minted = i32::from_be_bytes(raw);
            if let std::collections::hash_map::Entry::Vacant(v) = live.entry((pid, minted)) {
                v.insert(target);
                return Some(minted);
            }
        }
    }

    fn remove(&self, key: (i32, i32)) {
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
    }

    /// The upstream and its real key for a cancel by `requester`, only if
    /// `requester` owns the connection the minted key names.
    fn target_for(
        &self,
        key: (i32, i32),
        requester: Owner,
        any_owner: bool,
    ) -> Option<(CancelTarget, i32)> {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let t = live.get(&key)?;
        if t.owner != requester && !any_owner {
            return None;
        }
        Some((t.clone(), key.0))
    }

    /// How many connections hold a key now.
    pub fn len(&self) -> usize {
        self.live.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Removes a connection's cancel key when the connection ends.
struct KeyGuard {
    keys: Arc<CancelKeys>,
    key: (i32, i32),
}

impl Drop for KeyGuard {
    fn drop(&mut self) {
        self.keys.remove(self.key);
    }
}

/// Where a broker writes its log lines. The default is standard error, each
/// line stamped with the wall-clock time in milliseconds. No line holds a
/// password, a parameter value or a query.
pub type BrokerLog = Arc<dyn Fn(std::fmt::Arguments<'_>) + Send + Sync>;

fn log_to_stderr(message: std::fmt::Arguments<'_>) {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    eprintln!("ccsd-pg-broker: [{}.{:03}] {message}", ms / 1000, ms % 1000);
}

/// What every connection of one broker instance shares.
struct Shared {
    cfg: PgBrokerConfig,
    authority: Arc<dyn Authority>,
    keys: Arc<CancelKeys>,
    instance: [u8; 16],
    log: BrokerLog,
    /// What core's push channel closes.
    revokes: Arc<Revocations>,
    /// Test-only defeat: forward a cancel for any live key, whoever asks.
    #[cfg(test)]
    defeat_cancel_owner: bool,
    /// Test-only defeat: make each connection's end call on the async worker.
    #[cfg(test)]
    defeat_end_off_worker: bool,
    /// Test-only defeats of the relay's reauthorization.
    #[cfg(test)]
    relay_defeat: RelayDefeat,
    /// Test-only defeat: refuse a new connection on its first late answer.
    #[cfg(feature = "test-defeat-connect-retry")]
    defeat_connect_retry: bool,
}

/// Test-only defeats of the relay's reauthorization, each restoring the
/// behavior before feature `ccsd-broker-held-connection-still-reset-under-host-load`.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default)]
struct RelayDefeat {
    /// Close on the first reauthorization that does not pass, transient or not.
    close_on_first_miss: bool,
    /// Await each reauthorization inside the relay loop, so no byte moves
    /// while it is in flight.
    reauthorize_inline: bool,
    /// Time the first poll from the relay's start, not from the window's.
    first_poll_from_relay_start: bool,
}

impl Shared {
    fn any_owner(&self) -> bool {
        #[cfg(test)]
        {
            self.defeat_cancel_owner
        }
        #[cfg(not(test))]
        {
            false
        }
    }
}

/// Stops the push channel thread when the broker drops.
struct PushStop(Arc<AtomicBool>);

impl Drop for PushStop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A bound broker endpoint.
pub struct PgBroker {
    listener: UnixListener,
    shared: Shared,
    /// Removes the socket file when the broker, or its running task, drops.
    _unlink: Unlink,
    _push: PushStop,
}

impl PgBroker {
    /// Binds the endpoint. Refuses a non-loopback upstream without verified
    /// TLS ([`PgBrokerConfig::upstream_tls`]), and an existing file at the
    /// socket path, except a socket no process listens on: the endpoint of a
    /// broker that was killed, which its supervisor restarts
    /// ([`remove_dead_socket`]).
    pub fn bind(cfg: PgBrokerConfig, authority: Arc<dyn Authority>) -> io::Result<PgBroker> {
        if !cfg.upstream.ip().is_loopback() && cfg.upstream_tls.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a non-loopback upstream needs verified TLS: configure upstream TLS",
            ));
        }
        let mut instance = [0u8; 16];
        getrandom::fill(&mut instance).map_err(|e| io::Error::other(e.to_string()))?;
        let path = cfg.socket_path();
        remove_dead_socket(&path);
        let listener = UnixListener::bind(&path)?;
        // Any local UID may reach the socket. Core decides every connection
        // by the peer's kernel UID, and the directory is the workload's only.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
        let revokes = Arc::new(Revocations::default());
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (a, r, st) = (
                Arc::clone(&authority),
                Arc::clone(&revokes),
                Arc::clone(&stop),
            );
            std::thread::Builder::new()
                .name("ccsd-pg-broker-push".into())
                .spawn(move || {
                    // A channel that ends is opened again. Meanwhile the
                    // backstop reauthorization of each relay still runs.
                    while !st.load(Ordering::Acquire) {
                        if !a.push_channel(&r, &st) {
                            return;
                        }
                        std::thread::sleep(PUSH_RESUBSCRIBE);
                    }
                })?;
        }
        Ok(PgBroker {
            listener,
            _unlink: Unlink(path),
            _push: PushStop(stop),
            shared: Shared {
                cfg,
                authority,
                keys: CancelKeys::new(),
                instance,
                log: Arc::new(log_to_stderr),
                revokes,
                #[cfg(test)]
                defeat_cancel_owner: false,
                #[cfg(test)]
                defeat_end_off_worker: false,
                #[cfg(test)]
                relay_defeat: RelayDefeat::default(),
                #[cfg(feature = "test-defeat-connect-retry")]
                defeat_connect_retry: false,
            },
        })
    }

    /// Records this instance's cancel keys in `keys`, shared with other
    /// instances of the same process. Each key still belongs to the instance
    /// and workload UID that opened its connection.
    pub fn with_cancel_keys(mut self, keys: Arc<CancelKeys>) -> PgBroker {
        self.shared.keys = keys;
        self
    }

    /// Sends every log line to `sink` instead of standard error.
    pub fn with_log_sink(mut self, sink: BrokerLog) -> PgBroker {
        self.shared.log = sink;
        self
    }

    /// Test-only defeat: forward a cancel for any live key, whoever asks.
    #[cfg(test)]
    pub(crate) fn defeat_cancel_owner(mut self) -> PgBroker {
        self.shared.defeat_cancel_owner = true;
        self
    }

    /// Test-only defeat: make each connection's end call on the async
    /// worker, as before the end moved to the blocking pool.
    #[cfg(test)]
    pub(crate) fn defeat_end_off_worker(mut self) -> PgBroker {
        self.shared.defeat_end_off_worker = true;
        self
    }

    /// Test-only defeat: close a held connection on its first
    /// reauthorization that does not pass, as before retries inside the
    /// window.
    #[cfg(test)]
    pub(crate) fn defeat_close_on_first_miss(mut self) -> PgBroker {
        self.shared.relay_defeat.close_on_first_miss = true;
        self
    }

    /// Test-only defeat: await each reauthorization inside the relay loop,
    /// so no byte moves while it is in flight.
    #[cfg(test)]
    pub(crate) fn defeat_reauthorize_inline(mut self) -> PgBroker {
        self.shared.relay_defeat.reauthorize_inline = true;
        self
    }

    /// Test-only defeat: count the first poll from when the relay starts, so
    /// a slow setup puts it past the window's end.
    #[cfg(test)]
    pub(crate) fn defeat_first_poll_from_relay_start(mut self) -> PgBroker {
        self.shared.relay_defeat.first_poll_from_relay_start = true;
        self
    }

    /// Test-only defeat: refuse a new connection on its first
    /// `StaleLiveness` answer, as before it was asked again.
    #[cfg(feature = "test-defeat-connect-retry")]
    pub fn defeat_connect_retry(mut self) -> PgBroker {
        self.shared.defeat_connect_retry = true;
        self
    }

    /// This instance's cancel keys.
    pub fn cancel_keys(&self) -> Arc<CancelKeys> {
        Arc::clone(&self.shared.keys)
    }

    pub fn socket_path(&self) -> PathBuf {
        self.shared.cfg.socket_path()
    }

    /// Serves connections until the task is dropped or a fatal accept error,
    /// which it returns. A transient accept error (EMFILE, ENFILE, ENOBUFS,
    /// ENOMEM, ECONNABORTED, ECONNRESET, EPROTO, EPERM or EINTR,
    /// [`crate::accept::transient`]) does not end it: it logs at most one line
    /// a second, waits 10 ms doubling to at most 1 s, and accepts again, while
    /// accepted connections keep being served.
    pub async fn run(self) -> io::Result<()> {
        let PgBroker {
            listener,
            shared,
            _unlink,
            _push,
        } = self;
        let shared = Arc::new(shared);
        let mut retry = AcceptRetry::default();
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    retry.accepted();
                    tokio::spawn(serve(stream, Arc::clone(&shared)));
                }
                Err(e) => retry.failed(e, &*shared.log).await?,
            }
        }
    }
}

/// Removes the endpoint's socket file.
struct Unlink(PathBuf);

/// Removes `path` only when it is a socket (not a symlink or any other file)
/// whose connect is refused, so no live broker listens on it. A killed broker
/// leaves its endpoint behind, and a restarted one must reuse the path.
/// Anything else stays, and the bind then refuses it.
pub fn remove_dead_socket(path: &std::path::Path) {
    use std::os::unix::fs::FileTypeExt;
    let Ok(m) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !m.file_type().is_socket() {
        return;
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            let _ = std::fs::remove_file(path);
        }
        _ => {}
    }
}

impl Drop for Unlink {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Why a connection was refused before relaying. The text goes to the
/// workload. It never holds the password or a parameter value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub sqlstate: &'static str,
    pub message: String,
}

fn refused(sqlstate: &'static str, message: impl Into<String>) -> Refused {
    Refused {
        sqlstate,
        message: message.into(),
    }
}

/// A Postgres `ErrorResponse` with severity `FATAL`.
pub fn error_response(r: &Refused) -> Vec<u8> {
    let mut body = Vec::new();
    for (tag, value) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', r.sqlstate),
        (b'M', r.message.as_str()),
    ] {
        body.push(tag);
        body.extend(value.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    body.push(0);
    let mut out = vec![b'E'];
    out.extend(((body.len() + 4) as u32).to_be_bytes());
    out.extend(body);
    out
}

const AUTHENTICATION_OK: &[u8] = b"R\0\0\0\x08\0\0\0\0";

/// The workload's startup packet, checked.
#[derive(Debug, PartialEq, Eq)]
pub struct Startup {
    /// Parameters to pass on, beyond `user` and `database`.
    pub passthrough: Vec<(String, String)>,
}

/// Parses the body of a protocol 3.0 startup packet after its version, and
/// checks it against the broker's role and database.
pub fn check_startup(params: &[u8], cfg: &PgBrokerConfig) -> Result<Startup, Refused> {
    let bad = || refused("08P01", "invalid startup packet");
    let Some(rest) = params.strip_suffix(&[0]) else {
        return Err(bad());
    };
    let mut fields = Vec::new();
    if !rest.is_empty() {
        let rest = rest.strip_suffix(&[0]).ok_or_else(bad)?;
        for f in rest.split(|b| *b == 0) {
            fields.push(std::str::from_utf8(f).map_err(|_| bad())?.to_string());
        }
    }
    if fields.len() % 2 != 0 {
        return Err(bad());
    }
    let mut seen = BTreeSet::new();
    let (mut user, mut database) = (None, None);
    let mut passthrough = Vec::new();
    for kv in fields.chunks(2) {
        let (k, v) = (&kv[0], &kv[1]);
        if k.is_empty() || !seen.insert(k.to_ascii_lowercase()) {
            return Err(bad());
        }
        match k.as_str() {
            "user" => user = Some(v.clone()),
            "database" => database = Some(v.clone()),
            "replication" => {
                return Err(refused(
                    "28000",
                    "ccsd broker: replication connections are refused",
                ))
            }
            _ if PASSTHROUGH_PARAMS.contains(&k.to_ascii_lowercase().as_str()) => {
                passthrough.push((k.clone(), v.clone()))
            }
            _ => {
                return Err(refused(
                    "28000",
                    format!("ccsd broker: startup parameter {k:?} is refused"),
                ))
            }
        }
    }
    let Some(user) = user else {
        return Err(refused("28000", "ccsd broker: no role named"));
    };
    let database = database.filter(|d| !d.is_empty()).unwrap_or(user.clone());
    if user != cfg.role {
        return Err(refused(
            "28000",
            "ccsd broker: this endpoint serves another role",
        ));
    }
    if database != cfg.database {
        return Err(refused(
            "28000",
            "ccsd broker: this endpoint serves another database",
        ));
    }
    Ok(Startup { passthrough })
}

async fn read_exact_by(
    s: &mut UnixStream,
    out: &mut [u8],
    deadline: Instant,
) -> Result<(), Refused> {
    match timeout_at(deadline, s.read_exact(out)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(_)) => Err(refused("08006", "connection closed during startup")),
        Err(_) => Err(refused("08006", "no startup packet in time")),
    }
}

/// The first packet of a workload connection, checked.
enum First {
    Startup(Startup),
    /// A `CancelRequest`: the process ID and secret the workload presents.
    Cancel(i32, i32),
}

/// Reads the startup packet, or a cancel request.
async fn read_startup(
    s: &mut UnixStream,
    cfg: &PgBrokerConfig,
    deadline: Instant,
) -> Result<First, Refused> {
    let mut negotiations = 0;
    loop {
        let mut len = [0u8; 4];
        read_exact_by(s, &mut len, deadline).await?;
        let len = u32::from_be_bytes(len) as usize;
        if !(8..=MAX_STARTUP).contains(&len) {
            return Err(refused("08P01", "invalid startup packet length"));
        }
        let mut body = vec![0u8; len - 4];
        read_exact_by(s, &mut body, deadline).await?;
        let code = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
        match code {
            SSL_REQUEST | GSSENC_REQUEST if body.len() == 4 => {
                negotiations += 1;
                if negotiations > MAX_NEGOTIATIONS {
                    return Err(refused("08P01", "too many negotiation requests"));
                }
                // The endpoint is a local socket: no TLS or GSS here.
                if timeout_at(deadline, s.write_all(b"N")).await.is_err() {
                    return Err(refused("08006", "write timed out"));
                }
            }
            CANCEL_REQUEST if body.len() == CANCEL_BODY => {
                let pid = i32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                let secret = i32::from_be_bytes([body[8], body[9], body[10], body[11]]);
                return Ok(First::Cancel(pid, secret));
            }
            CANCEL_REQUEST => return Err(refused("08P01", "invalid cancel request")),
            PROTOCOL_3_0 => return check_startup(&body[4..], cfg).map(First::Startup),
            _ => return Err(refused("08P01", "unsupported frontend protocol")),
        }
    }
}

fn protocol_err(_: io::Error) -> Refused {
    refused("08P01", "ccsd broker: upstream protocol error")
}

fn auth_failed() -> Refused {
    refused("28000", "ccsd broker: upstream authentication failed")
}

/// Runs the upstream startup and SCRAM-SHA-256 exchange. Returns the bytes
/// the upstream sent after its `AuthenticationOk`. The grant's secret is
/// dropped, and zeroized, as soon as the codec has its copy.
async fn authenticate(
    up: &mut Box<dyn UpStream>,
    cfg: &PgBrokerConfig,
    startup: &Startup,
    grant: DbGrant,
    tls: Option<&TlsBinding>,
    deadline: Instant,
) -> Result<BytesMut, Refused> {
    let login: String = if cfg.login_from_secret {
        crate::pg_rotation::split_login(grant.secret.expose())
            .map(|(l, _)| l.to_string())
            .ok_or_else(auth_failed)?
    } else {
        cfg.role.clone()
    };
    let mut params: Vec<(&str, &str)> = vec![
        ("user", login.as_str()),
        ("database", cfg.database.as_str()),
    ];
    params.extend(
        startup
            .passthrough
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
    );
    let mut out = BytesMut::new();
    frontend::startup_message(params, &mut out).map_err(protocol_err)?;
    send(up, &out, deadline).await?;

    let mut secret = Some(grant.secret);
    let mut scram: Option<ScramSha256> = None;
    let mut verified = false;
    let mut buf = BytesMut::with_capacity(4096);
    loop {
        let msg = loop {
            if let Some(m) = Message::parse(&mut buf).map_err(protocol_err)? {
                break m;
            }
            if buf.len() >= MAX_AUTH_BUFFER {
                return Err(refused("08P01", "ccsd broker: upstream message too large"));
            }
            let mut chunk = [0u8; 4096];
            let n = match timeout_at(deadline, up.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return Err(auth_failed()),
                Err(_) => return Err(refused("08006", "ccsd broker: upstream timed out")),
                Ok(Ok(n)) => n,
            };
            buf.put_slice(&chunk[..n]);
        };
        match msg {
            Message::AuthenticationOk if verified => return Ok(buf),
            // A server that skips SCRAM never proved it knows the password.
            Message::AuthenticationOk => return Err(auth_failed()),
            Message::AuthenticationSasl(body) if scram.is_none() => {
                let offered: Vec<&str> = body.mechanisms().collect().map_err(protocol_err)?;
                let (mechanism, binding) = choose_mechanism(&offered, tls)?;
                let Some(s) = secret.take() else {
                    return Err(auth_failed());
                };
                let password = if cfg.login_from_secret {
                    crate::pg_rotation::split_login(s.expose())
                        .map(|(_, p)| p)
                        .ok_or_else(auth_failed)?
                } else {
                    s.expose()
                };
                let client = ScramSha256::new(password, binding);
                drop(s);
                out.clear();
                frontend::sasl_initial_response(mechanism, client.message(), &mut out)
                    .map_err(protocol_err)?;
                send(up, &out, deadline).await?;
                scram = Some(client);
            }
            Message::AuthenticationSaslContinue(body) => {
                let client = scram.as_mut().ok_or_else(auth_failed)?;
                client.update(body.data()).map_err(|_| auth_failed())?;
                out.clear();
                frontend::sasl_response(client.message(), &mut out).map_err(protocol_err)?;
                send(up, &out, deadline).await?;
            }
            Message::AuthenticationSaslFinal(body) => {
                let mut client = scram.take().ok_or_else(auth_failed)?;
                client.finish(body.data()).map_err(|_| auth_failed())?;
                drop(client);
                verified = true;
            }
            // Cleartext would hand the password to whoever answers; MD5 a
            // replayable hash. Every other method is unsupported.
            _ => return Err(auth_failed()),
        }
    }
}

/// The SASL mechanism and channel binding for the server's offer. Plaintext
/// (loopback only) never binds. Over TLS the broker binds whenever the
/// server offers SCRAM-SHA-256-PLUS; otherwise it says it supports binding
/// (`y`), so a server that offered PLUS and had it stripped refuses, or it
/// refuses the server itself under [`ChannelBindingMode::Require`].
pub(crate) fn choose_mechanism(
    offered: &[&str],
    tls: Option<&TlsBinding>,
) -> Result<(&'static str, ChannelBinding), Refused> {
    let Some(tls) = tls else {
        return if offered.contains(&SCRAM_SHA_256) {
            Ok((SCRAM_SHA_256, ChannelBinding::unsupported()))
        } else {
            Err(auth_failed())
        };
    };
    if offered.contains(&SCRAM_SHA_256_PLUS) {
        return match &tls.end_point {
            Some(h) => Ok((
                SCRAM_SHA_256_PLUS,
                ChannelBinding::tls_server_end_point(h.clone()),
            )),
            None => Err(refused(
                "28000",
                "ccsd broker: the upstream certificate's signature algorithm allows no channel binding",
            )),
        };
    }
    if tls.mode == ChannelBindingMode::Require {
        return Err(refused(
            "28000",
            "ccsd broker: the upstream offered no channel binding (SCRAM-SHA-256-PLUS)",
        ));
    }
    if offered.contains(&SCRAM_SHA_256) {
        Ok((SCRAM_SHA_256, ChannelBinding::unrequested()))
    } else {
        Err(auth_failed())
    }
}

async fn send(up: &mut Box<dyn UpStream>, bytes: &[u8], deadline: Instant) -> Result<(), Refused> {
    match timeout_at(deadline, up.write_all(bytes)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(auth_failed()),
    }
}

/// Reads the upstream's messages after `AuthenticationOk` up to its first
/// `ReadyForQuery` or `ErrorResponse`, starting with the `rest` bytes already
/// read. Returns the bytes for the workload, with the secret of a 12-byte
/// `BackendKeyData` replaced by one `register` mints, and the guard that
/// removes that key when the connection ends.
async fn startup_messages(
    up: &mut Box<dyn UpStream>,
    mut buf: BytesMut,
    deadline: Instant,
    register: impl Fn(i32, i32) -> Option<KeyGuard>,
) -> Result<(Vec<u8>, Option<KeyGuard>), Refused> {
    let mut out = Vec::with_capacity(buf.len());
    let mut guard = None;
    loop {
        // Every whole message in the buffer.
        while buf.len() >= 5 {
            let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
            if !(4..=MAX_AUTH_BUFFER).contains(&len) {
                return Err(refused("08P01", "ccsd broker: upstream protocol error"));
            }
            if buf.len() < len + 1 {
                break;
            }
            let msg = buf.split_to(len + 1);
            match msg[0] {
                b'K' if len == 12 && guard.is_none() => {
                    let pid = i32::from_be_bytes([msg[5], msg[6], msg[7], msg[8]]);
                    let secret = i32::from_be_bytes([msg[9], msg[10], msg[11], msg[12]]);
                    let g = register(pid, secret)
                        .ok_or_else(|| refused("08006", "ccsd broker: no cancel key"))?;
                    out.extend_from_slice(&msg[..9]);
                    out.extend_from_slice(&g.key.1.to_be_bytes());
                    guard = Some(g);
                }
                // Another key shape (a later protocol) or a second key: the
                // workload never gets an upstream secret, so it gets none.
                b'K' => {}
                b'Z' | b'E' => {
                    out.extend_from_slice(&msg);
                    out.extend_from_slice(&buf);
                    return Ok((out, guard));
                }
                _ => out.extend_from_slice(&msg),
            }
            if out.len() > MAX_AUTH_BUFFER {
                return Err(refused("08P01", "ccsd broker: upstream message too large"));
            }
        }
        let mut chunk = [0u8; 4096];
        match timeout_at(deadline, up.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return Err(refused("08006", "ccsd broker: upstream closed")),
            Err(_) => return Err(refused("08006", "ccsd broker: upstream timed out")),
            Ok(Ok(n)) => buf.put_slice(&chunk[..n]),
        }
    }
}

/// Forwards a workload's `CancelRequest` with the upstream's real key, only
/// for a live connection the requester owns. Nothing is ever sent back: a
/// refused cancel and a forwarded one look the same to the workload, as they
/// do in Postgres.
async fn forward_cancel(shared: &Shared, requester: Owner, key: (i32, i32), deadline: Instant) {
    let Some((target, pid)) = shared.keys.target_for(key, requester, shared.any_owner()) else {
        return;
    };
    let Ok((mut up, _)) = open_upstream(target.upstream, target.tls.as_ref(), deadline).await
    else {
        return;
    };
    let mut out = BytesMut::new();
    frontend::cancel_request(pid, target.secret, &mut out);
    let _ = timeout_at(deadline, up.write_all(&out)).await;
    // Postgres closes the connection once it has the request.
    let _ = timeout_at(deadline, up.read(&mut [0u8; 1])).await;
}

/// Ends the core request when the connection ends, however it ends.
///
/// The end call blocks for up to the core call timeout, so it runs on the
/// blocking pool, never on an async worker: a slow core must not stall the
/// other connections this runtime serves. Outside a runtime it runs inline.
struct EndGuard {
    call: Option<EndCall>,
    /// Test-only defeat: make the end call on the async worker.
    #[cfg(test)]
    on_worker: bool,
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        let Some(call) = self.call.take() else {
            return;
        };
        #[cfg(test)]
        if self.on_worker {
            drop(call);
            return;
        }
        match tokio::runtime::Handle::try_current() {
            // A runtime that is shutting down discards the task unrun, which
            // drops the closure and so still sends the end, inline.
            Ok(h) => drop(h.spawn_blocking(move || drop(call))),
            Err(_) => drop(call),
        }
    }
}

/// One `end` call to core. Dropping it sends it, so it is sent exactly once,
/// whether the blocking pool runs it or discards it unrun.
struct EndCall {
    authority: Arc<dyn Authority>,
    hash: [u8; 32],
}

impl Drop for EndCall {
    fn drop(&mut self) {
        self.authority.end(self.hash);
    }
}

async fn serve(mut client: UnixStream, shared: Arc<Shared>) {
    let cfg = &shared.cfg;
    let authority = &shared.authority;
    let deadline = Instant::now() + cfg.handshake_timeout;
    let Ok(cred) = client.peer_cred() else {
        return;
    };
    let owner = Owner {
        instance: shared.instance,
        uid: cred.uid(),
    };
    let startup = match read_startup(&mut client, cfg, deadline).await {
        Ok(First::Startup(s)) => s,
        Ok(First::Cancel(pid, secret)) => {
            forward_cancel(&shared, owner, (pid, secret), deadline).await;
            return;
        }
        Err(r) => {
            let _ = timeout_at(deadline, client.write_all(&error_response(&r))).await;
            return;
        }
    };
    let (hash, registration, asked, decided) = match authorize(&shared, cred.uid(), deadline).await
    {
        Some(v) => v,
        None => return,
    };
    let grant = match decided {
        Ok(g) => g,
        Err(r) => {
            let msg = refused(
                "28000",
                format!(
                    "ccsd broker: connection not authorized (refusal {})",
                    r.code()
                ),
            );
            let _ = timeout_at(deadline, client.write_all(&error_response(&msg))).await;
            return;
        }
    };
    let _end = EndGuard {
        call: Some(EndCall {
            authority: Arc::clone(authority),
            hash,
        }),
        #[cfg(test)]
        on_worker: shared.defeat_end_off_worker,
    };
    let (mut up, binding) =
        match open_upstream(cfg.upstream, cfg.upstream_tls.as_ref(), deadline).await {
            Ok(v) => v,
            Err(r) => {
                drop(grant);
                let _ = timeout_at(deadline, client.write_all(&error_response(&r))).await;
                return;
            }
        };
    let window = Window::of(&grant.auth, asked);
    let rest = match authenticate(&mut up, cfg, &startup, grant, binding.as_ref(), deadline).await {
        Ok(rest) => rest,
        Err(r) => {
            let _ = timeout_at(deadline, client.write_all(&error_response(&r))).await;
            return;
        }
    };
    // The connection's cancel key is recorded before the workload can see
    // it, and removed when this function returns.
    let register = |pid: i32, secret: i32| {
        let minted = shared.keys.register(
            pid,
            CancelTarget {
                owner,
                upstream: cfg.upstream,
                tls: cfg.upstream_tls.clone(),
                secret,
            },
        )?;
        Some(KeyGuard {
            keys: Arc::clone(&shared.keys),
            key: (pid, minted),
        })
    };
    let (startup_bytes, _key) = match startup_messages(&mut up, rest, deadline, register).await {
        Ok(v) => v,
        Err(r) => {
            let _ = timeout_at(deadline, client.write_all(&error_response(&r))).await;
            return;
        }
    };
    let mut first = AUTHENTICATION_OK.to_vec();
    first.extend_from_slice(&startup_bytes);
    if timeout_at(deadline, client.write_all(&first))
        .await
        .is_err()
    {
        return;
    }
    let mut framing = Framing::default();
    framing.feed(&first);
    relay(
        client,
        up,
        Relay {
            authority: Arc::clone(authority),
            hash,
            revoked: Arc::clone(&registration.revoked),
            window,
            framing,
            log: Arc::clone(&shared.log),
            #[cfg(test)]
            defeat: shared.relay_defeat,
        },
    )
    .await;
}

/// Asks core to authorize one new workload connection of `uid`. Returns the
/// connection's hash, when the deciding call was asked, and core's answer, or
/// `None` when there is no connection ID or the call was lost.
///
/// Core compares the observation this broker sends with its clock after the
/// call got the state lock. A call that waited longer than the liveness bound
/// is answered `StaleLiveness`, whatever the session's state, so the broker
/// asks again ([`late`]). Each try has its own connection ID and core runs
/// every check on it again against current state: a session that was denied,
/// expired or replaced meanwhile gets that refusal, which is final. No bound
/// is widened. There are at most [`CONNECT_LATE_RETRIES`] more tries, and none
/// starts at or after `deadline`.
async fn authorize(
    shared: &Arc<Shared>,
    uid: u32,
    deadline: Instant,
) -> Option<([u8; 32], Registration, Instant, Result<DbGrant, Declined>)> {
    let mut retries = 0;
    loop {
        let mut connection_id = [0u8; 16];
        getrandom::fill(&mut connection_id).ok()?;
        let s2 = Arc::clone(shared);
        let asked = Instant::now();
        let (hash, reg, decided) = tokio::task::spawn_blocking(move || {
            let c2 = &s2.cfg;
            let destination = c2.destination();
            let c = DbConnect {
                path: &c2.path,
                destination: &destination,
                database: &c2.database,
                role: &c2.role,
                scopes: c2.scopes.clone(),
                client_uid: uid,
                connection_id,
            };
            let hash = db_connect_hash(&c);
            // Before core can know the connection, so a push cannot miss it.
            let reg = s2.revokes.register(hash);
            (hash, reg, s2.authority.connect(c))
        })
        .await
        .ok()?;
        #[cfg(feature = "test-defeat-connect-retry")]
        if shared.defeat_connect_retry {
            return Some((hash, reg, asked, decided));
        }
        match decided {
            Err(why)
                if late(why)
                    && retries < CONNECT_LATE_RETRIES
                    && Instant::now() + REAUTH_RETRY < deadline =>
            {
                retries += 1;
                (shared.log)(format_args!(
                    "new connection {}: authorization {why}, call took {} ms; asking again ({retries} of {CONNECT_LATE_RETRIES})",
                    short(&hash),
                    asked.elapsed().as_millis(),
                ));
                tokio::time::sleep(REAUTH_RETRY).await;
            }
            decided => return Some((hash, reg, asked, decided)),
        }
    }
}

/// Whether core refused only because the observation reached it late.
fn late(d: Declined) -> bool {
    d == Declined::Refused(crate::runtime::Refusal::StaleLiveness.code())
}

/// The most times a new connection is asked again after a late answer. It
/// bounds the audit records one connection can cause when every observation
/// is late, as with a broker clock ahead of core's.
pub const CONNECT_LATE_RETRIES: u32 = 3;

/// How long after a transient miss the broker asks core again, while the
/// current authorization window lasts.
const REAUTH_RETRY: Duration = Duration::from_millis(250);
/// How long a cut connection's workload bytes are still read and dropped
/// after the broker's `ErrorResponse`, so a query the workload sent is never
/// left unread when the socket closes. Closing with unread data is what the
/// workload sees as a connection reset.
const CUT_DRAIN: Duration = Duration::from_secs(2);

/// The current authorization window of one relayed connection, on the
/// broker's monotonic clock. Core's `expires_at - authorized_at` is the
/// window's length, counted from when the broker asked, which is no later
/// than when core decided, so the broker's window never ends after core's
/// by more than core's whole-second rounding.
#[derive(Debug, Clone, Copy)]
struct Window {
    ends: Instant,
    /// When the broker asked for the grant that opened this window.
    asked: Instant,
}

impl Window {
    fn of(auth: &ProxyAuthorization, asked: Instant) -> Window {
        let secs = auth.expires_at.saturating_sub(auth.authorized_at);
        Window {
            ends: asked + Duration::from_secs(secs),
            asked,
        }
    }
}

/// The backstop poll interval: half the grant's window, so a poll is asked
/// and answered inside the window it renews.
fn poll_every(w: &Window) -> Duration {
    (w.ends - w.asked).div_f64(2.0).max(REAUTH_RETRY)
}

/// Whether a reauthorization that did not pass may be tried again inside the
/// current window: core was unavailable (the call timed out, failed to
/// connect, or its task was lost; or core's own journal was unavailable), or
/// the liveness the broker observed reached core late. Every other refusal
/// (`Denied`, `Expired`, `StaleEpoch`, `IncarnationMismatch`,
/// `UnknownSession`, `Replay` and the rest) is definitive and closes the
/// connection at once (ADR 0013, step 5).
fn transient(d: Declined) -> bool {
    use crate::runtime::Refusal;
    match d {
        Declined::Unavailable(_) => true,
        Declined::Refused(c) => {
            c == Refusal::StaleLiveness.code()
                || c == Refusal::Unavailable.code()
                || c == Refusal::JournalFault.code()
        }
    }
}

/// Where the upstream-to-workload byte stream is in Postgres's message
/// framing (a type byte, a 4-byte length that counts itself, then the
/// body), so a cut can add its `ErrorResponse` only between two messages.
#[derive(Debug, Default)]
struct Framing {
    header: [u8; 5],
    have: usize,
    left: usize,
}

impl Framing {
    fn feed(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.left > 0 {
                let n = self.left.min(bytes.len());
                self.left -= n;
                bytes = &bytes[n..];
                continue;
            }
            let n = (5 - self.have).min(bytes.len());
            self.header[self.have..self.have + n].copy_from_slice(&bytes[..n]);
            self.have += n;
            bytes = &bytes[n..];
            if self.have == 5 {
                let h = &self.header;
                let len = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
                self.left = len.saturating_sub(4);
                self.have = 0;
            }
        }
    }

    fn between_messages(&self) -> bool {
        self.have == 0 && self.left == 0
    }
}

/// What a relayed connection needs besides its two sockets.
struct Relay {
    authority: Arc<dyn Authority>,
    hash: [u8; 32],
    /// Set by core's push channel: close this connection now.
    revoked: Arc<Revoked>,
    window: Window,
    framing: Framing,
    log: BrokerLog,
    #[cfg(test)]
    defeat: RelayDefeat,
}

/// Why the broker cut a relayed connection.
struct Cut {
    sqlstate: &'static str,
    message: String,
}

/// One reauthorization call to core, run on the blocking pool.
type Call = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ProxyAuthorization, Declined>> + Send>,
>;

/// The answer of the reauthorization in flight, or never when none is.
async fn answer(call: &mut Option<Call>) -> Result<ProxyAuthorization, Declined> {
    match call {
        Some(c) => c.as_mut().await,
        None => std::future::pending().await,
    }
}

/// Copies both ways until either side closes, the authorization window ends
/// without a successful reauthorization, or core refuses one for good.
///
/// Bytes keep moving both ways while a reauthorization is in flight: the
/// call runs on the blocking pool, and its answer is one more event of the
/// loop. A transient miss ([`transient`]) is tried again every
/// [`REAUTH_RETRY`] until the window ends. No byte moves past the window's
/// end (`expires_at`: the broker must not send). One call then decides: the
/// one still in flight, or one asked at once when none is (this process was
/// itself stalled past a tick). A grant resumes the relay with a new window,
/// and anything else closes it. The wait is bounded by the authority's own
/// call timeout. A cut sends the workload a
/// `FATAL` `ErrorResponse` that names the reason when the upstream stream is
/// between two messages, then reads and drops what the workload still sends
/// for up to [`CUT_DRAIN`], so the workload never sees a bare reset.
async fn relay(mut client: UnixStream, up: Box<dyn UpStream>, r: Relay) {
    let Relay {
        authority,
        hash,
        revoked,
        mut window,
        mut framing,
        log,
        #[cfg(test)]
        defeat,
    } = r;
    #[cfg(test)]
    let transient = |d| transient(d) && !defeat.close_on_first_miss;
    // The backstop poll: every half of the grant's window.
    let mut every = poll_every(&window);
    let (mut client_read, mut client_write) = client.split();
    let (mut up_read, mut up_write) = tokio::io::split(up);
    // True while a chunk is being written to the workload, so a cut in the
    // middle of a write knows the framing is unknown.
    let mut writing = false;
    let cut = {
        let to_up = async {
            let _ = tokio::io::copy(&mut client_read, &mut up_write).await;
            let _ = up_write.shutdown().await;
        };
        let to_client = async {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                let n = match up_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                writing = true;
                if client_write.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                framing.feed(&buf[..n]);
                writing = false;
            }
            let _ = client_write.shutdown().await;
        };
        let copy = async { tokio::join!(to_up, to_client) };
        tokio::pin!(copy);
        let ends = tokio::time::sleep_until(window.ends);
        tokio::pin!(ends);
        // Counted from when the broker asked, as the window is and as every
        // later poll is. A slow setup then leaves the poll, and the retries
        // of a miss, inside the window. A time already past polls at once.
        let mut next_at = window.asked + every;
        #[cfg(test)]
        if defeat.first_poll_from_relay_start {
            next_at = Instant::now() + every;
        }
        let mut call: Option<Call> = None;
        let mut asked = Instant::now();
        let mut last_ok = Instant::now();
        let mut misses = 0u32;
        let mut last_miss: Option<Declined> = None;
        // Set when the window ended with a call in flight: no byte moves
        // until that call answers.
        let mut paused = false;
        let window_over = |why: String| {
            Cut {
            sqlstate: "08006",
            message: format!(
                "ccsd broker: access ended: no reauthorization within the authorization window ({why})"
            ),
        }
        };
        loop {
            tokio::select! {
                _ = &mut copy, if !paused => break None,
                // Core pushed the end of this connection (ADR 0013 step 5):
                // close now, whatever the window says and whatever a
                // reauthorization in flight answers.
                _ = revoked.wake.notified() => {
                    let code = revoked.code().unwrap_or(0);
                    log(format_args!(
                        "held connection {} cut: core pushed its end (refusal {code}), {} ms since the last successful reauthorization",
                        short(&hash),
                        last_ok.elapsed().as_millis(),
                    ));
                    crate::bound_timing::record("broker-window", "pushed", window.asked.into_std(), false);
                    break Some(Cut {
                        sqlstate: "57P01",
                        message: format!(
                            "ccsd broker: access ended: core revoked the connection (refusal {code})"
                        ),
                    });
                }
                _ = &mut ends, if !paused => {
                    // No byte moves past the window's end. One call decides:
                    // the one in flight, or one asked now, as when this
                    // process itself was stalled past a tick.
                    paused = true;
                    if call.is_none() {
                        next_at = Instant::now();
                    }
                    log(format_args!(
                        "held connection {}: the authorization window ended ({misses} misses, {} ms since the last successful one, a call {}); relaying nothing until core answers",
                        short(&hash),
                        last_ok.elapsed().as_millis(),
                        if call.is_some() { "in flight" } else { "asked now" },
                    ));
                }
                _ = tokio::time::sleep_until(next_at), if call.is_none() => {
                    let a = Arc::clone(&authority);
                    asked = Instant::now();
                    let h = tokio::task::spawn_blocking(move || a.reauthorize(hash));
                    let c: Call = Box::pin(async move {
                        h.await.unwrap_or(Err(Declined::Unavailable(CallPhase::Task)))
                    });
                    call = Some(c);
                    #[cfg(test)]
                    if defeat.reauthorize_inline {
                        let out = answer(&mut call).await;
                        call = Some(Box::pin(std::future::ready(out)));
                    }
                }
                out = answer(&mut call) => {
                    call = None;
                    let took = asked.elapsed();
                    match out {
                        Ok(auth) => {
                            if paused {
                                log(format_args!(
                                    "held connection {}: reauthorized {} ms after the window ended; relaying again",
                                    short(&hash),
                                    window.ends.elapsed().as_millis(),
                                ));
                            }
                            paused = false;
                            // How much of the window the next grant used.
                            crate::bound_timing::record("broker-window", "grant", window.asked.into_std(), true);
                            window = Window::of(&auth, asked);
                            every = poll_every(&window);
                            ends.as_mut().reset(window.ends);
                            last_ok = Instant::now();
                            next_at = asked + every;
                            misses = 0;
                            last_miss = None;
                        }
                        Err(why) if paused && transient(why) => {
                            let last = match last_miss {
                                Some(d) => format!("{d}"),
                                None => "none".to_string(),
                            };
                            log(format_args!(
                                "held connection {} cut: the authorization window ended and the deciding reauthorization answered {why}, call took {} ms, {} ms since the last successful one ({misses} misses inside the window, last: {last})",
                                short(&hash),
                                took.as_millis(),
                                last_ok.elapsed().as_millis(),
                            ));
                            crate::bound_timing::record("broker-window", "cut", window.asked.into_std(), false);
                            break Some(window_over(format!("{why}")));
                        }
                        Err(why) if transient(why) => {
                            misses += 1;
                            last_miss = Some(why);
                            next_at = Instant::now() + REAUTH_RETRY;
                            log(format_args!(
                                "held connection {}: reauthorization {why}, call took {} ms, {} ms since the last successful one; retrying inside the window",
                                short(&hash),
                                took.as_millis(),
                                last_ok.elapsed().as_millis(),
                            ));
                        }
                        Err(why) => {
                            log(format_args!(
                                "held connection {} cut: reauthorization {why}, call took {} ms, {} ms since the last successful one",
                                short(&hash),
                                took.as_millis(),
                                last_ok.elapsed().as_millis(),
                            ));
                            break Some(Cut {
                                sqlstate: "57P01",
                                message: format!(
                                    "ccsd broker: access ended: core refused the reauthorization (refusal {})",
                                    why.code()
                                ),
                            });
                        }
                    }
                }
            }
        }
    };
    let Some(cut) = cut else {
        return;
    };
    if !writing && framing.between_messages() {
        let r = refused(cut.sqlstate, cut.message);
        let _ = tokio::time::timeout(CUT_DRAIN, client_write.write_all(&error_response(&r))).await;
    }
    let _ = client_write.shutdown().await;
    drop(up_read);
    drop(up_write);
    let drained = Instant::now() + CUT_DRAIN;
    let mut sink = [0u8; 4096];
    while let Ok(Ok(n)) = timeout_at(drained, client_read.read(&mut sink)).await {
        if n == 0 {
            break;
        }
    }
}

/// The first bytes of a connection hash, enough to tell connections apart in
/// a log.
pub(crate) fn short(hash: &[u8; 32]) -> String {
    hash[..4].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[path = "pg_broker_tests.rs"]
mod pg_broker_tests;
