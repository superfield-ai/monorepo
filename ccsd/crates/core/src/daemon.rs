//! The core's local Unix socket daemon.
//!
//! The daemon listens on one pathname socket and speaks the version 1 frame
//! protocol of `ccsd-protocol`. On every accepted connection it reads the
//! peer's kernel credentials and refuses the connection, with an
//! [`ErrorCode::Unauthorized`] frame, unless the peer's UID is in
//! [`Config::allowed_uids`]. Pathname permissions are not relied on. If the
//! credentials cannot be read, the connection is closed without a reply.
//!
//! An authorized connection carries any number of request frames in sequence.
//! Each frame must arrive in full within [`Config::frame_deadline`], measured
//! from its first byte. The daemon answers `Ping` with `Pong`. Any rejected
//! frame gets an `Error` frame and the connection is closed.
//!
//! `KeyCreate`, `KeyInspect`, `KeySign`, and `KeyDelete` act on keys owned by the peer's
//! UID, see [`crate::keys`]. A request for a key the peer does not own gets
//! `Unauthorized`. A request for a missing key gets `UnknownKey`. `KeyCreate` is refused with `Unavailable` once the peer's
//! UID holds [`crate::keys::MAX_KEYS_PER_UID`] keys.
//!
//! `SigningKeyCreate`, `SigningKeyImport`, `SigningKeyPublic` and
//! `SigningKeyDelete` act on durable code-signing keys (ADR 0040) and need a
//! runtime. A code-signing key answers `KeySignTyped` with format 2 only:
//! `KeySign` and `KeyDelete` refuse it with `RuntimeRefused` code 125.
//!
//! The control messages (`PolicyApply`, `VaultInit`, `VaultImport`, `VaultImportNew`,
//! `VaultRetire`, the `Session*` messages, `EmergencyStop`,
//! `ConfirmReconcile`, source health, `AuthorizeProxyRequest`,
//! `ReauthorizeProxyStream`, `EndProxyRequest`, `ReleaseToBroker`,
//! `SecretStore`, `SecretRelease`, `ScramVerifierRelease`,
//! `PasswordHashRelease` and the database
//! broker messages `AuthorizeDbConnection`, `ReauthorizeDbConnection` and
//! `EndDbConnection`, and the administrator's `OperatorSessionBind`) are
//! dispatched to a [`Runtime`] only when one was attached with
//! [`Daemon::with_runtime`]. Without one each gets
//! [`ErrorCode::Unavailable`]. The `ccsd` binary attaches one when it is
//! started with `--store` (`src/programs/ccsd/start.rs`), and none without. This wire is
//! a prototype (27 October 2026) and is not a supported deployment.
//!
//! `SecretRelease`, `ScramVerifierRelease` and `PasswordHashRelease` are
//! decided from the connection's kernel peer UID and typed policy (ADR 0012,
//! ADR 0013 "The server's own bootstrap", ADR 0012 "The administrator's hash
//! release"). Its refusal reason names `unknown secret` or
//! `unauthorized peer`. No log line holds a frame body, so no secret value
//! reaches the log. [`Daemon::with_log_sink`] lets a test capture every line.
//!
//! The database broker messages serve the `ccsd-pg-broker` process (ADR 0013).
//! The broker UID passed to the runtime is the connection's kernel peer UID.
//! The runtime refuses, with `RuntimeRefused` and no password, any peer that
//! is not a configured broker UID of a Postgres provider. Only a granted
//! `DbConnectionAuthorized` carries a password, and every reply frame's
//! encoded bytes are zeroized after the write. The three database broker
//! calls run on tokio's blocking pool ([`off_worker`]), never on an async
//! worker: each may wait for the runtime's state lock, and for a journal
//! fsync after it, and on the async workers they kept the daemon from reading a broker's
//! reauthorization until its liveness was past the 5-second bound (found 7
//! November 2026, feature `ccsd-broker-long-held-connection-drops`).
//!
//! [`Daemon::with_bind_hook`] tells a caller of every session core binds, by
//! `SessionBind` or `OperatorSessionBind`, after core took it. The `ccsd`
//! binary uses it to start the supervised broker of a configured workload
//! (`crate::broker_supervisor`, ADR 0013 "Broker supervision").
//!
//! [`Daemon::with_watcher`] attaches the enrolled fastenv lifecycle watcher
//! (`crate::fastenv_watch`, feature `ccsd-daemon-renews-from-fastenv`). Only
//! then does the daemon serve `WatcherSessionBind` (type 67): the peer names
//! a session its own kernel UID prepared and the incarnation it expects, and
//! the watcher reads the prepared record from fastenv itself, binds only on a
//! match and answers the type 66 `ActivationReceipt`. Nothing the caller sends
//! is evidence. A refusal is `RuntimeRefused` with [`BindFault::code`]. The
//! watcher's blocking fastenv calls run off the async workers. Without a
//! watcher the message gets [`ErrorCode::Unavailable`].
//!
//! [`Daemon::with_env_watcher`] serves `WatcherSessionBindEnv` (type 72), the
//! lower-security environment opt-in of ADR 0012 (feature
//! `ccsd-env-release-wire-message`). The watcher binds as for type 67, core
//! releases each variable under typed policy and audits it by name digest,
//! and the watcher presents the receipt and the variables to fastenv itself
//! as one type 71 `ActivationReceiptEnv`. The daemon answers `ControlOk`: the
//! values never go back to the caller. Without it the message gets
//! [`ErrorCode::Unavailable`].
//!
//! [`Daemon::with_verifier_watcher`] serves `WatcherSessionBindScramVerifier`
//! (type 75, ADR 0013 step 10, feature
//! `ccsd-watcher-bind-releases-scram-verifier-at-activation`). The watcher
//! binds as for type 67, core releases a SCRAM-SHA-256 verifier of a Postgres
//! provider's entry under a rule naming the scram-verifier delivery mode, and
//! the watcher presents it to fastenv as the one variable of a type 71
//! `ActivationReceiptEnv`. The daemon answers `ControlOk`: the verifier never
//! goes back to the caller. The principal is the connection's kernel UID.
//! Without a runtime and the watcher the message gets
//! [`ErrorCode::Unavailable`].
//!
//! Not implemented yet: per-peer connection and concurrency limits.

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::accept::AcceptRetry;
use crate::audit::Action as AuditAction;
use crate::binding::{ActivationReceipt, BindFault, BindingIntent};
use crate::keys::{KeyError, KeyStore};
use crate::runtime::{Refusal, Runtime};
use crate::typed_sign::{
    ReleaseAudit, TypedRequest, TypedSignFault, TypedSignature, TypedSigner,
    FORMAT_MELT_RELEASE_MANIFEST,
};
use ccsd_peercred::{peer_credentials, PeerCredentials};
use ccsd_protocol::{check_length, ErrorCode, Frame, Message, RequestId, LENGTH_PREFIX_LEN};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

#[path = "daemon_signing_keys.rs"]
mod signing_keys;
use signing_keys::{signing_key_call, wrong_class};

/// Default time allowed to receive one whole frame, from its first byte.
pub const DEFAULT_FRAME_DEADLINE: Duration = Duration::from_secs(5);

/// Daemon configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Path of the listening socket. Its directory should be owned by the
    /// core's UID. Binding fails if the path already exists.
    pub socket_path: PathBuf,
    /// Peer UIDs allowed to use the socket. An empty set refuses every peer.
    pub allowed_uids: BTreeSet<u32>,
    /// Time allowed to receive one whole frame. Also bounds each reply write.
    pub frame_deadline: Duration,
}

