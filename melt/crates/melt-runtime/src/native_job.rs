//! Bounded jobs on the native provider: start one job to completion, observe it, read its log, stop it.
//!
//! Plan: platform-task-request-executor. Canonical: `melt/docs/design/runtime.md` ("Bounded jobs on the native
//! provider, as implemented") and `crates/fastenv/docs/service-seam.md`.
//!
//! A job is a provider service that is expected to exit by itself. [`JobHost`] is Melt's own seam for it: its
//! types name no fastenv type, so a caller such as Platform links `melt-runtime` and nothing else. [`NativeJobs`]
//! is the implementation over a `fastenv::backend::Backend` (the real wire client, or a double).
//!
//! Rules this file keeps:
//! - Every request ID derives from the session, the job and the step, so a retry after a crash or a lost reply
//!   resends the same request and the provider returns the stored operation. A job is never started twice.
//! - [`NativeJobs::start`] admits the whole request against the provider's capabilities before any side effect.
//!   A field the provider has not proven is [`JobError::Unsupported`], naming the field and the missing
//!   capability. Nothing falls back to a weaker profile, mode or provider.
//! - An outcome the provider reports `unknown` is [`JobError::Unknown`]. It is never retried as a new request.
//! - Every call after the start names the exact incarnation the provider allocated. A job's name never stands in
//!   for it.
//! - A source mount is a read-only volume and an output mount is a writable one. A provider whose launcher
//!   mounts no volume refuses such a job by name (`volumes` or `launcher`). That refusal is surfaced as
//!   unsupported, never worked around.
//! - A broker mount holds only CCSD broker sockets and is always read-only. One that names the source or output
//!   volume, or shares a path with either, is refused as unsupported (`broker_mount`) before any side effect, so a
//!   broker socket is never reached through a writable mount.
//! - A credential mode other than `none` starts only if the provider lists the mode, activates the prepared job,
//!   and says the activation consumed a receipt (`receipt_consumed: true`). Anything else (the mode is not
//!   offered, the activation is refused, or it succeeds with no consumed receipt) stops the exact incarnation
//!   and is `Unsupported` (`credentials.activation`), so a job never runs without its credential.
//! - A call refused `grant-expired` rereads the token file, dials again and is made once more ([`RereadBackend`]).
//!   A token from CCSD is released again after `grant-expired`, `grant-revoked` or `not-enrolled`
//!   ([`TokenSource`]).
//! - A dropped connection is dialed again (`connect` knows the socket and the token). A read that was never
//!   written is repeated. A mutation whose reply was lost is reconciled by asking the provider for the stored
//!   operation under the same request ID, and is resent with that same ID only if the provider holds none.
//!   A [`RereadBackend`] on its own dials again only where it is asked to ([`RereadBackend::redialing`]).
//!
//! Evidence: `tests/native_job.rs` runs it against a stateful provider double (advisory). No real container ran.

