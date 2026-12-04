//! The scheduler's `Launcher` over a `fastenv::backend::Backend` (the native provider).
//!
//! Canonical: `melt/docs/design/scheduler.md` ("The launcher and queue adapters, as implemented"),
//! `melt/docs/design/deploy.md` ("Native deployment client, as implemented"), and
//! `crates/fastenv/docs/service-seam.md` ("The controller and replica reservations, as implemented").
//!
//! Plan: melt-scheduler-launcher-and-queue-adapters.
//!
//! Rules this file keeps:
//! - Every call after the start names an exact incarnation. An incarnation is resolved to its replica only
//!   through the controller authority's record ([`Authority::replicas`]), never by looking a service name up in
//!   the provider. An incarnation the authority does not bind is refused, not guessed.
//! - A start is bound to the controller epoch and the reservation. It runs only while the authority still holds
//!   the epoch the replica was reserved under ([`Authority::held_epoch`]). A stale epoch starts nothing. The
//!   request IDs derive from the session, the replica, the epoch and the step, so a retry after a crash resends
//!   the same request and the provider returns the stored operation.
//! - The provider ends a session 24 hours after it opened, so the launcher opens a new one before the current one
//!   is [`SESSION_MAX_AGE`] old (feature `melt-scheduler-session-renewal-and-socket-timeout`). Only this session
//!   rotates: the controller lease keeps its own.
//! - One replica is one provider service, named from the replica ID ([`service_for`]). The reservation, not the
//!   name, is the authority. A process under that name that the authority does not bind is an orphan:
//!   [`NativeLauncher::reconcile_orphans`] adopts it (by incarnation, through `lookup`), stops it by its exact
//!   incarnation, or reports it. It is never silently ignored.
//! - An unobserved answer is `Unknown`, never `Known(None)`. A provider error that may have applied the request
//!   is `LaunchError::Unknown` and the capacity stays held.
//! - The launcher owns `MELT_WORKER_ID`, `MELT_AGENT_TYPE` and `MELT_INCARNATION_ID`, and a template that sets
//!   one, or sets `incarnation_env`, is refused. The incarnation is allocated by the provider at `prepare`, after
//!   the spec is fixed, so every replica spec asks the provider to hand it over: `incarnation_env:
//!   MELT_INCARNATION_ID` (feature `melt-native-provider-typical-app-profile`). A provider that does not declare
//!   `Capabilities::incarnation_env` refuses the create by name (`incarnation-env`), and the start fails. It
//!   never starts a worker that cannot register. Image tree and volume data inside the job are not mounted by
//!   the provider yet, so a template that needs them is refused by the provider.
//!
//! - Replica credentials (feature `melt-deploy-scaled-worker-credentials`). With a [`ReplicaCredentials`] set,
//!   the create carries its environment (a lease socket, never a secret) and its volume mounts (the read-only
//!   lease volume the socket is reached through), the credential is issued and enrolled
//!   for the exact incarnation after `prepare` and before `activate`, and an incarnation that fails to enroll is
//!   removed, never activated. Once a bound incarnation is known stopped, or a prepared one was removed, its
//!   enrollment is revoked, and a revocation that fails fails the stop, so the capacity stays held and the next
//!   stop retries it.
//!
//! Evidence: `crates/melt-runtime/tests/scheduler_launcher.rs` runs the real `fastenv::reservations::Reservations`
//! authority against a stateful provider double. That is advisory developer-host evidence. No real container ran.

use crate::provider_migration::Observed;
use crate::scheduler_controller::{LaunchError, Launcher, STOP_RETRY_EVERY, STOP_TRIES};
use fastenv::backend::{
    Backend, BackendError, DeploymentId, Envelope, Generation, IncarnationId, Lifecycle, Mutation,
    OperationState, RequestId, Scope, ServiceId, ServiceSpec, ServiceView, SessionId,
    PROTOCOL_VERSION,
};
use fastenv::journal::{Clock, SystemClock};
use fastenv::reservations::{Replica, ReplicaState, Reservations};
use sha2::{Digest as _, Sha256};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Environment names the launcher owns. A template that sets one is refused.
pub const ENV_WORKER_ID: &str = "MELT_WORKER_ID";
pub const ENV_AGENT_TYPE: &str = "MELT_AGENT_TYPE";
pub const ENV_INCARNATION_ID: &str = "MELT_INCARNATION_ID";

/// The environment variable a launch hands the worker its first task in (`melt-initial-task-payload-at-launch`).
/// `melt-worker` reads the same name (`melt_worker::ENV_INITIAL_TASK`, pinned by a test in melt-cli).
pub const ENV_INITIAL_TASK: &str = "MELT_INITIAL_TASK";

/// The initial-task option of one worker type: off unless set (`melt-initial-task-payload-at-launch`). With it
/// set, each launch asks the [`InitialTaskSource`] to pre-claim the oldest runnable task for the new replica and
/// resolve its payload `payload`, and carries the result in `MELT_INITIAL_TASK`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitialTaskOption {
    /// The one payload name to resolve, `[a-z0-9][a-z0-9_.-]{0,63}`.
    pub payload: String,
    /// The lease the pre-claim takes, 5 to 3600 seconds like `claim_secs`. The worker's first heartbeat extends it.
    pub lease_secs: u32,
}

impl InitialTaskOption {
    pub fn check(&self) -> Result<(), String> {
        let b = self.payload.as_bytes();
        let name_ok = !b.is_empty()
            && b.len() <= 64
            && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
            && b.iter().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'.' | b'-')
            });
        if !name_ok {
            return Err(format!(
                "initial task payload name {:?} must be [a-z0-9][a-z0-9_.-]{{0,63}}",
                self.payload
            ));
        }
        if !(5..=3600).contains(&self.lease_secs) {
            return Err(format!(
                "initial task lease {} must be 5 to 3600 seconds",
                self.lease_secs
            ));
        }
        Ok(())
    }
}

/// Why a launch carries no initial task. Each is named in the launch outcome. The launch continues as the default
/// register-then-claim path and the task is never silently dropped or replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialRefusal {
    /// The payload bytes do not have the SHA-256 or length the source declared.
    HashMismatch,
    /// The payload, or the whole bundle, is over a bound.
    OverBound,
    /// The source has no payload under the configured name, or there is no source.
    NoSource,
    /// No pending task was runnable for the replica.
    NoTask,
    /// The provider cannot hand a job a launch environment, so nothing was claimed.
    NoChannel,
}