/// Where the daemon writes its log lines. The default is standard error.
pub type LogSink = Arc<dyn Fn(std::fmt::Arguments<'_>) + Send + Sync>;

/// A session core just bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundSession {
    /// The session's principal.
    pub owner_uid: u32,
    pub service_id: [u8; 16],
    pub session_id: [u8; 16],
    pub incarnation_id: [u8; 16],
}

/// Called with every session core binds over the socket.
pub type BindHook = Arc<dyn Fn(BoundSession) + Send + Sync>;

/// The enrolled lifecycle watcher's bind: reads the prepared record itself,
/// binds the session in core and issues the receipt
/// ([`crate::fastenv_watch::FastenvWatch::bind`]). It blocks on fastenv.
pub type WatcherBind =
    Arc<dyn Fn(&Runtime, &BindingIntent) -> Result<ActivationReceipt, BindFault> + Send + Sync>;

/// The enrolled watcher's bind with environment
/// ([`crate::fastenv_watch::FastenvWatch::bind_with_env`]): binds, releases
/// each `(variable, path)` and presents both to fastenv. It blocks on fastenv.
pub type WatcherBindEnv = Arc<
    dyn Fn(&Runtime, &BindingIntent, &[(String, String)]) -> Result<ActivationReceipt, BindFault>
        + Send
        + Sync,
>;

/// The enrolled watcher's bind with a SCRAM verifier
/// ([`crate::fastenv_watch::FastenvWatch::bind_with_verifier`]): binds,
/// releases a verifier of the entry `path` as the variable `variable` and
/// presents both to fastenv. Arguments: runtime, intent, variable, path. It
/// blocks on fastenv.
pub type WatcherBindVerifier = Arc<
    dyn Fn(&Runtime, &BindingIntent, &str, &str) -> Result<ActivationReceipt, BindFault>
        + Send
        + Sync,
>;

/// The watcher binds the daemon serves, each optional.
#[derive(Clone, Default)]
struct Watchers {
    bind: Option<WatcherBind>,
    bind_env: Option<WatcherBindEnv>,
    bind_verifier: Option<WatcherBindVerifier>,
}

/// A bound daemon, ready to accept connections.
pub struct Daemon {
    listener: UnixListener,
    config: Arc<Config>,
    keys: Arc<KeyStore>,
    runtime: Option<Arc<Runtime>>,
    log: LogSink,
    bind_hook: Option<BindHook>,
    watcher: Watchers,
    typed: Option<Arc<TypedSigner>>,
}

impl Daemon {
    /// Binds the listening socket. Must be called inside a Tokio runtime.
    ///
    /// The socket is bound with `ccsd_peercred::bind_private`: mode 0600 before
    /// it reaches its path, whatever the process umask, and only a dead socket
    /// already at the path is replaced (review of 11 December 2026, findings I5
    /// and I7). An operator who opens it to another UID changes its mode after
    /// the bind.
    pub fn bind(config: Config) -> io::Result<Self> {
        let std_listener = ccsd_peercred::bind_private(&config.socket_path)?;
        std_listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(std_listener)?;
        Ok(Self {
            listener,
            config: Arc::new(config),
            keys: Arc::new(KeyStore::default()),
            runtime: None,
            log: Arc::new(log),
            bind_hook: None,
            watcher: Watchers::default(),
            typed: None,
        })
    }

    /// Sends every log line to `sink` instead of standard error.
    pub fn with_log_sink(mut self, sink: LogSink) -> Self {
        self.log = sink;
        self
    }

    /// Attaches a [`Runtime`] to handle policy, custody, vault, and proxy control wire frames.
    pub fn with_runtime(mut self, runtime: Arc<Runtime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Serves `KeySignTyped` through `signer` (ADR 0018). Without it the
    /// message is answered `Unavailable`.
    pub fn with_typed_signer(mut self, signer: Arc<TypedSigner>) -> Self {
        self.typed = Some(signer);
        self
    }

    /// Loads the runtime's durable code-signing keys (ADR 0040) into the key
    /// store. Call it after [`Daemon::with_runtime`] and before
    /// [`Daemon::run`]. Without a runtime there is none.
    pub fn load_signing_keys(&self) -> Result<usize, Refusal> {
        match &self.runtime {
            Some(rt) => rt.load_signing_keys(&self.keys),
            None => Ok(0),
        }
    }

    /// Calls `hook` with every session core binds over the socket.
    pub fn with_bind_hook(mut self, hook: BindHook) -> Self {
        self.bind_hook = Some(hook);
        self
    }

    /// Serves `WatcherSessionBind` through `watcher`. Needs a runtime too.
    pub fn with_watcher(mut self, watcher: WatcherBind) -> Self {
        self.watcher.bind = Some(watcher);
        self
    }

    /// Serves `WatcherSessionBindEnv` through `watcher`. Needs a runtime too.
    pub fn with_env_watcher(mut self, watcher: WatcherBindEnv) -> Self {
        self.watcher.bind_env = Some(watcher);
        self
    }

    /// Serves `WatcherSessionBindScramVerifier` through `watcher`. Needs a
    /// runtime too.
    pub fn with_verifier_watcher(mut self, watcher: WatcherBindVerifier) -> Self {
        self.watcher.bind_verifier = Some(watcher);
        self
    }

    /// Accepts connections until a fatal accept error, which it returns. Each
    /// connection is served on its own task. A transient accept error (EMFILE,
    /// ENFILE, ENOBUFS, ENOMEM, ECONNABORTED, ECONNRESET, EPROTO, EPERM or
    /// EINTR, [`crate::accept::transient`]) does not end the loop: it logs at
    /// most one line a second, waits 10 ms doubling to at most 1 s, and accepts
    /// again, while accepted connections keep being served.
    pub async fn run(self) -> io::Result<()> {
        let mut retry = AcceptRetry::default();
        loop {
            let stream = match self.listener.accept().await {
                Ok((stream, _)) => {
                    retry.accepted();
                    stream
                }
                Err(e) => {
                    retry.failed(e, &*self.log).await?;
                    continue;
                }
            };
            let config = Arc::clone(&self.config);
            let keys = Arc::clone(&self.keys);
            let runtime = self.runtime.clone();
            let log = Arc::clone(&self.log);
            let hook = self.bind_hook.clone();
            let watcher = self.watcher.clone();
            let typed = self.typed.clone();
            tokio::spawn(serve_connection(
                stream, config, keys, runtime, log, hook, watcher, typed,
            ));
        }
    }
}

const ZERO_REQUEST_ID: RequestId = [0; 16];

/// Runs one call to core on tokio's blocking pool (the database broker calls
/// and session prepare, bind and use), so a call waiting for the runtime's
/// state lock or its group's fsync never holds an async worker: the daemon
/// keeps reading every other frame, a reauthorization among them, and a group
/// is not limited to one call per worker. A
/// call the pool lost (a panic, or a runtime shutting down) is `Unavailable`.
async fn off_worker<T: Send + 'static>(
    rt: &Arc<Runtime>,
    call: impl FnOnce(&Runtime) -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    #[cfg(test)]
    if rt.keep_alive_priority_off() {
        return call(rt);
    }
    let rt = Arc::clone(rt);
    tokio::task::spawn_blocking(move || call(&rt))
        .await
        .unwrap_or(Err(Refusal::Unavailable))
}

/// The receipt deadline gate for a signing the daemon runs outside the
/// runtime (ADR 0032). Without a runtime nothing ships, so nothing is gated.
async fn gate_signing(
    rt: Option<&Arc<Runtime>>,
    uid: u32,
    action: AuditAction,
) -> Result<(), Refusal> {
    match rt {
        Some(rt) => off_worker(rt, move |rt| rt.audit_gate_for(uid, action)).await,
        None => Ok(()),
    }
}

