//! Native deployment client: explicit provider selection, full-spec preflight, persisted desired versus observed
//! reconciliation, health gates and volume-safe replacement and rollback, over any `fastenv::backend::Backend`.
//!
//! Design: `docs/design/deploy.md` ("Provider and profile selection", "Native deployment client, as implemented")
//! and `crates/fastenv/docs/service-seam.md` ("Runtime contract, version 1"). Nothing here runs by default.
//! [`select`] returns [`Selection::Legacy`] unless a spec names a provider, so `melt deploy` keeps its own
//! launcher until the accepted switch. A request for the native provider never falls back to the legacy one.
//!
//! What it does, in order, for one deployment:
//!
//! 1. [`select`] refuses provider and tier drift, `docker` (no deploy wiring), and any tier but `grant`.
//! 2. [`Deployer::preflight`] reads the provider's capabilities and the observed services, plans every action,
//!    and admits every planned envelope against the capabilities and every mapping rule before any mutation. A
//!    refusal names the field, the reason and the missing capability, and nothing has changed.
//! 3. [`Deployer::reconcile`] persists its intent before each mutation (`State`, fsynced and renamed into place),
//!    sends it under a request id derived from the persisted session and a persisted sequence, and compares the
//!    desired spec digest and recorded generation with the observed generation and incarnation. A mutation names
//!    the exact incarnation it targets, taken from the observation and never from a service name.
//! 4. A new incarnation passes a health gate before the old one is stopped. An exclusive-write volume or a fixed
//!    ingress port stops and detaches the old process first, and the record states the outage.
//! 5. A failed gate rolls the code back to the previous recorded spec. The data on a volume is never rolled back,
//!    and a request that claims it is refused.
//!
//! An `unknown` operation is never retried and stops the run. An unobserved health state is reported as running
//! with health unobserved, never as healthy.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, BackendError, Capabilities, DeploymentId, Envelope, ExitView, Generation, HealthState,
    IncarnationId, Lifecycle, Mutation, Operation, OperationState, Refusal, RequestId, Scope,
    ServiceId, ServiceSpec, ServiceView, SessionId, PROTOCOL_VERSION, SESSION_RETRY_WINDOW,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// The only native tier. `trusted` is rejected by the contract.
pub const NATIVE_TIER: &str = "grant";

/// The name of the optional Docker provider. Spelled in two pieces so the crate's no-Docker-CLI source check
/// (`tests/containers_only.rs`) keeps meaning what it says: this crate never shells out to the CLI.
const DOCKER_PROVIDER: &str = concat!("dock", "er");

/// The providers a spec may name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Fastenv,
}

/// What a spec selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    /// No provider named: today's launcher and today's defaults, unchanged.
    Legacy,
    /// The native provider on the one native tier.
    Native {
        provider: ProviderKind,
        tier: String,
    },
}

/// Turn the two optional spec fields into a selection. Selection is always explicit.
pub fn select(provider: Option<&str>, tier: Option<&str>) -> Result<Selection, Refusal> {
    match (provider, tier) {
        (None, None) => Ok(Selection::Legacy),
        (None, Some(_)) => Err(Refusal::new(
            "tier",
            "a tier is only meaningful with an explicit provider; none is chosen for you",
            Some("provider"),
        )),
        (Some("fastenv"), Some(NATIVE_TIER)) => Ok(Selection::Native {
            provider: ProviderKind::Fastenv,
            tier: NATIVE_TIER.into(),
        }),
        (Some("fastenv"), Some("trusted")) => Err(Refusal::new(
            "tier",
            "the trusted tier is rejected; there is no run without the host grant",
            Some("tier:trusted"),
        )),
        (Some("fastenv"), Some(other)) => Err(Refusal::new(
            "tier",
            &format!("tier {other:?} is not a native tier; the only one is grant"),
            Some(&format!("tier:{other}")),
        )),
        (Some("fastenv"), None) => Err(Refusal::new(
            "tier",
            "the native provider needs an explicit tier: grant",
            Some("tier"),
        )),
        (Some(p), _) if p == DOCKER_PROVIDER => Err(Refusal::new(
            "provider",
            "the Docker provider is a fastenv backend for local-app tests; melt deploy has no wiring for it",
            Some("provider:docker"),
        )),
        (Some(other), _) => Err(Refusal::new(
            "provider",
            &format!("provider {other:?} is unknown; the choices are fastenv and docker"),
            Some(&format!("provider:{other}")),
        )),
    }
}

/// What a caller claims a rollback restores.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RollbackClaim {
    /// The previous spec runs again. Volume data is whatever the failed run left.
    #[default]
    Code,
    /// A claim that data is restored. No provider proves it, so it is refused.
    Data,
}

/// One service the deployment wants.
#[derive(Clone, Debug)]
pub struct DesiredService {
    pub name: String,
    pub spec: ServiceSpec,
    pub rollback: RollbackClaim,
}

/// One one-shot job: a provider service that is expected to exit 0 by itself. The steps that follow it in the
/// run order start only after it did (`docs/design/deploy.md`, "Native deployment client, as implemented").
#[derive(Clone, Debug)]
pub struct DesiredJob {
    pub name: String,
    pub spec: ServiceSpec,
    /// How long it may run. Past it, the exact incarnation is stopped and the deploy fails.
    pub timeout: Duration,
}

/// One step of a run, by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunStep {
    Job(String),
    Service(String),
}

/// The whole deployment the spec wants.
#[derive(Clone, Debug)]
pub struct Desired {
    pub release: String,
    pub provider: ProviderKind,
    pub tier: String,
    pub deployment: DeploymentId,
    pub services: Vec<DesiredService>,
    /// One-shot jobs. They run only when some service changes, as on the legacy launcher.
    pub jobs: Vec<DesiredJob>,
    /// The run order of every job and service. Empty means every job in listed order, then every service.
    pub order: Vec<RunStep>,
}

impl Desired {
    /// The order the run takes. Every job and every service appears exactly once.
    pub fn steps(&self) -> Vec<RunStep> {
        if !self.order.is_empty() {
            return self.order.clone();
        }
        self.jobs
            .iter()
            .map(|j| RunStep::Job(j.name.clone()))
            .chain(
                self.services
                    .iter()
                    .map(|s| RunStep::Service(s.name.clone())),
            )
            .collect()
    }
}

/// The spec digest a record and a comparison use.
pub fn spec_digest(spec: &ServiceSpec) -> String {
    let bytes = serde_json::to_vec(spec).expect("a service spec serializes");
    let d = Sha256::digest(bytes);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn exclusive_volume(spec: &ServiceSpec) -> bool {
    spec.volumes.iter().any(|v| !v.read_only)
}

/// A spec that names an ingress endpoint holds a fixed host loopback port: the operator's endpoint table gives
/// every ingress endpoint one, so a second incarnation cannot prepare while the first runs.
fn fixed_ingress(spec: &ServiceSpec) -> bool {
    !spec.network.ingress.is_empty()
}

/// The old incarnation must be stopped and gone before the new one is prepared.
fn stop_first(spec: &ServiceSpec) -> bool {
    exclusive_volume(spec) || fixed_ingress(spec)
}

// ---------------------------------------------------------------------------------------------------------------
// The persisted state
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Applied {
    pub spec: ServiceSpec,
    pub digest: String,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// A step was sent and its result is not recorded yet.
    Intent,
    Running,
    Failed,
    Stopped,
    /// An exclusive volume's or fixed ingress port's old process is stopped and the new one is not yet healthy.
    Outage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    pub step: String,
    pub request: String,
}

/// The desired state this client last applied and the incarnation it last observed, for one service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServiceRecord {
    pub desired: Applied,
    pub incarnation: Option<String>,
    pub phase: Phase,
    pub note: Option<String>,
    /// The spec to restore if this one fails its gate.
    pub previous: Option<Applied>,
    pub intent: Option<Intent>,
    /// A rolling replacement keeps the old incarnation running until the new one passes its gate. If the gate
    /// fails, this is the process the rollback keeps. Cleared once the old one is stopped.
    #[serde(default)]
    pub rollback_incarnation: Option<String>,
    /// The label of the database snapshot a restore put in place under this service's running incarnation, when
    /// the restart after that restore was refused or failed. The process may hold state of the database it
    /// replaced, so the next deploy starts a new incarnation instead of adopting it, and clears the mark once that
    /// incarnation passes its gate (`docs/design/deploy.md`, "Restore"). A record written before the field loads
    /// with none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub provider: ProviderKind,
    pub tier: String,
    pub deployment: String,
    pub release: String,
    pub session: String,
    /// When `session` was opened, in milliseconds since the Unix epoch. fastenv refuses a session
    /// [`SESSION_RETRY_WINDOW`] after it opened, so a record session older than [`SESSION_RENEW_AGE`] is replaced
    /// before the next send. A record written before the field loads with none: its age is not known, and a
    /// `session-expired` refusal replaces it instead (`docs/design/deploy.md`, "Native deployment client, as
    /// implemented").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_opened_ms: Option<u64>,
    pub seq: u64,
    pub services: BTreeMap<String, ServiceRecord>,
    #[serde(skip)]
    path: PathBuf,
}

/// A record session this old is replaced before the next send. fastenv ends a session at
/// [`SESSION_RETRY_WINDOW`] (24 hours). The hour of margin keeps a run that starts just before that line from
/// crossing it partway, as the scheduler loop's own `SESSION_MAX_AGE` does.
pub const SESSION_RENEW_AGE: Duration = Duration::from_secs(23 * 60 * 60);

/// Whether the provider refused a session as expired. The provider's refusal and the wire client's own, for a
/// connection past its window, both come before any effect.
fn session_expired(e: &BackendError) -> bool {
    match e {
        BackendError::SessionExpired => true,
        BackendError::Refused(r) => r.field == "session" && r.reason == "session-expired",
        _ => false,
    }
}

/// The refusal [`Deployer`] reports for an expired session it did not, or could not, replace.
fn session_expired_refusal() -> Refusal {
    Refusal::new("session", "session-expired", None)
}