impl InitialRefusal {
    pub fn name(self) -> &'static str {
        match self {
            InitialRefusal::HashMismatch => "hash_mismatch",
            InitialRefusal::OverBound => "over_bound",
            InitialRefusal::NoSource => "no_source",
            InitialRefusal::NoTask => "no_task",
            InitialRefusal::NoChannel => "no_channel",
        }
    }
}

/// The first task of a launch, pre-claimed for one replica. `env_value` holds the claim token and the inline
/// payload bytes, so it is never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct InitialTask {
    pub task_id: String,
    /// The `MELT_INITIAL_TASK` value.
    pub env_value: String,
    pub sha256: String,
    /// True when the payload bytes ride in `env_value`.
    pub inline: bool,
}

impl std::fmt::Debug for InitialTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitialTask")
            .field("task_id", &self.task_id)
            .field("env_value", &"<redacted>")
            .field("sha256", &self.sha256)
            .field("inline", &self.inline)
            .finish()
    }
}

/// Where a launch gets its first task. The API server implements it in process (`melt-cli` wires it, because
/// melt-runtime has no melt-queue dependency): it pre-claims the oldest runnable task of `agent_type` for
/// `worker_id` (the replica id) and resolves the task's payload `payload` through the app's payload source.
pub trait InitialTaskSource: Send + Sync {
    fn preclaim(
        &self,
        agent_type: &str,
        worker_id: &str,
        payload: &str,
        lease_secs: u32,
    ) -> Result<InitialTask, InitialRefusal>;
}

/// What a launch did about its initial task, for the replica it started. Read with
/// [`NativeLauncher::initial_outcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitialOutcome {
    /// The launch carried the task. It rides in `MELT_INITIAL_TASK`.
    Carried {
        task_id: String,
        inline: bool,
        sha256: String,
    },
    /// The launch carried nothing, for this reason, and continued as the default path.
    Refused(InitialRefusal),
}

/// What the launcher needs from the controller authority. FastEnv owns the answers.
pub trait Authority: Send + Sync {
    /// The epoch the authority holds for this controller right now.
    fn held_epoch(&self) -> Option<u64>;
    /// Every replica reservation of the deployment, in every state.
    fn replicas(&self) -> Result<Vec<Replica>, String>;
}

/// The authority over the real `fastenv::reservations::Reservations`.
pub struct ReservationsAuthority {
    pub reservations: Arc<Reservations>,
    pub principal: String,
    pub deployment: DeploymentId,
}

impl Authority for ReservationsAuthority {
    fn held_epoch(&self) -> Option<u64> {
        self.reservations
            .held_epoch(&self.principal, &self.deployment)
    }
    fn replicas(&self) -> Result<Vec<Replica>, String> {
        Ok(self
            .reservations
            .replicas_of(&self.principal, &self.deployment))
    }
}

/// The credential a scaled replica starts with (feature `melt-deploy-scaled-worker-credentials`). The launcher
/// calls it at three fixed points of a start and a stop. `melt-cli` implements it over the queue API and a
/// melt-cred lease socket. The implementation owns the names [`ReplicaCredentials::owned_env`] lists.
pub trait ReplicaCredentials: Send + Sync {
    /// Environment names this implementation writes. A template that sets one is refused.
    fn owned_env(&self) -> Vec<String>;
    /// The environment the replica's create carries. It names where the credential is served, never a secret.
    fn env(&self, replica: &Replica) -> Result<std::collections::BTreeMap<String, String>, String>;
    /// The volume mounts the replica's create carries, so the place `env` names is reachable inside the job: the
    /// lease volume, read-only (feature `melt-deploy-replica-lease-socket-on-provider-volume`). None by default,
    /// for a provider that shares the host filesystem.
    fn volumes(&self) -> Vec<fastenv::backend::VolumeMount> {
        Vec::new()
    }
    /// Issue the exact incarnation its credential and enroll it, after `prepare` and before `activate`. An error
    /// means the incarnation must not run.
    fn enroll(&self, replica: &Replica, incarnation: &IncarnationId) -> Result<(), String>;
    /// Revoke the incarnation's enrollment and stop serving its credential. Revoking an incarnation that holds
    /// no enrollment is `Ok`.
    fn revoke(&self, replica: &Replica, incarnation: &IncarnationId) -> Result<(), String>;
}

/// What to do with a process found under a bound replica's name that the authority does not bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanPolicy {
    /// Report it. Nothing is stopped.
    Report,
    /// Stop it by its exact incarnation, then report that it was stopped.
    Stop,
}

/// A deliberately broken launcher, for the defeat runs. Compiled in tests and debug builds only.
#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LauncherDefeat {
    #[default]
    None,
    /// `stop` acts on whatever incarnation holds the replica's service name, not on the incarnation named.
    ActByServiceName,
    /// `start` does not check the controller epoch.
    DropEpochFence,
    /// Every read of a name's views keeps only the first listed incarnation (the launcher before the orphan
    /// finding of `melt-scheduler-real-recovery-run` was closed).
    FirstViewOnly,
    /// Every stop of an incarnation is asked under one request ID, so a failed answer is read back for good.
    ReuseStopRequest,
    /// A stop with no answer keeps its request ID and the provider's state is not read after it (the launcher
    /// before `melt-replica-stop-unknown-answer-retry`).
    KeepUnansweredStop,
    /// A name the provider lists nothing under is taken as a stopped incarnation, by `stop` and after a stop with no
    /// answer.
    ReadEmptyAsGone,
}

/// No provider mutation is started under a session this old. The provider ends it at 24 hours
/// ([`fastenv::backend::SESSION_RETRY_WINDOW`]).
pub const SESSION_MAX_AGE: Duration = Duration::from_secs(23 * 60 * 60);

/// The provider session new mutations are sent under.
struct ProviderSession {
    id: SessionId,
    opened_ms: u64,
}

/// The stops asked for one incarnation that has not been seen to stop.
#[derive(Default)]
struct StopTry {
    /// The number in the current request ID.
    attempt: u32,
    /// When that ID was first spent: the provider answered it `failed`, or gave no answer.
    spent_at: Option<Instant>,
    /// The last stop got no answer and the incarnation was not seen to be gone.
    unanswered: bool,
}