/// A reauthorization that takes longer than this in core is logged with its
/// phase times.
pub(crate) const SLOW_REAUTH: Duration = Duration::from_secs(1);

/// The log line for a slow `reauthorize_db_connection`, `None` when the call
/// was quicker than [`SLOW_REAUTH`]. It carries the wall-clock time in
/// milliseconds and the connection hash prefix the broker logs
/// (`pg_broker::short`), so it joins to the broker's miss and cut lines by
/// time and hash. `queue_ms` is the wait for a blocking-pool thread, `lock_ms`
/// the wait for the state lock, `checks_ms` the work under it, `sync_ms` the
/// group-commit fsync wait after it. It holds no secret.
pub(crate) fn slow_reauth_line<T>(
    hash: &[u8; 32],
    total: Duration,
    queue: Duration,
    phases: &crate::runtime::ReauthPhases,
    out: &Result<T, Refusal>,
) -> Option<String> {
    if total < SLOW_REAUTH {
        return None;
    }
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let outcome = match out {
        Ok(_) => "authorized".to_string(),
        Err(e) => format!("{e:?}"),
    };
    Some(format!(
        "slow reauthorize_db_connection [{}.{:03}] hash={} total_ms={} queue_ms={} lock_ms={} checks_ms={} sync_ms={} outcome={outcome}",
        at_ms / 1000,
        at_ms % 1000,
        crate::pg_broker::short(hash),
        total.as_millis(),
        queue.as_millis(),
        phases.lock_wait.as_millis(),
        phases.checks.as_millis(),
        phases.sync.as_millis(),
    ))
}

/// Pushes the end of each open database connection of `broker_uid` and
/// `session_id` that core would now refuse, on a connection the broker
/// subscribed with (ADR 0013 step 5). Core's own state decides, every
/// [`REVOKE_PUSH_SWEEP_MS`]: a revoke, a lease expiry, a session end and a
/// denial all show there, and no call of the broker is waited for. Each
/// connection is pushed once per subscription, so a broker that resubscribes
/// is told again of every connection still open and refused. Returns when the
/// broker closes the channel, writes to it, or a write fails. Nothing here
/// changes core's state: the broker closes the connection and ends it.
async fn push_db_revokes(
    stream: &mut UnixStream,
    config: &Config,
    rt: &Arc<Runtime>,
    broker_uid: u32,
    session_id: [u8; 16],
    log: &LogSink,
) {
    let mut sent: std::collections::HashSet<[u8; 32]> = std::collections::HashSet::new();
    let mut tick =
        tokio::time::interval(Duration::from_millis(crate::runtime::REVOKE_PUSH_SWEEP_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut unread = [0u8; 1];
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let cut = match off_worker(rt, move |rt| {
                    rt.db_connections_to_cut(broker_uid, session_id)
                })
                .await
                {
                    Ok(cut) => cut,
                    Err(r) => {
                        log(format_args!("revoke push for uid {broker_uid} ended: {r:?}"));
                        return;
                    }
                };
                sent.retain(|h| cut.iter().any(|(c, _)| c == h));
                for (hash, code) in cut {
                    if !sent.insert(hash) {
                        continue;
                    }
                    let frame = Frame {
                        request_id: ZERO_REQUEST_ID,
                        message: Message::DbConnectionRevoked {
                            session_id,
                            connection_hash: hash,
                            code,
                        },
                    };
                    if write_frame(stream, config, &frame).await.is_err() {
                        return;
                    }
                }
            }
            // The channel is one way. Anything the broker sends, or its end,
            // closes it.
            _ = stream.read(&mut unread) => return,
        }
    }
}