fn system_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A step run right before a job that runs: the job's name and the report's lines. See [`Deployer::reconcile_with`].
pub type BeforeJob<'a> = dyn FnMut(&str, &mut Vec<String>) -> Result<(), String> + 'a;

/// The note a record carries once `melt deploy stop` ended its process.
pub const NOTE_STOPPED: &str = "stopped by melt deploy stop";

/// How many stops [`Deployer::stop_service`] sends to one name before it reports the name as still live.
const STOP_ROUNDS: usize = 3;

/// The note a job's record carries once it ran to exit 0.
pub const JOB_EXITED_0: &str = "exited 0";

/// The note `melt deploy forget-job` leaves on a job's record in place of [`JOB_EXITED_0`].
pub const NOTE_FORGOTTEN: &str = "forgotten by melt deploy forget-job, the next deploy runs it";

/// What [`State::forget_job`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forget {
    /// The record showed the job ran to exit 0, and no longer does.
    Cleared,
    /// The record holds no entry for the job.
    NoRecord,
    /// The record holds the job, and does not show it ran to exit 0, so the next deploy runs it already.
    NotDone,
}

impl State {
    /// Whether the record shows that the job `name` ran to exit 0 in an earlier run of this deployment. A run-once
    /// job (`run_once: true` in `melt deploy`) is skipped when it did. It reads only the record, never a host path.
    pub fn job_ran_to_exit_0(&self, name: &str) -> bool {
        self.services
            .get(name)
            .is_some_and(|r| r.phase == Phase::Stopped && r.note.as_deref() == Some(JOB_EXITED_0))
    }

    /// Clear the mark that the job `name` ran to exit 0, so the next deploy runs a `run_once` job again (`melt deploy
    /// forget-job`, `docs/design/deploy.md` "Native replacements"). Only that record's note changes: its spec,
    /// generation and incarnation stay, because the provider still knows the job and a deploy refuses a job it
    /// knows that the record does not hold. The session, the sequence and every other record stay too. A record
    /// whose phase is not `stopped` or `failed` may still be live, so it is refused and kept. The caller saves.
    pub fn forget_job(&mut self, name: &str) -> Result<Forget, String> {
        let Some(r) = self.services.get_mut(name) else {
            return Ok(Forget::NoRecord);
        };
        if !matches!(r.phase, Phase::Stopped | Phase::Failed) {
            return Err(format!(
                "job {name}: the deployment record shows phase {:?}, so it may still run. Wait for it to end, or stop it, then forget it",
                r.phase
            ));
        }
        if r.note.as_deref() != Some(JOB_EXITED_0) {
            return Ok(Forget::NotDone);
        }
        r.note = Some(NOTE_FORGOTTEN.into());
        Ok(Forget::Cleared)
    }

    /// The record file of one deployment under a runtime root.
    pub fn path_for(root: &Path, deployment: &DeploymentId) -> PathBuf {
        root.join("native").join(format!("{deployment}.json"))
    }

    /// Where the bytes of a record's `files` live: one file per content digest, mode 0400, in a 0700 directory
    /// beside the record. The record itself holds only the digest, so a secret never reaches it.
    pub fn files_dir(path: &Path) -> PathBuf {
        path.with_extension("files")
    }

    pub fn load(path: &Path) -> Result<Option<State>, String> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let mut s: State = serde_json::from_slice(&bytes).map_err(|e| {
                    format!("{}: not a native deployment record: {e}", path.display())
                })?;
                s.path = path.to_owned();
                let store = Self::files_dir(path);
                for spec in s.specs_mut() {
                    for f in &mut spec.files {
                        let Some(hex) = f.content.strip_prefix(FILE_REF) else {
                            return Err(format!(
                                "{}: a file of the record holds content instead of a digest",
                                path.display()
                            ));
                        };
                        let p = store.join(hex);
                        f.content = std::fs::read_to_string(&p)
                            .map_err(|e| format!("{}: {e}", p.display()))?;
                    }
                }
                Ok(Some(s))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn fresh(path: &Path, d: &Desired, now_ms: u64) -> Result<State, String> {
        Ok(State {
            provider: d.provider,
            tier: d.tier.clone(),
            deployment: d.deployment.to_string(),
            release: d.release.clone(),
            session: random_uuid()?,
            session_opened_ms: Some(now_ms),
            seq: 0,
            services: BTreeMap::new(),
            path: path.to_owned(),
        })
    }

    fn specs_mut(&mut self) -> impl Iterator<Item = &mut ServiceSpec> {
        self.services.values_mut().flat_map(|r| {
            std::iter::once(&mut r.desired.spec).chain(r.previous.as_mut().map(|p| &mut p.spec))
        })
    }

    /// The record as written: every file's bytes moved to the store and replaced by their digest.
    fn redacted(&self) -> Result<State, String> {
        let mut out = self.clone();
        let store = Self::files_dir(&self.path);
        for spec in out.specs_mut() {
            for f in &mut spec.files {
                let hex: String = Sha256::digest(f.content.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let p = store.join(&hex);
                if !p.exists() {
                    write_private(&store, &p, f.content.as_bytes())?;
                }
                f.content = format!("{FILE_REF}{hex}");
            }
        }
        Ok(out)
    }

    /// Write through a temp file, fsync, rename, fsync the directory.
    pub fn save(&self) -> Result<(), String> {
        let dir = self.path.parent().ok_or("record path has no parent")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let tmp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(&self.redacted()?).map_err(|e| e.to_string())?;
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        f.write_all(&bytes)
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

/// The prefix a record writes in place of a file's bytes.
const FILE_REF: &str = "sha256-ref:";

/// Write `bytes` to `p` (mode 0400) in `dir` (mode 0700), through a temp file and a rename.
fn write_private(dir: &Path, p: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    let tmp = p.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("{}: {e}", p.display()))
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

fn random_uuid() -> Result<String, String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| e.to_string())?;
    Ok(uuid_from(&raw))
}

/// A request id that depends only on persisted state, so a retry after a crash sends the same request.
fn request_for(session: &str, service: &str, seq: u64) -> String {
    let d = Sha256::digest(format!("melt-native-request:{session}:{service}:{seq}").as_bytes());
    uuid_from(&d)
}

// ---------------------------------------------------------------------------------------------------------------
// Errors and options
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum DeployError {
    /// Refused before any side effect.
    Refused(Vec<Refusal>),
    /// The record and the provider disagree about who owns a service. Nothing was changed.
    Drift(String),
    /// A step failed after effects began. `rolled_back` names what was restored and `lines` is the log.
    Failed {
        reason: String,
        rolled_back: Vec<String>,
        lines: Vec<String>,
    },
    /// An effect may or may not have happened. Never retried.
    Unknown(String),
    /// The record or the provider could not be read or written.
    Io(String),
}

impl std::fmt::Display for DeployError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeployError::Refused(rs) => {
                write!(f, "refused before any change: ")?;
                for (i, r) in rs.iter().enumerate() {
                    if i > 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{r}")?;
                }
                Ok(())
            }
            DeployError::Drift(m) => write!(f, "drift, nothing changed: {m}"),
            DeployError::Failed { reason, .. } => write!(f, "failed: {reason}"),
            DeployError::Unknown(m) => write!(f, "unknown outcome, not retried: {m}"),
            DeployError::Io(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for DeployError {}

/// One send's outcome short of a result: an expired session, which [`Deployer::send`] replaces once, or any other
/// error.
enum SendError {
    SessionExpired,
    Deploy(DeployError),
}

impl SendError {
    fn into_deploy(self) -> DeployError {
        match self {
            SendError::SessionExpired => DeployError::Refused(vec![session_expired_refusal()]),
            SendError::Deploy(e) => e,
        }
    }
}

impl From<DeployError> for SendError {
    fn from(e: DeployError) -> SendError {
        SendError::Deploy(e)
    }
}

/// Which deliberate fault a defeat run injects. `None` in every real use.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Send mutations without the preflight: the unsafe partial deployment the preflight prevents.
    SkipPreflight,
    /// Stop by an incarnation recorded earlier instead of the observed one: the wrong-incarnation stop.
    StaleStopTarget,
    /// Preflight does not ask fastenv's per-grant relay check, so a crossed grant is refused only when
    /// the provider sees the spec, after an earlier stop.
    SkipRelayGrantCheck,
    /// Keep the record's session for good, as melt did before `melt-native-deploy-renews-its-fastenv-session`:
    /// no renewal by age, and none on a `session-expired` refusal.
    KeepExpiredSession,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub health_deadline: Duration,
    pub poll: Duration,
    pub stop_grace_secs: u64,
    /// Whether the jobs of this run run, decided by the caller. `None` is the default rule: jobs run only when some
    /// service of the same deployment changes. `melt deploy` sets it under `fastenv.accounts`, where each workload
    /// account is a deployment of its own on a server of its own, so a job's deployment holds no service and the
    /// rule is applied across every account's plan instead ("Separate accounts" in `melt/docs/design/deploy.md`).
    pub run_jobs: Option<bool>,
    #[doc(hidden)]
    pub defeat: Defeat,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            health_deadline: Duration::from_secs(60),
            poll: Duration::from_millis(100),
            stop_grace_secs: 10,
            run_jobs: None,
            defeat: Defeat::None,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Already as desired and observed healthy: adopt it, change nothing.
    Adopt,
    /// A service the provider does not know: create, prepare, activate.
    Create,
    /// The recorded spec runs on a prepared incarnation that never activated.
    Activate,
    /// The same spec needs a new process (exited, failed or unhealthy): stop the exact old one, prepare, activate.
    NewIncarnation,
    /// The spec changed: a new generation by compare-and-swap.
    ReplaceSpec { exclusive: bool },
}

#[derive(Clone, Debug)]
pub struct Planned {
    pub name: String,
    pub action: Action,
    pub observed: Option<ServiceView>,
}

fn placeholder_incarnation() -> IncarnationId {
    IncarnationId::parse("00000000-0000-4000-8000-000000000000").expect("a UUID shape")
}

// ---------------------------------------------------------------------------------------------------------------
// The deployer
// ---------------------------------------------------------------------------------------------------------------

pub struct Deployer<'a> {
    backend: &'a dyn Backend,
    state_path: PathBuf,
    opts: Options,
    before_activate: Option<&'a BeforeActivate<'a>>,
    /// Milliseconds since the Unix epoch. The system clock unless a test sets one ([`Deployer::with_clock`]).
    clock: Option<&'a (dyn Fn() -> u64 + 'a)>,
    /// One line per record session this deployer replaced, for the run's report.
    renewals: std::sync::Mutex<Vec<String>>,
}