#[derive(Debug, Clone)]
pub struct NativeLauncherConfig {
    pub deployment: DeploymentId,
    /// The worker type's service ID (the scope the replicas were reserved under).
    pub service: ServiceId,
    pub agent_type: String,
    pub session: SessionId,
    /// The worker type's service spec. `env` must not carry the names the launcher owns.
    pub template: ServiceSpec,
    pub orphans: OrphanPolicy,
    pub stop_grace_secs: u64,
    /// How long one provider operation may stay pending before the answer is `Unknown`.
    pub op_wait: Duration,
}

/// One finding of [`NativeLauncher::reconcile_orphans`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrphanFinding {
    /// A process runs under the name of a reserved replica that has no incarnation bound yet. `lookup` adopts it
    /// by incarnation on the next tick.
    Adoptable {
        replica: String,
        incarnation: IncarnationId,
    },
    /// The name holds an incarnation other than the one the authority bound. It was stopped by its exact id.
    Stopped {
        replica: String,
        incarnation: IncarnationId,
    },
    /// The name holds an incarnation other than the one the authority bound. It was reported and left running.
    Reported {
        replica: String,
        bound: IncarnationId,
        found: IncarnationId,
    },
    /// The provider could not say, or the stop failed. The replica stays held.
    Unobserved { replica: String, why: String },
}

pub struct NativeLauncher {
    backend: Arc<dyn Backend>,
    authority: Arc<dyn Authority>,
    cfg: NativeLauncherConfig,
    credentials: Option<Arc<dyn ReplicaCredentials>>,
    /// The initial-task option, off unless set with [`NativeLauncher::with_initial_task`].
    initial: Option<(InitialTaskOption, Arc<dyn InitialTaskSource>)>,
    /// What each launch did about its initial task, by replica id (the last launch of a replica wins).
    initial_outcomes: Mutex<std::collections::HashMap<String, InitialOutcome>>,
    /// What the last `reconcile_orphans` found. Kept so a caller can read it after a tick.
    findings: Mutex<Vec<OrphanFinding>>,
    /// The stops in flight or failed, by incarnation.
    stop_tries: Mutex<std::collections::HashMap<String, StopTry>>,
    stop_retry_every: Mutex<Duration>,
    session: Mutex<ProviderSession>,
    session_clock: Arc<dyn Clock>,
    /// What [`NativeLauncher::take_session_lines`] hands the caller to print.
    session_lines: Mutex<Vec<String>>,
    #[cfg(any(test, debug_assertions))]
    defeat: Mutex<LauncherDefeat>,
}

/// `replica/<deployment>/<service>/<seq>` becomes the provider service `<service>-r<seq>`.
/// A replica of another deployment or worker type, or an ID of another shape, is refused.
pub fn service_for(replica: &Replica) -> Result<ServiceId, String> {
    let parts: Vec<&str> = replica.id.split('/').collect();
    let [tag, dep, svc, seq] = parts.as_slice() else {
        return Err(format!("replica id {:?} has an unknown shape", replica.id));
    };
    if *tag != "replica"
        || *dep != replica.scope.deployment_id.as_str()
        || *svc != replica.scope.service_id.as_str()
        || seq.is_empty()
        || !seq.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!(
            "replica id {:?} does not match its reservation scope",
            replica.id
        ));
    }
    ServiceId::parse(&format!("{svc}-r{seq}")).map_err(|e| e.to_string())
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

impl NativeLauncher {
    pub fn new(
        backend: Arc<dyn Backend>,
        authority: Arc<dyn Authority>,
        cfg: NativeLauncherConfig,
    ) -> Result<NativeLauncher, String> {
        for owned in [ENV_WORKER_ID, ENV_AGENT_TYPE, ENV_INCARNATION_ID] {
            if cfg.template.env.contains_key(owned) {
                return Err(format!(
                    "template env {owned} is refused: the launcher owns it{}",
                    if owned == ENV_INCARNATION_ID {
                        " (the provider allocates the incarnation after the spec is fixed; the launcher asks the provider to deliver it through incarnation_env, and a written value is unsupported)"
                    } else {
                        ""
                    }
                ));
            }
        }
        if let Some(other) = &cfg.template.incarnation_env {
            return Err(format!(
                "template incarnation_env {other} is refused: the launcher owns it and always asks for {ENV_INCARNATION_ID}"
            ));
        }
        let session_clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let session = Mutex::new(ProviderSession {
            id: cfg.session.clone(),
            opened_ms: session_clock.now_ms(),
        });
        Ok(NativeLauncher {
            backend,
            authority,
            cfg,
            session,
            session_clock,
            session_lines: Mutex::new(Vec::new()),
            credentials: None,
            initial: None,
            initial_outcomes: Mutex::new(std::collections::HashMap::new()),
            findings: Mutex::new(Vec::new()),
            stop_tries: Mutex::new(std::collections::HashMap::new()),
            stop_retry_every: Mutex::new(STOP_RETRY_EVERY),
            #[cfg(any(test, debug_assertions))]
            defeat: Mutex::new(LauncherDefeat::None),
        })
    }

    /// The clock the age of the provider session is read from, in place of the system clock. The session counts as
    /// opened now.
    pub fn with_session_clock(mut self, clock: Arc<dyn Clock>) -> NativeLauncher {
        self.session
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .opened_ms = clock.now_ms();
        self.session_clock = clock;
        self
    }

    /// The session a mutation starting now is sent under: a new one once the current one is [`SESSION_MAX_AGE`] old.
    fn session(&self) -> SessionId {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let age = self.session_clock.now_ms().saturating_sub(s.opened_ms);
        if u128::from(age) >= SESSION_MAX_AGE.as_millis() {
            self.rotate(&mut s);
        }
        s.id.clone()
    }

    /// The provider refused `old` as expired: open a new session at once, whatever the age of this one.
    fn replace_expired(&self, old: &SessionId) {
        let mut s = self.session.lock().unwrap_or_else(|p| p.into_inner());
        if s.id == *old {
            self.rotate(&mut s);
        }
        self.session_lines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(format!("scheduler: session {old} expired, opened {}", s.id));
    }

    /// Open a new session. The provider records it at its first mutation. The connection is renewed too, because the
    /// wire client refuses a mutation on a connection older than the provider's window.
    fn rotate(&self, s: &mut ProviderSession) {
        let now = self.session_clock.now_ms();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let d = Sha256::digest(format!(
            "melt-sched-session:{}:{now}:{nanos}:{}",
            s.id,
            std::process::id()
        ));
        s.id = SessionId::parse(&uuid_from(&d)).expect("a formatted uuid parses");
        s.opened_ms = now;
        self.backend.renew_connection();
    }