/// The identity of [`JobSpec::image_user`], so a caller can write one.
pub use fastenv::backend::ImageIds;
use fastenv::backend::{
    Backend, BackendError, Capabilities, Credentials, Cursor, DeploymentId, Envelope, EventStream,
    ExitView, ImageRef, IncarnationId, Lifecycle, Limits, LogCursor, LogStream, Mutation,
    NetworkSpec, Next, Operation, OperationState, ReadTimeouts, Refusal, RequestId, Scope,
    ServiceId, ServiceSpec, SessionId, Snapshot, StreamItem, UnixStreamDialer, UnixTransport,
    VolumeMount, WireBackend, PROTOCOL_VERSION,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::fastenv_token::{DialError, Dialed, TokenSource};

/// The most log bytes one read returns.
pub const MAX_LOG_BYTES: usize = 1 << 20;

/// One bounded job. Every field is the same on every attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct JobSpec {
    /// The job's stable name (1 to 64 of `[A-Za-z0-9_-]`). It becomes the provider service name.
    pub id: String,
    pub image_repository: String,
    /// `sha256:` and 64 hex characters. A tag never names an image.
    pub image_digest: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub profile: String,
    /// `none`, `file` or `ccsd-proxy`.
    pub credentials_mode: String,
    /// Operator-declared endpoint names. Empty means no network.
    pub egress: Vec<String>,
    pub memory_bytes: u64,
    pub cpus: Option<f64>,
    pub pids: Option<u64>,
    /// The writable disk bound, sent as `limits.disk_bytes`. A fastenv server admits no job without one.
    pub disk_bytes: Option<u64>,
    /// The deadline the provider enforces.
    pub wall_clock_secs: u64,
    /// A read-only volume of the pinned source, mounted at this path.
    pub source_mount: Option<SourceMount>,
    /// A writable volume the job writes its output files to, mounted at this path.
    pub output_mount: Option<SourceMount>,
    /// A volume that holds only CCSD Postgres broker sockets, mounted at this path, always read-only. The job
    /// reaches Postgres through those sockets and holds no password (ccsd ADR 0013, step 12). It is never the
    /// source or the output volume, and never shares a path with either.
    pub broker_mount: Option<SourceMount>,
    /// The numeric identity the job runs as inside its sandbox, resolved from the image's own passwd file. `None`
    /// runs it as the host user.
    pub image_user: Option<ImageIds>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMount {
    pub volume: String,
    pub path: String,
}

/// What a start returns: the exact incarnation the provider allocated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobStart {
    pub incarnation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobExit {
    Code(i32),
    Signal(i32),
    Unobserved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobPhase {
    /// The provider holds no such job.
    Absent,
    /// Created or prepared, not yet running.
    Starting,
    Running,
    Stopping,
    Exited,
    /// The provider could not start or keep it.
    Failed,
    /// The provider cannot say what became of it.
    Uncertain,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobObservation {
    pub phase: JobPhase,
    pub incarnation: Option<String>,
    pub exit: Option<JobExit>,
    pub note: Option<String>,
}

impl JobObservation {
    /// True while a process of the job may still run. `Uncertain` counts: nobody knows it ended.
    pub fn alive(&self) -> bool {
        matches!(
            self.phase,
            JobPhase::Starting | JobPhase::Running | JobPhase::Stopping | JobPhase::Uncertain
        )
    }
}

/// What the host proves, in Melt's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobCapabilities {
    pub provider: String,
    pub profiles: Vec<String>,
    pub credential_modes: Vec<String>,
    pub egress_endpoints: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobError {
    /// Refused before any side effect: the field, the reason and the capability the provider lacks.
    Unsupported {
        field: String,
        reason: String,
        missing: Option<String>,
    },
    /// The provider may or may not have applied the request. Never retried as new work.
    Unknown(String),
    /// The provider was not reached. Nothing was sent.
    Unavailable(String),
    /// The provider answered that the request failed.
    Failed(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobError::Unsupported {
                field,
                reason,
                missing,
            } => write!(
                f,
                "unsupported {field}: {reason}{}",
                missing
                    .as_ref()
                    .map(|m| format!(" (missing capability {m})"))
                    .unwrap_or_default()
            ),
            JobError::Unknown(m) => write!(f, "unknown outcome: {m}"),
            JobError::Unavailable(m) => write!(f, "provider unavailable: {m}"),
            JobError::Failed(m) => write!(f, "failed: {m}"),
        }
    }
}

impl std::error::Error for JobError {}

/// Melt's seam for bounded jobs. Every call names the job by its stable ID.
pub trait JobHost: Send + Sync {
    fn capabilities(&self) -> Result<JobCapabilities, JobError>;
    /// Start the job. A repeat of the same `id` and body returns the same incarnation and starts nothing.
    fn start(&self, job: &JobSpec) -> Result<JobStart, JobError>;
    fn observe(&self, id: &str) -> Result<JobObservation, JobError>;
    /// The job's log, at most [`MAX_LOG_BYTES`].
    fn logs(&self, incarnation: &str) -> Result<String, JobError>;
    /// Stop the exact incarnation. A repeat is harmless.
    fn stop(&self, id: &str, incarnation: &str, grace_secs: u64) -> Result<(), JobError>;
}

/// A deliberately broken host, for the defeat runs. Compiled in tests and debug builds only.
#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobDefeat {
    #[default]
    None,
    /// `stop` succeeds without sending anything, so a child outlives its timeout.
    SkipStop,
    /// Weaken the profile: start under `native-service` whatever the job asked for.
    WeakenProfile,
    /// Take an activation for a credentialed job as good without checking that it consumed a receipt.
    SkipReceiptCheck,
    /// Never dial a dropped connection again.
    NoReconnect,
    /// Mount the broker volume writable and skip the broker mount's refusals.
    WritableBrokerMount,
    /// Start a job that ran before under the same name with a `create`, as if the provider forgot an ended scope.
    CreateOverEndedJob,
}

/// The first step a start sent: `create`, or `replace` of the generation the provider held.
enum FirstStep {
    Create,
    Replace(fastenv::backend::Generation),
}

struct Dial {
    socket: PathBuf,
    token: TokenSource,
}

pub struct NativeJobs {
    backend: RwLock<Arc<dyn Backend>>,
    dial: Option<Dial>,
    deployment: DeploymentId,
    session: SessionId,
    op_wait: Duration,
    #[cfg(any(test, debug_assertions))]
    defeat: std::sync::Mutex<JobDefeat>,
}

fn uuid_from(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// The request ID of one step of one job in one session.
pub fn request_id(session: &str, job: &str, step: &str) -> String {
    uuid_from(&Sha256::digest(
        format!("melt-native-job:{session}:{job}:{step}").as_bytes(),
    ))
}

fn unsupported(r: fastenv::backend::Refusal) -> JobError {
    JobError::Unsupported {
        field: r.field,
        reason: r.reason,
        missing: r.missing_capability,
    }
}

fn no_activation(mode: &str, why: &str) -> JobError {
    JobError::Unsupported {
        field: "credentials.activation".into(),
        reason: format!("mode {mode:?} needs an activation with a consumed receipt: {why}; the job is not run without it"),
        missing: Some(format!("credentials:{mode}")),
    }
}

type Wire = WireBackend<UnixTransport>;

/// A wire client that outlives its token (feature `fastenv-run-enrolled-renews-its-token`). A call
/// refused `grant-expired` was refused before any effect. The client then gets the next token from its
/// [`TokenSource`], dials, and makes the same call once more. A second refusal is the call's answer. So
/// is the first one when no new connection can be made. A token from CCSD is also released again after
/// `grant-revoked` and `not-enrolled`.
///
/// With [`RereadBackend::redialing`] it outlives its connection too (feature
/// `melt-replica-stop-unknown-answer-retry`). A connection that answered `NotSent`, or lost the reply to a
/// submit, is not used again: the next call dials first, and is `NotSent` while that fails. `NotSent` is a request
/// never written, or a read, which has no effect, so such a call is made once more on the new connection. A submit
/// whose reply was lost is never sent again. A snapshot that was not made because the provider refused that new
/// connection, as it does after three refusals of an expired token have closed the old one, answers with the
/// provider's refusal (feature `melt-worker-credential-refusal-reason-and-ready-wait`).
pub struct RereadBackend {
    socket: PathBuf,
    token: TokenSource,
    timeouts: Option<ReadTimeouts>,
    /// Streams are opened on connections of their own.
    streams: bool,
    current: RwLock<Arc<Connection>>,
    redial: bool,
    /// The current connection failed. It is dialled again before it would be used.
    broken: AtomicBool,
    /// Why the provider refused the last such dial. `None` once a connection is made, or when the last dial failed
    /// for another reason.
    redial_refused: Mutex<Option<Refusal>>,
}

/// A connection, and which of the source's tokens opened it.
struct Connection {
    wire: Wire,
    token: u64,
}

fn connection(socket: &Path, streams: bool, (wire, token): Dialed) -> Connection {
    let wire = if streams {
        wire.with_stream_dialer(Arc::new(UnixStreamDialer::new(socket)))
    } else {
        wire
    };
    Connection { wire, token }
}

impl RereadBackend {
    /// Connect to the provider at `socket` with the token of `token`. No reply is waited for longer than
    /// `timeouts`, and `None` waits until the server answers or closes.
    pub fn new(
        socket: &Path,
        token: &TokenSource,
        timeouts: Option<ReadTimeouts>,
    ) -> Result<RereadBackend, String> {
        Self::open(socket, token, timeouts, false)
    }

    fn open(
        socket: &Path,
        token: &TokenSource,
        timeouts: Option<ReadTimeouts>,
        streams: bool,
    ) -> Result<RereadBackend, String> {
        let dialed = token.dial(socket, timeouts).map_err(|e| e.to_string())?;
        Ok(RereadBackend {
            current: RwLock::new(Arc::new(connection(socket, streams, dialed))),
            socket: socket.to_path_buf(),
            token: token.clone(),
            timeouts,
            streams,
            redial: false,
            broken: AtomicBool::new(false),
            redial_refused: Mutex::new(None),
        })
    }

    /// Dial again after the connection failed, for a caller that outlives it and does not reconnect itself.
    pub fn redialing(mut self) -> RereadBackend {
        self.redial = true;
        self
    }

    fn use_connection(&self, fresh: Connection) -> Arc<Connection> {
        let fresh = Arc::new(fresh);
        *self.current.write().unwrap_or_else(|p| p.into_inner()) = Arc::clone(&fresh);
        self.broken.store(false, Ordering::SeqCst);
        self.note_redial(None);
        fresh
    }

    fn note_redial(&self, refused: Option<Refusal>) {
        *self
            .redial_refused
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = refused;
    }

    fn drop_connection(&self) {
        if self.redial {
            self.broken.store(true, Ordering::SeqCst);
        }
    }

    /// The connection the next call is made on.
    fn live(&self) -> Result<Arc<Connection>, BackendError> {
        if self.broken.load(Ordering::SeqCst) {
            let dialed = self.token.dial(&self.socket, self.timeouts).map_err(|e| {
                self.note_redial(match &e {
                    DialError::Refused {
                        error: BackendError::Refused(r),
                        ..
                    } => Some(r.clone()),
                    _ => None,
                });
                BackendError::NotSent(e.to_string())
            })?;
            return Ok(self.use_connection(connection(&self.socket, self.streams, dialed)));
        }
        Ok(self
            .current
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }

    fn call<T>(&self, f: impl Fn(&Wire) -> Result<T, BackendError>) -> Result<T, BackendError> {
        match self.once(&f) {
            Err(BackendError::NotSent(_)) if self.redial => self.once(&f),
            other => other,
        }
    }

    fn once<T>(&self, f: &impl Fn(&Wire) -> Result<T, BackendError>) -> Result<T, BackendError> {
        let used = self.live()?;
        let answer = match f(&used.wire) {
            Err(e) if self.token.is_over(&e) => {
                let fresh = self
                    .token
                    .renew(used.token)
                    .ok()
                    .and_then(|()| self.token.dial_once(&self.socket, self.timeouts).ok());
                let Some(dialed) = fresh else {
                    return Err(e);
                };
                f(&self
                    .use_connection(connection(&self.socket, self.streams, dialed))
                    .wire)
            }
            other => other,
        };
        if matches!(answer, Err(BackendError::NotSent(_))) {
            self.drop_connection();
        }
        answer
    }

    /// [`WireBackend::attest`], under the same rule.
    pub fn attest(
        &self,
        incarnation: &fastenv::backend::IncarnationId,
    ) -> Result<Value, BackendError> {
        self.call(|b| b.attest(incarnation))
    }
}

/// A submit that was written and got no reply: the socket client reports it `unknown`, in these words.
fn reply_lost(op: &Operation) -> bool {
    matches!(&op.state, OperationState::Unknown { reason }
        if reason.starts_with("no reply after the request was sent"))
}

impl Backend for RereadBackend {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.call(|b| b.capabilities())
    }
    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        let op = self.call(|b| b.submit(env))?;
        // The connection is closed, or out of step with the replies on it.
        if reply_lost(&op) {
            self.drop_connection();
        }
        Ok(op)
    }
    fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.call(|b| b.operation(s, r))
    }
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        match self.call(|b| b.snapshot(scope)) {
            Err(BackendError::NotSent(why)) => {
                let refused = self
                    .redial_refused
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                Err(refused.map_or(BackendError::NotSent(why), BackendError::Refused))
            }
            other => other,
        }
    }
    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.call(|b| b.events(scope, after))
    }
    fn logs(&self, i: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
        self.call(|b| b.logs(i, from))
    }
    /// Only a backend that dials again on its own drops its connection ([`RereadBackend::redialing`]).
    fn renew_connection(&self) {
        self.drop_connection();
    }
}