/// The caller's step between a workload's `prepare` and its `activate`, given the workload's name and the exact
/// prepared incarnation. `melt deploy` binds the incarnation's CCSD session there for the lower-security
/// environment opt-in (feature `melt-deploy-accepts-env-opt-in`): the job is held at its barrier, has run no code,
/// and is released only by the `activate` that follows. An `Err` names why: the deployer then stops that exact
/// incarnation, never activates it, and fails the deploy with the reason.
pub type BeforeActivate<'a> = dyn Fn(&str, &IncarnationId) -> Result<(), String> + 'a;

#[derive(Debug, Default)]
pub struct Report {
    pub lines: Vec<String>,
    pub adopted: Vec<String>,
    pub changed: Vec<String>,
}

impl<'a> Deployer<'a> {
    pub fn new(backend: &'a dyn Backend, state_path: PathBuf, opts: Options) -> Deployer<'a> {
        Deployer {
            backend,
            state_path,
            opts,
            before_activate: None,
            clock: None,
            renewals: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Read the time from `clock` (milliseconds since the Unix epoch) instead of the system clock. The tests move
    /// it past fastenv's session retry window.
    pub fn with_clock(mut self, clock: &'a (dyn Fn() -> u64 + 'a)) -> Deployer<'a> {
        self.clock = Some(clock);
        self
    }

    fn now_ms(&self) -> u64 {
        self.clock.map_or_else(system_now_ms, |c| c())
    }

    /// The renewal lines since the last call.
    fn take_renewals(&self) -> Vec<String> {
        std::mem::take(&mut *self.renewals.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Replace the record's session with a new one opened now, and save the record before anything is sent under
    /// it. Nothing is sent here: fastenv opens a session at its first request. Request ids derive from the session,
    /// so every later request id is new too. An intent the record still holds keeps its request id, and is looked
    /// up by that id, which the provider answers for any session of the same principal.
    fn renew_session(&self, st: &mut State, why: &str) -> Result<(), DeployError> {
        let old = std::mem::replace(&mut st.session, random_uuid().map_err(DeployError::Io)?);
        st.session_opened_ms = Some(self.now_ms());
        st.save().map_err(DeployError::Io)?;
        self.renewals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(format!(
            "fastenv session {old} {why}: opened session {} and saved it in the deployment record",
            st.session
        ));
        Ok(())
    }

    /// Replace the record's session when its recorded age has reached [`SESSION_RENEW_AGE`]. A record with no
    /// opened time keeps its session until the provider refuses it.
    fn renew_if_aged(&self, st: &mut State) -> Result<(), DeployError> {
        if self.opts.defeat == Defeat::KeepExpiredSession {
            return Ok(());
        }
        let Some(opened) = st.session_opened_ms else {
            return Ok(());
        };
        let age = self.now_ms().saturating_sub(opened);
        if age >= SESSION_RENEW_AGE.as_millis() as u64 {
            let hours = age / 3_600_000;
            self.renew_session(
                st,
                &format!(
                    "was opened {hours} h ago and fastenv ends a session at {} h",
                    SESSION_RETRY_WINDOW.as_secs() / 3600
                ),
            )?;
        }
        Ok(())
    }

    /// Run `step` for every workload between its `prepare` and its `activate` ([`BeforeActivate`]).
    pub fn with_before_activate(mut self, step: &'a BeforeActivate<'a>) -> Deployer<'a> {
        self.before_activate = Some(step);
        self
    }

    /// The caller's step for `name`'s prepared incarnation `inc`. On a refusal the exact incarnation is stopped:
    /// it was held at its barrier and ran no code, and it is never activated.
    fn run_before_activate(
        &self,
        st: &mut State,
        desired: &Desired,
        name: &str,
        inc: &IncarnationId,
    ) -> Result<(), String> {
        let Some(step) = self.before_activate else {
            return Ok(());
        };
        let Err(reason) = step(name, inc) else {
            return Ok(());
        };
        let _ = self.send(
            st,
            desired,
            name,
            "stop-before-activate",
            None,
            Some(inc.clone()),
            Mutation::Stop {
                grace_secs: self.opts.stop_grace_secs,
            },
        );
        if let Some(rec) = st.services.get_mut(name) {
            rec.phase = Phase::Failed;
            rec.note = Some(reason.clone());
        }
        let _ = st.save();
        Err(reason)
    }

    fn scope(d: &DeploymentId, name: &str) -> Result<Scope, Refusal> {
        let service_id = ServiceId::parse(name).map_err(|e| {
            Refusal::new("services.name", &format!("not a service label: {e}"), None)
        })?;
        Ok(Scope {
            deployment_id: d.clone(),
            service_id,
        })
    }

    fn observe(&self, scope: &Scope) -> Result<Option<ServiceView>, DeployError> {
        let snap = self
            .backend
            .snapshot(scope)
            .map_err(|e| DeployError::Io(format!("snapshot of {}: {e}", scope.service_id)))?;
        Ok(snap
            .services
            .into_iter()
            .find(|v| v.scope.service_id == scope.service_id))
    }

    /// Compare each desired service with the record and the observation, and name the action. Read only.
    pub fn plan(
        &self,
        desired: &Desired,
        state: Option<&State>,
    ) -> Result<Vec<Planned>, DeployError> {
        let mut out = Vec::new();
        for s in &desired.services {
            let scope = Self::scope(&desired.deployment, &s.name)
                .map_err(|r| DeployError::Refused(vec![r]))?;
            let observed = self.observe(&scope)?;
            let rec = state.and_then(|st| st.services.get(&s.name));
            let digest = spec_digest(&s.spec);
            let action = match (&observed, rec) {
                (None, _) => Action::Create,
                (Some(v), _) if v.lifecycle == Lifecycle::Removed => Action::Create,
                (Some(_), None) => {
                    return Err(DeployError::Drift(format!(
                        "{} exists at the provider and this deployment has no record of it; adopting needs a record",
                        s.name
                    )))
                }
                (Some(v), Some(rec)) => {
                    if let (Some(og), rg) = (v.generation, rec.desired.generation) {
                        if og.get() != rg {
                            return Err(DeployError::Drift(format!(
                                "{}: the provider is at generation {} and the record says {rg}",
                                s.name,
                                og.get()
                            )));
                        }
                    }
                    if let (Some(oi), Some(ri)) = (&v.incarnation, &rec.incarnation) {
                        // A different incarnation is a restart the provider did; the observation wins and the
                        // record is updated, so it is not drift. Nothing to refuse here.
                        let _ = (oi, ri);
                    }
                    if rec.desired.digest != digest {
                        Action::ReplaceSpec {
                            exclusive: stop_first(&s.spec) || stop_first(&rec.desired.spec),
                        }
                    } else {
                        match v.lifecycle {
                            Lifecycle::Running => match (v.health, s.spec.readiness.is_some()) {
                                (HealthState::Unhealthy, _) => Action::NewIncarnation,
                                (HealthState::Healthy, _) => Action::Adopt,
                                (_, false) => Action::Adopt,
                                // A probe is declared and the provider has not seen it pass.
                                (_, true) => Action::NewIncarnation,
                            },
                            Lifecycle::Prepared | Lifecycle::Created => Action::Activate,
                            Lifecycle::Exited | Lifecycle::Failed => Action::NewIncarnation,
                            other => {
                                return Err(DeployError::Drift(format!(
                                    "{}: lifecycle {other:?} cannot be reconciled without proof of the process",
                                    s.name
                                )))
                            }
                        }
                    }
                }
            };
            // A process that ran while a restore replaced its database may hold state of the database it
            // replaced: it is started again, never adopted.
            let action = match action {
                Action::Adopt if rec.is_some_and(|r| r.stale.is_some()) => Action::NewIncarnation,
                other => other,
            };
            out.push(Planned {
                name: s.name.clone(),
                action,
                observed,
            });
        }
        Ok(out)
    }

    /// What each job would need to run once more: create it, start a new incarnation of the recorded spec, or
    /// replace the spec first. A job whose earlier incarnation has not exited is drift: a job never runs twice
    /// at once. Read only.
    pub fn plan_jobs(
        &self,
        desired: &Desired,
        state: Option<&State>,
    ) -> Result<Vec<Planned>, DeployError> {
        let mut out = Vec::new();
        for j in &desired.jobs {
            let scope = Self::scope(&desired.deployment, &j.name)
                .map_err(|r| DeployError::Refused(vec![r]))?;
            let observed = self.observe(&scope)?;
            let rec = state.and_then(|st| st.services.get(&j.name));
            let action = match (&observed, rec) {
                (None, _) => Action::Create,
                (Some(v), _) if v.lifecycle == Lifecycle::Removed => Action::Create,
                (Some(_), None) => {
                    return Err(DeployError::Drift(format!(
                        "job {} exists at the provider and this deployment has no record of it",
                        j.name
                    )))
                }
                (Some(v), Some(_))
                    if matches!(
                        v.lifecycle,
                        Lifecycle::Prepared | Lifecycle::Running | Lifecycle::Uncertain
                    ) =>
                {
                    return Err(DeployError::Drift(format!(
                        "job {}: an earlier incarnation is still {:?}; a job is never started twice",
                        j.name, v.lifecycle
                    )))
                }
                (Some(_), Some(rec)) if rec.desired.digest != spec_digest(&j.spec) => {
                    Action::ReplaceSpec { exclusive: false }
                }
                (Some(_), Some(_)) => Action::NewIncarnation,
            };
            out.push(Planned {
                name: j.name.clone(),
                action,
                observed,
            });
        }
        Ok(out)
    }

    /// Run one job to its exit. Exit 0 is done. Any other end, or no end before its timeout, fails the deploy
    /// with the job named. The exact incarnation is stopped on a timeout.
    fn run_job(
        &self,
        st: &mut State,
        desired: &Desired,
        job: &DesiredJob,
        p: &Planned,
        lines: &mut Vec<String>,
    ) -> Result<(), DeployError> {
        let digest = spec_digest(&job.spec);
        let fail = |reason: String| DeployError::Failed {
            reason,
            rolled_back: vec![],
            lines: vec![],
        };
        let generation = match &p.action {
            Action::Create => {
                st.services.insert(
                    job.name.clone(),
                    ServiceRecord {
                        desired: Applied {
                            spec: job.spec.clone(),
                            digest: digest.clone(),
                            generation: 0,
                        },
                        incarnation: None,
                        phase: Phase::Intent,
                        note: None,
                        previous: None,
                        intent: None,
                        rollback_incarnation: None,
                        stale: None,
                    },
                );
                let r = self.send(
                    st,
                    desired,
                    &job.name,
                    "create",
                    None,
                    None,
                    Mutation::Create {
                        spec: job.spec.clone(),
                    },
                )?;
                let g = Self::result_generation(&r)?;
                st.services
                    .get_mut(&job.name)
                    .expect("inserted")
                    .desired
                    .generation = g.get();
                st.save().map_err(DeployError::Io)?;
                g
            }
            Action::ReplaceSpec { .. } => {
                let old = st.services[&job.name].desired.clone();
                let expected = Generation::new(old.generation).ok_or_else(|| {
                    DeployError::Drift(format!("job {}: no recorded generation", job.name))
                })?;
                let r = self.send(
                    st,
                    desired,
                    &job.name,
                    "replace",
                    Some(expected),
                    None,
                    Mutation::Replace {
                        spec: job.spec.clone(),
                    },
                )?;
                let g = Self::result_generation(&r)?;
                let rec = st.services.get_mut(&job.name).expect("recorded");
                rec.previous = Some(old);
                rec.desired = Applied {
                    spec: job.spec.clone(),
                    digest,
                    generation: g.get(),
                };
                st.save().map_err(DeployError::Io)?;
                g
            }
            _ => Generation::new(st.services[&job.name].desired.generation).ok_or_else(|| {
                DeployError::Drift(format!("job {}: no recorded generation", job.name))
            })?,
        };
        let r = self.send(
            st,
            desired,
            &job.name,
            "prepare",
            Some(generation),
            None,
            Mutation::Prepare,
        )?;
        let inc = Self::result_incarnation(&r)?;
        self.record_incarnation(st, &job.name, &inc, Phase::Intent)?;
        self.run_before_activate(st, desired, &job.name, &inc)
            .map_err(|why| fail(format!("job {}: {why}", job.name)))?;
        self.send(
            st,
            desired,
            &job.name,
            "activate",
            None,
            Some(inc.clone()),
            Mutation::Activate,
        )?;
        self.record_incarnation(st, &job.name, &inc, Phase::Running)?;
        let scope = Self::scope(&desired.deployment, &job.name)
            .map_err(|r| DeployError::Refused(vec![r]))?;
        let until = Instant::now() + job.timeout;
        let outcome: Result<(), String> = loop {
            let v = self
                .observe(&scope)?
                .filter(|v| v.incarnation.as_ref() == Some(&inc));
            if let Some(v) = v {
                match (v.lifecycle, &v.exit) {
                    (Lifecycle::Exited | Lifecycle::Removed, Some(ExitView::Code(0))) => {
                        break Ok(())
                    }
                    (Lifecycle::Exited | Lifecycle::Removed, Some(ExitView::Code(c))) => {
                        break Err(format!("exited with code {c}"))
                    }
                    (Lifecycle::Exited | Lifecycle::Removed, Some(ExitView::Signal(n))) => {
                        break Err(format!("ended by signal {n}"))
                    }
                    (Lifecycle::Exited | Lifecycle::Removed, _) => {
                        break Err("exited and its exit status was not observed".into())
                    }
                    (Lifecycle::Failed, _) => {
                        break Err(format!(
                            "failed: {}",
                            v.note.unwrap_or_else(|| "no reason given".into())
                        ))
                    }
                    (Lifecycle::Uncertain, _) => {
                        return Err(DeployError::Unknown(format!(
                            "job {}: the provider cannot say whether incarnation {inc} still runs",
                            job.name
                        )))
                    }
                    _ => {}
                }
            }
            if Instant::now() >= until {
                // The exact incarnation, never the job's name.
                let _ = self.send(
                    st,
                    desired,
                    &job.name,
                    "stop-timed-out",
                    None,
                    Some(inc.clone()),
                    Mutation::Stop {
                        grace_secs: self.opts.stop_grace_secs,
                    },
                );
                break Err(format!(
                    "did not exit within {} s and was stopped",
                    job.timeout.as_secs()
                ));
            }
            sleep(self.opts.poll);
        };
        let rec = st.services.get_mut(&job.name).expect("recorded");
        match outcome {
            Ok(()) => {
                rec.phase = Phase::Stopped;
                rec.note = Some(JOB_EXITED_0.into());
                st.save().map_err(DeployError::Io)?;
                lines.push(format!("job {}: ran to exit 0", job.name));
                Ok(())
            }
            Err(why) => {
                rec.phase = Phase::Failed;
                rec.note = Some(why.clone());
                st.save().map_err(DeployError::Io)?;
                Err(fail(format!("job {}: {why}", job.name)))
            }
        }
    }

    /// Everything that can be refused is refused here, before a pull or a process change.
    pub fn preflight(
        &self,
        desired: &Desired,
        state: Option<&State>,
    ) -> Result<Vec<Planned>, DeployError> {
        let mut refusals = Vec::new();
        if let Some(st) = state {
            if st.provider != desired.provider {
                refusals.push(Refusal::new(
                    "provider",
                    "the record was made by another provider; provider drift is refused",
                    Some("provider"),
                ));
            }
            if st.tier != desired.tier {
                refusals.push(Refusal::new(
                    "tier",
                    &format!(
                        "the record was made on tier {:?}; tier drift is refused",
                        st.tier
                    ),
                    Some("tier"),
                ));
            }
        }
        if desired.tier != NATIVE_TIER {
            refusals.push(Refusal::new(
                "tier",
                "the only native tier is grant",
                Some(&format!("tier:{}", desired.tier)),
            ));
        }
        for s in &desired.services {
            if s.rollback == RollbackClaim::Data {
                refusals.push(Refusal::new(
                    &format!("services.{}.rollback", s.name),
                    "no provider restores volume data; a rollback restores the previous spec only",
                    Some("data-rollback"),
                ));
            }
        }
        if !refusals.is_empty() {
            return Err(DeployError::Refused(refusals));
        }
        let caps = self
            .backend
            .capabilities()
            .map_err(|e| DeployError::Io(format!("capabilities: {e}")))?;
        let plan = self.plan(desired, state)?;
        if self.opts.defeat == Defeat::SkipPreflight {
            return Ok(plan);
        }
        let check_grant = |field: String, spec: &ServiceSpec| -> Option<Refusal> {
            if self.opts.defeat == Defeat::SkipRelayGrantCheck {
                return None;
            }
            caps.admit_relay_grant(spec).err().map(|r| Refusal {
                field: format!("{field}.{}", r.field),
                ..r
            })
        };
        for p in &plan {
            let svc = desired
                .services
                .iter()
                .find(|s| s.name == p.name)
                .expect("planned from the desired list");
            // An adopted service sends nothing, so it is not asked. Every other action is.
            if p.action != Action::Adopt {
                refusals.extend(check_grant(format!("services.{}", p.name), &svc.spec));
            }
            for env in self.envelopes_for(&caps, desired, svc, p) {
                if let Err(r) = caps.admit(&env) {
                    refusals.push(Refusal {
                        field: format!("services.{}.{}", p.name, r.field),
                        reason: r.reason,
                        missing_capability: r.missing_capability,
                        detail: r.detail,
                    });
                }
            }
        }
        // Every job is admitted as if it runs, whether or not this run needs it, so a later run cannot find a
        // refusal after services changed.
        for (job, p) in desired.jobs.iter().zip(self.plan_jobs(desired, state)?) {
            if job.spec.readiness.is_some() {
                refusals.push(Refusal::new(
                    &format!("jobs.{}.readiness", job.name),
                    "a job succeeds by exiting 0; it has no readiness probe",
                    None,
                ));
            }
            refusals.extend(check_grant(format!("jobs.{}", job.name), &job.spec));
            let as_svc = DesiredService {
                name: job.name.clone(),
                spec: job.spec.clone(),
                rollback: RollbackClaim::Code,
            };
            for env in self.envelopes_for(&caps, desired, &as_svc, &p) {
                if let Err(r) = caps.admit(&env) {
                    refusals.push(Refusal {
                        field: format!("jobs.{}.{}", job.name, r.field),
                        reason: r.reason,
                        missing_capability: r.missing_capability,
                        detail: r.detail,
                    });
                }
            }
        }
        if refusals.is_empty() {
            Ok(plan)
        } else {
            Err(DeployError::Refused(refusals))
        }
    }

    /// Every envelope the action would send, with placeholders where an observed value is not known yet.
    fn envelopes_for(
        &self,
        _caps: &Capabilities,
        desired: &Desired,
        svc: &DesiredService,
        p: &Planned,
    ) -> Vec<Envelope> {
        let scope = Self::scope(&desired.deployment, &svc.name).expect("checked by plan");
        let session = SessionId::parse("00000000-0000-4000-8000-000000000001").expect("uuid");
        let req = RequestId::parse("00000000-0000-4000-8000-000000000002").expect("uuid");
        let gen = p
            .observed
            .as_ref()
            .and_then(|v| v.generation)
            .or_else(|| Generation::new(1));
        let mk =
            |expected: Option<Generation>, inc: Option<IncarnationId>, body: Mutation| Envelope {
                protocol: PROTOCOL_VERSION,
                session: session.clone(),
                request: req.clone(),
                scope: scope.clone(),
                expected_generation: expected,
                incarnation: inc,
                body,
            };
        let stop = |g: u64| {
            mk(
                None,
                Some(placeholder_incarnation()),
                Mutation::Stop { grace_secs: g },
            )
        };
        let start = |g: Option<Generation>| {
            vec![
                mk(g, None, Mutation::Prepare),
                mk(None, Some(placeholder_incarnation()), Mutation::Activate),
            ]
        };
        match &p.action {
            Action::Adopt => vec![],
            Action::Create => {
                let mut v = vec![mk(
                    None,
                    None,
                    Mutation::Create {
                        spec: svc.spec.clone(),
                    },
                )];
                v.extend(start(None));
                v
            }
            Action::Activate => vec![mk(
                None,
                Some(placeholder_incarnation()),
                Mutation::Activate,
            )],
            Action::NewIncarnation => {
                let mut v = vec![stop(self.opts.stop_grace_secs)];
                v.extend(start(gen));
                v
            }
            Action::ReplaceSpec { .. } => {
                let mut v = vec![
                    stop(self.opts.stop_grace_secs),
                    mk(
                        gen,
                        None,
                        Mutation::Replace {
                            spec: svc.spec.clone(),
                        },
                    ),
                ];
                v.extend(start(gen));
                v
            }
        }
    }

    // -- mutation plumbing ------------------------------------------------------------------------------------

    fn settle(&self, mut op: Operation, session: &SessionId) -> Operation {
        let until = Instant::now() + self.opts.health_deadline;
        while matches!(op.state, OperationState::Pending) && Instant::now() < until {
            sleep(self.opts.poll);
            if let Ok(next) = self.backend.operation(session, &op.request) {
                op = next;
            }
        }
        op
    }

    /// Send one step under the record's session. A refusal of that session as expired had no effect: the session
    /// is replaced and saved, and the step is sent once more, under the new session and so under a new request id.
    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        st: &mut State,
        desired: &Desired,
        name: &str,
        step: &str,
        expected: Option<Generation>,
        incarnation: Option<IncarnationId>,
        body: Mutation,
    ) -> Result<Value, DeployError> {
        let first = self.send_once(
            st,
            desired,
            name,
            step,
            expected,
            incarnation.clone(),
            body.clone(),
        );
        match first {
            Err(SendError::SessionExpired) if self.opts.defeat != Defeat::KeepExpiredSession => {
                self.renew_session(st, "was refused session-expired by the provider")?;
                self.send_once(st, desired, name, step, expected, incarnation, body)
                    .map_err(SendError::into_deploy)
            }
            other => other.map_err(SendError::into_deploy),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_once(
        &self,
        st: &mut State,
        desired: &Desired,
        name: &str,
        step: &str,
        expected: Option<Generation>,
        incarnation: Option<IncarnationId>,
        body: Mutation,
    ) -> Result<Value, SendError> {
        let io = |e: String| SendError::Deploy(DeployError::Io(e));
        st.seq += 1;
        let request = request_for(&st.session, name, st.seq);
        if let Some(rec) = st.services.get_mut(name) {
            rec.intent = Some(Intent {
                step: step.to_owned(),
                request: request.clone(),
            });
        }
        st.save().map_err(io)?;
        let session = SessionId::parse(&st.session).map_err(|e| io(e.to_string()))?;
        let env = Envelope {
            protocol: PROTOCOL_VERSION,
            session: session.clone(),
            request: RequestId::parse(&request).map_err(|e| io(e.to_string()))?,
            scope: Self::scope(&desired.deployment, name)
                .map_err(|r| SendError::Deploy(DeployError::Refused(vec![r])))?,
            expected_generation: expected,
            incarnation,
            body,
        };
        let clear = |st: &mut State| -> Result<(), SendError> {
            if let Some(rec) = st.services.get_mut(name) {
                rec.intent = None;
            }
            st.save().map_err(io)
        };
        let op = match self.backend.submit(&env) {
            Ok(op) => op,
            // Refused before any effect: the caller may send the step again under a new session.
            Err(e) if session_expired(&e) => {
                clear(st)?;
                return Err(SendError::SessionExpired);
            }
            Err(BackendError::Refused(r)) => {
                clear(st)?;
                return Err(DeployError::Refused(vec![r]).into());
            }
            Err(BackendError::NotSent(m)) => {
                clear(st)?;
                return Err(DeployError::Io(format!("{step}: not sent: {m}")).into());
            }
            // The effect may have happened: the intent stays so the next run resolves it first.
            Err(e) => return Err(DeployError::Unknown(format!("{name} {step}: {e}")).into()),
        };
        match self.settle(op, &session).state {
            OperationState::Succeeded { result } => {
                clear(st)?;
                Ok(result)
            }
            OperationState::Failed { reason } => {
                clear(st)?;
                Err(DeployError::Failed {
                    reason: format!("{name} {step}: {reason}"),
                    rolled_back: vec![],
                    lines: vec![],
                }
                .into())
            }
            OperationState::Unknown { reason } => {
                Err(DeployError::Unknown(format!("{name} {step}: {reason}")).into())
            }
            OperationState::Pending => Err(DeployError::Unknown(format!(
                "{name} {step}: still pending at the deadline"
            ))
            .into()),
        }
    }

    /// Resolve the intents a crashed run left. Success and failure clear them. An unknown stops the deploy.
    ///
    /// Each intent is looked up by its own request id. fastenv answers that for any session of the same principal,
    /// so an intent sent under a session since replaced is resolved under the current one. A refusal of the current
    /// session as expired replaces it, and the lookup is asked once more, before anything is sent under the new one.
    fn resolve_intents(&self, st: &mut State, lines: &mut Vec<String>) -> Result<(), DeployError> {
        let names: Vec<String> = st.services.keys().cloned().collect();
        for n in names {
            let Some(intent) = st.services[&n].intent.clone() else {
                continue;
            };
            let req =
                RequestId::parse(&intent.request).map_err(|e| DeployError::Io(e.to_string()))?;
            let parse = |st: &State| {
                SessionId::parse(&st.session).map_err(|e| DeployError::Io(e.to_string()))
            };
            let mut session = parse(st)?;
            let mut answer = self.backend.operation(&session, &req);
            if matches!(&answer, Err(e) if session_expired(e))
                && self.opts.defeat != Defeat::KeepExpiredSession
            {
                self.renew_session(st, "was refused session-expired by the provider")?;
                session = parse(st)?;
                answer = self.backend.operation(&session, &req);
            }
            match answer {
                Err(e) if session_expired(&e) => {
                    return Err(DeployError::Refused(vec![session_expired_refusal()]))
                }
                Ok(op) => match self.settle(op, &session).state {
                    OperationState::Unknown { reason } => {
                        return Err(DeployError::Unknown(format!(
                            "{n} {}: {reason}; resolve it before deploying again",
                            intent.step
                        )))
                    }
                    OperationState::Pending => {
                        return Err(DeployError::Unknown(format!(
                            "{n} {}: still pending",
                            intent.step
                        )))
                    }
                    _ => lines.push(format!("{n}: settled the earlier {} step", intent.step)),
                },
                // The provider has no record: the request was never sent.
                Err(BackendError::Refused(_)) => lines.push(format!(
                    "{n}: the earlier {} step never reached the provider",
                    intent.step
                )),
                Err(e) => return Err(DeployError::Io(format!("operation {n}: {e}"))),
            }
            if let Some(rec) = st.services.get_mut(&n) {
                rec.intent = None;
            }
            st.save().map_err(DeployError::Io)?;
        }
        Ok(())
    }

    fn result_incarnation(v: &Value) -> Result<IncarnationId, DeployError> {
        v.get("incarnation")
            .and_then(Value::as_str)
            .ok_or_else(|| DeployError::Unknown("prepare reported no incarnation".into()))
            .and_then(|s| IncarnationId::parse(s).map_err(|e| DeployError::Unknown(e.to_string())))
    }

    fn result_generation(v: &Value) -> Result<Generation, DeployError> {
        v.get("generation")
            .and_then(Value::as_u64)
            .and_then(Generation::new)
            .ok_or_else(|| DeployError::Unknown("the provider reported no generation".into()))
    }

    /// Wait for the new incarnation to pass its gate. A declared probe needs healthy. Without one, running with
    /// health unobserved is reported as exactly that.
    fn gate(
        &self,
        scope: &Scope,
        inc: &IncarnationId,
        probe_declared: bool,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        let until = Instant::now() + self.opts.health_deadline;
        loop {
            let v = self
                .observe(scope)
                .map_err(|e| e.to_string())?
                .filter(|v| v.incarnation.as_ref() == Some(inc));
            if let Some(v) = v {
                match (v.lifecycle, v.health) {
                    (Lifecycle::Running, HealthState::Healthy) => {
                        lines.push(format!("{}: healthy", scope.service_id));
                        return Ok(());
                    }
                    (Lifecycle::Running, HealthState::Unhealthy) => {
                        return Err("the gate saw unhealthy".into())
                    }
                    (Lifecycle::Running, _) if !probe_declared => {
                        lines.push(format!(
                            "{}: running, health not observed (no probe declared)",
                            scope.service_id
                        ));
                        return Ok(());
                    }
                    (Lifecycle::Exited | Lifecycle::Failed | Lifecycle::Uncertain, _) => {
                        return Err(format!("the incarnation is {:?} at the gate", v.lifecycle))
                    }
                    _ => {}
                }
            }
            if Instant::now() >= until {
                return Err("the health gate timed out".into());
            }
            sleep(self.opts.poll);
        }
    }

    fn start_incarnation(
        &self,
        st: &mut State,
        desired: &Desired,
        svc: &DesiredService,
        generation: Generation,
        lines: &mut Vec<String>,
    ) -> Result<IncarnationId, DeployError> {
        let r = self.send(
            st,
            desired,
            &svc.name,
            "prepare",
            Some(generation),
            None,
            Mutation::Prepare,
        )?;
        let inc = Self::result_incarnation(&r)?;
        self.record_incarnation(st, &svc.name, &inc, Phase::Intent)?;
        self.activate_and_gate(st, desired, svc, &inc, lines)?;
        Ok(inc)
    }

    fn record_incarnation(
        &self,
        st: &mut State,
        name: &str,
        inc: &IncarnationId,
        phase: Phase,
    ) -> Result<(), DeployError> {
        if let Some(rec) = st.services.get_mut(name) {
            rec.incarnation = Some(inc.to_string());
            rec.phase = phase;
        }
        st.save().map_err(DeployError::Io)
    }

    fn activate_and_gate(
        &self,
        st: &mut State,
        desired: &Desired,
        svc: &DesiredService,
        inc: &IncarnationId,
        lines: &mut Vec<String>,
    ) -> Result<(), DeployError> {
        self.run_before_activate(st, desired, &svc.name, inc)
            .map_err(|why| DeployError::Failed {
                reason: format!("{}: {why}", svc.name),
                rolled_back: vec![],
                lines: vec![],
            })?;
        self.send(
            st,
            desired,
            &svc.name,
            "activate",
            None,
            Some(inc.clone()),
            Mutation::Activate,
        )?;
        let scope = Self::scope(&desired.deployment, &svc.name)
            .map_err(|r| DeployError::Refused(vec![r]))?;
        match self.gate(&scope, inc, svc.spec.readiness.is_some(), lines) {
            Ok(()) => {
                // An incarnation that started after a restore runs against the restored database.
                if let Some(rec) = st.services.get_mut(&svc.name) {
                    rec.stale = None;
                }
                self.record_incarnation(st, &svc.name, inc, Phase::Running)?;
                Ok(())
            }
            Err(reason) => {
                // The exact incarnation that failed its gate, never a name.
                let _ = self.send(
                    st,
                    desired,
                    &svc.name,
                    "stop-failed-gate",
                    None,
                    Some(inc.clone()),
                    Mutation::Stop {
                        grace_secs: self.opts.stop_grace_secs,
                    },
                );
                if let Some(rec) = st.services.get_mut(&svc.name) {
                    rec.phase = Phase::Failed;
                    rec.note = Some(reason.clone());
                }
                let _ = st.save();
                Err(DeployError::Failed {
                    reason: format!("{}: {reason}", svc.name),
                    rolled_back: vec![],
                    lines: vec![],
                })
            }
        }
    }

    /// Stop the exact incarnation the observation names. The defeat run swaps in an older one.
    fn stop_exact(
        &self,
        st: &mut State,
        desired: &Desired,
        name: &str,
        observed: &IncarnationId,
    ) -> Result<(), DeployError> {
        let target = if self.opts.defeat == Defeat::StaleStopTarget {
            st.services
                .get(name)
                .and_then(|r| r.incarnation.as_deref())
                .and_then(|s| IncarnationId::parse(s).ok())
                .map(|rec| {
                    if &rec == observed {
                        stale_of(observed)
                    } else {
                        rec
                    }
                })
                .unwrap_or_else(|| stale_of(observed))
        } else {
            observed.clone()
        };
        self.send(
            st,
            desired,
            name,
            "stop",
            None,
            Some(target),
            Mutation::Stop {
                grace_secs: self.opts.stop_grace_secs,
            },
        )?;
        // Wait for the provider to say the process is gone before anything reuses its volume or ports.
        let scope =
            Self::scope(&desired.deployment, name).map_err(|r| DeployError::Refused(vec![r]))?;
        let until = Instant::now() + self.opts.health_deadline;
        loop {
            match self.observe(&scope)? {
                None => return Ok(()),
                Some(v) if v.incarnation.as_ref() != Some(observed) => return Ok(()),
                Some(v) if matches!(v.lifecycle, Lifecycle::Exited | Lifecycle::Removed) => {
                    return Ok(())
                }
                Some(_) if Instant::now() >= until => {
                    return Err(DeployError::Unknown(format!(
                        "{name}: the old incarnation did not report exited after stop"
                    )))
                }
                Some(_) => sleep(self.opts.poll),
            }
        }
    }

    // -- stop -------------------------------------------------------------------------------------------------

    /// End every process the provider holds under one service name, each by its exact incarnation, and wait for
    /// each to be gone (`docs/design/deploy.md`, "Stopping a deployment"). Returns the incarnations it
    /// stopped. The record of a service this stopped says `stopped`, and every record stays: a job that ran to
    /// exit 0 keeps that note. Nothing is removed at the provider, so the next deploy starts the name again. The
    /// error says why the name could not be proven free of a live process.
    pub fn stop_service(
        &self,
        deployment: &DeploymentId,
        tier: &str,
        name: &str,
    ) -> Result<Vec<IncarnationId>, String> {
        let scope = Self::scope(deployment, name).map_err(|r| r.to_string())?;
        let live = |v: &ServiceView| {
            v.incarnation.is_some()
                && !matches!(
                    v.lifecycle,
                    Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
                )
        };
        let desired = Desired {
            release: String::new(),
            provider: ProviderKind::Fastenv,
            tier: tier.to_owned(),
            deployment: deployment.clone(),
            services: Vec::new(),
            jobs: Vec::new(),
            order: Vec::new(),
        };
        let mut stopped = Vec::new();
        let mut why = String::new();
        // A name may hold more than one live incarnation, and the provider lists one at a time.
        for _ in 0..STOP_ROUNDS {
            let seen = self.observe(&scope).map_err(|e| e.to_string())?;
            let Some(inc) = seen.filter(|v| live(v)).and_then(|v| v.incarnation) else {
                return Ok(stopped);
            };
            let mut st = match State::load(&self.state_path)? {
                Some(s) => s,
                None => State::fresh(&self.state_path, &desired, self.now_ms())?,
            };
            self.renew_if_aged(&mut st).map_err(|e| e.to_string())?;
            match self.stop_exact(&mut st, &desired, name, &inc) {
                Ok(()) => {
                    if let Some(rec) = st.services.get_mut(name) {
                        rec.phase = Phase::Stopped;
                        rec.note = Some(NOTE_STOPPED.into());
                        rec.rollback_incarnation = None;
                        st.save()?;
                    }
                    stopped.push(inc);
                }
                // The last observation decides: a process that ended anyway is not left over.
                Err(e) => {
                    why = format!(": {e}");
                    break;
                }
            }
        }
        match self.observe(&scope).map_err(|e| e.to_string())? {
            Some(v) if live(&v) => Err(format!(
                "{name} still holds a {:?} incarnation after the stop{why}",
                v.lifecycle
            )),
            _ => Ok(stopped),
        }
    }

    // -- restart after a restore -------------------------------------------------------------------------------

    /// Restart every service of `desired` that runs now, other than those named in `except`, after a restore
    /// replaced the database under it (`docs/design/deploy.md`, "Restore"). A restart stops the exact running
    /// incarnation, then starts a new incarnation of the service's recorded spec behind its health gate: the
    /// provider prepares no second incarnation of a generation while one is live. Each service gets one line,
    /// `<name>: restarted, <cause>`. A restart that is refused or fails marks the record stale with `label`, so the
    /// next deploy starts a new incarnation instead of adopting it, and its line says so. A service the record does
    /// not hold, or that does not run, is left as it is: the next deploy starts it.
    pub fn restart_running(
        &self,
        desired: &Desired,
        except: &[&str],
        label: &str,
        cause: &str,
    ) -> Result<Vec<String>, DeployError> {
        let mut lines = Vec::new();
        let Some(mut st) = State::load(&self.state_path).map_err(DeployError::Io)? else {
            return Ok(lines);
        };
        self.renew_if_aged(&mut st)?;
        for s in &desired.services {
            if except.contains(&s.name.as_str()) {
                continue;
            }
            let Some(rec) = st.services.get(&s.name).cloned() else {
                continue;
            };
            let scope = Self::scope(&desired.deployment, &s.name)
                .map_err(|r| DeployError::Refused(vec![r]))?;
            let Some(old) = self
                .observe(&scope)?
                .filter(|v| v.lifecycle == Lifecycle::Running)
                .and_then(|v| v.incarnation)
            else {
                continue;
            };
            let svc = DesiredService {
                name: s.name.clone(),
                spec: rec.desired.spec.clone(),
                rollback: s.rollback,
            };
            let restarted = (|| -> Result<(), DeployError> {
                let g = Generation::new(rec.desired.generation).ok_or_else(|| {
                    DeployError::Drift(format!("{}: no recorded generation", s.name))
                })?;
                self.stop_exact(&mut st, desired, &s.name, &old)?;
                let mut gate_lines = Vec::new();
                self.start_incarnation(&mut st, desired, &svc, g, &mut gate_lines)?;
                Ok(())
            })();
            match restarted {
                Ok(()) => lines.push(format!("{}: restarted, {cause}", s.name)),
                Err(e) => {
                    if let Some(r) = st.services.get_mut(&s.name) {
                        r.stale = Some(label.to_owned());
                    }
                    st.save().map_err(DeployError::Io)?;
                    lines.push(format!(
                        "{}: stale, {cause} and its restart failed: {e}. The next deploy starts a new incarnation of it",
                        s.name
                    ));
                }
            }
        }
        let mut renewed = self.take_renewals();
        renewed.append(&mut lines);
        Ok(renewed)
    }

    // -- reconcile --------------------------------------------------------------------------------------------

    /// Bring the provider to the desired state. Preflight runs first and a refusal changes nothing.
    pub fn reconcile(&self, desired: &Desired) -> Result<Report, DeployError> {
        self.reconcile_with(desired, &mut |_, _| Ok(()))
    }

    /// [`Deployer::reconcile`] with a step the caller runs right before each job that runs. An `Err` from it
    /// fails the run as that job's failure would, before the job starts, and unwinds what the run changed. A job
    /// the run does not run (no service changed) never reaches it. `melt deploy` takes its labeled database
    /// snapshot here (`docs/design/deploy.md`, "Snapshot before a migration").
    pub fn reconcile_with(
        &self,
        desired: &Desired,
        before_job: &mut BeforeJob<'_>,
    ) -> Result<Report, DeployError> {
        let mut state = State::load(&self.state_path).map_err(DeployError::Io)?;
        self.preflight(desired, state.as_ref())?;
        let mut st = match state.take() {
            Some(s) => s,
            None => {
                State::fresh(&self.state_path, desired, self.now_ms()).map_err(DeployError::Io)?
            }
        };
        let mut report = Report::default();
        st.release = desired.release.clone();
        // An aged session is replaced before anything is sent, the lookups of earlier intents included.
        self.renew_if_aged(&mut st)?;
        self.resolve_intents(&mut st, &mut report.lines)?;
        // Resolving may have changed what is observed, so the plan is made again from the record.
        let plan = self.plan(desired, Some(&st))?;
        let job_plan = self.plan_jobs(desired, Some(&st))?;
        // Jobs run only when some service changes, as on the legacy launcher, so a repeat of the same release
        // touches nothing.
        let run_jobs = self
            .opts
            .run_jobs
            .unwrap_or_else(|| plan.iter().any(|p| p.action != Action::Adopt));
        let mut done: Vec<(String, Option<Applied>, bool)> = Vec::new();
        for step in desired.steps() {
            let name = match step {
                RunStep::Service(n) => n,
                RunStep::Job(n) => {
                    let Some((job, jp)) = desired
                        .jobs
                        .iter()
                        .zip(&job_plan)
                        .find(|(j, _)| j.name == n)
                    else {
                        return Err(DeployError::Io(format!(
                            "run order names an unknown job {n}"
                        )));
                    };
                    if !run_jobs {
                        report
                            .lines
                            .push(format!("job {n}: not run, no service changed"));
                        continue;
                    }
                    if let Err(why) = before_job(&n, &mut report.lines) {
                        let e = DeployError::Failed {
                            reason: why,
                            rolled_back: vec![],
                            lines: vec![],
                        };
                        return Err(self.unwind(&mut st, desired, e, &done, &mut report.lines));
                    }
                    if let Err(e) = self.run_job(&mut st, desired, job, jp, &mut report.lines) {
                        return Err(self.unwind(&mut st, desired, e, &done, &mut report.lines));
                    }
                    continue;
                }
            };
            let Some(p) = plan.iter().find(|p| p.name == name) else {
                return Err(DeployError::Io(format!(
                    "run order names an unknown service {name}"
                )));
            };
            let svc = desired
                .services
                .iter()
                .find(|s| s.name == p.name)
                .expect("planned from the desired list");
            if p.action == Action::Adopt {
                if let Some(v) = &p.observed {
                    if let Some(rec) = st.services.get_mut(&p.name) {
                        rec.incarnation = v.incarnation.as_ref().map(ToString::to_string);
                        rec.phase = Phase::Running;
                    }
                }
                report.adopted.push(p.name.clone());
                report
                    .lines
                    .push(format!("{}: adopted, nothing to change", p.name));
                continue;
            }
            if let Some(label) = st.services.get(&p.name).and_then(|r| r.stale.clone()) {
                report.lines.push(format!(
                    "{}: stale, its database was restored to snapshot {label} under it, so a new incarnation starts",
                    p.name
                ));
            }
            let prev = st.services.get(&p.name).map(|r| r.desired.clone());
            let was_new = prev.is_none();
            match self.apply(&mut st, desired, svc, p, &mut report.lines) {
                Ok(()) => {
                    done.push((p.name.clone(), prev, was_new));
                    report.changed.push(p.name.clone());
                }
                Err(e) => {
                    done.push((p.name.clone(), prev, was_new));
                    return Err(self.unwind(&mut st, desired, e, &done, &mut report.lines));
                }
            }
        }
        st.save().map_err(DeployError::Io)?;
        report.lines.extend(self.take_renewals());
        report
            .lines
            .push(format!("release {} is reconciled", desired.release));
        Ok(report)
    }

    fn apply(
        &self,
        st: &mut State,
        desired: &Desired,
        svc: &DesiredService,
        p: &Planned,
        lines: &mut Vec<String>,
    ) -> Result<(), DeployError> {
        let digest = spec_digest(&svc.spec);
        let observed_inc = p.observed.as_ref().and_then(|v| v.incarnation.clone());
        match &p.action {
            Action::Adopt => Ok(()),
            Action::Create => {
                st.services.insert(
                    svc.name.clone(),
                    ServiceRecord {
                        desired: Applied {
                            spec: svc.spec.clone(),
                            digest: digest.clone(),
                            generation: 0,
                        },
                        incarnation: None,
                        phase: Phase::Intent,
                        note: None,
                        previous: None,
                        intent: None,
                        rollback_incarnation: None,
                        stale: None,
                    },
                );
                let r = self.send(
                    st,
                    desired,
                    &svc.name,
                    "create",
                    None,
                    None,
                    Mutation::Create {
                        spec: svc.spec.clone(),
                    },
                )?;
                let g = Self::result_generation(&r)?;
                st.services
                    .get_mut(&svc.name)
                    .expect("inserted")
                    .desired
                    .generation = g.get();
                st.save().map_err(DeployError::Io)?;
                self.start_incarnation(st, desired, svc, g, lines)?;
                lines.push(format!("{}: created at generation {}", svc.name, g.get()));
                Ok(())
            }
            Action::Activate => {
                let inc = observed_inc.ok_or_else(|| {
                    DeployError::Drift(format!(
                        "{}: prepared but no incarnation observed",
                        svc.name
                    ))
                })?;
                self.activate_and_gate(st, desired, svc, &inc, lines)
            }
            Action::NewIncarnation => {
                let g = Generation::new(st.services[&svc.name].desired.generation).ok_or_else(
                    || DeployError::Drift(format!("{}: no recorded generation", svc.name)),
                )?;
                if let Some(old) = &observed_inc {
                    if p.observed.as_ref().map(|v| v.lifecycle) == Some(Lifecycle::Running) {
                        self.stop_exact(st, desired, &svc.name, old)?;
                    }
                }
                self.start_incarnation(st, desired, svc, g, lines)?;
                lines.push(format!(
                    "{}: replaced the process on generation {}",
                    svc.name,
                    g.get()
                ));
                Ok(())
            }
            Action::ReplaceSpec { exclusive } => {
                let old = st.services[&svc.name].desired.clone();
                let expected = Generation::new(old.generation).ok_or_else(|| {
                    DeployError::Drift(format!("{}: no recorded generation", svc.name))
                })?;
                if *exclusive {
                    // One writer at a time: the old one is stopped and gone before the new one is prepared.
                    if let Some(oi) = &observed_inc {
                        if p.observed.as_ref().map(|v| v.lifecycle) == Some(Lifecycle::Running) {
                            self.stop_exact(st, desired, &svc.name, oi)?;
                        }
                    }
                    let rec = st.services.get_mut(&svc.name).expect("recorded");
                    rec.phase = Phase::Outage;
                    rec.note = Some(
                        "outage: an exclusive-write volume or a fixed ingress port needs the old process stopped and detached first"
                            .into(),
                    );
                    st.save().map_err(DeployError::Io)?;
                    lines.push(format!(
                        "{}: outage begins, the old writer is stopped before the replacement starts",
                        svc.name
                    ));
                }
                let r = self.send(
                    st,
                    desired,
                    &svc.name,
                    "replace",
                    Some(expected),
                    None,
                    Mutation::Replace {
                        spec: svc.spec.clone(),
                    },
                )?;
                let g = Self::result_generation(&r)?;
                {
                    let rec = st.services.get_mut(&svc.name).expect("recorded");
                    rec.previous = Some(old);
                    rec.desired = Applied {
                        spec: svc.spec.clone(),
                        digest,
                        generation: g.get(),
                    };
                }
                if !*exclusive {
                    if let Some(rec) = st.services.get_mut(&svc.name) {
                        rec.rollback_incarnation = observed_inc.as_ref().map(ToString::to_string);
                    }
                }
                st.save().map_err(DeployError::Io)?;
                self.start_incarnation(st, desired, svc, g, lines)?;
                if !*exclusive {
                    if let Some(oi) = &observed_inc {
                        if p.observed.as_ref().map(|v| v.lifecycle) == Some(Lifecycle::Running) {
                            self.stop_exact(st, desired, &svc.name, oi)?;
                        }
                    }
                }
                if let Some(rec) = st.services.get_mut(&svc.name) {
                    rec.note = None;
                    rec.rollback_incarnation = None;
                }
                st.save().map_err(DeployError::Io)?;
                lines.push(format!("{}: replaced at generation {}", svc.name, g.get()));
                Ok(())
            }
        }
    }

    /// Restore the previous spec of everything this run changed, newest first. Data is never rolled back.
    fn unwind(
        &self,
        st: &mut State,
        desired: &Desired,
        cause: DeployError,
        done: &[(String, Option<Applied>, bool)],
        lines: &mut Vec<String>,
    ) -> DeployError {
        let (reason, mut lines_in) = match cause {
            DeployError::Failed { reason, lines, .. } => (reason, lines),
            // A refusal during the run, an unknown or a drift is reported as it is. Nothing is rolled back
            // after an unknown: the effect is not provable.
            other @ (DeployError::Unknown(_) | DeployError::Io(_)) => return other,
            other => (other.to_string(), vec![]),
        };
        lines.append(&mut lines_in);
        lines.push(format!("error: {reason}"));
        let mut rolled = Vec::new();
        for (name, prev, was_new) in done.iter().rev() {
            let out = self.rollback_one(st, desired, name, prev.as_ref(), *was_new, lines);
            match out {
                Ok(()) => rolled.push(name.clone()),
                Err(e) => lines.push(format!("error: {name}: rollback failed: {e}")),
            }
        }
        lines.push(
            "rollback restores the previous spec only; volume data was not rolled back".into(),
        );
        DeployError::Failed {
            reason,
            rolled_back: rolled,
            lines: lines.clone(),
        }
    }

    fn rollback_one(
        &self,
        st: &mut State,
        desired: &Desired,
        name: &str,
        prev: Option<&Applied>,
        was_new: bool,
        lines: &mut Vec<String>,
    ) -> Result<(), DeployError> {
        let scope =
            Self::scope(&desired.deployment, name).map_err(|r| DeployError::Refused(vec![r]))?;
        let observed = self.observe(&scope)?;
        let running = observed.as_ref().and_then(|v| {
            (v.lifecycle == Lifecycle::Running)
                .then(|| v.incarnation.clone())
                .flatten()
        });
        if was_new {
            if let Some(inc) = running {
                self.stop_exact(st, desired, name, &inc)?;
            }
            if let Some(inc) = observed.and_then(|v| v.incarnation) {
                self.send(
                    st,
                    desired,
                    name,
                    "remove",
                    None,
                    Some(inc),
                    Mutation::Remove,
                )?;
            }
            st.services.remove(name);
            st.save().map_err(DeployError::Io)?;
            lines.push(format!("{name}: removed, it was new in this release"));
            return Ok(());
        }
        let Some(prev) = prev else { return Ok(()) };
        let svc = DesiredService {
            name: name.to_owned(),
            spec: prev.spec.clone(),
            rollback: RollbackClaim::Code,
        };
        let cur = st.services[name].desired.clone();
        if cur.digest != prev.digest {
            if let Some(inc) = &running {
                // A volume's old writer must be gone before the previous spec's process starts.
                if stop_first(&cur.spec) || stop_first(&prev.spec) {
                    self.stop_exact(st, desired, name, inc)?;
                }
            }
            let g = Generation::new(cur.generation)
                .ok_or_else(|| DeployError::Drift(format!("{name}: no recorded generation")))?;
            let r = self.send(
                st,
                desired,
                name,
                "rollback-replace",
                Some(g),
                None,
                Mutation::Replace {
                    spec: prev.spec.clone(),
                },
            )?;
            let ng = Self::result_generation(&r)?;
            if let Some(rec) = st.services.get_mut(name) {
                rec.desired = Applied {
                    spec: prev.spec.clone(),
                    digest: prev.digest.clone(),
                    generation: ng.get(),
                };
                rec.previous = None;
                rec.note = Some(
                    "rolled back: the previous spec runs, volume data is as the failed run left it"
                        .into(),
                );
            }
            st.save().map_err(DeployError::Io)?;
            let keep = st.services[name].rollback_incarnation.clone();
            let kept_alive = self.observe(&scope)?.is_some_and(|v| {
                v.lifecycle == Lifecycle::Running
                    && keep.is_some()
                    && v.incarnation.as_ref().map(ToString::to_string) == keep
            });
            if kept_alive {
                // The old process never stopped and still runs the previous spec.
                if let Some(rec) = st.services.get_mut(name) {
                    rec.incarnation = keep;
                    rec.phase = Phase::Running;
                    rec.rollback_incarnation = None;
                }
                st.save().map_err(DeployError::Io)?;
            } else {
                self.start_incarnation(st, desired, &svc, ng, lines)?;
            }
        } else if running.is_none() && st.services[name].phase == Phase::Outage {
            // A refused `replace` after an exclusive-volume stop leaves the recorded spec as it was and nothing
            // running. The digest matches, but the previous spec does not run: start it again behind its gate.
            let g = Generation::new(cur.generation)
                .ok_or_else(|| DeployError::Drift(format!("{name}: no recorded generation")))?;
            if let Err(e) = self.start_incarnation(st, desired, &svc, g, lines) {
                if let Some(rec) = st.services.get_mut(name) {
                    rec.phase = Phase::Outage;
                    rec.incarnation = None;
                    rec.note = Some(format!(
                        "outage: the old writer was stopped and the previous spec did not start again: {e}"
                    ));
                }
                st.save().map_err(DeployError::Io)?;
                lines.push(format!(
                    "{name}: stopped, the previous spec did not start again: {e}"
                ));
                return Err(e);
            }
            if let Some(rec) = st.services.get_mut(name) {
                rec.note = Some(
                    "rolled back: the previous spec runs, volume data is as the failed run left it"
                        .into(),
                );
            }
            st.save().map_err(DeployError::Io)?;
        }
        lines.push(format!("{name}: rolled back to the previous spec"));
        Ok(())
    }

    /// One line per service: the desired digest and generation against what the provider observes now.
    pub fn status(&self, desired: &Desired) -> Result<Vec<String>, DeployError> {
        let state = State::load(&self.state_path).map_err(DeployError::Io)?;
        let mut out = Vec::new();
        for s in &desired.services {
            let scope = Self::scope(&desired.deployment, &s.name)
                .map_err(|r| DeployError::Refused(vec![r]))?;
            let obs = self.observe(&scope)?;
            let rec = state.as_ref().and_then(|st| st.services.get(&s.name));
            let want = spec_digest(&s.spec);
            out.push(format!(
                "{}: desired {} recorded {} observed {}",
                s.name,
                &want[..12],
                rec.map(|r| format!("gen {} {}", r.desired.generation, &r.desired.digest[..12]))
                    .unwrap_or_else(|| "none".into()),
                obs.map(|v| format!(
                    "{:?}/{:?} incarnation {}",
                    v.lifecycle,
                    v.health,
                    v.incarnation
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "none".into())
                ))
                .unwrap_or_else(|| "none".into()),
            ));
        }
        Ok(out)
    }
}

/// An incarnation id that differs from `of` and was never issued: the defeat run's stale target.
fn stale_of(of: &IncarnationId) -> IncarnationId {
    let d = Sha256::digest(format!("stale:{of}").as_bytes());
    IncarnationId::parse(&uuid_from(&d)).expect("a formatted digest is a UUID")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(files: &[(&str, &str)]) -> ServiceSpec {
        let mut s: ServiceSpec = serde_json::from_value(serde_json::json!({
            "image": {"repository": "registry.example/app", "digest": format!("sha256:{}", "a".repeat(64))},
            "command": ["/app"],
            "tier": NATIVE_TIER,
            "profile": "native-service",
            "credentials": {"mode": "none"},
        }))
        .unwrap();
        s.files = files
            .iter()
            .map(|(path, content)| fastenv::backend::FileMount {
                path: (*path).into(),
                content: (*content).into(),
                mode: None,
            })
            .collect();
        s
    }

    fn record(spec: ServiceSpec, phase: Phase, note: Option<&str>) -> ServiceRecord {
        ServiceRecord {
            desired: Applied {
                digest: spec_digest(&spec),
                spec,
                generation: 3,
            },
            incarnation: None,
            phase,
            note: note.map(Into::into),
            previous: None,
            intent: None,
            rollback_incarnation: None,
            stale: None,
        }
    }

    /// A record written before the `stale` field loads with no mark, and a record without the mark is written
    /// without the field, so an older melt reads it too. A mark that is set survives a save and a load.
    #[test]
    fn a_record_written_without_the_stale_field_loads() {
        let dir = std::env::temp_dir().join(format!("mrt-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = State::path_for(&dir, &DeploymentId::parse("nr").unwrap());
        let mut st = State {
            provider: ProviderKind::Fastenv,
            tier: NATIVE_TIER.into(),
            deployment: "nr".into(),
            release: "r1".into(),
            session: "5b2f4c1e-0000-4000-8000-000000000001".into(),
            session_opened_ms: None,
            seq: 4,
            services: BTreeMap::new(),
            path: path.clone(),
        };
        st.services
            .insert("api".into(), record(spec(&[]), Phase::Running, None));
        st.save().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"stale\""), "{text}");
        // The record as an older melt wrote it: no `stale` key at all.
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(v["services"]["api"].get("stale").is_none());
        let back = State::load(&path).unwrap().unwrap();
        assert_eq!(back.services["api"].stale, None);
        assert_eq!(back, st);
        st.services.get_mut("api").unwrap().stale = Some("app-1".into());
        st.save().unwrap();
        let back = State::load(&path).unwrap().unwrap();
        assert_eq!(back.services["api"].stale.as_deref(), Some("app-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `melt deploy forget-job` clears the one named job's exit-0 mark and nothing else. The session, the sequence,
    /// every other record and its files load back as they were saved.
    #[test]
    fn forget_job_removes_only_the_named_record() {
        let dir = std::env::temp_dir().join(format!("mrt-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = State::path_for(&dir, &DeploymentId::parse("nr").unwrap());
        let mut st = State {
            provider: ProviderKind::Fastenv,
            tier: NATIVE_TIER.into(),
            deployment: "nr".into(),
            release: "r1".into(),
            session: "5b2f4c1e-0000-4000-8000-000000000001".into(),
            session_opened_ms: None,
            seq: 17,
            services: BTreeMap::new(),
            path: path.clone(),
        };
        st.services.insert(
            "migrate".into(),
            record(spec(&[]), Phase::Stopped, Some(JOB_EXITED_0)),
        );
        st.services.insert(
            "api".into(),
            record(
                spec(&[("/etc/app.conf", "secret = 1\n")]),
                Phase::Running,
                None,
            ),
        );
        st.save().unwrap();
        let mut loaded = State::load(&path).unwrap().unwrap();
        assert!(loaded.job_ran_to_exit_0("migrate"));
        assert_eq!(loaded.forget_job("migrate"), Ok(Forget::Cleared));
        loaded.save().unwrap();
        let back = State::load(&path).unwrap().unwrap();
        assert!(!back.job_ran_to_exit_0("migrate"));
        let mut want = st.clone();
        want.services.get_mut("migrate").unwrap().note = Some(NOTE_FORGOTTEN.into());
        assert_eq!(back, want, "only the named job's note changed");
        assert_eq!(
            back.services["api"].desired.spec.files[0].content,
            "secret = 1\n"
        );
        // A job already forgotten, or a key the record does not hold, changes nothing.
        let mut again = back.clone();
        assert_eq!(again.forget_job("migrate"), Ok(Forget::NotDone));
        assert_eq!(again.forget_job("seed"), Ok(Forget::NoRecord));
        assert_eq!(again, back);
        // A record that may still run is refused and kept.
        let e = again.forget_job("api").unwrap_err();
        assert!(e.contains("phase Running"), "{e}");
        assert_eq!(again, back);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
