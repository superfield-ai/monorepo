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
//!    journals the use-intent before it opens the password,
//! 4. connects to the upstream, runs SCRAM-SHA-256 through the bought
//!    `postgres-protocol` codec, requires the server's SCRAM proof, refuses
//!    cleartext, MD5 and every other method, and drops the password as soon
//!    as the exchange is done,
//! 5. reads the upstream's startup messages up to `ReadyForQuery`, records
//!    the connection's `BackendKeyData` under the workload that owns it, and
//!    hands the workload the same process ID with a secret the broker mints,
//! 6. sends the workload `AuthenticationOk` and relays bytes both ways,
//!    reauthorizing with core every half [`STREAM_REAUTH_SECS`] and closing
//!    both sides at the first refusal.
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
//! the `ccsd-pg-broker` process (`src/bin/ccsd-pg-broker.rs`), running as the
//! configured broker UID, asks core over core's socket with wire types 61 to
//! 64. Core takes the broker's identity from the socket's kernel peer UID and
//! refuses any peer that is not the configured broker UID, so only that
//! process ever receives the password. [`InProcessCore`] calls a [`Runtime`]
//! in the same process, for the library tests.
//!
//! Not implemented here: TLS to the upstream (so the upstream must be a
//! loopback address, refused otherwise).

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::message::backend::Message;
use postgres_protocol::message::frontend;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::time::{timeout_at, Instant};

use crate::runtime::{
    db_connect_hash, BrokerSecret, DbConnect, DbGrant, Liveness, ProxyAuthorization, Runtime,
    STREAM_REAUTH_SECS,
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
    /// Core could not be reached, or its reply was not the expected one.
    Unavailable,
}

impl Declined {
    /// The code the workload's error message names. `0` is an unreachable core.
    pub fn code(&self) -> u16 {
        match self {
            Declined::Refused(c) => *c,
            Declined::Unavailable => 0,
        }
    }
}

/// Who decides each connection. In production this is core over its socket
/// ([`WireCore`]); [`InProcessCore`] calls a [`Runtime`] directly.
pub trait Authority: Send + Sync + 'static {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined>;
    fn reauthorize(&self, connection_hash: [u8; 32]) -> Result<ProxyAuthorization, Declined>;
    fn end(&self, connection_hash: [u8; 32]);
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
        use std::io::{Read, Write};
        let mut s = std::os::unix::net::UnixStream::connect(&self.socket)
            .map_err(|_| Declined::Unavailable)?;
        s.set_read_timeout(Some(self.timeout))
            .and_then(|_| s.set_write_timeout(Some(self.timeout)))
            .map_err(|_| Declined::Unavailable)?;
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).map_err(|_| Declined::Unavailable)?;
        let frame = ccsd_protocol::Frame {
            request_id,
            message,
        };
        s.write_all(&frame.encode())
            .map_err(|_| Declined::Unavailable)?;
        let mut prefix = [0u8; ccsd_protocol::LENGTH_PREFIX_LEN];
        s.read_exact(&mut prefix)
            .map_err(|_| Declined::Unavailable)?;
        let len = ccsd_protocol::check_length(prefix).map_err(|_| Declined::Unavailable)?;
        let mut payload = zeroize::Zeroizing::new(vec![0u8; len]);
        s.read_exact(&mut payload)
            .map_err(|_| Declined::Unavailable)?;
        let reply =
            ccsd_protocol::Frame::decode_payload(&payload).map_err(|_| Declined::Unavailable)?;
        if reply.request_id != request_id {
            return Err(Declined::Unavailable);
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
            _ => Err(Declined::Unavailable),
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
            _ => Err(Declined::Unavailable),
        }
    }

    fn end(&self, connection_hash: [u8; 32]) {
        let _ = self.call(ccsd_protocol::Message::EndDbConnection {
            session_id: self.session_id,
            connection_hash,
        });
    }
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
    /// The Postgres server. Loopback only until upstream TLS exists.
    pub upstream: std::net::SocketAddr,
    /// The vault path of the role password.
    pub path: String,
    pub database: String,
    pub role: String,
    pub scopes: BTreeSet<String>,
    /// The longest a workload's startup plus the upstream handshake may take.
    pub handshake_timeout: Duration,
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

/// Who opened a relayed connection: the broker instance and the workload's
/// kernel UID. A cancel must come from the same owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    instance: [u8; 16],
    uid: u32,
}