    /// The lines about the provider session since the last call, for the caller to print.
    pub fn take_session_lines(&self) -> Vec<String> {
        std::mem::take(&mut self.session_lines.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Start every replica with a credential from `credentials`. A template that sets a name it owns is refused.
    pub fn with_credentials(
        mut self,
        credentials: Arc<dyn ReplicaCredentials>,
    ) -> Result<NativeLauncher, String> {
        for owned in credentials.owned_env() {
            if self.cfg.template.env.contains_key(&owned) {
                return Err(format!(
                    "template env {owned} is refused: the replica's credential owns it"
                ));
            }
        }
        self.credentials = Some(credentials);
        Ok(self)
    }

    /// Turn the initial task on for this worker type: each launch pre-claims the oldest runnable task for the
    /// replica through `source` and carries it in `MELT_INITIAL_TASK`. A template that sets the name is refused.
    /// Off by default: without it the prepare request and every launch outcome are what they always were.
    pub fn with_initial_task(
        mut self,
        option: InitialTaskOption,
        source: Arc<dyn InitialTaskSource>,
    ) -> Result<NativeLauncher, String> {
        option.check()?;
        if self.cfg.template.env.contains_key(ENV_INITIAL_TASK) {
            return Err(format!(
                "template env {ENV_INITIAL_TASK} is refused: the launcher owns it when the initial task is on"
            ));
        }
        self.initial = Some((option, source));
        Ok(self)
    }

    /// What the last launch of `replica_id` did about its initial task: `None` when the option is off or the
    /// replica never reached the step.
    pub fn initial_outcome(&self, replica_id: &str) -> Option<InitialOutcome> {
        self.initial_outcomes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(replica_id)
            .cloned()
    }

    fn note_initial(&self, replica_id: &str, outcome: InitialOutcome) {
        self.initial_outcomes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(replica_id.to_owned(), outcome);
    }

    /// The `launch_env` of this replica's prepare, or `None` for the default path. Runs after `create` and before
    /// `prepare`. A refusal is recorded by name and the launch continues without it.
    fn initial_launch_env(
        &self,
        replica: &Replica,
    ) -> Option<std::collections::BTreeMap<String, String>> {
        let (option, source) = self.initial.as_ref()?;
        // A provider that cannot hand a job the value is found out before anything is claimed.
        let delivers = self
            .backend
            .capabilities()
            .map(|c| c.launch_env)
            .unwrap_or(false);
        if !delivers {
            self.note_initial(
                &replica.id,
                InitialOutcome::Refused(InitialRefusal::NoChannel),
            );
            return None;
        }
        match source.preclaim(
            &self.cfg.agent_type,
            &replica.id,
            &option.payload,
            option.lease_secs,
        ) {
            Ok(task) => {
                self.note_initial(
                    &replica.id,
                    InitialOutcome::Carried {
                        task_id: task.task_id,
                        inline: task.inline,
                        sha256: task.sha256,
                    },
                );
                Some(std::collections::BTreeMap::from([(
                    ENV_INITIAL_TASK.to_owned(),
                    task.env_value,
                )]))
            }
            Err(why) => {
                self.note_initial(&replica.id, InitialOutcome::Refused(why));
                None
            }
        }
    }

    /// Revoke the credential of an incarnation that is not running (stopped, exited, or removed before it ran).
    fn revoke(&self, replica: &Replica, inc: &IncarnationId) -> Result<(), String> {
        match &self.credentials {
            Some(c) => c.revoke(replica, inc).map_err(|e| {
                format!("{inc} is not running, but revoking its enrollment failed: {e}")
            }),
            None => Ok(()),
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn set_defeat(&self, d: LauncherDefeat) {
        *self.defeat.lock().unwrap_or_else(|p| p.into_inner()) = d;
    }

    fn defeat_is(&self, _which: u8) -> bool {
        #[cfg(any(test, debug_assertions))]
        {
            let d = *self.defeat.lock().unwrap_or_else(|p| p.into_inner());
            return match _which {
                0 => d == LauncherDefeat::ActByServiceName,
                1 => d == LauncherDefeat::DropEpochFence,
                2 => d == LauncherDefeat::FirstViewOnly,
                3 => d == LauncherDefeat::ReuseStopRequest,
                4 => d == LauncherDefeat::KeepUnansweredStop,
                _ => d == LauncherDefeat::ReadEmptyAsGone,
            };
        }
        #[allow(unreachable_code)]
        false
    }

    /// The provider this launcher calls (tests).
    #[cfg(any(test, debug_assertions))]
    pub fn backend(&self) -> Arc<dyn Backend> {
        Arc::clone(&self.backend)
    }

    /// The configuration, for building a variant (tests and wiring).
    pub fn cfg_clone(&self) -> NativeLauncherConfig {
        self.cfg.clone()
    }

    pub fn cfg_template(&self) -> ServiceSpec {
        self.cfg.template.clone()
    }

    /// The findings of the last [`NativeLauncher::reconcile_orphans`].
    pub fn last_findings(&self) -> Vec<OrphanFinding> {
        self.findings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn scope_of(&self, replica: &Replica) -> Result<Scope, String> {
        if replica.scope.deployment_id != self.cfg.deployment
            || replica.scope.service_id != self.cfg.service
        {
            return Err(format!(
                "replica {} is not of {}/{}",
                replica.id, self.cfg.deployment, self.cfg.service
            ));
        }
        Ok(Scope {
            deployment_id: self.cfg.deployment.clone(),
            service_id: service_for(replica)?,
        })
    }

    /// The step a stop of `inc` is asked under. The provider answers a repeated request ID from its record of the
    /// first attempt, `failed` and `unknown` included, so a stop it did not finish is tried again only under a new
    /// one: at once for the first [`STOP_TRIES`] attempts, then one every `stop_retry_every`, so a stop that never
    /// succeeds does not grow the provider's journal on every pass. In between, the last ID is repeated, which
    /// reads that operation. A request that was never written, or was refused before any effect, keeps its ID.
    /// The ID also derives from the provider session, so after a rotation the same step is a new request.
    fn stop_step(&self, inc: &IncarnationId) -> String {
        let mut tries = self.stop_tries.lock().unwrap_or_else(|p| p.into_inner());
        let t = tries.entry(inc.to_string()).or_default();
        if let Some(at) = t.spent_at {
            let every = *self
                .stop_retry_every
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let due = t.attempt.saturating_add(1) < STOP_TRIES || at.elapsed() >= every;
            if due && !self.defeat_is(3) {
                t.attempt = t.attempt.saturating_add(1);
                t.spent_at = None;
            }
        }
        match t.attempt {
            0 => format!("stop:{inc}"),
            n => format!("stop:{inc}:{n}"),
        }
    }

    /// The current request ID of `inc`'s stop is spent. `unanswered` says it got no answer.
    fn stop_spent(&self, inc: &IncarnationId, unanswered: bool) {
        let mut tries = self.stop_tries.lock().unwrap_or_else(|p| p.into_inner());
        let t = tries.entry(inc.to_string()).or_default();
        t.spent_at.get_or_insert_with(Instant::now);
        t.unanswered = unanswered;
    }

    /// A stop with no answer: it may or may not have run. The provider is asked what it holds, and an
    /// incarnation proven gone is stopped. Otherwise the request ID is spent, because the provider may answer it
    /// `unknown` for good, and the capacity stays held.
    fn stop_unknown(&self, scope: &Scope, inc: &IncarnationId, why: &str) -> Result<(), String> {
        let why = format!("stop outcome unknown: {why}");
        if self.defeat_is(4) {
            return Err(why);
        }
        self.stop_spent(inc, true);
        let vs = self
            .views(scope)
            .map_err(|e| format!("{why}: the state of {inc} was not read: {e}"))?;
        match self.not_proven_gone(&vs, inc) {
            None => {
                self.forget_stop(inc);
                Ok(())
            }
            Some(seen) => Err(format!("{why}: {seen}")),
        }
    }

    /// What in the provider's views keeps `inc` from being proven gone. It is gone when it is listed as ended, or
    /// when the name is listed with no incarnation at all. A name that lists another one and not `inc` proves
    /// nothing. Neither does an empty answer: the provider keeps every service it was given and lists only the
    /// asking principal's, so it means another principal's token or a lost journal.
    fn not_proven_gone(&self, vs: &[ServiceView], inc: &IncarnationId) -> Option<String> {
        match vs.iter().find(|v| v.incarnation.as_ref() == Some(inc)) {
            Some(v) if Self::dead(v.lifecycle) => None,
            Some(v) => Some(format!(
                "the provider still reports {inc} {:?}",
                v.lifecycle
            )),
            None if vs.is_empty() && !self.defeat_is(5) => {
                Some("the provider lists nothing under the name".into())
            }
            None => vs
                .iter()
                .find_map(|v| v.incarnation.as_ref())
                .map(|held| format!("the provider lists {held} under the name and not {inc}")),
        }
    }

    fn forget_stop(&self, inc: &IncarnationId) {
        self.stop_tries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
    }

    /// Tests shorten how often a stop that has failed [`STOP_TRIES`] times is tried again.
    #[cfg(any(test, debug_assertions))]
    pub fn set_stop_retry_every(&self, every: Duration) {
        *self
            .stop_retry_every
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = every;
    }

    fn request(&self, session: &SessionId, replica: &Replica, step: &str) -> RequestId {
        let d = Sha256::digest(
            format!(
                "melt-sched-launch:{session}:{}:{}:{step}",
                replica.id, replica.epoch
            )
            .as_bytes(),
        );
        RequestId::parse(&uuid_from(&d)).expect("a formatted uuid parses")
    }

    /// One request of `replica` under the current provider session.
    fn envelope(
        &self,
        replica: &Replica,
        scope: &Scope,
        step: &str,
        generation: Option<Generation>,
        incarnation: Option<IncarnationId>,
        body: Mutation,
    ) -> Envelope {
        let session = self.session();
        Envelope {
            protocol: PROTOCOL_VERSION,
            request: self.request(&session, replica, step),
            session,
            scope: scope.clone(),
            expected_generation: generation,
            incarnation,
            body,
        }
    }

    /// [`NativeLauncher::run`] one step of `replica` under the current session. A refusal of that session as expired
    /// had no effect: the step is asked once more under a new session, so under a new request ID.
    fn run_step(
        &self,
        replica: &Replica,
        scope: &Scope,
        step: &str,
        generation: Option<Generation>,
        incarnation: Option<IncarnationId>,
        body: Mutation,
    ) -> Result<OperationState, BackendError> {
        let envelope = || {
            self.envelope(
                replica,
                scope,
                step,
                generation,
                incarnation.clone(),
                body.clone(),
            )
        };
        let env = envelope();
        match self.run(&env) {
            Err(e) if session_expired(&e) => {
                self.replace_expired(&env.session);
                self.run(&envelope())
            }
            other => other,
        }
    }

    /// Submit and wait for a terminal answer within `op_wait`. A pending answer that does not settle, or cannot be
    /// read back, is unknown: the provider accepted the request, so a failed query never says it did not apply. An
    /// error is the submit's own.
    fn run(&self, env: &Envelope) -> Result<OperationState, BackendError> {
        let caps = self.backend.capabilities()?;
        caps.admit(env).map_err(BackendError::Refused)?;
        let op = self.backend.submit(env)?;
        let deadline = Instant::now() + self.cfg.op_wait;
        let mut state = op.state;
        while matches!(state, OperationState::Pending) {
            if Instant::now() >= deadline {
                return Ok(OperationState::Unknown {
                    reason: "operation still pending at the wait limit".into(),
                });
            }
            std::thread::sleep(Duration::from_millis(10));
            state = match self.backend.operation(&env.session, &env.request) {
                Ok(op) => op.state,
                Err(e) => {
                    return Ok(OperationState::Unknown {
                        reason: format!("the pending operation could not be read back: {e}"),
                    })
                }
            };
        }
        Ok(state)
    }

    /// Every view the provider holds under this scope. A provider may list more than one incarnation under a
    /// name (a process started outside the authority beside the bound one), so no caller may read "the" view
    /// by taking the first.
    fn views(&self, scope: &Scope) -> Result<Vec<ServiceView>, BackendError> {
        let mut vs: Vec<ServiceView> = self
            .backend
            .snapshot(scope)?
            .services
            .into_iter()
            .filter(|s| s.scope == *scope)
            .collect();
        if self.defeat_is(2) {
            vs.truncate(1);
        }
        Ok(vs)
    }

    /// The one view of a scope for callers that act on a single incarnation. When the name holds several live
    /// incarnations the answer prefers a live one, and the last listed. Callers that must not guess use
    /// [`NativeLauncher::views`].
    fn view(&self, scope: &Scope) -> Result<Option<ServiceView>, BackendError> {
        let mut vs = self.views(scope)?;
        let pick = vs
            .iter()
            .rposition(|v| !Self::dead(v.lifecycle))
            .or(vs.len().checked_sub(1));
        Ok(pick.map(|i| vs.swap_remove(i)))
    }

    /// The replica the authority bound to this exact incarnation.
    fn bound_replica(&self, inc: &IncarnationId) -> Result<Replica, String> {
        self.authority
            .replicas()?
            .into_iter()
            .find(|r| r.incarnation.as_ref() == Some(inc))
            .ok_or_else(|| {
                format!("the authority binds no replica to incarnation {inc}: refused, not guessed")
            })
    }

    /// Whether this lifecycle means a process exists or may exist.
    fn exists(l: Lifecycle) -> bool {
        !matches!(l, Lifecycle::Removed)
    }

    fn dead(l: Lifecycle) -> bool {
        matches!(
            l,
            Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
        )
    }

    /// Find processes under bound replicas' names that the authority does not bind. Never silent: every
    /// finding is returned, kept in [`NativeLauncher::last_findings`], and an unobserved name is a finding too.
    pub fn reconcile_orphans(&self) -> Vec<OrphanFinding> {
        self.orphans_under(self.cfg.orphans)
    }

    /// [`NativeLauncher::reconcile_orphans`] that stops every unbound process under a bound replica's name by its
    /// exact incarnation, whatever the configured policy: the pass `melt deploy stop` asks for, which leaves no
    /// process of the worker type.
    pub fn stop_orphans(&self) -> Vec<OrphanFinding> {
        self.orphans_under(OrphanPolicy::Stop)
    }

    fn orphans_under(&self, policy: OrphanPolicy) -> Vec<OrphanFinding> {
        let mut out = Vec::new();
        match self.authority.replicas() {
            Err(why) => out.push(OrphanFinding::Unobserved {
                replica: "*".into(),
                why: format!("authority unreadable: {why}"),
            }),
            Ok(replicas) => {
                for r in replicas {
                    let Ok(scope) = self.scope_of(&r) else {
                        continue;
                    };
                    let seen = match self.views(&scope) {
                        Ok(v) => v,
                        Err(e) => {
                            out.push(OrphanFinding::Unobserved {
                                replica: r.id.clone(),
                                why: e.to_string(),
                            });
                            continue;
                        }
                    };
                    // Every live incarnation under the name, not the first one listed.
                    let live: Vec<(IncarnationId, ServiceView)> = seen
                        .into_iter()
                        .filter(|v| !Self::dead(v.lifecycle))
                        .filter_map(|v| v.incarnation.clone().map(|i| (i, v)))
                        .collect();
                    for (found, _) in &live {
                        let found = found.clone();
                        match &r.incarnation {
                            Some(bound) if *bound == found => {}
                            None if r.state == ReplicaState::Prepared && live.len() == 1 => {
                                out.push(OrphanFinding::Adoptable {
                                    replica: r.id.clone(),
                                    incarnation: found,
                                })
                            }
                            None if r.state == ReplicaState::Prepared => {
                                out.push(OrphanFinding::Unobserved {
                                    replica: r.id.clone(),
                                    why: format!(
                                        "{} live incarnations under one prepared replica's name: {found} is not adopted by guess",
                                        live.len()
                                    ),
                                })
                            }
                            Some(bound) => match policy {
                                OrphanPolicy::Report => out.push(OrphanFinding::Reported {
                                    replica: r.id.clone(),
                                    bound: bound.clone(),
                                    found,
                                }),
                                OrphanPolicy::Stop => match self.stop_exact(&r, &scope, &found) {
                                    Ok(()) => out.push(OrphanFinding::Stopped {
                                        replica: r.id.clone(),
                                        incarnation: found,
                                    }),
                                    Err(why) => out.push(OrphanFinding::Unobserved {
                                        replica: r.id.clone(),
                                        why,
                                    }),
                                },
                            },
                            // Reserved past `prepared` with no incarnation, yet a process exists: report it.
                            None => out.push(OrphanFinding::Unobserved {
                                replica: r.id.clone(),
                                why: format!(
                                    "state {} has no bound incarnation but the provider holds {found}",
                                    r.state.name()
                                ),
                            }),
                        }
                    }
                }
            }
        }
        *self.findings.lock().unwrap_or_else(|p| p.into_inner()) = out.clone();
        out
    }

    /// Stop one exact incarnation of a replica's service and wait for the provider to report it gone.
    fn stop_exact(
        &self,
        replica: &Replica,
        scope: &Scope,
        inc: &IncarnationId,
    ) -> Result<(), String> {
        let generation = self
            .views(scope)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|v| v.incarnation.as_ref() == Some(inc))
            .and_then(|v| v.generation);
        match self.run_step(
            replica,
            scope,
            &self.stop_step(inc),
            generation,
            Some(inc.clone()),
            Mutation::Stop {
                grace_secs: self.cfg.stop_grace_secs,
            },
        ) {
            Ok(OperationState::Succeeded { .. }) => {}
            Ok(OperationState::Failed { reason }) => {
                self.stop_spent(inc, false);
                return Err(format!("stop refused: {reason}"));
            }
            Ok(OperationState::Unknown { reason }) => {
                return self.stop_unknown(scope, inc, &reason)
            }
            // `run` waits a pending answer out and returns it as unknown.
            Ok(OperationState::Pending) => {
                return self.stop_unknown(scope, inc, "the operation is still pending")
            }
            Err(e) => match unknown_or_failed(e) {
                LaunchError::Unknown(why) => return self.stop_unknown(scope, inc, &why),
                // Never written, or refused before any effect: the same ID is safe to send again.
                LaunchError::Failed(why) => return Err(why),
            },
        }
        // Trust the provider's observation of the exact incarnation, not the operation alone.
        let deadline = Instant::now() + self.cfg.op_wait;
        loop {
            match self.views(scope) {
                Ok(vs) => {
                    match vs
                        .iter()
                        .find(|v| v.incarnation.as_ref() == Some(inc) && !Self::dead(v.lifecycle))
                    {
                        Some(v) => {
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "{inc} is still {:?} after the stop",
                                    v.lifecycle
                                ));
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        None => {
                            self.forget_stop(inc);
                            return Ok(());
                        }
                    }
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

/// The provider's refusal of an expired session, or the wire client's own for a connection past its window. Both
/// come before any effect.
fn session_expired(e: &BackendError) -> bool {
    match e {
        BackendError::SessionExpired => true,
        BackendError::Refused(r) => r.field == "session" && r.reason == "session-expired",
        _ => false,
    }
}

fn unknown_or_failed(e: BackendError) -> LaunchError {
    match e {
        // Refused before any side effect, or never written: nothing was started.
        BackendError::Refused(_)
        | BackendError::UnsupportedVersion { .. }
        | BackendError::Frame(_)
        | BackendError::NotSent(_)
        | BackendError::SessionExpired => LaunchError::Failed(e.to_string()),
        // The provider failed before it could say: the request may have applied.
        BackendError::Backend(_) => LaunchError::Unknown(e.to_string()),
    }
}

impl Launcher for NativeLauncher {
    fn start(&self, replica: &Replica) -> Result<IncarnationId, LaunchError> {
        let scope = self.scope_of(replica).map_err(LaunchError::Failed)?;
        if replica.state != ReplicaState::Prepared || replica.incarnation.is_some() {
            return Err(LaunchError::Failed(format!(
                "replica {} is {} with incarnation {:?}: only a prepared, unbound replica starts",
                replica.id,
                replica.state.name(),
                replica.incarnation
            )));
        }
        // The epoch fence: a replica reserved under an epoch the authority no longer holds starts nothing.
        if !self.defeat_is(1) {
            match self.authority.held_epoch() {
                Some(e) if e == replica.epoch => {}
                other => {
                    return Err(LaunchError::Failed(format!(
                        "fenced: replica {} was reserved under epoch {}, the authority holds {:?}",
                        replica.id, replica.epoch, other
                    )))
                }
            }
        }
        // A process already under this name that the authority does not bind is never started over.
        let all = match self.views(&scope) {
            Ok(v) => v,
            Err(e) => return Err(LaunchError::Unknown(format!("snapshot: {e}"))),
        };
        if let Some(v) = all.iter().find(|v| {
            v.incarnation.is_some() && Self::exists(v.lifecycle) && !Self::dead(v.lifecycle)
        }) {
            return Err(LaunchError::Unknown(format!(
                "{} already holds incarnation {:?}: not started again, adopted by lookup",
                scope.service_id, v.incarnation
            )));
        }
        let existing = self
            .view(&scope)
            .map_err(|e| LaunchError::Unknown(format!("snapshot: {e}")))?;

        let mut spec = self.cfg.template.clone();
        spec.env.insert(ENV_WORKER_ID.into(), replica.id.clone());
        spec.env
            .insert(ENV_AGENT_TYPE.into(), self.cfg.agent_type.clone());
        // The provider fills it at prepare, with the incarnation it allocates. A provider that cannot is refused
        // by name at create, so no worker starts that could not register.
        spec.incarnation_env = Some(ENV_INCARNATION_ID.into());
        if let Some(c) = &self.credentials {
            let extra = c
                .env(replica)
                .map_err(|e| LaunchError::Failed(format!("credential: {e}")))?;
            spec.env.extend(extra);
            spec.volumes.extend(c.volumes());
        }

        // 1. Create the service, unless a prior attempt already did.
        let mut generation = existing.as_ref().and_then(|v| v.generation);
        if existing.is_none() {
            match self.run_step(
                replica,
                &scope,
                "create",
                None,
                None,
                Mutation::Create { spec },
            ) {
                Ok(OperationState::Succeeded { result }) => {
                    generation = result
                        .get("generation")
                        .and_then(|g| g.as_u64())
                        .and_then(Generation::new);
                }
                Ok(OperationState::Failed { reason }) => {
                    return Err(LaunchError::Failed(format!("create refused: {reason}")))
                }
                Ok(OperationState::Unknown { reason }) => {
                    return Err(LaunchError::Unknown(format!("create: {reason}")))
                }
                Ok(OperationState::Pending) => {
                    return Err(LaunchError::Unknown("create still pending".into()))
                }
                Err(e) => return Err(unknown_or_failed(e)),
            }
        }

        // 2. Prepare. The incarnation is allocated here. With the initial task on, the first task is pre-claimed
        // for this replica now (its id is known before prepare) and rides the prepare request as `launch_env`,
        // outside the spec digest, so the worker starts with it and makes no claim call for it.
        let body = match self.initial_launch_env(replica) {
            Some(launch_env) => Mutation::PrepareLaunch { launch_env },
            None => Mutation::Prepare,
        };
        let inc = match self.run_step(replica, &scope, "prepare", generation, None, body) {
            Ok(OperationState::Succeeded { result }) => result
                .get("incarnation")
                .and_then(|v| v.as_str())
                .and_then(|s| IncarnationId::parse(s).ok())
                .ok_or_else(|| {
                    LaunchError::Unknown("prepare succeeded but named no incarnation".into())
                })?,
            Ok(OperationState::Failed { reason }) => {
                return Err(LaunchError::Failed(format!("prepare refused: {reason}")))
            }
            Ok(OperationState::Unknown { reason }) => {
                return Err(LaunchError::Unknown(format!("prepare: {reason}")))
            }
            Ok(OperationState::Pending) => {
                return Err(LaunchError::Unknown("prepare still pending".into()))
            }
            Err(e) => return Err(unknown_or_failed(e)),
        };

        // 3. Issue and enroll that exact incarnation's credential before it runs. One that cannot be enrolled is
        // removed and never activated, so no replica runs without its credential.
        if let Some(c) = &self.credentials {
            if let Err(e) = c.enroll(replica, &inc) {
                let _ = self.run_step(
                    replica,
                    &scope,
                    "remove",
                    generation,
                    Some(inc.clone()),
                    Mutation::Remove,
                );
                let _ = c.revoke(replica, &inc);
                return Err(LaunchError::Failed(format!(
                    "credential for {inc} was not enrolled, so it was not activated: {e}"
                )));
            }
        }

        // 4. Activate that exact incarnation.
        match self.run_step(
            replica,
            &scope,
            "activate",
            generation,
            Some(inc.clone()),
            Mutation::Activate,
        ) {
            Ok(OperationState::Succeeded { .. }) => Ok(inc),
            Ok(OperationState::Failed { reason }) => {
                // Prepared but not running: remove that exact incarnation, best effort.
                let _ = self.run_step(
                    replica,
                    &scope,
                    "remove",
                    generation,
                    Some(inc.clone()),
                    Mutation::Remove,
                );
                let revoked = match self.revoke(replica, &inc) {
                    Ok(()) => String::new(),
                    Err(e) => format!("; {e}"),
                };
                Err(LaunchError::Failed(format!(
                    "activate refused: {reason}{revoked}"
                )))
            }
            Ok(OperationState::Unknown { reason }) => {
                Err(LaunchError::Unknown(format!("activate: {reason}")))
            }
            Ok(OperationState::Pending) => {
                Err(LaunchError::Unknown("activate still pending".into()))
            }
            Err(e) => Err(unknown_or_failed(e)),
        }
    }

    fn lookup(&self, replica_id: &str) -> Observed<Option<IncarnationId>> {
        let replica = match self.authority.replicas() {
            Ok(rs) => rs.into_iter().find(|r| r.id == replica_id),
            Err(_) => {
                return Observed::Unknown {
                    operation: "lookup: authority unreadable".into(),
                }
            }
        };
        let Some(replica) = replica else {
            return Observed::Unknown {
                operation: format!("lookup: the authority holds no replica {replica_id}"),
            };
        };
        let Ok(scope) = self.scope_of(&replica) else {
            return Observed::Unknown {
                operation: "lookup: replica scope refused".into(),
            };
        };
        match self.views(&scope) {
            Err(_) => Observed::Unknown {
                operation: "lookup: snapshot".into(),
            },
            Ok(vs) => {
                let live: Vec<&ServiceView> = vs
                    .iter()
                    .filter(|v| v.incarnation.is_some() && Self::exists(v.lifecycle))
                    .collect();
                match live.as_slice() {
                    // The provider answered and holds no such service: proof of none.
                    [] => Observed::Known(None),
                    [v] => Observed::Known(v.incarnation.clone()),
                    // Several incarnations under one name: adopting one would be a guess.
                    _ => Observed::Unknown {
                        operation: format!(
                            "lookup: {} incarnations under one name, none adopted by guess",
                            live.len()
                        ),
                    },
                }
            }
        }
    }

    fn liveness(&self, incarnation: &IncarnationId) -> Observed<bool> {
        let Ok(replica) = self.bound_replica(incarnation) else {
            return Observed::Unknown {
                operation: "liveness: incarnation not bound by the authority".into(),
            };
        };
        let Ok(scope) = self.scope_of(&replica) else {
            return Observed::Unknown {
                operation: "liveness: replica scope refused".into(),
            };
        };
        match self.views(&scope) {
            Err(_) => Observed::Unknown {
                operation: "liveness: snapshot".into(),
            },
            Ok(vs) => match vs
                .iter()
                .find(|v| v.incarnation.as_ref() == Some(incarnation))
            {
                Some(v) => match v.lifecycle {
                    Lifecycle::Uncertain => Observed::Unknown {
                        operation: "liveness: provider reports uncertain".into(),
                    },
                    l => Observed::Known(!Self::dead(l)),
                },
                // The name holds other incarnations or none: the one asked about is gone.
                None => Observed::Known(false),
            },
        }
    }

    fn stop(&self, incarnation: &IncarnationId) -> Result<(), String> {
        let replica = self.bound_replica(incarnation)?;
        let scope = self.scope_of(&replica)?;
        let vs = self.views(&scope).map_err(|e| e.to_string())?;
        // Defeat: an empty answer is taken as a stopped incarnation.
        if vs.is_empty() && self.defeat_is(5) {
            self.forget_stop(incarnation);
            return self.revoke(&replica, incarnation);
        }
        // The bound incarnation's own view when the provider lists it, else the live one the name holds.
        let seen = vs
            .iter()
            .find(|v| v.incarnation.as_ref() == Some(incarnation))
            .cloned()
            .or_else(|| self.view(&scope).ok().flatten());
        let Some(v) = seen else {
            return Err(format!("{} is not known to the provider", scope.service_id));
        };
        let mut target = incarnation.clone();
        if v.incarnation.as_ref() != Some(incarnation) {
            if self.defeat_is(0) {
                // Defeat: act on whatever the service name currently holds.
                if let Some(held) = v.incarnation.clone() {
                    target = held;
                }
            } else {
                // The name holds another incarnation. The one the authority bound is not what is there.
                return match &v.incarnation {
                    Some(held) => Err(format!(
                        "{} holds {held}, not the bound {incarnation}: refused, nothing stopped",
                        scope.service_id
                    )),
                    // The name holds no incarnation: the bound one is gone.
                    None => self.revoke(&replica, incarnation),
                };
            }
        } else if Self::dead(v.lifecycle) {
            self.forget_stop(incarnation);
            return self.revoke(&replica, incarnation);
        }
        self.stop_exact(&replica, &scope, &target)?;
        if target == *incarnation {
            self.revoke(&replica, incarnation)?;
        }
        Ok(())
    }

    fn stop_unanswered(&self, incarnation: &IncarnationId) -> bool {
        self.stop_tries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(incarnation.as_str())
            .is_some_and(|t| t.unanswered)
    }
}

/// The scheduler owns its launcher by value. A shared handle lets the wiring also call
/// [`NativeLauncher::reconcile_orphans`] between ticks.
impl Launcher for Arc<NativeLauncher> {
    fn start(&self, replica: &Replica) -> Result<IncarnationId, LaunchError> {
        (**self).start(replica)
    }
    fn lookup(&self, replica_id: &str) -> Observed<Option<IncarnationId>> {
        (**self).lookup(replica_id)
    }
    fn liveness(&self, incarnation: &IncarnationId) -> Observed<bool> {
        (**self).liveness(incarnation)
    }
    fn stop(&self, incarnation: &IncarnationId) -> Result<(), String> {
        (**self).stop(incarnation)
    }
    fn stop_unanswered(&self, incarnation: &IncarnationId) -> bool {
        (**self).stop_unanswered(incarnation)
    }
}