/// Dial the operator's fastenv service socket with a job token.
fn dial_reread(socket: &Path, token: &TokenSource) -> Result<RereadBackend, String> {
    RereadBackend::open(socket, token, None, true)
}

/// The backend of a client whose token file did not exist when it was built. Every call is refused as not
/// sent, with the file named, so nothing starts and `NativeJobs::reconnect` dials once the file exists.
struct NoTokenYet {
    token_file: PathBuf,
}

impl NoTokenYet {
    fn refuse<T>(&self) -> Result<T, BackendError> {
        Err(BackendError::NotSent(format!(
            "no job token yet: {} does not exist, the operator has not enrolled this worker",
            self.token_file.display()
        )))
    }
}

impl Backend for NoTokenYet {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.refuse()
    }
    fn submit(&self, _: &Envelope) -> Result<Operation, BackendError> {
        self.refuse()
    }
    fn operation(&self, _: &SessionId, _: &RequestId) -> Result<Operation, BackendError> {
        self.refuse()
    }
    fn snapshot(&self, _: &Scope) -> Result<Snapshot, BackendError> {
        self.refuse()
    }
    fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
        self.refuse()
    }
    fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
        self.refuse()
    }
}

fn from_backend(e: BackendError) -> JobError {
    match e {
        BackendError::Refused(r) => unsupported(r),
        BackendError::NotSent(m) => JobError::Unavailable(m),
        other => JobError::Unknown(other.to_string()),
    }
}

/// Why the operator socket gave no job token or did not revoke one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantError {
    /// The operator answered no, with its reason (`refused <field>: <reason>`). Nothing was issued.
    Refused(String),
    /// The operator socket was not reached or its reply was unusable.
    Unavailable(String),
}

impl std::fmt::Display for GrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GrantError::Refused(m) | GrantError::Unavailable(m) => f.write_str(m),
        }
    }
}

/// The client of the operator socket's job verbs (`grant-job`, `revoke-job`): one token per job, naming that
/// job only. The policy (name prefix, lifetime cap) is the operator's record for the principal, not this client's.
pub struct JobGrantClient {
    operator_socket: PathBuf,
    principal: String,
}

impl JobGrantClient {
    pub fn new(operator_socket: &std::path::Path, principal: &str) -> Self {
        JobGrantClient {
            operator_socket: operator_socket.to_path_buf(),
            principal: principal.to_owned(),
        }
    }

    fn classify(why: String) -> GrantError {
        if why.starts_with("refused ") {
            GrantError::Refused(why)
        } else {
            GrantError::Unavailable(why)
        }
    }

    /// Ask for a token naming exactly `job`, valid for `ttl_secs`, and write it to `token_file` (mode 0600).
    /// The token goes nowhere else.
    pub fn grant(
        &self,
        job: &str,
        ttl_secs: u64,
        token_file: &std::path::Path,
    ) -> Result<(), GrantError> {
        self.grant_with_volumes(job, ttl_secs, &[], token_file)
    }