/// The upstream's own cancel key for one relayed connection.
#[derive(Debug, Clone, Copy)]
struct CancelTarget {
    owner: Owner,
    upstream: std::net::SocketAddr,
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
    ) -> Option<(std::net::SocketAddr, i32, i32)> {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let t = live.get(&key)?;
        if t.owner != requester && !any_owner {
            return None;
        }
        Some((t.upstream, key.0, t.secret))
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

/// What every connection of one broker instance shares.
struct Shared {
    cfg: PgBrokerConfig,
    authority: Arc<dyn Authority>,
    keys: Arc<CancelKeys>,
    instance: [u8; 16],
    /// Test-only defeat: forward a cancel for any live key, whoever asks.
    #[cfg(test)]
    defeat_cancel_owner: bool,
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

/// A bound broker endpoint.
pub struct PgBroker {
    listener: UnixListener,
    shared: Shared,
    /// Removes the socket file when the broker, or its running task, drops.
    _unlink: Unlink,
}

impl PgBroker {
    /// Binds the endpoint. Refuses a non-loopback upstream, because no TLS to
    /// the upstream exists yet, and an existing file at the socket path.
    pub fn bind(cfg: PgBrokerConfig, authority: Arc<dyn Authority>) -> io::Result<PgBroker> {
        if !cfg.upstream.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the upstream must be a loopback address: TLS to the upstream is not implemented",
            ));
        }
        let mut instance = [0u8; 16];
        getrandom::fill(&mut instance).map_err(|e| io::Error::other(e.to_string()))?;
        let path = cfg.socket_path();
        let listener = UnixListener::bind(&path)?;
        // Any local UID may reach the socket. Core decides every connection
        // by the peer's kernel UID, and the directory is the workload's only.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
        Ok(PgBroker {
            listener,
            _unlink: Unlink(path),
            shared: Shared {
                cfg,
                authority,
                keys: CancelKeys::new(),
                instance,
                #[cfg(test)]
                defeat_cancel_owner: false,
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

    /// Test-only defeat: forward a cancel for any live key, whoever asks.
    #[cfg(test)]
    pub(crate) fn defeat_cancel_owner(mut self) -> PgBroker {
        self.shared.defeat_cancel_owner = true;
        self
    }

    /// This instance's cancel keys.
    pub fn cancel_keys(&self) -> Arc<CancelKeys> {
        Arc::clone(&self.shared.keys)
    }

    pub fn socket_path(&self) -> PathBuf {
        self.shared.cfg.socket_path()
    }

    /// Serves connections until the task is dropped or the listener fails.
    pub async fn run(self) -> io::Result<()> {
        let PgBroker {
            listener,
            shared,
            _unlink,
        } = self;
        let shared = Arc::new(shared);
        loop {
            let (stream, _) = listener.accept().await?;
            tokio::spawn(serve(stream, Arc::clone(&shared)));
        }
    }
}

/// Removes the endpoint's socket file.
struct Unlink(PathBuf);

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
    up: &mut TcpStream,
    cfg: &PgBrokerConfig,
    startup: &Startup,
    grant: DbGrant,
    deadline: Instant,
) -> Result<BytesMut, Refused> {
    let mut params: Vec<(&str, &str)> = vec![
        ("user", cfg.role.as_str()),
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
                if !offered.contains(&SCRAM_SHA_256) {
                    return Err(auth_failed());
                }
                let Some(s) = secret.take() else {
                    return Err(auth_failed());
                };
                // No channel binding over plaintext loopback.
                let client = ScramSha256::new(s.expose(), ChannelBinding::unsupported());
                drop(s);
                out.clear();
                frontend::sasl_initial_response(SCRAM_SHA_256, client.message(), &mut out)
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

async fn send(up: &mut TcpStream, bytes: &[u8], deadline: Instant) -> Result<(), Refused> {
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
    up: &mut TcpStream,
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
            if len < 4 || len > MAX_AUTH_BUFFER {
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
            Ok(Ok(0)) | Ok(Err(_)) => {
                return Err(refused("08006", "ccsd broker: upstream closed"))
            }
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
    let Some((upstream, pid, secret)) =
        shared
            .keys
            .target_for(key, requester, shared.any_owner())
    else {
        return;
    };
    let Ok(Ok(mut up)) = timeout_at(deadline, TcpStream::connect(upstream)).await else {
        return;
    };
    let mut out = BytesMut::new();
    frontend::cancel_request(pid, secret, &mut out);
    let _ = timeout_at(deadline, up.write_all(&out)).await;
    // Postgres closes the connection once it has the request.
    let _ = timeout_at(deadline, up.read(&mut [0u8; 1])).await;
}

/// Ends the core request when the connection ends, however it ends.
struct EndGuard {
    authority: Arc<dyn Authority>,
    hash: [u8; 32],
}

impl Drop for EndGuard {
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
    let mut connection_id = [0u8; 16];
    if getrandom::fill(&mut connection_id).is_err() {
        return;
    }
    let s2 = Arc::clone(&shared);
    let uid = cred.uid();
    let decided = tokio::task::spawn_blocking(move || {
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
        (hash, s2.authority.connect(c))
    })
    .await;
    let Ok((hash, decided)) = decided else {
        return;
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
        authority: Arc::clone(authority),
        hash,
    };
    let mut up = match timeout_at(deadline, TcpStream::connect(cfg.upstream)).await {
        Ok(Ok(s)) => s,
        _ => {
            drop(grant);
            let r = refused("08006", "ccsd broker: upstream unreachable");
            let _ = timeout_at(deadline, client.write_all(&error_response(&r))).await;
            return;
        }
    };
    let rest = match authenticate(&mut up, cfg, &startup, grant, deadline).await {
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
                secret,
            },
        )?;
        Some(KeyGuard {
            keys: Arc::clone(&shared.keys),
            key: (pid, minted),
        })
    };
    let (startup_bytes, _key) = match startup_messages(&mut up, rest, deadline, register).await
    {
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
    relay(client, up, Arc::clone(authority), hash).await;
}

/// Copies both ways until either side closes or core refuses a
/// reauthorization.
async fn relay(
    mut client: UnixStream,
    mut up: TcpStream,
    authority: Arc<dyn Authority>,
    hash: [u8; 32],
) {
    let every = Duration::from_millis(STREAM_REAUTH_SECS * 1000 / 2);
    let mut tick = tokio::time::interval_at(Instant::now() + every, every);
    let copy = tokio::io::copy_bidirectional(&mut client, &mut up);
    tokio::pin!(copy);
    loop {
        tokio::select! {
            _ = &mut copy => return,
            _ = tick.tick() => {
                let a = Arc::clone(&authority);
                let ok = tokio::task::spawn_blocking(move || a.reauthorize(hash).is_ok())
                    .await
                    .unwrap_or(false);
                if !ok {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "pg_broker_tests.rs"]
mod pg_broker_tests;
