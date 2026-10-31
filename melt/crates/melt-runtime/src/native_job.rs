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
//! - A source mount is a read-only volume. The native server does not mount a volume into a job yet, so it
//!   refuses such a job by name (`volumes` or `launcher`). That refusal is surfaced as unsupported.
//! - `ccsd-proxy` and `file` credentials are admitted or refused by the provider's capabilities alone. This
//!   module runs no activation, so a provider that lists `ccsd-proxy` still has nothing activated here: the job
//!   is refused as unsupported (`credentials.activation`) instead of started without its credential.
//!
//! Evidence: `tests/native_job.rs` runs it against a stateful provider double (advisory). No real container ran.

use fastenv::backend::{
    Backend, BackendError, Credentials, DeploymentId, Envelope, ExitView, ImageRef, Lifecycle,
    Limits, LogCursor, Mutation, NetworkSpec, Next, Operation, OperationState, RequestId, Scope,
    ServiceId, ServiceSpec, SessionId, StreamItem, UnixStreamDialer, UnixTransport, VolumeMount,
    WireBackend, PROTOCOL_VERSION,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    /// The deadline the provider enforces.
    pub wall_clock_secs: u64,
    /// A read-only volume of the pinned source, mounted at this path.
    pub source_mount: Option<SourceMount>,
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
}

pub struct NativeJobs {
    backend: Arc<dyn Backend>,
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

fn from_backend(e: BackendError) -> JobError {
    match e {
        BackendError::Refused(r) => unsupported(r),
        BackendError::NotSent(m) => JobError::Unavailable(m),
        other => JobError::Unknown(other.to_string()),
    }
}

impl NativeJobs {
    pub fn new(backend: Arc<dyn Backend>, deployment: &str, session: &str) -> Result<Self, String> {
        Ok(NativeJobs {
            backend,
            deployment: DeploymentId::parse(deployment).map_err(|e| e.to_string())?,
            session: SessionId::parse(session).map_err(|e| e.to_string())?,
            op_wait: Duration::from_secs(10),
            #[cfg(any(test, debug_assertions))]
            defeat: std::sync::Mutex::new(JobDefeat::None),
        })
    }

    /// Connect to the operator's fastenv service socket with a job token, and run jobs on it. The socket's
    /// owner decides what the token may do. A socket or token that cannot be used is an error, never a fallback.
    pub fn connect(
        socket: &std::path::Path,
        token_file: &std::path::Path,
        deployment: &str,
        session: &str,
    ) -> Result<Self, String> {
        let token = std::fs::read_to_string(token_file)
            .map_err(|e| format!("cannot read the job token {}: {e}", token_file.display()))?;
        let t = UnixTransport::connect(socket).map_err(|e| {
            format!(
                "cannot reach the fastenv service at {}: {e}",
                socket.display()
            )
        })?;
        let backend = WireBackend::connect_with_token(t, &[PROTOCOL_VERSION], token.trim())
            .map_err(|e| format!("the fastenv service refused the connection: {e}"))?
            .with_stream_dialer(Arc::new(UnixStreamDialer::new(socket)));
        Self::new(Arc::new(backend), deployment, session)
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

    /// Submit and wait for a settled answer. `Pending` past the wait is `Unknown`.
    fn send(&self, env: &Envelope) -> Result<Value, JobError> {
        let first = self.backend.submit(env).map_err(from_backend)?;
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
                    op = self
                        .backend
                        .operation(&self.session, &env.request)
                        .map_err(from_backend)?;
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
        if credentials_mode != "none" {
            // Activation is not wired to jobs. A mode that needs it would start the job without its credential.
            return Err(JobError::Unsupported {
                field: "credentials.activation".into(),
                reason: format!(
                    "mode {credentials_mode:?} needs an activation this client does not run; the job is not started without it"
                ),
                missing: Some(format!("credentials:{credentials_mode}")),
            });
        }
        let caps = self.backend.capabilities().map_err(from_backend)?;
        let create = self.envelope(id, "create", None, None, Mutation::Create { spec })?;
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
        self.send(&activate)?;
        Ok(JobStart {
            incarnation: inc.to_string(),
        })
    }

    /// Admit a create against the provider's capabilities without sending anything. A refusal names the field and the
    /// missing capability, so a caller can refuse a whole plan before its first side effect.
    pub(crate) fn admit_wire(
        &self,
        id: &str,
        credentials_mode: &str,
        spec: ServiceSpec,
    ) -> Result<(), JobError> {
        if credentials_mode != "none" {
            return Err(JobError::Unsupported {
                field: "credentials.activation".into(),
                reason: format!(
                    "mode {credentials_mode:?} needs an activation this client does not run"
                ),
                missing: Some(format!("credentials:{credentials_mode}")),
            });
        }
        let caps = self.backend.capabilities().map_err(from_backend)?;
        let create = self.envelope(id, "create", None, None, Mutation::Create { spec })?;
        caps.admit(&create).map_err(unsupported)
    }

    /// The provider's view of one service, or `None` when it holds none.
    pub(crate) fn view_of(
        &self,
        id: &str,
    ) -> Result<Option<fastenv::backend::ServiceView>, JobError> {
        let scope = self.scope(id)?;
        let snap = self.backend.snapshot(&scope).map_err(from_backend)?;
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
                disk_bytes: None,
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
                })
                .collect(),
            files: Vec::new(),
            readiness: None,
        }
    }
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
        let c = self.backend.capabilities().map_err(from_backend)?;
        Ok(JobCapabilities {
            provider: c.provider,
            profiles: c.profiles,
            credential_modes: c.credential_modes,
            egress_endpoints: c.egress_endpoints,
        })
    }

    fn start(&self, job: &JobSpec) -> Result<JobStart, JobError> {
        self.start_wire(&job.id, &job.credentials_mode, self.wire_spec(job))
    }

    fn observe(&self, id: &str) -> Result<JobObservation, JobError> {
        let scope = self.scope(id)?;
        let snap = self.backend.snapshot(&scope).map_err(from_backend)?;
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
        let stream = self
            .backend
            .logs(
                &inc,
                LogCursor {
                    segment: 0,
                    offset: 0,
                },
            )
            .map_err(from_backend)?;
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