#[allow(clippy::too_many_arguments)] // one connection task takes the daemon's shared parts
async fn serve_connection(
    mut stream: UnixStream,
    config: Arc<Config>,
    keys: Arc<KeyStore>,
    runtime: Option<Arc<Runtime>>,
    log: LogSink,
    bind_hook: Option<BindHook>,
    watcher: Watchers,
    typed: Option<Arc<TypedSigner>>,
) {
    let peer = match peer_credentials(&stream) {
        Ok(peer) => peer,
        Err(e) => {
            log(format_args!(
                "refused connection: peer credentials unavailable: {e}"
            ));
            return;
        }
    };
    if !config.allowed_uids.contains(&peer.uid) {
        log(format_args!(
            "refused connection: {} is not an allowed UID",
            describe(&peer)
        ));
        let _ = send_error(
            &mut stream,
            &config,
            ZERO_REQUEST_ID,
            ErrorCode::Unauthorized,
        )
        .await;
        return;
    }
    // The offer this connection began a sync import on (ADR 0041): its
    // `SyncEntry` frames are staged there.
    let mut sync_import: Option<[u8; 32]> = None;
    loop {
        let frame = match read_frame(&mut stream, config.frame_deadline).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(ReadError::Io(e)) => {
                log(format_args!("closed {}: {e}", describe(&peer)));
                return;
            }
            Err(ReadError::Refused(code, why)) => {
                log(format_args!(
                    "rejected frame from {}: {why}",
                    describe(&peer)
                ));
                let _ = send_error(&mut stream, &config, ZERO_REQUEST_ID, code).await;
                return;
            }
        };
        // The optional MCP interface's UID is answered three messages only,
        // each audited (ADR 0016). Any other UID passes through.
        if let Some(rt) = runtime.as_ref() {
            let admitted = match rt
                .migrate_only_admit(&frame.message)
                .and_then(|()| rt.mcp_admit(peer.uid, &frame.message))
            {
                // A workload key call writes no record and never reaches the
                // runtime. It is refused under a journal fault too (ADR 0010).
                Ok(())
                    if matches!(
                        frame.message,
                        Message::KeyCreate
                            | Message::KeyCreateSecp256k1
                            | Message::KeyInspect(_)
                            | Message::KeyDelete(_)
                    ) =>
                {
                    off_worker(rt, Runtime::require_recorded).await
                }
                other => other,
            };
            if let Err(r) = admitted {
                log(format_args!(
                    "refused request from {}: {r:?}",
                    describe(&peer)
                ));
                let refused = Frame {
                    request_id: frame.request_id,
                    message: Message::RuntimeRefused {
                        code: r.code(),
                        reason: format!("{r:?}"),
                    },
                };
                if write_frame(&mut stream, &config, &refused).await.is_err() {
                    return;
                }
                continue;
            }
        }
        let outcome: Result<Message, DaemonOutcomeError> = match frame.message {
            Message::Ping(body) => Ok(Message::Pong(body)),
            Message::KeyCreate => keys
                .create(peer.uid)
                .map(|(key_id, public_key)| Message::KeyInfo { key_id, public_key })
                .map_err(DaemonOutcomeError::Key),
            Message::KeyCreateSecp256k1 => keys
                .create_secp256k1(peer.uid)
                .map(|(key_id, public_key)| Message::KeyInfo { key_id, public_key })
                .map_err(DaemonOutcomeError::Key),
            Message::KeyInspect(key_id) => keys
                .inspect(peer.uid, &key_id)
                .map(|public_key| Message::KeyInfo { key_id, public_key })
                .map_err(DaemonOutcomeError::Key),
            Message::KeySign { key_id, message } => {
                // No signature while retention is lost (ADR 0032).
                match gate_signing(runtime.as_ref(), peer.uid, AuditAction::KeySign).await {
                    Err(r) => Err(DaemonOutcomeError::Refusal(r)),
                    Ok(()) => keys
                        .sign(peer.uid, &key_id, &message)
                        .map(Message::Signature)
                        .or_else(wrong_class),
                }
            }
            Message::KeySignTyped {
                key_id,
                format,
                nonce,
                approved_digest,
                payload,
            } => {
                // No signature while retention is lost (ADR 0032). A release
                // manifest is gated inside the signer, so its refusal is
                // recorded as a release manifest refusal (ADR 0040).
                let gate = if format == FORMAT_MELT_RELEASE_MANIFEST {
                    Ok(())
                } else {
                    gate_signing(runtime.as_ref(), peer.uid, AuditAction::TypedSign).await
                };
                if let Err(r) = gate {
                    Err(DaemonOutcomeError::Refusal(r))
                } else {
                    let Some(signer) = typed.clone() else {
                        let _ = send_error(
                            &mut stream,
                            &config,
                            frame.request_id,
                            ErrorCode::Unavailable,
                        )
                        .await;
                        return;
                    };
                    let (keys, uid) = (Arc::clone(&keys), peer.uid);
                    let audit = runtime.clone();
                    // The ledger fsyncs, so it runs off the async workers.
                    let done = tokio::task::spawn_blocking(move || {
                        signer.sign_audited(
                            &keys,
                            uid,
                            &TypedRequest {
                                key_id,
                                format,
                                nonce,
                                approved_digest,
                                payload: &payload,
                            },
                            audit.as_deref().map(|rt| rt as &dyn ReleaseAudit),
                        )
                    })
                    .await;
                    match done {
                        Ok(Ok(TypedSignature::P256(sig))) => Ok(Message::Signature(sig)),
                        Ok(Ok(TypedSignature::Recoverable(sig))) => {
                            Ok(Message::SignatureRecoverable(sig))
                        }
                        Ok(Err(fault)) => {
                            log(format_args!(
                                "refused typed signing from {}: {fault:?}",
                                describe(&peer)
                            ));
                            Ok(Message::RuntimeRefused {
                                code: fault.code(),
                                reason: format!("{fault:?}"),
                            })
                        }
                        Err(_) => Err(DaemonOutcomeError::Key(KeyError::Unavailable)),
                    }
                }
            }
            Message::KeyDelete(key_id) => keys
                .delete(peer.uid, &key_id)
                .map(|()| Message::ControlOk)
                .or_else(wrong_class),
            message @ (Message::SigningKeyCreate { .. }
            | Message::SigningKeyImport { .. }
            | Message::SigningKeyPublic { .. }
            | Message::SigningKeyDelete { .. }) => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                signing_key_call(rt, &keys, peer.uid, message)
                    .await
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::PolicyApply { policy } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.apply_policy(peer.uid, &policy)
                    .map(|policy_epoch| Message::PolicyApplied { policy_epoch })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::VaultInit => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // Off the async worker: under a seal service it waits for
                // the service's disk (`operator_seal`).
                let uid = peer.uid;
                off_worker(rt, move |rt| rt.init_vault(uid))
                    .await
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::VaultImport {
                owner_uid,
                path,
                tier,
                provider,
                material,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.import_secret(
                    peer.uid,
                    owner_uid,
                    &path,
                    tier,
                    &provider,
                    zeroize::Zeroizing::new(material),
                )
                .map(|version| Message::VaultVersion { version })
                .map_err(DaemonOutcomeError::Refusal)
            }
            Message::VaultImportNew {
                owner_uid,
                path,
                tier,
                provider,
                material,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.import_new_secret(
                    peer.uid,
                    owner_uid,
                    &path,
                    tier,
                    &provider,
                    zeroize::Zeroizing::new(material.expose().to_vec()),
                )
                .map(|version| Message::VaultVersion { version })
                .map_err(DaemonOutcomeError::Refusal)
            }
            Message::VaultRetire { path, version } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.retire_secret(peer.uid, &path, version)
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SessionPrepare {
                service_id,
                incarnation_id,
                nonce,
                digest,
                job_deadline,
                path,
                tier,
                assurance,
                local_lifetime_secs,
                upstream_lifetime_secs,
                scopes,
                destination,
                delivery_mode,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let ids = crate::runtime::SessionIds {
                    service_id,
                    incarnation_id,
                    nonce,
                    digest,
                    job_deadline,
                };
                let dm = match delivery_mode {
                    1 => crate::policy::DeliveryMode::File,
                    _ => crate::policy::DeliveryMode::CcsdProxy,
                };
                let req = crate::policy::Request {
                    action: crate::policy::Action::Authorize,
                    uid: peer.uid,
                    path,
                    tier,
                    assurance,
                    local_lifetime_secs,
                    upstream_lifetime_secs,
                    scopes: scopes.into_iter().collect(),
                    destination,
                    delivery_mode: dm,
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| rt.prepare_session(uid, ids, req))
                    .await
                    .map(|session_id| Message::SessionPrepared { session_id })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::OperatorSessionBind {
                owner_uid,
                service_id,
                incarnation_id,
                nonce,
                digest,
                path,
                tier,
                local_lifetime_secs,
                scopes,
                destination,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let ids = crate::runtime::SessionIds {
                    service_id,
                    incarnation_id,
                    nonce,
                    digest,
                    job_deadline: None,
                };
                let req = crate::policy::Request {
                    action: crate::policy::Action::Authorize,
                    uid: owner_uid,
                    path,
                    tier,
                    assurance: 0,
                    local_lifetime_secs,
                    upstream_lifetime_secs: None,
                    scopes: scopes.into_iter().collect(),
                    destination: Some(destination),
                    delivery_mode: crate::policy::DeliveryMode::CcsdProxy,
                };
                // The caller is the kernel's answer for this connection, never a field.
                rt.operator_bind_session(peer.uid, owner_uid, ids, req)
                    .map(|session_id| {
                        if let Some(h) = &bind_hook {
                            h(BoundSession {
                                owner_uid,
                                service_id,
                                session_id,
                                incarnation_id,
                            });
                        }
                        Message::SessionPrepared { session_id }
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SessionBind {
                session_id,
                service_id,
                incarnation_id,
                nonce,
                digest,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let ev = crate::runtime::Evidence {
                    incarnation_id,
                    nonce,
                    service_id,
                    digest,
                    observed_at,
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| rt.bind_session(uid, session_id, ev))
                    .await
                    .map(|_| {
                        if let Some(h) = &bind_hook {
                            h(BoundSession {
                                owner_uid: peer.uid,
                                service_id,
                                session_id,
                                incarnation_id,
                            });
                        }
                        Message::ControlOk
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::WatcherSessionBind {
                session_id,
                domain,
                deployment,
                service_id,
                generation,
                incarnation_id,
                digest,
                nonce,
            } => {
                let (Some(rt), Some(w)) = (runtime.as_ref(), watcher.bind.as_ref()) else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // The principal is the kernel's answer for this connection.
                // Every other field is an intent the watcher checks against
                // the record it reads from fastenv itself.
                let intent = BindingIntent {
                    uid: peer.uid,
                    session_id,
                    domain,
                    deployment,
                    service_id,
                    generation,
                    incarnation_id,
                    digest,
                    nonce,
                };
                let (rt, w) = (Arc::clone(rt), Arc::clone(w));
                match tokio::task::spawn_blocking(move || w(&rt, &intent)).await {
                    Ok(Ok(receipt)) => {
                        if let Some(h) = &bind_hook {
                            h(BoundSession {
                                owner_uid: peer.uid,
                                service_id: receipt.body.service_id,
                                session_id,
                                incarnation_id: receipt.body.incarnation_id,
                            });
                        }
                        Ok(Message::ActivationReceipt(receipt.to_wire()))
                    }
                    Ok(Err(f)) => Err(DaemonOutcomeError::Bind(f)),
                    Err(_) => Err(DaemonOutcomeError::Bind(BindFault::SourceUnavailable)),
                }
            }
            Message::WatcherSessionBindEnv {
                session_id,
                domain,
                deployment,
                service_id,
                generation,
                incarnation_id,
                digest,
                nonce,
                env,
            } => {
                let (Some(rt), Some(w)) = (runtime.as_ref(), watcher.bind_env.as_ref()) else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // As for type 67: the principal is the kernel's answer, every
                // other field an intent. The pairs name variables and secret
                // paths, never values; core decides each under typed policy.
                let intent = BindingIntent {
                    uid: peer.uid,
                    session_id,
                    domain,
                    deployment,
                    service_id,
                    generation,
                    incarnation_id,
                    digest,
                    nonce,
                };
                let pairs: Vec<(String, String)> =
                    env.into_iter().map(|b| (b.name, b.path)).collect();
                let (rt, w) = (Arc::clone(rt), Arc::clone(w));
                match tokio::task::spawn_blocking(move || w(&rt, &intent, &pairs)).await {
                    Ok(Ok(receipt)) => {
                        if let Some(h) = &bind_hook {
                            h(BoundSession {
                                owner_uid: peer.uid,
                                service_id: receipt.body.service_id,
                                session_id,
                                incarnation_id: receipt.body.incarnation_id,
                            });
                        }
                        Ok(Message::ControlOk)
                    }
                    Ok(Err(f)) => Err(DaemonOutcomeError::Bind(f)),
                    Err(_) => Err(DaemonOutcomeError::Bind(BindFault::SourceUnavailable)),
                }
            }
            Message::WatcherSessionBindScramVerifier {
                session_id,
                domain,
                deployment,
                service_id,
                generation,
                incarnation_id,
                digest,
                nonce,
                variable,
                path,
            } => {
                let (Some(rt), Some(w)) = (runtime.as_ref(), watcher.bind_verifier.as_ref()) else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // As for type 67: the principal is the kernel's answer, every
                // other field an intent. The body names a variable and an
                // entry, never a value; core decides the release under typed
                // policy, and only fastenv receives the verifier.
                let intent = BindingIntent {
                    uid: peer.uid,
                    session_id,
                    domain,
                    deployment,
                    service_id,
                    generation,
                    incarnation_id,
                    digest,
                    nonce,
                };
                let (rt, w) = (Arc::clone(rt), Arc::clone(w));
                match tokio::task::spawn_blocking(move || w(&rt, &intent, &variable, &path)).await {
                    Ok(Ok(receipt)) => {
                        if let Some(h) = &bind_hook {
                            h(BoundSession {
                                owner_uid: peer.uid,
                                service_id: receipt.body.service_id,
                                session_id,
                                incarnation_id: receipt.body.incarnation_id,
                            });
                        }
                        Ok(Message::ControlOk)
                    }
                    Ok(Err(f)) => Err(DaemonOutcomeError::Bind(f)),
                    Err(_) => Err(DaemonOutcomeError::Bind(BindFault::SourceUnavailable)),
                }
            }
            Message::SessionAuthorizeUse {
                session_id,
                incarnation_id,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let live = crate::runtime::Liveness {
                    incarnation_id,
                    observed_at,
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| rt.authorize_use(uid, session_id, live))
                    .await
                    .map(|ack| Message::SessionUses {
                        session_id: ack.session_id,
                        expires_at: ack.expires_at,
                        policy_epoch: ack.policy_epoch,
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SessionRenew {
                session_id,
                incarnation_id,
                service_id,
                digest,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let seen = crate::runtime::Presence {
                    incarnation_id,
                    service_id,
                    digest,
                    observed_at,
                };
                rt.renew_session(peer.uid, session_id, seen)
                    .map(|ren| Message::SessionRenewed {
                        session_id: ren.session_id,
                        expires_at: ren.expires_at,
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::OperatorSessionRenew {
                owner_uid,
                session_id,
                incarnation_id,
                service_id,
                digest,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let seen = crate::runtime::Presence {
                    incarnation_id,
                    service_id,
                    digest,
                    observed_at,
                };
                // The caller is the kernel's answer for this connection, never a field.
                rt.operator_renew_session(peer.uid, owner_uid, session_id, seen)
                    .map(|ren| Message::SessionRenewed {
                        session_id: ren.session_id,
                        expires_at: ren.expires_at,
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SessionDeny {
                scope_kind,
                scope_id,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let id16: [u8; 16] = match scope_id.as_slice().try_into() {
                    Ok(b) => b,
                    Err(_) => {
                        let _ = send_error(
                            &mut stream,
                            &config,
                            frame.request_id,
                            ErrorCode::UnexpectedMessage,
                        )
                        .await;
                        return;
                    }
                };
                // No wire message denies a source: only a refused report does.
                let Some(scope) = crate::latch::Scope::from_parts(scope_kind, id16)
                    .filter(|s| !matches!(s, crate::latch::Scope::Source(_)))
                else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::UnexpectedMessage,
                    )
                    .await;
                    return;
                };
                rt.deny(peer.uid, scope)
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::EmergencyStop {
                scope_kind,
                scope_id,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let id16: [u8; 16] = match scope_id.as_slice().try_into() {
                    Ok(b) => b,
                    Err(_) => {
                        let _ = send_error(
                            &mut stream,
                            &config,
                            frame.request_id,
                            ErrorCode::UnexpectedMessage,
                        )
                        .await;
                        return;
                    }
                };
                // No wire message denies a source: only a refused report does.
                let Some(scope) = crate::latch::Scope::from_parts(scope_kind, id16)
                    .filter(|s| !matches!(s, crate::latch::Scope::Source(_)))
                else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::UnexpectedMessage,
                    )
                    .await;
                    return;
                };
                rt.emergency_stop(peer.uid, scope)
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ConfirmReconcile => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.confirm_reconcile(peer.uid)
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ReportSourceHealth { source, healthy } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.report_source_health(peer.uid, &source, healthy)
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::CheckSourcesHealthy => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.sources_healthy()
                    .map(|healthy| Message::SourcesHealthStatus {
                        healthy,
                        degraded_optional: Vec::new(),
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::AuthorizeProxyRequest {
                session_id,
                path,
                scopes,
                request,
                incarnation_id,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let req = crate::runtime::ProxyRequest {
                    path: &path,
                    scopes: scopes.into_iter().collect(),
                    request: &request,
                };
                let live = crate::runtime::Liveness {
                    incarnation_id,
                    observed_at,
                };
                rt.authorize_proxy_request(peer.uid, session_id, req, live)
                    .map(|auth| Message::ProxyRequestAuthorized {
                        session_id: auth.session_id,
                        request_hash: auth.request_hash,
                        authorized_at: auth.authorized_at,
                        expires_at: auth.expires_at,
                        policy_epoch: auth.policy_epoch,
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ReauthorizeProxyStream {
                session_id,
                request_hash,
                incarnation_id,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let live = crate::runtime::Liveness {
                    incarnation_id,
                    observed_at,
                };
                rt.reauthorize_proxy_stream(peer.uid, session_id, request_hash, live)
                    .map(|auth| Message::ProxyRequestAuthorized {
                        session_id: auth.session_id,
                        request_hash: auth.request_hash,
                        authorized_at: auth.authorized_at,
                        expires_at: auth.expires_at,
                        policy_epoch: auth.policy_epoch,
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::EndProxyRequest {
                session_id,
                request_hash,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.end_proxy_request(peer.uid, session_id, request_hash);
                Ok(Message::ControlOk)
            }
            Message::ProviderMint {
                session_id,
                path,
                scopes,
                destination,
                upstream_lifetime_secs,
                incarnation_id,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let live = crate::runtime::Liveness {
                    incarnation_id,
                    observed_at,
                };
                // The broker is the kernel's answer for this connection.
                let broker_uid = peer.uid;
                off_worker(rt, move |rt| {
                    let req = crate::runtime::MintRequest {
                        path,
                        scopes: scopes.into_iter().collect(),
                        destination: (!destination.is_empty()).then_some(destination),
                        upstream_lifetime_secs,
                    };
                    rt.begin_mint(broker_uid, session_id, req, live)
                })
                .await
                .map(|i| crate::provider_wire::intent_to_wire(&i))
                .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ProviderMintComplete {
                operation_id,
                outcome,
                granted_scopes,
                provider_expires_at,
                handle_digest,
                scope_assurance,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let broker_uid = peer.uid;
                off_worker(rt, move |rt| {
                    let result = crate::provider_wire::result_from_wire(
                        outcome,
                        granted_scopes,
                        provider_expires_at,
                        handle_digest,
                        scope_assurance,
                    )?;
                    rt.complete_mint(broker_uid, operation_id, result)
                })
                .await
                .map(|v| crate::provider_wire::verdict_to_wire(&v))
                .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ProviderInspectReport {
                operation_id,
                outcome,
                handle_digest,
                provider_expires_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let broker_uid = peer.uid;
                off_worker(rt, move |rt| {
                    let report = crate::provider_wire::inspect_from_wire(
                        outcome,
                        handle_digest,
                        provider_expires_at,
                    )?;
                    rt.record_inspect(broker_uid, operation_id, report)
                })
                .await
                .map(|v| crate::provider_wire::inspect_verdict_to_wire(&v))
                .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ProviderRevokeOrdersRequest => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.pending_revocations(peer.uid)
                    .map(|o| crate::provider_wire::orders_to_wire(&o))
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ProviderRevokeReport {
                operation_id,
                outcome,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                crate::provider_wire::revoke_from_wire(outcome)
                    .and_then(|o| rt.record_revoke(peer.uid, operation_id, o))
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ProviderRevokeRequest { operation_id } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.request_revoke(peer.uid, operation_id)
                    .map(|_| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            m @ (Message::IncidentReportRequest
            | Message::RotationWorkRequest
            | Message::FrozenSourcesRequest
            | Message::MonitorCursorRequest { .. }
            | Message::MonitorRecordIncidents { .. }
            | Message::MonitorRecordGap { .. }
            | Message::MonitorAckCursor { .. }
            | Message::IncidentBlocksClear { .. }
            | Message::IncidentClearRequest { .. }) => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                crate::monitor_wire::serve(rt, peer.uid, m).map_err(DaemonOutcomeError::Refusal)
            }
            m @ (Message::TeamRequest { .. }
            | Message::TeamExecute { .. }
            | Message::TeamRosterRequest
            | Message::TeamPendingRequest) => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| crate::team_wire::serve(rt, uid, m))
                    .await
                    .map_err(DaemonOutcomeError::Refusal)
            }
            m @ (Message::FenceStatusRequest | Message::FenceSubmit { .. }) => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| crate::fence_wire::serve(rt, uid, m))
                    .await
                    .map_err(DaemonOutcomeError::Refusal)
            }
            m @ (Message::SealRun { .. } | Message::SealQuorumRequest { .. }) => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| crate::seal_wire::serve(rt, uid, m))
                    .await
                    .map_err(DaemonOutcomeError::Refusal)
            }
            m @ (Message::RotationStart { .. }
            | Message::RotationAdvance { .. }
            | Message::RotationAbort { .. }
            | Message::RotationReconcile { .. }
            | Message::RotationJobsRequest { .. }
            | Message::RotationSchedulesRequest
            | Message::RotationOrdersRequest
            | Message::RotationCandidate { .. }
            | Message::RotationReport { .. }) => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| crate::rotation_wire::serve(rt, uid, m))
                    .await
                    .map_err(DaemonOutcomeError::Refusal)
            }
            m @ (Message::AuditPull { .. }
            | Message::ReceiptSubmit { .. }
            | Message::ShipperAck { .. }
            | Message::AuditStatusRequest
            | Message::AuditEpochsRequest
            | Message::AuditKeyRotate
            | Message::AuditHistoryPull { .. }) => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let uid = peer.uid;
                off_worker(rt, move |rt| crate::shipper::serve(rt, uid, m))
                    .await
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ProviderLeasesRequest => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                rt.provider_leases_for(peer.uid)
                    .map(|l| crate::provider_wire::leases_to_wire(&l))
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ReleaseToBroker {
                session_id,
                path,
                scopes,
                destination,
                incarnation_id,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let breq = crate::runtime::BrokerRequest {
                    path,
                    scopes: scopes.into_iter().collect(),
                    destination,
                };
                let live = crate::runtime::Liveness {
                    incarnation_id,
                    observed_at,
                };
                rt.release_to_broker(peer.uid, session_id, breq, live)
                    .map(|secret| Message::BrokerRelease {
                        session_id,
                        path: secret.path.clone(),
                        version: secret.version,
                        expires_at: secret.expires_at,
                        secret: secret.expose().to_vec(),
                    })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SecretStore {
                owner_uid,
                path,
                secret,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let value = zeroize::Zeroizing::new(secret.expose().to_vec());
                drop(secret);
                rt.store_static_secret(peer.uid, owner_uid, &path, value)
                    .map(|version| Message::VaultVersion { version })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SyncOfferRequest { .. }
            | Message::SyncExport { .. }
            | Message::SyncImport { .. }
            | Message::SyncEntry { .. }
            | Message::SyncCommit { .. }
            | Message::SecretRetire { .. }
                if runtime.is_none() =>
            {
                let _ = send_error(
                    &mut stream,
                    &config,
                    frame.request_id,
                    ErrorCode::Unavailable,
                )
                .await;
                return;
            }
            Message::SyncOfferRequest { request } => runtime
                .as_ref()
                .expect("checked")
                .sync_offer(peer.uid, &request)
                .map(|offer| Message::SyncOffer { offer })
                .map_err(DaemonOutcomeError::Refusal),
            Message::SyncExport { export } => {
                let rt = runtime.as_ref().expect("checked");
                match rt.sync_export(peer.uid, &export) {
                    Ok(crate::runtime::SyncExportReply::Exported(exported, entries)) => {
                        // The header, then each sealed entry on the same
                        // request ID. Only ciphertext is written.
                        let mut frames = vec![Message::SyncExported { exported }];
                        frames.extend(
                            entries
                                .into_iter()
                                .map(|entry| Message::SyncEntry { entry }),
                        );
                        for message in frames {
                            let f = Frame {
                                request_id: frame.request_id,
                                message,
                            };
                            if write_frame(&mut stream, &config, &f).await.is_err() {
                                return;
                            }
                        }
                        continue;
                    }
                    Ok(crate::runtime::SyncExportReply::List(list)) => {
                        Ok(Message::SyncSourceList { list })
                    }
                    Ok(crate::runtime::SyncExportReply::Request(approval)) => {
                        Ok(Message::SyncApprovalRequest { approval })
                    }
                    Err(r) => Err(DaemonOutcomeError::Refusal(r)),
                }
            }
            Message::SyncImport { import } => {
                let key = import.key_hash;
                sync_import = None;
                let r = runtime
                    .as_ref()
                    .expect("checked")
                    .sync_import_begin(peer.uid, import);
                if r.is_ok() {
                    sync_import = Some(key);
                }
                r.map(|()| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SyncEntry { entry } => match sync_import {
                Some(key) => runtime
                    .as_ref()
                    .expect("checked")
                    .sync_import_entry(peer.uid, &key, entry)
                    .map(|()| Message::ControlOk)
                    .map_err(DaemonOutcomeError::Refusal),
                None => Err(DaemonOutcomeError::Refusal(crate::runtime::Refusal::Sync(
                    crate::runtime::SyncFault::FramesMismatch,
                ))),
            },
            Message::SyncCommit { key_hash } => {
                sync_import = None;
                runtime
                    .as_ref()
                    .expect("checked")
                    .sync_commit(peer.uid, &key_hash)
                    .map(|committed| Message::SyncCommitted { committed })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::SecretRetire { path } => runtime
                .as_ref()
                .expect("checked")
                .retire_static_secret(peer.uid, &path)
                .map(|version| Message::VaultVersion { version })
                .map_err(DaemonOutcomeError::Refusal),
            Message::SecretRelease { path } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // The peer is the kernel's answer for this connection. Nothing
                // in the frame names it.
                rt.release_static_secret(peer.uid, &path)
                    .map(|released| Message::SecretReleased {
                        path: released.path.clone(),
                        version: released.version,
                        secret: ccsd_protocol::SecretBytes::new(released.expose().to_vec()),
                    })
                    .map_err(DaemonOutcomeError::Release)
            }
            Message::ScramVerifierRelease { path } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // The peer is the kernel's answer for this connection. Nothing
                // in the frame names it. Only the verifier leaves core.
                rt.release_scram_verifier(peer.uid, &path)
                    .map(|released| Message::ScramVerifierReleased {
                        path: released.path.clone(),
                        version: released.version,
                        verifier: ccsd_protocol::SecretBytes::new(
                            released.expose().as_bytes().to_vec(),
                        ),
                    })
                    .map_err(DaemonOutcomeError::Release)
            }
            Message::PasswordHashRelease { path } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // The peer is the kernel's answer for this connection. Nothing
                // in the frame names it. Only the Argon2id hash leaves core.
                rt.release_password_hash(peer.uid, &path)
                    .map(|released| Message::PasswordHashReleased {
                        path: released.path.clone(),
                        version: released.version,
                        phc: ccsd_protocol::SecretBytes::new(released.expose().as_bytes().to_vec()),
                    })
                    .map_err(DaemonOutcomeError::Release)
            }
            Message::AppJwtSign {
                path,
                signing_input,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                // The peer is the kernel's answer for this connection. Nothing
                // in the frame names it. Only a signature leaves core.
                rt.sign_app_jwt(peer.uid, &path, &signing_input)
                    .map(|signature| Message::AppJwtSignature { signature })
                    .map_err(DaemonOutcomeError::Refusal)
            }
            Message::AuthorizeDbConnection {
                session_id,
                path,
                destination,
                database,
                role,
                scopes,
                client_uid,
                connection_id,
                incarnation_id,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let live = crate::runtime::Liveness {
                    incarnation_id,
                    observed_at,
                };
                // The broker is the kernel's answer for this connection.
                // Nothing in the frame names it.
                let broker_uid = peer.uid;
                off_worker(rt, move |rt| {
                    let c = crate::runtime::DbConnect {
                        path: &path,
                        destination: &destination,
                        database: &database,
                        role: &role,
                        scopes: scopes.into_iter().collect(),
                        client_uid,
                        connection_id,
                    };
                    rt.authorize_db_connection(broker_uid, session_id, c, live)
                })
                .await
                .map(|grant| Message::DbConnectionAuthorized {
                    session_id: grant.auth.session_id,
                    connection_hash: grant.auth.request_hash,
                    authorized_at: grant.auth.authorized_at,
                    expires_at: grant.auth.expires_at,
                    policy_epoch: grant.auth.policy_epoch,
                    version: grant.secret.version,
                    secret: ccsd_protocol::SecretBytes::new(grant.secret.expose().to_vec()),
                })
                .map_err(DaemonOutcomeError::Refusal)
            }
            Message::ReauthorizeDbConnection {
                session_id,
                connection_hash,
                incarnation_id,
                observed_at,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let live = crate::runtime::Liveness {
                    incarnation_id,
                    observed_at,
                };
                let broker_uid = peer.uid;
                let submitted = std::time::Instant::now();
                let (out, phases, queue) = off_worker(rt, move |rt| {
                    let queue = submitted.elapsed();
                    let (out, phases) = rt.reauthorize_db_connection_timed(
                        broker_uid,
                        session_id,
                        connection_hash,
                        live,
                    );
                    Ok((out, phases, queue))
                })
                .await
                .unwrap_or((
                    Err(Refusal::Unavailable),
                    crate::runtime::ReauthPhases::default(),
                    submitted.elapsed(),
                ));
                if let Some(line) =
                    slow_reauth_line(&connection_hash, submitted.elapsed(), queue, &phases, &out)
                {
                    log(format_args!("{line}"));
                }
                out.map(|auth| Message::ProxyRequestAuthorized {
                    session_id: auth.session_id,
                    request_hash: auth.request_hash,
                    authorized_at: auth.authorized_at,
                    expires_at: auth.expires_at,
                    policy_epoch: auth.policy_epoch,
                })
                .map_err(DaemonOutcomeError::Refusal)
            }
            Message::EndDbConnection {
                session_id,
                connection_hash,
            } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let broker_uid = peer.uid;
                let _ = off_worker(rt, move |rt| {
                    rt.end_db_connection(broker_uid, session_id, connection_hash);
                    Ok(())
                })
                .await;
                Ok(Message::ControlOk)
            }
            Message::SubscribeDbRevokes { session_id } => {
                let Some(rt) = runtime.as_ref() else {
                    let _ = send_error(
                        &mut stream,
                        &config,
                        frame.request_id,
                        ErrorCode::Unavailable,
                    )
                    .await;
                    return;
                };
                let broker_uid = peer.uid;
                let subscribing = Arc::clone(rt);
                let subscribed = off_worker(rt, move |_| {
                    subscribing.db_revoke_subscribe(broker_uid, session_id)
                })
                .await;
                match subscribed {
                    Err(r) => Err(DaemonOutcomeError::Refusal(r)),
                    Ok(_channel) => {
                        let ack = Frame {
                            request_id: frame.request_id,
                            message: Message::ControlOk,
                        };
                        if write_frame(&mut stream, &config, &ack).await.is_err() {
                            return;
                        }
                        // The connection is a push channel from here on.
                        push_db_revokes(&mut stream, &config, rt, broker_uid, session_id, &log)
                            .await;
                        return;
                    }
                }
            }
            Message::Pong(_)
            | Message::ActivationReceipt(_)
            | Message::ActivationReceiptEnv(_)
            | Message::KeyInfo { .. }
            | Message::Signature(_)
            | Message::SignatureRecoverable(_)
            | Message::PolicyApplied { .. }
            | Message::ControlOk
            | Message::VaultVersion { .. }
            | Message::SessionPrepared { .. }
            | Message::SessionUses { .. }
            | Message::SessionRenewed { .. }
            | Message::SourcesHealthStatus { .. }
            | Message::ProxyRequestAuthorized { .. }
            | Message::BrokerRelease { .. }
            | Message::SecretReleased { .. }
            | Message::ScramVerifierReleased { .. }
            | Message::PasswordHashReleased { .. }
            | Message::AppJwtSignature { .. }
            | Message::DbConnectionAuthorized { .. }
            | Message::ProviderMintIntent { .. }
            | Message::ProviderMintVerdict { .. }
            | Message::ProviderInspectVerdict { .. }
            | Message::ProviderRevokeOrders { .. }
            | Message::ProviderLeases { .. }
            | Message::RotationJobs { .. }
            | Message::RotationSchedules { .. }
            | Message::FenceStatus { .. }
            | Message::SealResult { .. }
            | Message::SealQuorumReply { .. }
            | Message::RotationJob { .. }
            | Message::RotationOrders { .. }
            | Message::TeamRequestReply { .. }
            | Message::TeamOutcome { .. }
            | Message::TeamRoster { .. }
            | Message::TeamPending { .. }
            | Message::IncidentReport { .. }
            | Message::RotationWork { .. }
            | Message::FrozenSources { .. }
            | Message::IncidentBlocksCleared { .. }
            | Message::IncidentClearReply { .. }
            | Message::SyncOffer { .. }
            | Message::SyncExported { .. }
            | Message::SyncSourceList { .. }
            | Message::SyncCommitted { .. }
            | Message::SyncApprovalRequest { .. }
            | Message::MonitorCursor { .. }
            | Message::MonitorIncidentsRecorded { .. }
            | Message::AuditBatch { .. }
            | Message::AuditEpochs { .. }
            | Message::AuditStatus { .. }
            | Message::DbConnectionRevoked { .. }
            | Message::RuntimeRefused { .. }
            | Message::Error(_) => {
                log(format_args!(
                    "rejected frame from {}: message type {} is daemon-to-client only",
                    describe(&peer),
                    frame.message.message_type()
                ));
                let code = ErrorCode::UnexpectedMessage;
                let _ = send_error(&mut stream, &config, frame.request_id, code).await;
                return;
            }
        };
        let reply = match outcome {
            Ok(reply) => reply,
            Err(DaemonOutcomeError::Key(e)) => {
                let code = match e {
                    KeyError::Unknown => ErrorCode::UnknownKey,
                    KeyError::NotOwner => ErrorCode::Unauthorized,
                    KeyError::Unavailable => ErrorCode::Unavailable,
                    KeyError::QuotaExceeded => ErrorCode::Unavailable,
                    KeyError::WrongKind => ErrorCode::Unauthorized,
                    // Answered by `wrong_class` before this.
                    KeyError::WrongClass => ErrorCode::Unauthorized,
                };
                log(format_args!(
                    "refused key request from {}: {e:?}",
                    describe(&peer)
                ));
                let _ = send_error(&mut stream, &config, frame.request_id, code).await;
                return;
            }
            Err(DaemonOutcomeError::Refusal(r)) => {
                log(format_args!(
                    "refused request from {}: {r:?}",
                    describe(&peer)
                ));
                // A sync refusal names its fault in words (ADR 0041).
                let reason = match &r {
                    crate::runtime::Refusal::Sync(f) => f.reason().to_string(),
                    other => format!("{other:?}"),
                };
                Message::RuntimeRefused {
                    code: r.code(),
                    reason,
                }
            }
            Err(DaemonOutcomeError::Bind(f)) => {
                log(format_args!(
                    "refused watcher bind from {}: {f:?}",
                    describe(&peer)
                ));
                Message::RuntimeRefused {
                    code: f.code(),
                    reason: format!("{f:?}"),
                }
            }
            Err(DaemonOutcomeError::Release(r)) => {
                let reason = crate::runtime::release_refusal_reason(&r);
                log(format_args!(
                    "refused secret release to {}: {reason}",
                    describe(&peer)
                ));
                Message::RuntimeRefused {
                    code: r.code(),
                    reason,
                }
            }
        };
        let reply = Frame {
            request_id: frame.request_id,
            message: reply,
        };
        if write_frame(&mut stream, &config, &reply).await.is_err() {
            return;
        }
    }
}

enum DaemonOutcomeError {
    Key(KeyError),
    Refusal(Refusal),
    /// A refused `SecretRelease`, whose reason names why (ADR 0012).
    Release(Refusal),
    /// A refused `WatcherSessionBind`.
    Bind(BindFault),
}

enum ReadError {
    Io(io::Error),
    Refused(ErrorCode, String),
}

/// Reads one frame. Returns `Ok(None)` on a clean end of stream between frames.
async fn read_frame(
    stream: &mut UnixStream,
    deadline: Duration,
) -> Result<Option<Frame>, ReadError> {
    let mut prefix = [0u8; LENGTH_PREFIX_LEN];
    // Waiting for the next frame is not bounded. The deadline starts at its
    // first byte.
    if stream.read(&mut prefix[..1]).await.map_err(ReadError::Io)? == 0 {
        return Ok(None);
    }
    let assemble = async {
        stream
            .read_exact(&mut prefix[1..])
            .await
            .map_err(ReadError::Io)?;
        let len = check_length(prefix).map_err(|e| ReadError::Refused(e.code(), e.to_string()))?;
        let mut payload = zeroize::Zeroizing::new(vec![0u8; len]);
        stream
            .read_exact(&mut payload)
            .await
            .map_err(ReadError::Io)?;
        Frame::decode_payload(&payload).map_err(|e| ReadError::Refused(e.code(), e.to_string()))
    };
    match tokio::time::timeout(deadline, assemble).await {
        Ok(result) => result.map(Some),
        Err(_) => Err(ReadError::Refused(
            ErrorCode::Deadline,
            format!("frame not received within {deadline:?}"),
        )),
    }
}

async fn write_frame(stream: &mut UnixStream, config: &Config, frame: &Frame) -> io::Result<()> {
    // A reply may carry a secret: zeroize its encoding once written.
    let bytes = zeroize::Zeroizing::new(frame.encode());
    match tokio::time::timeout(config.frame_deadline, stream.write_all(&bytes)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "reply write deadline",
        )),
    }
}

async fn send_error(
    stream: &mut UnixStream,
    config: &Config,
    request_id: RequestId,
    code: ErrorCode,
) -> io::Result<()> {
    let frame = Frame {
        request_id,
        message: Message::Error(code),
    };
    write_frame(stream, config, &frame).await?;
    stream.shutdown().await?;
    drain_peer(stream, config.frame_deadline).await;
    Ok(())
}

/// Most bytes read from a refused peer before the connection is closed anyway.
const DRAIN_LIMIT: usize = 1 << 20;

/// Reads and discards what a refused peer still sends, until it closes or `deadline` passes.
///
/// Closing a socket that holds unread data makes the kernel reset the peer. A client whose request
/// arrives after the refusal would then see a broken pipe or a reset instead of the typed refusal
/// already written. Draining lets the client read the refusal first. The wait and the byte count are bounded.
async fn drain_peer(stream: &mut UnixStream, deadline: Duration) {
    let drain = async {
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        while total < DRAIN_LIMIT {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => total += n,
            }
        }
    };
    let _ = tokio::time::timeout(deadline, drain).await;
}

fn describe(peer: &PeerCredentials) -> String {
    format!(
        "peer uid={} gid={} pid={} (pid advisory)",
        peer.uid, peer.gid, peer.advisory_pid
    )
}

fn log(message: std::fmt::Arguments<'_>) {
    eprintln!("ccsd: {message}");
}