    /// [`Self::grant`] for a token that may also mount the named registered `volumes`, by exact name. Each must
    /// be on the server's live registry and owned by this principal, or the operator refuses
    /// (`volume-not-grantable`) and nothing is issued.
    pub fn grant_with_volumes(
        &self,
        job: &str,
        ttl_secs: u64,
        volumes: &[String],
        token_file: &std::path::Path,
    ) -> Result<(), GrantError> {
        let t = fastenv::watcher_token::request_grant_job_with_volumes(
            &self.operator_socket,
            &self.principal,
            job,
            ttl_secs,
            volumes,
        )
        .map_err(Self::classify)?;
        fastenv::watcher_token::write_token_file(token_file, &t.token)
            .map_err(|e| GrantError::Unavailable(format!("{}: {e}", token_file.display())))
    }

    /// Register a volume on the server's live registry for this principal (`register-volume`). The reply names the
    /// directory the controller populates and the job mounts, and whether this call made it (`created`: false is
    /// an identical shared read-only record that already existed). A refusal is named and nothing is made.
    pub fn register_volume(
        &self,
        id: &str,
        scope: &str,
        shared_readonly: bool,
        byte_budget: u64,
        inode_budget: u64,
    ) -> Result<fastenv::watcher_token::RegisteredVolume, GrantError> {
        fastenv::watcher_token::request_register_volume(
            &self.operator_socket,
            &self.principal,
            id,
            scope,
            shared_readonly,
            byte_budget,
            inode_budget,
        )
        .map_err(Self::classify)
    }

    /// Delete a registered volume, its data and its reservation (`unregister-volume`). A volume still attached is
    /// refused `attached` and nothing is removed.
    pub fn unregister_volume(&self, id: &str) -> Result<(), GrantError> {
        fastenv::watcher_token::request_unregister_volume(
            &self.operator_socket,
            &self.principal,
            id,
        )
        .map_err(Self::classify)
    }

    /// Revoke every token of `job`. Revoking a job with none is not an error.
    pub fn revoke(&self, job: &str) -> Result<usize, GrantError> {
        fastenv::watcher_token::request_revoke_job(&self.operator_socket, &self.principal, job)
            .map_err(Self::classify)
    }
}

impl NativeJobs {
    pub fn new(backend: Arc<dyn Backend>, deployment: &str, session: &str) -> Result<Self, String> {
        Ok(NativeJobs {
            backend: RwLock::new(backend),
            dial: None,
            deployment: DeploymentId::parse(deployment).map_err(|e| e.to_string())?,
            session: SessionId::parse(session).map_err(|e| e.to_string())?,
            op_wait: Duration::from_secs(10),
            #[cfg(any(test, debug_assertions))]
            defeat: std::sync::Mutex::new(JobDefeat::None),
        })
    }

    /// Connect to the operator's fastenv service socket with a job token, and run jobs on it. The socket's
    /// owner decides what the token may do. A socket or token that cannot be used is an error, never a fallback.
    ///
    /// A token file that does not exist yet is not an error (feature
    /// `fastenv-operator-enroll-controller-by-pid`): the worker starts first and the operator enrolls its pid
    /// afterwards, then writes the file. Until then every job call is refused as not sent, naming the file,
    /// and starts nothing. The first call after the file exists dials. A token file that exists and cannot
    /// be read, or a socket that cannot be reached, is still an error.
    pub fn connect(
        socket: &std::path::Path,
        token_file: &std::path::Path,
        deployment: &str,
        session: &str,
    ) -> Result<Self, String> {
        let token = TokenSource::File(token_file.to_path_buf());
        Self::connect_from(socket, &token, deployment, session)
    }

    /// [`Self::connect`] with the job token from `token`. A CCSD secret that cannot be released is an
    /// error: only a token file may be written after the worker starts.
    pub fn connect_from(
        socket: &std::path::Path,
        token: &TokenSource,
        deployment: &str,
        session: &str,
    ) -> Result<Self, String> {
        let backend: Arc<dyn Backend> = match token {
            TokenSource::File(file)
                if std::fs::metadata(file)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                Arc::new(NoTokenYet {
                    token_file: file.clone(),
                })
            }
            _ => Arc::new(dial_reread(socket, token)?),
        };
        let mut jobs = Self::new(backend, deployment, session)?;
        jobs.dial = Some(Dial {
            socket: socket.to_path_buf(),
            token: token.clone(),
        });
        Ok(jobs)
    }

    fn be(&self) -> Arc<dyn Backend> {
        self.backend
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Dial the socket again after the connection dropped. False when this client cannot (it was built over a
    /// given backend, the socket is gone, or the token cannot be read): the caller then keeps its error.
    fn reconnect(&self) -> bool {
        #[cfg(any(test, debug_assertions))]
        if self.defeat() == JobDefeat::NoReconnect {
            return false;
        }
        let Some(d) = &self.dial else {
            return false;
        };
        match dial_reread(&d.socket, &d.token) {
            Ok(b) => {
                *self.backend.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(b);
                true
            }
            Err(_) => false,
        }
    }

    /// A read-only call. One that was never written (or whose session ran out) is repeated once on a new
    /// connection. A read has no effect, so a repeat is always safe.
    fn read<T>(&self, f: impl Fn(&dyn Backend) -> Result<T, BackendError>) -> Result<T, JobError> {
        match f(self.be().as_ref()) {
            Err(BackendError::NotSent(_) | BackendError::SessionExpired) if self.reconnect() => {
                f(self.be().as_ref()).map_err(from_backend)
            }
            other => other.map_err(from_backend),
        }
    }

    pub fn with_op_wait(mut self, wait: Duration) -> Self {
        self.op_wait = wait;
        self
    }

    #[cfg(any(test, debug_assertions))]
    pub fn set_defeat(&self, d: JobDefeat) {
        *self.defeat.lock().unwrap() = d;
    }

    #[cfg(any(test, debug_assertions))]
    fn defeat(&self) -> JobDefeat {
        *self.defeat.lock().unwrap()
    }

    fn scope(&self, id: &str) -> Result<Scope, JobError> {
        Ok(Scope {
            deployment_id: self.deployment.clone(),
            service_id: ServiceId::parse(id).map_err(|e| JobError::Failed(e.to_string()))?,
        })
    }

    fn envelope(
        &self,
        id: &str,
        step: &str,
        expected: Option<fastenv::backend::Generation>,
        incarnation: Option<fastenv::backend::IncarnationId>,
        body: Mutation,
    ) -> Result<Envelope, JobError> {
        Ok(Envelope {
            protocol: PROTOCOL_VERSION,
            session: self.session.clone(),
            request: RequestId::parse(&request_id(self.session.as_str(), id, step))
                .map_err(|e| JobError::Failed(e.to_string()))?,
            scope: self.scope(id)?,
            expected_generation: expected,
            incarnation,
            body,
        })
    }

    /// Submit once. A request never written is sent again on a new connection. A request written whose reply was
    /// lost is reconciled: on a new connection the provider is asked for the stored operation under the same
    /// request ID, and the request is resent with that same ID only if the provider holds none.
    fn submit_reconciled(&self, env: &Envelope) -> Result<Operation, JobError> {
        let first = match self.be().submit(env) {
            Err(BackendError::NotSent(_) | BackendError::SessionExpired) if self.reconnect() => {
                self.be().submit(env)
            }
            other => other,
        }
        .map_err(from_backend)?;
        if reply_lost(&first) && self.reconnect() {
            match self.be().operation(&self.session, &env.request) {
                Ok(op) => return Ok(op),
                Err(BackendError::Refused(_)) => {
                    return self.be().submit(env).map_err(from_backend)
                }
                Err(_) => {}
            }
        }
        Ok(first)
    }

    /// Submit and wait for a settled answer. `Pending` past the wait is `Unknown`.
    fn send(&self, env: &Envelope) -> Result<Value, JobError> {
        let first = self.submit_reconciled(env)?;
        let started = Instant::now();
        let mut op: Operation = first;
        loop {
            match op.state {
                OperationState::Succeeded { result } => return Ok(result),
                OperationState::Failed { reason } => return Err(JobError::Failed(reason)),
                OperationState::Unknown { reason } => return Err(JobError::Unknown(reason)),
                OperationState::Pending => {
                    if started.elapsed() >= self.op_wait {
                        return Err(JobError::Unknown("still pending at the deadline".into()));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    // The request was written, so a read that fails leaves its outcome unknown.
                    op = self
                        .read(|b| b.operation(&self.session, &env.request))
                        .map_err(|e| JobError::Unknown(e.to_string()))?;
                }
            }
        }
    }

    /// Create, prepare and activate one service from a wire spec. Shared with [`crate::native_app`]: the same
    /// admission, the same idempotent request IDs and the same refusal of a credential mode that needs activation.
    pub(crate) fn start_wire(
        &self,
        id: &str,
        credentials_mode: &str,
        spec: ServiceSpec,
    ) -> Result<JobStart, JobError> {
        self.start_wire_at(id, credentials_mode, spec, None)
    }

    /// [`NativeJobs::start_wire`], with `replace` naming the generation of a scope the provider already holds: the
    /// first step is then a `replace` of that exact generation in place of a `create`. A provider keeps every scope
    /// it was given, so a job that runs again under the same name is a new generation of it.
    fn start_wire_at(
        &self,
        id: &str,
        credentials_mode: &str,
        spec: ServiceSpec,
        replace: Option<fastenv::backend::Generation>,
    ) -> Result<JobStart, JobError> {
        let caps = self.read(|b| b.capabilities())?;
        let credentialed = credentials_mode != "none";
        if credentialed && !caps.credential_modes.iter().any(|m| m == credentials_mode) {
            return Err(no_activation(
                credentials_mode,
                "the provider does not offer this mode",
            ));
        }
        let create = match replace {
            None => self.envelope(id, "create", None, None, Mutation::Create { spec })?,
            Some(g) => self.envelope(id, "replace", Some(g), None, Mutation::Replace { spec })?,
        };
        // Admit the whole plan before any side effect.
        caps.admit(&create).map_err(unsupported)?;
        let made = self.send(&create)?;
        let generation = made
            .get("generation")
            .and_then(Value::as_u64)
            .and_then(fastenv::backend::Generation::new);
        let prepare = self.envelope(id, "prepare", generation, None, Mutation::Prepare)?;
        caps.admit(&prepare).map_err(unsupported)?;
        let prepared = self.send(&prepare)?;
        let inc = incarnation_of(&prepared)?;
        let activate = self.envelope(
            id,
            "activate",
            generation,
            Some(inc.clone()),
            Mutation::Activate,
        )?;
        caps.admit(&activate).map_err(unsupported)?;
        let activated = self.send(&activate);
        if !credentialed {
            activated?;
            return Ok(JobStart {
                incarnation: inc.to_string(),
            });
        }
        // The receipt check: a credentialed job runs only if the provider says the activation consumed a receipt.
        let consumed =
            matches!(&activated, Ok(v) if v.get("receipt_consumed") == Some(&Value::Bool(true)));
        #[cfg(any(test, debug_assertions))]
        let consumed =
            consumed || (activated.is_ok() && self.defeat() == JobDefeat::SkipReceiptCheck);
        if consumed {
            return Ok(JobStart {
                incarnation: inc.to_string(),
            });
        }
        let why = match activated {
            // The outcome is not known: it is never retried as a new request, and the job is not stopped on a guess.
            Err(e @ (JobError::Unknown(_) | JobError::Unavailable(_))) => return Err(e),
            Err(e) => format!("the provider did not activate the job: {e}"),
            Ok(_) => "the activation succeeded and reported no consumed receipt".to_string(),
        };
        // Nothing may run without its credential. Stop the exact incarnation, then report what is missing.
        let _ = self.stop_wire(id, &inc.to_string(), 0);
        let _ = self.remove_wire(id, &inc);
        Err(no_activation(credentials_mode, &why))
    }

    /// Admit a create against the provider's capabilities without sending anything. A refusal names the field and the
    /// missing capability, so a caller can refuse a whole plan before its first side effect.
    pub(crate) fn admit_wire(
        &self,
        id: &str,
        credentials_mode: &str,
        spec: ServiceSpec,
    ) -> Result<(), JobError> {
        let caps = self.read(|b| b.capabilities())?;
        if credentials_mode != "none"
            && !caps.credential_modes.iter().any(|m| m == credentials_mode)
        {
            return Err(no_activation(
                credentials_mode,
                "the provider does not offer this mode",
            ));
        }
        let create = self.envelope(id, "create", None, None, Mutation::Create { spec })?;
        caps.admit(&create).map_err(unsupported)
    }

    /// The first step of a start this session already sent for `id`, as the provider stored it: a `create`, or a
    /// `replace` of the generation it named. `None` when the provider holds neither.
    fn first_step_sent(&self, id: &str) -> Option<FirstStep> {
        let stored = |step: &str| {
            let r = RequestId::parse(&request_id(self.session.as_str(), id, step)).ok()?;
            self.be().operation(&self.session, &r).ok()
        };
        if stored("create").is_some() {
            return Some(FirstStep::Create);
        }
        let op = stored("replace")?;
        let OperationState::Succeeded { result } = op.state else {
            return None;
        };
        let made = result.get("generation").and_then(Value::as_u64)?;
        fastenv::backend::Generation::new(made.checked_sub(1)?).map(FirstStep::Replace)
    }

    /// The provider's view of one service, or `None` when it holds none.
    pub(crate) fn view_of(
        &self,
        id: &str,
    ) -> Result<Option<fastenv::backend::ServiceView>, JobError> {
        let scope = self.scope(id)?;
        let snap = self.read(|b| b.snapshot(&scope))?;
        Ok(snap.services.into_iter().find(|s| s.scope == scope))
    }

    /// Stop the exact incarnation of one service. A stop of a process that already exited is the state wanted.
    pub(crate) fn stop_wire(
        &self,
        id: &str,
        incarnation: &str,
        grace_secs: u64,
    ) -> Result<(), JobError> {
        let inc = fastenv::backend::IncarnationId::parse(incarnation)
            .map_err(|e| JobError::Failed(e.to_string()))?;
        let env = self.envelope(
            id,
            &format!("stop:{incarnation}"),
            None,
            Some(inc),
            Mutation::Stop { grace_secs },
        )?;
        match self.send(&env) {
            Ok(_) => Ok(()),
            Err(JobError::Failed(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Remove an incarnation that ended, so an abandoned start leaves nothing behind. The provider refuses a
    /// remove of one still alive, which is the state wanted: the caller ignores the answer.
    fn remove_wire(&self, id: &str, inc: &fastenv::backend::IncarnationId) -> Result<(), JobError> {
        let env = self.envelope(
            id,
            &format!("remove:{inc}"),
            None,
            Some(inc.clone()),
            Mutation::Remove,
        )?;
        self.send(&env).map(|_| ())
    }

    /// Remove the exact incarnation of a job that ended, so the next job of the same name can be created. A job
    /// still alive is refused by the provider and stays as it is.
    pub fn remove_ended(&self, id: &str, incarnation: &str) -> Result<(), JobError> {
        let inc = fastenv::backend::IncarnationId::parse(incarnation)
            .map_err(|e| JobError::Failed(e.to_string()))?;
        self.remove_wire(id, &inc)
    }

    /// Remove a job the provider holds with its `create` and no incarnation: the client died between `create` and
    /// `prepare`. Nothing of it ran, and its name refuses a second `create`. The wire removes only an incarnation,
    /// so this makes one with `prepare`, which holds the process at its barrier before any image code, then stops
    /// and removes that exact incarnation. A `prepare` that fails leaves a failed incarnation, which is removed too.
    /// `Ok(false)` when the provider holds no such job. `held` is told each incarnation the `prepare` made, as soon
    /// as the provider names it, so a caller whose stop or remove then fails still knows the process it holds. An
    /// [`JobError::Unknown`] with `held` never called means the `prepare` may have made one nobody was told of.
    pub fn remove_unprepared(
        &self,
        id: &str,
        held: &mut dyn FnMut(&str),
    ) -> Result<bool, JobError> {
        let Some(v) = self.view_of(id)? else {
            return Ok(false);
        };
        if v.incarnation.is_some() || v.lifecycle != Lifecycle::Created {
            return Ok(false);
        }
        let prepare = self.envelope(
            id,
            "prepare-leftover",
            v.generation,
            None,
            Mutation::Prepare,
        )?;
        let inc = match self.send(&prepare) {
            Ok(result) => incarnation_of(&result)?,
            Err(e) => {
                // A view that cannot be read never replaces the `prepare`'s own error.
                let failed = self
                    .view_of(id)
                    .ok()
                    .flatten()
                    .filter(|v| v.lifecycle == Lifecycle::Failed)
                    .and_then(|v| v.incarnation);
                let Some(inc) = failed else {
                    return Err(e);
                };
                self.remove_wire(id, &inc)?;
                return Ok(true);
            }
        };
        held(&inc.to_string());
        self.stop_wire(id, &inc.to_string(), 0)?;
        self.remove_wire(id, &inc)?;
        Ok(true)
    }

    fn wire_spec(&self, job: &JobSpec) -> ServiceSpec {
        #[allow(unused_mut)]
        let mut profile = job.profile.clone();
        #[cfg(any(test, debug_assertions))]
        if self.defeat() == JobDefeat::WeakenProfile {
            profile = "native-service".into();
        }
        ServiceSpec {
            image: ImageRef {
                repository: job.image_repository.clone(),
                digest: job.image_digest.clone(),
            },
            command: job.command.clone(),
            env: job.env.clone(),
            network: NetworkSpec {
                egress: job.egress.clone(),
                ingress: Vec::new(),
            },
            limits: Limits {
                memory_bytes: Some(job.memory_bytes),
                cpus: job.cpus,
                pids: job.pids,
                disk_bytes: job.disk_bytes,
                wall_clock_secs: Some(job.wall_clock_secs),
            },
            tier: "grant".into(),
            profile,
            credentials: Credentials {
                mode: job.credentials_mode.clone(),
            },
            volumes: job
                .source_mount
                .iter()
                .map(|m| VolumeMount {
                    name: m.volume.clone(),
                    path: m.path.clone(),
                    read_only: true,
                    before_service: None,
                })
                .chain(job.output_mount.iter().map(|m| VolumeMount {
                    name: m.volume.clone(),
                    path: m.path.clone(),
                    read_only: false,
                    before_service: None,
                }))
                .chain(job.broker_mount.iter().map(|m| VolumeMount {
                    name: m.volume.clone(),
                    path: m.path.clone(),
                    read_only: self.broker_read_only(),
                    before_service: None,
                }))
                .collect(),
            files: Vec::new(),
            readiness: None,
            incarnation_env: None,
            image_user: job.image_user,
        }
    }
}

impl NativeJobs {
    /// What the provider lists, unabridged.
    pub(crate) fn provider_capabilities(&self) -> Result<Capabilities, JobError> {
        self.read(|b| b.capabilities())
    }

    /// [`JobHost::start`], with `extra` mounts after the ones `job` names. The caller checked that none of them
    /// meets another (`forge_jobs::ForgeJobs::plan`).
    pub(crate) fn start_with_mounts(
        &self,
        job: &JobSpec,
        extra: &[VolumeMount],
    ) -> Result<JobStart, JobError> {
        if self.broker_read_only() {
            admit_broker_mount(job)?;
        }
        // A provider keeps a scope after its incarnation ended, and refuses a second `create` of it
        // (`already-exists`). A job that ran before under this name, such as each tool job of a snapshot, is
        // started again as a `replace` of the generation the provider holds. A retry of this session's own start
        // resends the same first request, so it starts nothing new. A job still alive is never replaced: its
        // `create` is refused by the provider.
        let replace = match self.first_step_sent(&job.id) {
            Some(FirstStep::Create) => None,
            Some(FirstStep::Replace(g)) => Some(g),
            None => match self.view_of(&job.id)? {
                Some(v)
                    if matches!(
                        v.lifecycle,
                        Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
                    ) =>
                {
                    v.generation
                }
                _ => None,
            },
        };
        #[cfg(any(test, debug_assertions))]
        let replace = if self.defeat() == JobDefeat::CreateOverEndedJob {
            None
        } else {
            replace
        };
        let mut spec = self.wire_spec(job);
        spec.volumes.extend_from_slice(extra);
        self.start_wire_at(&job.id, &job.credentials_mode, spec, replace)
    }

    /// A broker mount is always read-only. Only the defeat run mounts it writable and skips its refusals.
    fn broker_read_only(&self) -> bool {
        #[cfg(any(test, debug_assertions))]
        if self.defeat() == JobDefeat::WritableBrokerMount {
            return false;
        }
        true
    }
}

/// The broker mount's rules, before any side effect: it never names the source or the output volume, and never
/// shares a path with either, so a broker socket is never reached through a writable mount.
fn admit_broker_mount(job: &JobSpec) -> Result<(), JobError> {
    let Some(b) = &job.broker_mount else {
        return Ok(());
    };
    let refuse = |reason: String| JobError::Unsupported {
        field: "broker_mount".into(),
        reason,
        missing: None,
    };
    for (what, m) in [("source", &job.source_mount), ("output", &job.output_mount)] {
        let Some(m) = m else { continue };
        if m.volume == b.volume {
            return Err(refuse(format!(
                "volume {} is the {what} volume; a broker volume holds only broker sockets and is mounted read-only",
                b.volume
            )));
        }
        if m.path.trim_end_matches('/') == b.path.trim_end_matches('/') {
            return Err(refuse(format!(
                "path {} is the {what} mount's path; a broker volume is mounted read-only at a path of its own",
                b.path
            )));
        }
    }
    Ok(())
}

fn incarnation_of(v: &Value) -> Result<fastenv::backend::IncarnationId, JobError> {
    v.get("incarnation")
        .and_then(Value::as_str)
        .ok_or_else(|| JobError::Unknown("the provider named no incarnation".into()))
        .and_then(|s| {
            fastenv::backend::IncarnationId::parse(s).map_err(|e| JobError::Unknown(e.to_string()))
        })
}

impl JobHost for NativeJobs {
    fn capabilities(&self) -> Result<JobCapabilities, JobError> {
        let c = self.read(|b| b.capabilities())?;
        Ok(JobCapabilities {
            provider: c.provider,
            profiles: c.profiles,
            credential_modes: c.credential_modes,
            egress_endpoints: c.egress_endpoints,
        })
    }

    fn start(&self, job: &JobSpec) -> Result<JobStart, JobError> {
        self.start_with_mounts(job, &[])
    }

    fn observe(&self, id: &str) -> Result<JobObservation, JobError> {
        let scope = self.scope(id)?;
        let snap = self.read(|b| b.snapshot(&scope))?;
        let Some(v) = snap.services.iter().find(|s| s.scope == scope) else {
            return Ok(JobObservation {
                phase: JobPhase::Absent,
                incarnation: None,
                exit: None,
                note: None,
            });
        };
        let phase = match v.lifecycle {
            Lifecycle::Created
            | Lifecycle::Preparing
            | Lifecycle::Prepared
            | Lifecycle::Activating => JobPhase::Starting,
            Lifecycle::Running => JobPhase::Running,
            Lifecycle::Stopping => JobPhase::Stopping,
            Lifecycle::Exited => JobPhase::Exited,
            Lifecycle::Removed => JobPhase::Removed,
            Lifecycle::Failed => JobPhase::Failed,
            Lifecycle::Uncertain => JobPhase::Uncertain,
        };
        Ok(JobObservation {
            phase,
            incarnation: v.incarnation.as_ref().map(|i| i.to_string()),
            exit: v.exit.map(|e| match e {
                ExitView::Code(c) => JobExit::Code(c),
                ExitView::Signal(s) => JobExit::Signal(s),
                ExitView::Unobserved => JobExit::Unobserved,
            }),
            note: v.note.clone(),
        })
    }

    fn logs(&self, incarnation: &str) -> Result<String, JobError> {
        let inc = fastenv::backend::IncarnationId::parse(incarnation)
            .map_err(|e| JobError::Failed(e.to_string()))?;
        let stream = self.read(|b| {
            b.logs(
                &inc,
                LogCursor {
                    segment: 0,
                    offset: 0,
                },
            )
        })?;
        let mut out = String::new();
        let until = Instant::now() + self.op_wait.min(Duration::from_secs(5));
        loop {
            match stream.next(Duration::from_millis(100)) {
                Next::Item(StreamItem::Item(chunk)) => {
                    out.push_str(&chunk.text);
                    if out.len() >= MAX_LOG_BYTES {
                        let mut cut = MAX_LOG_BYTES;
                        while !out.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        out.truncate(cut);
                        stream.cancel();
                        break;
                    }
                }
                Next::Item(_) => {}
                // Nothing yet. A stream of a finished job ends by itself, so wait for its end up to the bound.
                Next::Idle => {
                    if Instant::now() >= until {
                        stream.cancel();
                        break;
                    }
                }
                Next::End(_) => break,
            }
        }
        Ok(out)
    }

    fn stop(&self, id: &str, incarnation: &str, grace_secs: u64) -> Result<(), JobError> {
        #[cfg(any(test, debug_assertions))]
        if self.defeat() == JobDefeat::SkipStop {
            return Ok(());
        }
        let inc = fastenv::backend::IncarnationId::parse(incarnation)
            .map_err(|e| JobError::Failed(e.to_string()))?;
        let env = self.envelope(
            id,
            &format!("stop:{incarnation}"),
            None,
            Some(inc),
            Mutation::Stop { grace_secs },
        )?;
        match self.send(&env) {
            Ok(_) => Ok(()),
            // The provider refuses a stop of a process that already exited: that is the state wanted.
            Err(JobError::Failed(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_job_fixture::{serve_checked, FixtureProvider, LineCheck};
    use std::sync::Mutex;

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// ADVISORY (fixture): the real wire client against the fixture provider, behind a check that refuses
    /// every operation line whose token is not the one named live, with the gate's own reply shape.
    #[test]
    fn grant_expired_rereads_the_token_file_and_retries_once() {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let dir = Dir(base.join(format!("nj-exp-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let (socket, token_file) = (dir.0.join("s"), dir.0.join("t"));
        let live = Arc::new(Mutex::new("first".to_owned()));
        // The token of every operation line, in order. The hello of a new connection is not one.
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let (l, s) = (Arc::clone(&live), Arc::clone(&seen));
        serve_checked(&socket, Arc::new(FixtureProvider::new()), move |_| {
            let (live, seen) = (Arc::clone(&l), Arc::clone(&s));
            let check: LineCheck = Box::new(move |line| {
                let v: Value = serde_json::from_str(line).ok()?;
                if v.get("hello").is_some() {
                    return None;
                }
                let token = v["token"].as_str()?.to_owned();
                seen.lock().unwrap().push(token.clone());
                (token != *live.lock().unwrap()).then(|| {
                    serde_json::json!({"ok": false, "error": {
                        "kind": "refused", "message": fastenv::socket_grant::GRANT_EXPIRED }})
                    .to_string()
                })
            });
            check
        })
        .unwrap();
        std::fs::write(&token_file, "first\n").unwrap();
        let jobs = NativeJobs::connect(
            &socket,
            &token_file,
            "shop",
            "00000000-0000-4000-8000-000000000001",
        )
        .unwrap();
        jobs.observe("web").unwrap();

        // The token is renewed under the client, and the one it holds expires.
        std::fs::write(&token_file, "second\n").unwrap();
        *live.lock().unwrap() = "second".to_owned();
        seen.lock().unwrap().clear();
        jobs.observe("web")
            .expect("the call is retried with the reread token");
        assert_eq!(*seen.lock().unwrap(), ["first", "second"]);

        // The file holds nothing newer: one retry, and the call fails naming the refusal.
        *live.lock().unwrap() = "third".to_owned();
        seen.lock().unwrap().clear();
        let why = jobs.observe("web").unwrap_err().to_string();
        assert!(why.contains(fastenv::socket_grant::GRANT_EXPIRED), "{why}");
        assert_eq!(*seen.lock().unwrap(), ["second", "second"]);
    }

    /// ADVISORY (fixture): as above with a token that comes from a credential manager. The connection's
    /// first line is refused too, as the real gate refuses it.
    #[test]
    fn a_released_token_is_released_again_only_after_the_provider_refuses_it() {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let dir = Dir(base.join(format!("nj-rel-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let socket = dir.0.join("s");
        // The token the provider admits, the one the manager releases, and the refusal for any other.
        let live = Arc::new(Mutex::new("first".to_owned()));
        let stored = Arc::new(Mutex::new(Ok("first".to_owned())));
        let reason = Arc::new(Mutex::new(fastenv::socket_grant::GRANT_EXPIRED));
        let (l, why) = (Arc::clone(&live), Arc::clone(&reason));
        serve_checked(&socket, Arc::new(FixtureProvider::new()), move |_| {
            let (live, why) = (Arc::clone(&l), Arc::clone(&why));
            let check: LineCheck = Box::new(move |line| {
                let v: Value = serde_json::from_str(line).ok()?;
                (v["token"].as_str()? != *live.lock().unwrap()).then(|| {
                    serde_json::json!({"ok": false, "error": {
                        "kind": "refused", "message": *why.lock().unwrap() }})
                    .to_string()
                })
            });
            check
        })
        .unwrap();
        let releases = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (s, n) = (Arc::clone(&stored), Arc::clone(&releases));
        let token = TokenSource::ccsd(dir.0.join("c"), "/p".into(), move || {
            n.fetch_add(1, Ordering::SeqCst);
            let next: Result<String, String> = s.lock().unwrap().clone();
            next.map(zeroize::Zeroizing::new)
        });
        let connect = || {
            NativeJobs::connect_from(
                &socket,
                &token,
                "shop",
                "00000000-0000-4000-8000-000000000001",
            )
        };
        let jobs = connect().unwrap();
        jobs.observe("web").unwrap();
        // A second client of the same source, and calls on both, ask for nothing more.
        connect().unwrap().observe("web").unwrap();
        assert_eq!(releases.load(Ordering::SeqCst), 1);

        for (n, over) in crate::fastenv_token::TOKEN_OVER.iter().enumerate() {
            let next = format!("token-{n}");
            *live.lock().unwrap() = next.clone();
            *stored.lock().unwrap() = Ok(next);
            *reason.lock().unwrap() = over;
            let before = releases.load(Ordering::SeqCst);
            jobs.observe("web")
                .unwrap_or_else(|e| panic!("{over}: {e}"));
            connect().unwrap().observe("web").unwrap();
            assert_eq!(releases.load(Ordering::SeqCst), before + 1, "{over}");
        }

        // A release that fails keeps the refusal, and a later dial still names both.
        *live.lock().unwrap() = "gone".to_owned();
        *reason.lock().unwrap() = fastenv::socket_grant::GRANT_EXPIRED;
        *stored.lock().unwrap() = Err("the manager said no".to_owned());
        let why = jobs.observe("web").unwrap_err().to_string();
        assert!(why.contains(fastenv::socket_grant::GRANT_EXPIRED), "{why}");
        for _ in 0..2 {
            let why = connect().err().expect("refused");
            assert!(
                why.contains(fastenv::socket_grant::GRANT_EXPIRED)
                    && why.contains("the manager said no"),
                "{why}"
            );
        }
        assert!(!format!("{token:?}").contains("token-"));

        // The failed release is not asked again until the pause has passed.
        let asked = releases.load(Ordering::SeqCst);
        for _ in 0..20 {
            assert!(connect().is_err());
        }
        assert_eq!(releases.load(Ordering::SeqCst), asked);

        // A release that brings a token which is already over is followed by another one, after the pause
        // when it brought the same token again.
        std::thread::sleep(crate::fastenv_token::RELEASE_PAUSE);
        *stored.lock().unwrap() = Ok("dead".to_owned());
        assert!(jobs.observe("web").is_err());
        for _ in 0..20 {
            assert!(connect().is_err());
        }
        let asked_dead = releases.load(Ordering::SeqCst);
        assert!(asked_dead <= asked + 3, "{asked} then {asked_dead}");
        std::thread::sleep(crate::fastenv_token::RELEASE_PAUSE);
        *stored.lock().unwrap() = Ok("gone".to_owned());
        jobs.observe("web").unwrap();
        assert_eq!(releases.load(Ordering::SeqCst), asked_dead + 1);

        // A token bound to another process is never released again, and the question about it says so.
        let timeouts = ReadTimeouts::uniform(std::time::Duration::from_secs(5));
        assert_eq!(token.refusal(&socket, timeouts), None);
        *live.lock().unwrap() = "mine".to_owned();
        *reason.lock().unwrap() = fastenv::socket_grant::TOKEN_AUDIENCE_MISMATCH;
        let before = releases.load(Ordering::SeqCst);
        let why = token.refusal(&socket, timeouts).expect("over");
        assert!(
            why.contains(fastenv::socket_grant::TOKEN_AUDIENCE_MISMATCH) && why.contains("/p"),
            "{why}"
        );
        assert_eq!(releases.load(Ordering::SeqCst), before);
        let file = dir.0.join("token");
        std::fs::write(&file, "gone").unwrap();
        assert_eq!(TokenSource::File(file).refusal(&socket, timeouts), None);
    }
}
