//! Wires the scheduler to a deployment: the `QueueApi` over `melt-queue`'s registry and the authenticated QUIC
//! transport, the `Launcher` over the fastenv native provider, and one runnable loop.
//!
//! Canonical: `melt/docs/design/scheduler.md` ("The launcher and queue adapters, as implemented") and
//! `melt/docs/design/deploy.md`. Plan: melt-scheduler-launcher-and-queue-adapters.
//!
//! Why this crate. `melt-runtime` owns the `Scheduler`, `QueueApi` and `Launcher` and cannot depend on
//! `melt-queue`, which dev-depends on `melt-runtime`. `melt-worker` must stay free of the launcher and a
//! database. `melt-cli` already links `melt-runtime`, `melt-worker` and `fastenv` and owns the deployment
//! wiring (`native_deploy`), so the adapter lives here. This adds no crate (`melt/docs/decisions.md` rejected a
//! new crate for the scheduler) and `melt-queue` is only a dev-dependency, used by the tests that run the
//! real registry. The scheduler process holds no database credentials: it reaches the registry through the API
//! server (`scheduler.pending`, `scheduler.workers`, `scheduler.idle`, `worker.drain`, `worker.finish`).
//!
//! Rules this file keeps:
//! - The legacy launcher stays the default. [`wire`] refuses anything but an explicit native selection, and a
//!   refusal never falls back to the legacy launcher.
//! - An operation the API server does not offer is refused by name and read as unobserved, never as an answer.
//!   The oldest pending task's age is not offered, so the queue-to-work budget is not observed (`None`).
//! - A transport failure is `Unavailable`, which the scheduler reads as unknown, never as empty or idle.
//! - Report ages arrive in whole seconds. The adapter reports the upper bound of the second, so a worker is
//!   never judged fresher than it is.
//!
//! The scheduler process, `melt deploy scheduler <spec.yaml>` ([`scheduler`]), runs it for a native spec whose
//! services set `scale` (features `melt-deploy-worker-scaling` and `melt-deploy-scaled-returns`):
//! `native_deploy::run_scaled` maps each scaled service to a [`WireConfig`], [`run_scaled`] wires every one through
//! [`wire`] and runs [`run_loop`] for each until `melt deploy stop` asks the loop to stop. `melt deploy` itself
//! never runs the loop: it reconciles the unscaled services and returns. [`ProductionDeps`] is what the binary hands
//! it. The tests hand it the stateful provider double and the stub queue API.

use crate::replica_credentials::{QueueKey, QueueKeys};
use fastenv::backend::{Backend, DeploymentId, ReadTimeouts, ServiceId, ServiceSpec, SessionId};
use fastenv::journal::Clock;
use fastenv::reservations::Reservations;
use melt_runtime::native::Selection;
use melt_runtime::provider_migration::Observed;
use melt_runtime::scheduler_controller::{
    FastenvController, QueueApi, QueueRefusal, QueueView, ScaleConfig, Scheduler, TickReport,
    TriggerConfig, WorkerReg, WorkerView,
};
use melt_runtime::scheduler_launcher::{
    InitialRefusal, InitialTask, InitialTaskOption, InitialTaskSource, NativeLauncher,
    NativeLauncherConfig, OrphanFinding, OrphanPolicy, ReservationsAuthority,
};
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
use melt_worker::transport::{QuicControllerClient, WorkerRow, WorkerScope};
use melt_worker::ApiError;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The line `melt deploy scheduler` prints once every scaled service is wired and its loops start. A caller that
/// starts the scheduler, as `melt dev` does, waits for it.
pub const READY_LINE: &str = "scheduler: every scaled service is wired";

/// The queue operations this adapter implements over the transport, by name.
pub const SUPPORTED: [&str; 5] = [
    "pending",
    "workers",
    "idle_workers",
    "begin_drain",
    "finish_drain",
];

/// The queue facts the API server does not offer, and why. Each is read as unobserved.
pub const UNSUPPORTED: [(&str, &str); 1] = [(
    "oldest_pending_age",
    "scheduler.pending returns a count only: the queue-to-work budget is not observed",
)];

/// `QueueApi` over the authenticated QUIC transport. One adapter serves one agent type of one tenant.
pub struct QuicQueueApi {
    client: QuicControllerClient,
    agent_type: String,
}

impl QuicQueueApi {
    pub fn new(client: QuicControllerClient, agent_type: &str) -> QuicQueueApi {
        QuicQueueApi {
            client,
            agent_type: agent_type.to_owned(),
        }
    }

    fn scope(&self, worker_id: &str, incarnation: &str) -> WorkerScope {
        WorkerScope {
            tenant: self.client.tenant().to_owned(),
            agent_type: self.agent_type.clone(),
            worker_id: worker_id.to_owned(),
            incarnation: incarnation.to_owned(),
        }
    }

    /// A call for another agent type is refused by name. The adapter is bound to one.
    fn bound<T>(&self, op: &str, agent_type: &str) -> Result<(), Observed<T>> {
        if agent_type == self.agent_type {
            Ok(())
        } else {
            Err(Observed::Unknown {
                operation: format!(
                    "{op}: adapter is bound to type {}, refused {agent_type}",
                    self.agent_type
                ),
            })
        }
    }
}

/// How an API error reads to the scheduler: the server said no for a reason it named, or it did not answer.
fn observed<T>(op: &str, e: ApiError) -> Observed<T> {
    match e {
        ApiError::Transient(_) => Observed::Unavailable,
        ApiError::Unsupported(m) => Observed::Unknown {
            operation: format!("{op}: unsupported operation: {m}"),
        },
        ApiError::Rejected(m) => Observed::Unknown {
            operation: format!("{op}: refused: {m}"),
        },
    }
}

fn refusal(e: ApiError) -> QueueRefusal {
    match e {
        ApiError::Rejected(m) if m.starts_with("not_accepting") => QueueRefusal::NotAccepting,
        ApiError::Rejected(m) if m.contains("unknown worker") => QueueRefusal::UnknownWorker,
        ApiError::Rejected(m) | ApiError::Unsupported(m) | ApiError::Transient(m) => {
            QueueRefusal::Unavailable(m)
        }
    }
}

fn reg_of(state: &str) -> Option<WorkerReg> {
    match state {
        "starting" => Some(WorkerReg::Starting),
        "accepting" => Some(WorkerReg::Accepting),
        "draining" => Some(WorkerReg::Draining),
        "stopped" => Some(WorkerReg::Stopped),
        _ => None,
    }
}

fn view_of(r: WorkerRow) -> Result<WorkerView, String> {
    let state = reg_of(&r.state).ok_or_else(|| format!("unknown worker state {:?}", r.state))?;
    Ok(WorkerView {
        worker_id: r.worker_id,
        incarnation: r.incarnation,
        state,
        slots: r.slots,
        free_slots: r.free_slots,
        // Whole seconds floor the age, so the upper bound of the second is the safe reading.
        report_age_ms: r.report_age_secs.map(|s| s.saturating_mul(1000) + 999),
        reported_claims: r.reported_claims,
    })
}

/// Seconds, rounded the way that never makes a worker look idler or fresher than the scheduler's ms bound.
fn ceil_secs(ms: u64) -> u32 {
    u32::try_from(ms.div_ceil(1000)).unwrap_or(u32::MAX)
}

fn floor_secs(ms: u64) -> u32 {
    u32::try_from(ms / 1000).unwrap_or(u32::MAX)
}

impl QueueApi for QuicQueueApi {
    fn pending(&self, agent_type: &str) -> Observed<QueueView> {
        if let Err(o) = self.bound("pending", agent_type) {
            return o;
        }
        match self.client.pending(agent_type) {
            Ok(pending) => Observed::Known(QueueView {
                pending,
                oldest_pending_age_ms: None,
            }),
            Err(e) => observed("pending", e),
        }
    }

    fn workers(&self, agent_type: &str) -> Observed<Vec<WorkerView>> {
        if let Err(o) = self.bound("workers", agent_type) {
            return o;
        }
        match self.client.workers(agent_type) {
            Ok(rows) => {
                let mut out = Vec::new();
                for r in rows {
                    match view_of(r) {
                        Ok(v) => out.push(v),
                        // A row this adapter cannot read makes the whole list unobserved.
                        Err(why) => {
                            return Observed::Unknown {
                                operation: format!("workers: {why}"),
                            }
                        }
                    }
                }
                Observed::Known(out)
            }
            Err(e) => observed("workers", e),
        }
    }

    fn idle_workers(
        &self,
        agent_type: &str,
        idle_after_ms: u64,
        stale_after_ms: u64,
    ) -> Observed<Vec<String>> {
        if let Err(o) = self.bound("idle_workers", agent_type) {
            return o;
        }
        // Idle rounds up and the stale bound rounds down: both can only list fewer workers.
        match self.client.idle_workers(
            agent_type,
            ceil_secs(idle_after_ms),
            floor_secs(stale_after_ms),
        ) {
            Ok(ids) => Observed::Known(ids),
            Err(e) => observed("idle_workers", e),
        }
    }

    fn begin_drain(&self, worker_id: &str, incarnation: &str) -> Result<Vec<String>, QueueRefusal> {
        self.client
            .begin_drain(&self.scope(worker_id, incarnation))
            .map(|r| r.owned_claims)
            .map_err(refusal)
    }

    fn finish_drain(
        &self,
        worker_id: &str,
        incarnation: &str,
        forced: bool,
    ) -> Result<Vec<String>, QueueRefusal> {
        self.client
            .finish_drain(&self.scope(worker_id, incarnation), forced)
            .map(|r| r.abandoned)
            .map_err(refusal)
    }
}

/// Everything one deployment's scheduler needs.
pub struct WireConfig {
    pub selection: Selection,
    pub scale: ScaleConfig,
    pub deployment: String,
    pub service: String,
    pub principal: String,
    pub session: String,
    pub generation: u64,
    pub template: ServiceSpec,
    pub orphans: OrphanPolicy,
    pub state_dir: std::path::PathBuf,
    /// The service's secrets, name to host file or CCSD static secret. They are not in `template`: each replica
    /// leases them from its own socket (`replica_credentials`, feature `melt-deploy-replica-leases-product-scopes`).
    pub secrets: BTreeMap<String, crate::deploy::SecretSource>,
    /// Where each replica reaches its lease socket inside its job: the scheduler binds the sockets in
    /// `volume_dir`, and each create mounts `volume` read-only at `path` (feature
    /// `melt-deploy-replica-lease-socket-on-provider-volume`). `None` keeps the host path under `state_dir` and
    /// adds no mount, for a provider that shares the host filesystem. `wire_configs` always sets it.
    pub lease_volume: Option<crate::deploy::LeaseVolume>,
    /// A hash of the template, of each host file secret's contents and of each CCSD secret's path and socket, as an
    /// unscaled service's fingerprint covers its configuration and its secrets. A changed secret file changes it. A
    /// new CCSD version does not.
    pub fingerprint: String,
    /// The worker class's initial task option, from `scale.initial_task` (`melt-deploy-manifest-initial-task-key`).
    /// `None` is the default launch.
    pub initial_task: Option<InitialTaskOption>,
}

/// The initial-task source of the scheduler process: the controller client's `scheduler.preclaim` call, so the
/// API server (which owns the queue, the payload source and the claim guard) makes the pre-claim and the scheduler
/// holds no handler and no database credential (`docs/decisions.md`, 2026-11-15, the manifest key). A source that
/// cannot be reached is `no_source`: the launch goes on as register-then-claim.
pub struct QuicInitialTasks {
    client: QuicControllerClient,
}

impl QuicInitialTasks {
    pub fn new(client: QuicControllerClient) -> QuicInitialTasks {
        QuicInitialTasks { client }
    }
}

impl InitialTaskSource for QuicInitialTasks {
    fn preclaim(
        &self,
        agent_type: &str,
        worker_id: &str,
        payload: &str,
        lease_secs: u32,
    ) -> Result<InitialTask, InitialRefusal> {
        match self
            .client
            .preclaim_for_launch(agent_type, worker_id, payload, lease_secs)
        {
            Ok(Ok(b)) => Ok(InitialTask {
                task_id: b.task_id,
                env_value: b.value,
                sha256: b.sha256,
                inline: b.inline,
            }),
            Ok(Err(name)) => Err(match name.as_str() {
                "hash_mismatch" => InitialRefusal::HashMismatch,
                "over_bound" => InitialRefusal::OverBound,
                "no_task" => InitialRefusal::NoTask,
                _ => InitialRefusal::NoSource,
            }),
            // The server did not answer, or refused the call: there is no source for this launch.
            Err(_) => Err(InitialRefusal::NoSource),
        }
    }
}

/// The initial-task source over an API server in this process (`melt-initial-task-payload-at-launch`): a launch
/// asks the [`melt_queue::api::WorkerApiHandler`] to pre-claim the oldest runnable task for the replica and
/// resolve its payload through the handler's payload source. No wire op is involved. Only a process that holds the
/// handler can build it, which is why melt-cli (the one place that links melt-runtime and melt-queue) owns it.
// No production caller yet: `melt deploy scheduler` runs the scheduler in a process that holds no API server
// handler, so only a process that embeds the API server builds this (the tests do).
#[cfg_attr(not(test), allow(dead_code))]
pub struct InProcessInitialTasks {
    handler: Arc<melt_queue::api::WorkerApiHandler>,
    tenant: String,
}

#[cfg_attr(not(test), allow(dead_code))]
impl InProcessInitialTasks {
    pub fn new(
        handler: Arc<melt_queue::api::WorkerApiHandler>,
        tenant: &str,
    ) -> InProcessInitialTasks {
        InProcessInitialTasks {
            handler,
            tenant: tenant.to_owned(),
        }
    }
}

impl InitialTaskSource for InProcessInitialTasks {
    fn preclaim(
        &self,
        agent_type: &str,
        worker_id: &str,
        payload: &str,
        lease_secs: u32,
    ) -> Result<InitialTask, InitialRefusal> {
        use melt_queue::api::LaunchRefusal;
        self.handler
            .preclaim_for_launch(&self.tenant, agent_type, worker_id, payload, lease_secs)
            .map(|b| InitialTask {
                task_id: b.task_id,
                env_value: b.value,
                sha256: b.sha256,
                inline: b.inline,
            })
            .map_err(|why| match why {
                LaunchRefusal::HashMismatch => InitialRefusal::HashMismatch,
                LaunchRefusal::OverBound => InitialRefusal::OverBound,
                LaunchRefusal::NoSource => InitialRefusal::NoSource,
                LaunchRefusal::NoTask => InitialRefusal::NoTask,
            })
    }
}

pub type NativeScheduler = Scheduler<FastenvController, QuicQueueApi, Arc<NativeLauncher>>;

pub struct Wired {
    pub scheduler: NativeScheduler,
    pub launcher: Arc<NativeLauncher>,
}

/// Build the scheduler over the FastEnv authority, the QUIC queue adapter and the native launcher. Only an
/// explicit native selection builds. The legacy default is never a fallback.
///
/// `credentials` is what each replica starts with ([`crate::replica_credentials`]). [`run_scaled`], the path of
/// `melt deploy scheduler`, always passes one from [`ScaleDeps::credentials`]. `None` is left for the real-process
/// recovery harness, which issues and enrolls its own test certificates.
// `run_scaled` now builds through `wire_with_initial_task`, so the default-path builder is called by the tests and
// by the real-process recovery harness only.
#[cfg_attr(not(test), allow(dead_code))]
pub fn wire(
    cfg: WireConfig,
    authority: Arc<Reservations>,
    backend: Arc<dyn Backend>,
    queue: QuicControllerClient,
    clock: Arc<dyn Clock>,
    credentials: Option<Arc<dyn melt_runtime::scheduler_launcher::ReplicaCredentials>>,
) -> Result<Wired, String> {
    wire_with_initial_task(cfg, authority, backend, queue, clock, credentials, None)
}

/// [`wire`] with the initial task on for this worker type: each launch pre-claims the oldest runnable task for
/// the replica through the source and carries it in `MELT_INITIAL_TASK`. `None` is [`wire`] exactly: off by
/// default, the prepare request and every launch outcome unchanged.
pub fn wire_with_initial_task(
    cfg: WireConfig,
    authority: Arc<Reservations>,
    backend: Arc<dyn Backend>,
    queue: QuicControllerClient,
    clock: Arc<dyn Clock>,
    credentials: Option<Arc<dyn melt_runtime::scheduler_launcher::ReplicaCredentials>>,
    initial: Option<(InitialTaskOption, Arc<dyn InitialTaskSource>)>,
) -> Result<Wired, String> {
    match &cfg.selection {
        Selection::Native { .. } => {}
        Selection::Legacy => {
            return Err(
                "the scheduler runs only for an explicit native selection (provider: fastenv, tier: grant): the legacy launcher is the default and is not switched implicitly"
                    .into(),
            )
        }
    }
    let deployment = DeploymentId::parse(&cfg.deployment).map_err(|e| e.to_string())?;
    let service = ServiceId::parse(&cfg.service).map_err(|e| e.to_string())?;
    let launcher = NativeLauncher::new(
        backend,
        Arc::new(ReservationsAuthority {
            reservations: Arc::clone(&authority),
            principal: cfg.principal.clone(),
            deployment: deployment.clone(),
        }),
        NativeLauncherConfig {
            deployment,
            service,
            agent_type: cfg.scale.agent_type.clone(),
            session: SessionId::parse(&cfg.session).map_err(|e| e.to_string())?,
            template: cfg.template,
            orphans: cfg.orphans,
            stop_grace_secs: launcher_stop_grace_secs(&cfg.scale),
            op_wait: Duration::from_millis(cfg.scale.budgets.ready_ms.max(1_000)),
        },
    )?;
    // The provider session ages by the scheduler's clock, which is the system clock in `melt deploy scheduler`.
    let launcher = launcher.with_session_clock(Arc::clone(&clock));
    let launcher = match credentials {
        Some(c) => launcher.with_credentials(c)?,
        None => launcher,
    };
    let launcher = Arc::new(match initial {
        Some((option, source)) => launcher.with_initial_task(option, source)?,
        None => launcher,
    });
    let controller = FastenvController::new(
        authority,
        &cfg.principal,
        &cfg.deployment,
        &cfg.service,
        &cfg.session,
        cfg.generation,
        &cfg.scale,
    )?;
    let api = QuicQueueApi::new(queue, &cfg.scale.agent_type);
    let scheduler = Scheduler::new(
        cfg.scale,
        &TriggerConfig::Queue,
        controller,
        api,
        Arc::clone(&launcher),
        clock,
        &cfg.state_dir,
    )?;
    Ok(Wired {
        scheduler,
        launcher,
    })
}

/// The provider's stop grace for a replica: the drain grace in whole seconds, at least one. A replica is stopped
/// only after its drain finished or was forced, so it gets as long to exit as its claims got to finish.
pub fn launcher_stop_grace_secs(scale: &ScaleConfig) -> u64 {
    (scale.drain_grace_ms / 1000).max(1)
}

/// What [`run_scaled`] needs from the world. The binary uses [`ProductionDeps`]. Tests use doubles.
pub trait ScaleDeps: Sync {
    /// The reservation authority of one scaled service.
    fn authority(&self, cfg: &WireConfig) -> Result<Arc<Reservations>, String>;
    fn backend(&self) -> Arc<dyn Backend>;
    fn queue(&self) -> Result<QuicControllerClient, String>;
    fn clock(&self) -> Arc<dyn Clock>;
    /// The credential every replica of one scaled service starts with: a certificate per incarnation, enrolled
    /// with the API server before the replica starts and revoked once it stops, served through a melt-cred lease
    /// socket (feature `melt-deploy-scaled-worker-credentials`).
    fn credentials(
        &self,
        cfg: &WireConfig,
    ) -> Result<Arc<dyn melt_runtime::scheduler_launcher::ReplicaCredentials>, String>;
    /// The source of each launch's initial task, asked for only when the service sets `scale.initial_task`. The
    /// scheduler process holds no API server handler, so the default is the controller client's
    /// `scheduler.preclaim` call over the connection [`ScaleDeps::queue`] opens ([`QuicInitialTasks`]). An error
    /// is a named refusal of the whole run: the option is never dropped silently.
    fn initial_task_source(&self, _cfg: &WireConfig) -> Result<Arc<dyn InitialTaskSource>, String> {
        Ok(Arc::new(QuicInitialTasks::new(self.queue()?)))
    }
    /// One line the loop prints as it happens (the launch outcome of an initial task). The binary prints it. The
    /// default drops it, so a double that does not care sees no change.
    fn report(&self, _line: &str) {}
    /// Every service is wired and the loops start now. The binary prints [`READY_LINE`].
    fn ready(&self) {}
    /// How long ending the replicas of one scaled service may take. The tests shorten it.
    fn stop_bound(&self, scale: &ScaleConfig) -> Duration {
        replica_stop_bound(scale)
    }
    /// The reason the provider refuses this process's job token as expired or revoked, asked with the token its
    /// source has now, as a renewal leaves it. `None` for every other answer, a provider it cannot reach included.
    /// [`run_scaled`] asks several times each renewal interval and ends the process on a reason.
    fn token_refusal(&self) -> Option<String> {
        None
    }
    /// The token is refused and a loop is still inside a pass half a renewal interval later. The binary ends the
    /// process, as a kill would: the next scheduler adopts its replicas. The default waits for the pass.
    fn abandon(&self, _why: &str) {}
}

/// How many times in one renewal interval [`run_scaled`] asks [`ScaleDeps::token_refusal`].
const TOKEN_ASKS_PER_INTERVAL: u32 = 4;

/// Why the run ends when the provider refuses the job token. It is asked twice, so a token renewed between the read
/// and the answer is not taken as refused.
fn token_refused(deps: &dyn ScaleDeps) -> Option<String> {
    deps.token_refusal()
        .and_then(|_| deps.token_refusal())
        .map(|why| {
            format!(
                "the job token was refused ({why}) and its source holds no other, so its renewal failed. Run the scheduler under fastenv run-enrolled --renew, then start it again"
            )
        })
}

/// Ask `deps` about the job token while any loop runs. On a refusal ([`token_refused`]), record the reason and stop every loop. A loop still running two asks later
/// is abandoned ([`ScaleDeps::abandon`]), so the process ends within the renewal interval whatever a pass waits on.
fn watch_token(
    deps: &dyn ScaleDeps,
    every: Duration,
    loops: &AtomicUsize,
    stop: &AtomicBool,
    refused: &Mutex<Option<String>>,
) {
    let mut next = std::time::Instant::now();
    while loops.load(Ordering::SeqCst) > 0 {
        if std::time::Instant::now() >= next {
            if let Some(why) = token_refused(deps) {
                *refused.lock().unwrap_or_else(|p| p.into_inner()) = Some(why.clone());
                stop.store(true, Ordering::SeqCst);
                let until = std::time::Instant::now() + every * (TOKEN_ASKS_PER_INTERVAL / 2);
                while loops.load(Ordering::SeqCst) > 0 {
                    if std::time::Instant::now() >= until {
                        deps.abandon(&why);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                return;
            }
            next = std::time::Instant::now() + every;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Counts a loop out when it ends, a panic included, so [`watch_token`] ends too.
struct LoopEnds<'a>(&'a AtomicUsize);

impl Drop for LoopEnds<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The launch outcome of each replica a pass started, as the lines the scheduler prints: `carried` with the task
/// id, or `refused` with the refusal's name, after which the launch continued as register-then-claim. Empty when
/// the option is off.
pub fn initial_task_lines(service: &str, launcher: &NativeLauncher, r: &TickReport) -> Vec<String> {
    use melt_runtime::scheduler_launcher::InitialOutcome;
    r.started
        .iter()
        .filter_map(|id| {
            launcher.initial_outcome(id).map(|o| match o {
                InitialOutcome::Carried { task_id, .. } => {
                    format!("{service}: initial task carried to {id}: task {task_id}")
                }
                InitialOutcome::Refused(why) => format!(
                    "{service}: initial task refused for {id}: {}, the launch continues as register-then-claim",
                    why.name()
                ),
            })
        })
        .collect()
}

/// One event line a loop reports, prefixed by its service.
pub fn event_lines(service: &str, r: &TickReport) -> Vec<String> {
    let mut out = Vec::new();
    for (what, ids) in [
        ("started", &r.started),
        ("ready", &r.ready),
        ("draining", &r.draining),
        ("stopped", &r.stopped),
        ("released", &r.released),
        ("failed", &r.failed),
    ] {
        for id in ids {
            out.push(format!("{service}: {what} {id}"));
        }
    }
    for why in r.not_ready.iter().chain(&r.stop_failing) {
        out.push(format!("{service}: {why}"));
    }
    for (id, claims) in &r.forced {
        out.push(format!(
            "{service}: drain of {id} forced after drain_grace, abandoned claims [{}]",
            claims.join(", ")
        ));
    }
    if let Some(why) = &r.lapsed {
        out.push(format!(
            "{service}: controller lease lapsed with no successor: {why}"
        ));
    }
    if r.fenced {
        out.push(format!("{service}: fenced by another controller epoch"));
    }
    out
}

/// How long an observation that repeats every pass is held back after it is printed. The next print of it after the
/// window states how many repeats were held back.
pub const OBSERVATION_WINDOW: Duration = Duration::from_secs(60);

/// `time` as a UTC RFC 3339 timestamp with milliseconds, such as `2026-12-11T00:02:59.123Z`.
pub fn utc_rfc3339(time: std::time::SystemTime) -> String {
    let ms = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let (secs, milli) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{milli:03}Z")
}

/// A scheduler line as `melt deploy scheduler` prints it: the UTC time, a space, the line.
pub fn stamped(time: std::time::SystemTime, line: &str) -> String {
    format!("{} {line}", utc_rfc3339(time))
}

/// A printed scheduler line without its leading timestamp. A line with none is returned as it is.
pub fn unstamped(line: &str) -> &str {
    match line.split_once(' ') {
        Some((stamp, rest))
            if stamp.len() >= 20
                && stamp.ends_with('Z')
                && stamp.as_bytes()[4] == b'-'
                && stamp.as_bytes()[10] == b'T' =>
        {
            rest
        }
        _ => line,
    }
}

/// The observations a [`TickPrinter`] printed, by service and exact text.
type HeldBack = BTreeMap<(String, String), Held>;

/// When an observation was last printed, and how many repeats of it were held back since.
struct Held {
    printed: std::time::SystemTime,
    repeats: u64,
}

/// What `melt deploy scheduler` prints for each pass of each scaled service: every event line, every observation of
/// the controller (such as why a replica start failed) and every orphan finding, each prefixed by the service and a
/// UTC timestamp. An observation that repeats inside [`OBSERVATION_WINDOW`] is held back and counted. The binary
/// passes stdout and the system clock ([`scheduler`]). The tests pass a buffer and a fake clock.
pub struct TickPrinter<W, C> {
    out: Mutex<(W, HeldBack)>,
    clock: C,
}

impl<W: std::io::Write + Send, C: Fn() -> std::time::SystemTime + Sync> TickPrinter<W, C> {
    pub fn new(out: W, clock: C) -> TickPrinter<W, C> {
        TickPrinter {
            out: Mutex::new((out, BTreeMap::new())),
            clock,
        }
    }

    /// Print one line with the time now. A write that fails is dropped: the scheduler keeps running.
    pub fn line(&self, line: &str) {
        let now = (self.clock)();
        let mut g = self.out.lock().unwrap_or_else(|p| p.into_inner());
        let _ = writeln!(g.0, "{}", stamped(now, line));
        let _ = g.0.flush();
    }

    /// Print one pass of `service`.
    pub fn observe(&self, service: &str, r: &TickReport, orphans: &[OrphanFinding]) {
        let now = (self.clock)();
        let mut g = self.out.lock().unwrap_or_else(|p| p.into_inner());
        let (out, held) = &mut *g;
        let mut lines = event_lines(service, r);
        for o in &r.observations {
            let key = (service.to_owned(), o.clone());
            match held.get_mut(&key) {
                Some(h) if within(h.printed, now) => h.repeats += 1,
                Some(h) => {
                    lines.push(match h.repeats {
                        0 => format!("{service}: {o}"),
                        n => format!("{service}: {o} ({n} repeats held back)"),
                    });
                    *h = Held {
                        printed: now,
                        repeats: 0,
                    };
                }
                None => {
                    lines.push(format!("{service}: {o}"));
                    held.insert(
                        key,
                        Held {
                            printed: now,
                            repeats: 0,
                        },
                    );
                }
            }
        }
        // An observation that stopped repeating is forgotten once its window is over and nothing is held back. One
        // whose repeats are held back is kept for 10 windows, so its count reaches a print if it comes back, and the
        // record stays bounded by what those windows saw.
        held.retain(|_, h| {
            within(h.printed, now)
                || (h.repeats > 0
                    && now
                        .duration_since(h.printed)
                        .is_ok_and(|d| d < OBSERVATION_WINDOW * 10))
        });
        lines.extend(orphans.iter().map(|o| format!("{service}: orphan {o:?}")));
        for l in lines {
            let _ = writeln!(out, "{}", stamped(now, &l));
        }
        let _ = out.flush();
    }
}

/// Whether `now` is still inside the observation window that began at `printed`.
fn within(printed: std::time::SystemTime, now: std::time::SystemTime) -> bool {
    now.duration_since(printed)
        .map_or(true, |d| d < OBSERVATION_WINDOW)
}

/// How long ending the replicas of one scaled service may take: the drain grace, one start still in flight, one
/// stop grace for each replica it may hold, and a minute for the provider.
pub fn replica_stop_bound(scale: &ScaleConfig) -> Duration {
    Duration::from_millis(
        scale
            .drain_grace_ms
            .saturating_add(scale.budgets.ready_ms.max(1_000)),
    ) + Duration::from_secs(
        scale
            .max
            .saturating_add(1)
            .saturating_mul(launcher_stop_grace_secs(scale))
            .saturating_add(60),
    )
}

/// The file under `<root>/native/<deployment>.scheduler/` where `melt deploy scheduler` records each replica it
/// exits still holding, and why ([`LeftReplica`]). A scheduler that exits holding none removes it. `melt deploy
/// stop` reads it to say why a replica it cannot prove stopped was left.
pub const SCHEDULER_LEFT: &str = "scheduler.left";

/// One replica a scheduler exited still holding: one line of [`SCHEDULER_LEFT`], `<id> <incarnation> <reason>`.
/// The incarnation is `none` when the replica held none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftReplica {
    pub id: String,
    pub incarnation: String,
    pub reason: String,
}

impl LeftReplica {
    fn of(r: &fastenv::reservations::Replica, reason: String) -> LeftReplica {
        LeftReplica {
            id: r.id.to_string(),
            incarnation: r
                .incarnation
                .as_ref()
                .map_or_else(|| "none".into(), ToString::to_string),
            reason,
        }
    }

    /// The record line. A reason is kept on one line.
    pub fn line(&self) -> String {
        format!(
            "{} {} {}",
            self.id,
            self.incarnation,
            self.reason.replace(['\n', '\r'], " ")
        )
    }

    /// A record line read back. `None` for a line that is not one.
    pub fn parse(line: &str) -> Option<LeftReplica> {
        let mut parts = line.splitn(3, ' ');
        let (id, incarnation) = (parts.next()?, parts.next()?);
        if id.is_empty() || incarnation.is_empty() {
            return None;
        }
        Some(LeftReplica {
            id: id.to_owned(),
            incarnation: incarnation.to_owned(),
            reason: parts.next().unwrap_or("").to_owned(),
        })
    }
}

/// Write `left` to the record at `path`, or remove the record when `left` is empty.
pub fn write_scheduler_left(path: &std::path::Path, left: &[LeftReplica]) -> Result<(), String> {
    let done = if left.is_empty() {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    } else {
        let text: String = left.iter().map(|l| l.line() + "\n").collect();
        std::fs::write(path, text)
    };
    done.map_err(|e| format!("cannot record {}: {e}", path.display()))
}

/// The record at `path`, empty when there is none.
pub fn read_scheduler_left(path: &std::path::Path) -> Result<Vec<LeftReplica>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t.lines().filter_map(LeftReplica::parse).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Whether `text` names the replica `id`, and not one whose id only begins with it.
fn names_replica(text: &str, id: &str) -> bool {
    text.match_indices(id).any(|(i, _)| {
        !text[i + id.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// What [`retire`] could not end: the lines it reports, and one [`LeftReplica`] for each replica still held.
#[derive(Debug, Default)]
pub struct Unretired {
    pub lines: Vec<String>,
    pub replicas: Vec<LeftReplica>,
}

/// Drain, stop and release every replica the authority holds, for the stop request of `melt deploy stop`
/// ([`Scheduler::retire_tick`]). It returns once none is held. At `bound` past `asked`, when this process saw the
/// stop request, the error names each replica still held and what the last pass observed. At least one pass runs,
/// even when the bound has passed before the call. It returns at once, naming the reason, when `refused` says the job token can end
/// nothing more. Each replica left carries the last observation that named it, such as the provider's answer to its
/// stop, or else what the last pass observed.
pub fn retire(
    w: &mut Wired,
    bound: Duration,
    asked: std::time::Instant,
    mut refused: impl FnMut() -> Option<String>,
    mut observe: impl FnMut(&TickReport, &[OrphanFinding]),
) -> Result<(), Unretired> {
    // Counted from the request, as the wait of `melt deploy stop` is: a pass the loop was in used up part of it.
    let until = asked + bound;
    let mut passed = false;
    let mut why: Vec<String> = Vec::new();
    // The last observation that named each replica.
    let mut about: BTreeMap<String, String> = BTreeMap::new();
    loop {
        let held = w.scheduler.held_replicas();
        if held.as_ref().is_ok_and(|h| h.is_empty()) {
            return Ok(());
        }
        let over = refused();
        if over.is_some() || (passed && std::time::Instant::now() >= until) {
            let ran_out = format!(
                "it was still held when the scheduler's stop bound of {} s ran out, and no pass named a reason",
                bound.as_secs()
            );
            let reason = |id: &str| match (&over, about.get(id)) {
                (Some(o), _) => format!("the scheduler stopped: {o}"),
                (None, Some(a)) => a.clone(),
                (None, None) if !why.is_empty() => why.join("; "),
                (None, None) => ran_out.clone(),
            };
            let mut left = match &held {
                Ok(h) => Unretired {
                    lines: h
                        .iter()
                        .map(|r| {
                            format!(
                                "{} is still held, {}, incarnation {}",
                                r.id,
                                r.state.name(),
                                r.incarnation
                                    .as_ref()
                                    .map_or_else(|| "none".into(), ToString::to_string)
                            )
                        })
                        .collect(),
                    replicas: h
                        .iter()
                        .map(|r| LeftReplica::of(r, reason(&r.id)))
                        .collect(),
                },
                Err(e) => Unretired {
                    lines: vec![format!("the held replicas cannot be read: {e:?}")],
                    replicas: Vec::new(),
                },
            };
            // The refused token explains every replica left, and the caller names it.
            if over.is_none() {
                left.lines.append(&mut why);
            }
            return Err(left);
        }
        let ids: Vec<String> = held
            .map(|h| h.iter().map(|r| r.id.clone()).collect())
            .unwrap_or_default();
        let launcher = Arc::clone(&w.launcher);
        let findings = w.scheduler.keeping_lease(|_| launcher.stop_orphans());
        let report = w.scheduler.retire_tick();
        if report.standby {
            why = vec!["another controller holds the lease".into()];
        } else if !report.observations.is_empty() {
            why = report.observations.clone();
        }
        for o in report.observations.iter().chain(&report.stop_failing) {
            for id in ids.iter().filter(|id| names_replica(o, id)) {
                about.insert(id.clone(), o.clone());
            }
        }
        observe(&report, &findings);
        passed = true;
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Wire every scaled service, then run one loop per service until `stop`. A job token the provider refuses ends the
/// call before a service is set up. Every service is wired before any loop
/// runs, so a refusal of one starts none. Returns one summary line per service. With `retire_asked` set when a
/// loop stops, to the time the stop request was seen, its replicas are drained, stopped and released before the call
/// returns ([`retire`]), and a replica
/// that could not be is the error. Without it they are left as they are, for a successor to adopt. Once the loops
/// ran, each replica left by a failed retire or a refused job token is recorded in [`SCHEDULER_LEFT`] beside the
/// services' state directories, with its reason, and a run that left none removes the record.
pub fn run_scaled(
    configs: Vec<WireConfig>,
    deps: &dyn ScaleDeps,
    stop: &AtomicBool,
    retire_asked: &OnceLock<std::time::Instant>,
    observe: &(dyn Fn(&str, &TickReport, &[OrphanFinding]) + Sync),
) -> Result<Vec<String>, String> {
    let mut wired = Vec::new();
    let mut every = Duration::from_secs(60);
    // Every service's state directory is `<root>/native/<deployment>.scheduler/<service>`.
    let record = configs
        .first()
        .and_then(|c| c.state_dir.parent())
        .map(|d| d.join(SCHEDULER_LEFT));
    for cfg in configs {
        let service = cfg.service.clone();
        let bound = deps.stop_bound(&cfg.scale);
        let ask = Duration::from_millis(cfg.scale.renew_every_ms) / TOKEN_ASKS_PER_INTERVAL;
        every = every.min(ask);
        // Asked before each service is set up: a refused token ends the run with nothing of the service opened.
        if let Some(why) = token_refused(deps) {
            return Err(format!("the scheduler stopped: {why}. No loop was started"));
        }
        let authority = deps.authority(&cfg)?;
        let credentials = deps
            .credentials(&cfg)
            .map_err(|e| format!("services.{service}: replica credentials: {e}"))?;
        // CCSD is asked once for each CCSD secret before any loop runs, so a missing entry or a refusing policy
        // stops the wiring. Each replica's start asks again.
        crate::replica_credentials::check_ccsd_secrets(&service, &cfg.secrets)?;
        let initial = match cfg.initial_task.clone() {
            None => None,
            Some(option) => {
                option
                    .check()
                    .map_err(|e| format!("services.{service}.scale.initial_task: {e}"))?;
                match deps.initial_task_source(&cfg) {
                    Ok(source) => Some((option, source)),
                    // Defeat run only: the refusal is swallowed and the option silently dropped.
                    #[cfg(test)]
                    Err(_) if tests::TEST_DROP_SOURCE_REFUSAL.with(|d| d.get()) => None,
                    Err(e) => {
                        return Err(format!(
                            "services.{service}.scale.initial_task: this scheduler process cannot supply an initial task source, so the option is refused and not dropped: {e}"
                        ))
                    }
                }
            }
        };
        let w = wire_with_initial_task(
            cfg,
            authority,
            deps.backend(),
            deps.queue()?,
            deps.clock(),
            Some(credentials),
            initial,
        )
        .map_err(|e| format!("services.{service}.scale: {e}"))?;
        #[cfg(test)]
        let w = {
            let mut w = w;
            if let Some(d) = tests::TEST_DEFEAT.with(|d| d.get()) {
                w.scheduler.set_defeat(d);
            }
            w
        };
        wired.push((service, bound, w));
    }
    let lines = Mutex::new(Vec::new());
    let left = Mutex::new(Vec::new());
    let unended: Mutex<Vec<LeftReplica>> = Mutex::new(Vec::new());
    let refused = Mutex::new(None);
    let loops = AtomicUsize::new(wired.len());
    deps.ready();
    std::thread::scope(|s| {
        s.spawn(|| watch_token(deps, every, &loops, stop, &refused));
        for (service, bound, w) in wired.iter_mut() {
            let (lines, left, unended) = (&lines, &left, &unended);
            let (refused, ends) = (&refused, LoopEnds(&loops));
            let (service, bound): (&str, Duration) = (service, *bound);
            s.spawn(move || {
                let _ends = ends;
                let launcher = Arc::clone(&w.launcher);
                let see = |r: &TickReport, f: &[OrphanFinding]| {
                    for l in launcher.take_session_lines() {
                        deps.report(&l);
                    }
                    for l in initial_task_lines(service, &launcher, r) {
                        deps.report(&l);
                    }
                    observe(service, r, f)
                };
                let ticks = run_loop(w, stop, see);
                lines
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(format!(
                        "{service}: scheduler loop stopped after {ticks} reconcile passes"
                    ));
                let over = || refused.lock().unwrap_or_else(|p| p.into_inner()).clone();
                let Some(&asked) = retire_asked.get() else {
                    // A refused token ended the loop: what it still holds is left, for that reason.
                    if let (Some(why), Ok(held)) = (over(), w.scheduler.held_replicas()) {
                        unended.lock().unwrap_or_else(|p| p.into_inner()).extend(
                            held.iter().map(|r| {
                                LeftReplica::of(r, format!("the scheduler stopped: {why}"))
                            }),
                        );
                    }
                    return;
                };
                match retire(w, bound, asked, over, see) {
                    Ok(()) => lines
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(format!("{service}: every replica is stopped and released")),
                    Err(why) => {
                        left.lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .extend(why.lines.into_iter().map(|w| format!("{service}: {w}")));
                        unended
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .extend(why.replicas);
                    }
                }
            });
        }
    });
    let left = left.into_inner().unwrap_or_else(|p| p.into_inner());
    let unended = unended.into_inner().unwrap_or_else(|p| p.into_inner());
    let recorded = record
        .as_deref()
        .map_or(Ok(()), |p| write_scheduler_left(p, &unended));
    if let Err(e) = recorded {
        let held = if left.is_empty() {
            String::new()
        } else {
            format!(". {}", left.join(". "))
        };
        return Err(format!(
            "the scheduler could not record what it left: {e}{held}"
        ));
    }
    if let Some(why) = refused.into_inner().unwrap_or_else(|p| p.into_inner()) {
        let held = if left.is_empty() {
            "Its replicas are left as they are".to_owned()
        } else {
            left.join(". ")
        };
        return Err(format!("the scheduler stopped: {why}. {held}"));
    }
    if !left.is_empty() {
        return Err(format!(
            "the scheduler did not end every replica: {}",
            left.join(". ")
        ));
    }
    let mut lines = lines.into_inner().unwrap_or_else(|p| p.into_inner());
    lines.sort();
    lines.push(format!("queue operations read: {}", SUPPORTED.join(", ")));
    for (fact, why) in UNSUPPORTED {
        lines.push(format!("not observed: {fact}: {why}"));
    }
    Ok(lines)
}

// ---- the scheduler process: `melt deploy scheduler <spec.yaml>` ----------------------------------------------

/// Why `melt deploy scheduler` would not run for this spec, as the report it exits with: 2 and one `refused:` line
/// each. `None` when it would run.
fn scheduler_refusal(spec: &crate::deploy::Spec) -> Option<crate::deploy::Report> {
    let refused = |rs: Vec<String>| {
        let mut lines: Vec<String> = rs.into_iter().map(|r| format!("refused: {r}")).collect();
        lines.push("no scheduler loop was started".into());
        Some(crate::deploy::Report { code: 2, lines })
    };
    if spec.provider.is_none() {
        return refused(vec![
            "melt deploy scheduler runs on the native provider (provider: fastenv)".into(),
        ]);
    }
    if !spec.services.iter().any(|w| w.native.scale.is_some()) {
        return refused(vec![
            "this spec has no service that sets scale, so there is no scheduler loop to run".into(),
        ]);
    }
    crate::native_deploy::wire_configs(spec)
        .err()
        .and_then(refused)
}

/// What the binary's scheduler process hands [`run_scaled`]: the operator's fastenv socket, recorded through
/// [`SeenIncarnations`] under the deployment's scheduler directory, the spec's `queue_api` and its private `keys`.
/// The socket is dialled again after it fails ([`melt_runtime::native_job::RereadBackend::redialing`]), and no reply
/// is waited for without end ([`scheduler_read_timeouts`]).
pub fn production_deps(
    spec: &crate::deploy::Spec,
    keys: QueueKeys,
) -> Result<ProductionDeps, String> {
    production_deps_timed(spec, keys, Duration::from_secs(1))
}

/// fastenv gives a whole `prepare`, image pull and expansion included, its `images.max_secs`. The dev
/// configurations set 600.
const PREPARE_WAIT_SECS: u64 = 630;

/// What a call gets above the longest legitimate server wait for it.
const REPLY_MARGIN_SECS: u64 = 30;

/// How long the scheduler waits for the provider's reply to each call. `ready_ms` is the longest ready budget of
/// its services. `second` is the length of one second: tests shorten it.
fn scheduler_read_timeouts(ready_ms: u64, second: Duration) -> ReadTimeouts {
    let secs = |n: u64| second.saturating_mul(u32::try_from(n).unwrap_or(u32::MAX));
    ReadTimeouts {
        call: secs(
            ready_ms
                .div_ceil(1_000)
                .max(30)
                .saturating_add(REPLY_MARGIN_SECS),
        ),
        prepare: secs(PREPARE_WAIT_SECS),
        stop_margin: secs(REPLY_MARGIN_SECS),
        grace_second: second,
    }
}

/// [`production_deps`] on a time scale of `second`.
fn production_deps_timed(
    spec: &crate::deploy::Spec,
    keys: QueueKeys,
    second: Duration,
) -> Result<ProductionDeps, String> {
    let seen_path = crate::native_deploy::stop_request(spec).with_file_name("incarnations.json");
    if let Some(dir) = seen_path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let ready_ms = spec
        .services
        .iter()
        .filter_map(crate::native_deploy::scale_config)
        .map(|c| c.budgets.ready_ms)
        .max()
        .unwrap_or(0);
    let timeouts = scheduler_read_timeouts(ready_ms, second);
    // The loops live as long as the deployment, so a connection that fails is dialled again.
    let backend = crate::native_deploy::connect_with(spec, Some(timeouts))?.redialing();
    Ok(ProductionDeps {
        backend: Arc::new(RecordingBackend {
            inner: Arc::new(backend),
            seen: Arc::new(SeenIncarnations::open(&seen_path)?),
        }),
        fastenv: spec.fastenv.clone().ok_or("fastenv: section missing")?,
        queue_api: queue_api(spec)?.clone(),
        keys,
        timeouts,
    })
}

/// The `queue_api` section of a spec with a scaled service.
fn queue_api(spec: &crate::deploy::Spec) -> Result<&crate::deploy::QueueApiConn, String> {
    spec.queue_api.as_ref().ok_or_else(|| {
        "a scaled service needs queue_api: checked when the spec was parsed".to_owned()
    })
}

/// `melt deploy scheduler <spec.yaml>`: the long-lived scheduler process of a native spec's scaled services. It exits
/// 1 within one renewal interval of the provider refusing its job token as expired or revoked, asked to stop or not
/// ([`ScaleDeps::token_refusal`]). It runs
/// one loop per scaled service and prints each loop event, until `melt deploy stop` writes the stop request. It then
/// drains, stops and releases every replica and exits. A stop request written before this process started belongs to
/// an earlier run and is ignored, as the backup worker ignores it. It exits 0 when it stopped on request and ended
/// every replica, 1 when CCSD gave no usable `queue_api` key, a loop could not be wired or a replica could not be
/// ended, and 2 when the spec was refused before any loop started.
pub fn scheduler(spec: &crate::deploy::Spec) -> Result<crate::deploy::Report, String> {
    if !spec.fastenv_accounts.is_empty() {
        return crate::native_deploy::accounts::scheduler(spec);
    }
    if let Some(r) = scheduler_refusal(spec) {
        return Ok(r);
    }
    // The run begins before CCSD is asked for a key, which can wait: a `melt deploy stop` from here on is this
    // run's, and waits for it.
    let run = begin_run(spec)?;
    // CCSD releases each `*_ccsd` key here, once. A refusal ends the process before anything is wired.
    let keys = match QueueKeys::take(queue_api(spec)?) {
        Ok(keys) => keys,
        Err(e) => return Ok(failed(e)),
    };
    let deps = production_deps(spec, keys)?;
    let printer = stdout_printer();
    let observe = |svc: &str, r: &TickReport, f: &[OrphanFinding]| printer.observe(svc, r, f);
    scheduler_with(spec, run, &deps, &observe, |_| {})
}

/// The clock of the binary's [`TickPrinter`].
pub type SystemClockFn = fn() -> std::time::SystemTime;

/// The [`TickPrinter`] of `melt deploy scheduler`: stdout and the system clock.
pub fn stdout_printer() -> TickPrinter<std::io::Stdout, SystemClockFn> {
    TickPrinter::new(std::io::stdout(), std::time::SystemTime::now)
}

/// One run of the scheduler process, begun before it calls out ([`begin_run`]).
pub struct Run {
    /// A stop request written from this moment on is this run's.
    started: std::time::SystemTime,
    /// `melt deploy stop` waits until this lock is free.
    _running: std::fs::File,
}

/// Mark this process as the deployment's scheduler and note the time. It waits while a `melt deploy stop` runs.
fn begin_run(spec: &crate::deploy::Spec) -> Result<Run, String> {
    let started = std::time::SystemTime::now();
    let _running = crate::native_deploy::running(spec, crate::native_deploy::SCHEDULER_LOCK)?;
    Ok(Run { started, _running })
}

/// [`scheduler`] over any [`ScaleDeps`], in a `run` already begun. The binary passes [`ProductionDeps`] and no
/// `tune`. The tests pass the provider double and the stub queue API, and shorten the reconcile timings with `tune`.
pub fn scheduler_with(
    spec: &crate::deploy::Spec,
    run: Run,
    deps: &dyn ScaleDeps,
    observe: &(dyn Fn(&str, &TickReport, &[OrphanFinding]) + Sync),
    tune: impl Fn(&mut WireConfig),
) -> Result<crate::deploy::Report, String> {
    if let Some(r) = scheduler_refusal(spec) {
        return Ok(r);
    }
    let stop_file = crate::native_deploy::stop_request(spec);
    let stop = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    let retire_asked = OnceLock::new();
    // DEFEAT HOOK (tests only): the scheduler stops on request and leaves its replicas, as it once did.
    #[cfg(test)]
    let end = !tests::TEST_KEEP_REPLICAS.with(|d| d.get());
    #[cfg(not(test))]
    let end = true;
    let heed = || {
        let asked = std::fs::metadata(&stop_file)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t >= run.started);
        if asked {
            // Only this request ends the replicas. Set first: a loop reads it once it sees `stop`.
            if end {
                retire_asked.get_or_init(std::time::Instant::now);
            }
            stop.store(true, Ordering::SeqCst);
        }
    };
    // A request written before now, such as during the key release, is heeded before any loop runs.
    heed();
    let out = std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::SeqCst) && !done.load(Ordering::SeqCst) {
                heed();
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let out = crate::native_deploy::wire_configs(spec)
            .map_err(|rs| rs.join("\n"))
            .and_then(|mut configs| {
                configs.iter_mut().for_each(&tune);
                run_scaled(configs, deps, &stop, &retire_asked, observe)
            });
        done.store(true, Ordering::SeqCst);
        out
    });
    Ok(match out {
        Ok(lines) => crate::deploy::Report { code: 0, lines },
        Err(e) => failed(e),
    })
}

/// The report of a scheduler that ends with 1.
fn failed(why: String) -> crate::deploy::Report {
    crate::deploy::Report {
        code: 1,
        lines: vec![format!("error: {why}")],
    }
}

// ---- production wiring --------------------------------------------------------------------------------------

/// The incarnations the provider reported for replica services, and the scope each was reported under. The
/// fastenv service keeps its journal to itself, so the client records what the provider told it. Kept in a file
/// so a restarted loop can still speak for the replicas it started.
pub struct SeenIncarnations {
    path: std::path::PathBuf,
    map: Mutex<BTreeMap<String, (String, String)>>,
}

impl SeenIncarnations {
    pub fn open(path: &std::path::Path) -> Result<SeenIncarnations, String> {
        let map = match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| format!("{} is unreadable: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        Ok(SeenIncarnations {
            path: path.to_owned(),
            map: Mutex::new(map),
        })
    }

    fn note(&self, inc: &str, scope: &fastenv::backend::Scope) {
        let mut g = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let v = (
            scope.deployment_id.to_string(),
            scope.service_id.to_string(),
        );
        if g.get(inc) == Some(&v) {
            return;
        }
        g.insert(inc.to_owned(), v);
        // Temp file and rename, so a crash leaves the old record or the new one.
        let tmp = self.path.with_extension("tmp");
        if let Ok(b) = serde_json::to_vec(&*g) {
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }

    fn scope_of(&self, inc: &str) -> Option<fastenv::backend::Scope> {
        let g = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let (d, s) = g.get(inc)?;
        Some(fastenv::backend::Scope {
            deployment_id: DeploymentId::parse(d).ok()?,
            service_id: ServiceId::parse(s).ok()?,
        })
    }
}

/// The process binding the provider supplies: the root pid its snapshot reports for the incarnation (fastenv
/// capability `incarnation-root-pid`). The scope comes from what the provider reported before. The pid is read on
/// every call, never kept, and only a view that names this exact incarnation counts. A provider that reports no
/// pid (it is not running, or the observation no longer matches) gives `None`, so the peer is refused. A snapshot
/// the provider refuses, such as under an expired job token, is returned with its codes, so the peer is told them.
pub struct ProviderProcessBinding {
    pub backend: Arc<dyn Backend>,
    pub seen: Arc<SeenIncarnations>,
}

impl crate::replica_credentials::ReplicaProcessBinding for ProviderProcessBinding {
    fn root_pid(
        &self,
        incarnation: &str,
    ) -> Result<Option<u32>, crate::replica_credentials::ProviderRefusal> {
        let Some(scope) = self.seen.scope_of(incarnation) else {
            return Ok(None);
        };
        let snap = match self.backend.snapshot(&scope) {
            Ok(snap) => snap,
            Err(fastenv::backend::BackendError::Refused(r)) => {
                return Err(crate::replica_credentials::ProviderRefusal {
                    field: r.field,
                    reason: r.reason,
                })
            }
            // No refusal, so nothing to name: the peer is refused as for a pid the provider does not report.
            Err(_) => return Ok(None),
        };
        Ok(snap
            .services
            .iter()
            .filter(|v| v.scope == scope)
            .find(|v| v.incarnation.as_ref().map(|i| i.as_str()) == Some(incarnation))
            .and_then(|v| v.root_pid))
    }
}

/// A provider wrapper that records every incarnation the provider names, with its scope.
pub struct RecordingBackend {
    pub inner: Arc<dyn Backend>,
    pub seen: Arc<SeenIncarnations>,
}

impl Backend for RecordingBackend {
    fn capabilities(
        &self,
    ) -> Result<fastenv::backend::Capabilities, fastenv::backend::BackendError> {
        self.inner.capabilities()
    }
    fn submit(
        &self,
        env: &fastenv::backend::Envelope,
    ) -> Result<fastenv::backend::Operation, fastenv::backend::BackendError> {
        let op = self.inner.submit(env)?;
        if let fastenv::backend::OperationState::Succeeded { result } = &op.state {
            if let Some(inc) = result.get("incarnation").and_then(|v| v.as_str()) {
                self.seen.note(inc, &env.scope);
            }
        }
        Ok(op)
    }
    fn operation(
        &self,
        session: &SessionId,
        request: &fastenv::backend::RequestId,
    ) -> Result<fastenv::backend::Operation, fastenv::backend::BackendError> {
        self.inner.operation(session, request)
    }
    fn snapshot(
        &self,
        scope: &fastenv::backend::Scope,
    ) -> Result<fastenv::backend::Snapshot, fastenv::backend::BackendError> {
        let snap = self.inner.snapshot(scope)?;
        for v in &snap.services {
            if let Some(inc) = &v.incarnation {
                self.seen.note(inc.as_str(), &v.scope);
            }
        }
        Ok(snap)
    }
    fn events(
        &self,
        scope: &fastenv::backend::Scope,
        from: fastenv::backend::Cursor,
    ) -> Result<fastenv::backend::EventStream, fastenv::backend::BackendError> {
        self.inner.events(scope, from)
    }
    fn logs(
        &self,
        inc: &fastenv::backend::IncarnationId,
        from: fastenv::backend::LogCursor,
    ) -> Result<fastenv::backend::LogStream, fastenv::backend::BackendError> {
        self.inner.logs(inc, from)
    }
    fn renew_connection(&self) {
        self.inner.renew_connection()
    }
}

/// The authority's durable record, read from the provider. An incarnation is held when the provider reported it
/// under a replica service (`<service>-r<seq>`) of the asked scope. Liveness is the provider's own view of that
/// incarnation. Anything the provider did not answer is `Unknown`, which keeps the capacity held.
pub struct ProviderRecord {
    pub backend: Arc<dyn Backend>,
    pub seen: Arc<SeenIncarnations>,
}

fn replica_of(scope: &fastenv::backend::Scope, replica: &fastenv::backend::Scope) -> bool {
    let prefix = format!("{}-r", scope.service_id);
    replica.deployment_id == scope.deployment_id
        && replica
            .service_id
            .as_str()
            .strip_prefix(&prefix)
            .is_some_and(|seq| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()))
}

impl fastenv::reservations::DurableRecord for ProviderRecord {
    fn current_generation(
        &self,
        _: &str,
        _: &fastenv::backend::Scope,
    ) -> Option<fastenv::backend::Generation> {
        // The worker type's own scope holds no provider service: replicas are `<type>-r<seq>`. The generation is
        // the deployment's, fixed at 1 until the provider reports one for a type scope (`docs/decisions.md`).
        fastenv::backend::Generation::new(1)
    }
    fn holds(
        &self,
        _: &str,
        scope: &fastenv::backend::Scope,
        inc: &fastenv::backend::IncarnationId,
    ) -> bool {
        self.seen
            .scope_of(inc.as_str())
            .is_some_and(|r| replica_of(scope, &r))
    }
    fn liveness(
        &self,
        _: &str,
        scope: &fastenv::backend::Scope,
        inc: &fastenv::backend::IncarnationId,
    ) -> fastenv::reservations::Liveness {
        use fastenv::backend::Lifecycle as L;
        use fastenv::reservations::Liveness;
        let Some(r) = self
            .seen
            .scope_of(inc.as_str())
            .filter(|r| replica_of(scope, r))
        else {
            return Liveness::Unknown;
        };
        let Ok(snap) = self.backend.snapshot(&r) else {
            return Liveness::Unknown;
        };
        match snap
            .services
            .iter()
            .find(|v| v.incarnation.as_ref() == Some(inc))
        {
            Some(v) => match v.lifecycle {
                L::Exited | L::Removed | L::Failed => Liveness::Gone,
                L::Uncertain => Liveness::Unknown,
                _ => Liveness::Live,
            },
            // The provider answered and holds nothing under the name: the incarnation is gone.
            None if snap.services.is_empty() => Liveness::Gone,
            None => Liveness::Unknown,
        }
    }
}

/// The capacity the local ledger admits. The replica count is bounded by `worker_max` (the spec's `max`), not by
/// this, so a changed `max` or service size never trips the ledger's stored configuration.
fn ledger_capacity() -> fastenv::quota::admission::Resources {
    fastenv::quota::admission::Resources {
        memory_bytes: 1 << 50,
        cpu_millis: 1 << 40,
        pids: 1 << 40,
        containers: 1 << 20,
        pulls: 1 << 20,
        expanded_bytes: 1 << 50,
        writable_bytes: 1 << 50,
        log_bytes: 1 << 50,
        records: 1 << 40,
        streams: 1 << 20,
        connections: 1 << 20,
        network_buffer_bytes: 1 << 40,
    }
}

/// Open the reservation authority of one scaled service under `cfg.state_dir`.
pub fn open_authority(
    cfg: &WireConfig,
    record: Arc<dyn fastenv::reservations::DurableRecord>,
    clock: Arc<dyn Clock>,
) -> Result<Arc<Reservations>, String> {
    use fastenv::quota::admission::{DomainConfig, Ledger, Resources, DOMAIN};
    use fastenv::reservations::Settings;
    let config = DomainConfig {
        capacity: ledger_capacity(),
        // The service's own journal and relays, and room for denial records and terminal events.
        control_plane: Resources {
            records: 1 << 10,
            log_bytes: 1 << 20,
            ..Resources::default()
        },
        headroom: Resources {
            records: 1 << 10,
            log_bytes: 1 << 20,
            ..Resources::default()
        },
    };
    let dir = &cfg.state_dir;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let ledger = Ledger::open(&dir.join("admission"), config).map_err(|e| e.to_string())?;
    let budget = config.work_budget().map_err(|e| e.to_string())?;
    if let Err(e) = ledger.add_grant(DOMAIN, "grant-root", budget) {
        // A restarted loop reopens the stored ledger, where the grant exists already.
        if !e.to_string().contains("already-exists") {
            return Err(e.to_string());
        }
    }
    let settings = Settings::new("grant-root", budget).with_worker_max(&cfg.service, cfg.scale.max);
    let (r, _) = Reservations::open(
        &dir.join("controllers"),
        Arc::new(ledger),
        record,
        clock,
        settings,
    )
    .map_err(|e| e.to_string())?;
    Ok(Arc::new(r))
}

/// What the `melt` binary hands [`run_scaled`]: the operator's fastenv socket, the queue API from the spec's
/// `queue_api`, the system clock and a local authority per service over [`ProviderRecord`].
pub struct ProductionDeps {
    pub backend: Arc<RecordingBackend>,
    pub queue_api: crate::deploy::QueueApiConn,
    /// `queue_api`'s private keys, taken once when the process started.
    pub keys: QueueKeys,
    /// The socket and token source the backend dials with. They share the backend's held token.
    pub fastenv: crate::deploy::FastenvConn,
    /// How long a reply on that socket is waited for.
    pub timeouts: ReadTimeouts,
}

impl ScaleDeps for ProductionDeps {
    /// A new connection with the token the source has now: the file's content, or the token held from CCSD,
    /// which is released again only if the provider refuses it ([`TokenSource::refusal`]).
    /// A connection of its own, because the provider closes those a revoked token opened.
    fn token_refusal(&self) -> Option<String> {
        self.fastenv
            .token
            .refusal(&self.fastenv.socket, self.timeouts)
    }
    fn abandon(&self, why: &str) {
        stdout_printer().line(&format!("error: the scheduler stopped: {why}. A pass is still waiting, so the process ends now and its replicas are left as they are"));
        std::process::exit(1);
    }
    fn report(&self, line: &str) {
        stdout_printer().line(line);
    }
    fn ready(&self) {
        stdout_printer().line(READY_LINE);
    }
    fn authority(&self, cfg: &WireConfig) -> Result<Arc<Reservations>, String> {
        let record = Arc::new(ProviderRecord {
            backend: Arc::clone(&self.backend.inner),
            seen: Arc::clone(&self.backend.seen),
        });
        open_authority(cfg, record, self.clock())
    }
    fn backend(&self) -> Arc<dyn Backend> {
        Arc::clone(&self.backend) as Arc<dyn Backend>
    }
    fn queue(&self) -> Result<QuicControllerClient, String> {
        let q = &self.queue_api;
        let read = |p: &std::path::Path| {
            std::fs::read(p).map_err(|e| format!("queue_api: cannot read {}: {e}", p.display()))
        };
        let cert = read(&q.cert_file)?;
        let identity = match &self.keys.controller {
            QueueKey::File(p) => melt_quic::Identity::from_pem(&cert, &read(p)?),
            QueueKey::Released(pem) => melt_quic::Identity::from_pem(&cert, pem.as_bytes()),
        }
        .map_err(|e| format!("queue_api: controller identity: {e}"))?;
        let trust = melt_quic::Trust::from_ca_pem(&read(&q.ca_file)?)
            .map_err(|e| format!("queue_api: ca_file: {e}"))?;
        QuicControllerClient::connect(
            q.address,
            q.server_name.clone(),
            &identity,
            &trust,
            q.tenant.clone(),
        )
        .map_err(|e| format!("queue_api: cannot reach {}: {e}", q.address))
    }
    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(fastenv::journal::SystemClock)
    }
    fn credentials(
        &self,
        cfg: &WireConfig,
    ) -> Result<Arc<dyn melt_runtime::scheduler_launcher::ReplicaCredentials>, String> {
        let ca =
            crate::replica_credentials::WorkerCa::from_spec(&self.queue_api, &self.keys.worker_ca)?;
        let enroller = Arc::new(self.queue()?);
        let mut c = crate::replica_credentials::QueueReplicaCredentials::new(
            ca,
            enroller,
            &self.queue_api.tenant,
            &cfg.scale.agent_type,
            &cfg.state_dir,
        )?;
        if let Some(lv) = &cfg.lease_volume {
            c = c.with_lease_volume(lv)?;
        }
        // Only a provider that declares the capability can bind a socket to a replica's process. One that does not
        // gets no binding, and `with_secrets` refuses its secrets by name.
        if self
            .backend
            .capabilities()
            .map_err(|e| e.to_string())?
            .incarnation_root_pid
        {
            c = c.with_process_binding(Arc::new(ProviderProcessBinding {
                backend: Arc::clone(&self.backend.inner),
                seen: Arc::clone(&self.backend.seen),
            }));
        }
        Ok(Arc::new(c.with_secrets(&cfg.service, cfg.secrets.clone())?))
    }
}

/// Run reconcile passes until `stop`. Each pass first reports the processes found under a bound replica's name
/// that the authority does not bind, then ticks. Returns the number of ticks. The caller owns the thread.
pub fn run_loop(
    w: &mut Wired,
    stop: &AtomicBool,
    mut observe: impl FnMut(&TickReport, &[OrphanFinding]),
) -> u64 {
    let mut ticks = 0;
    while !stop.load(Ordering::SeqCst) {
        if w.scheduler.due() {
            // Provider reads outside the tick can be slow too: the lease is renewed while they run.
            let launcher = &w.launcher;
            let findings = w.scheduler.keeping_lease(|_| launcher.reconcile_orphans());
            let report = w.scheduler.tick();
            ticks += 1;
            observe(&report, &findings);
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    ticks
}

// Evidence class: ADVISORY. These tests run the real adapter, the real QUIC client and server (mutual TLS), the
// real `fastenv::reservations::Reservations` authority and the real `NativeLauncher`. The API server is a stub
// (`Stub`) that answers the operations of `melt-queue`'s `WorkerApiHandler` from a table and checks the caller's
// certificate fingerprint. The provider is a small stateful double. The real registry on Postgres is covered by
// `real_queue_tests` below, which needs the Postgres harness.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use fastenv::backend::*;
    use fastenv::quota::admission::{DomainConfig, Ledger, Resources, DOMAIN};
    use fastenv::reservations::{DurableRecord, Liveness, ReplicaState, Settings};
    use melt_quic::{BlockingServer, Identity, Trust};
    use melt_runtime::scheduler_controller::Launcher as _;
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::AtomicU64;
    use std::sync::Mutex;
    use zeroize::Zeroizing;

    pub(crate) struct Dir(pub PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    static N: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        /// Defeat run only: [`scheduler_with`] on this thread leaves the replicas at the stop request.
        pub(super) static TEST_KEEP_REPLICAS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(crate) fn tmp(prefix: &str) -> Dir {
        let p = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }

    fn openssl(dir: &Path, args: &[&str]) {
        let out = Command::new("openssl")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("openssl runs");
        assert!(
            out.status.success(),
            "openssl {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub(crate) struct Pki {
        pub dir: Dir,
        pub ca: Vec<u8>,
    }

    impl Pki {
        pub fn new() -> Pki {
            let dir = tmp("melt-sched-pki");
            let p = &dir.0;
            openssl(
                p,
                &[
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-keyout",
                    "ca.key",
                    "-out",
                    "ca.pem",
                    "-days",
                    "2",
                    "-subj",
                    "/CN=melt-sched-test-ca",
                    "-addext",
                    "basicConstraints=critical,CA:TRUE",
                    "-addext",
                    "keyUsage=critical,keyCertSign",
                ],
            );
            std::fs::write(
                p.join("ext.cnf"),
                "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
            )
            .unwrap();
            let ca = std::fs::read(p.join("ca.pem")).unwrap();
            Pki { dir, ca }
        }
        pub fn trust(&self) -> Trust {
            Trust::from_ca_pem(&self.ca).unwrap()
        }
        pub fn issue(&self, name: &str) -> Identity {
            let p = &self.dir.0;
            let (key, csr, pem) = (
                format!("{name}.key"),
                format!("{name}.csr"),
                format!("{name}.pem"),
            );
            openssl(
                p,
                &[
                    "req",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-keyout",
                    &key,
                    "-out",
                    &csr,
                    "-subj",
                    &format!("/CN={name}"),
                ],
            );
            openssl(
                p,
                &[
                    "x509",
                    "-req",
                    "-in",
                    &csr,
                    "-CA",
                    "ca.pem",
                    "-CAkey",
                    "ca.key",
                    "-CAcreateserial",
                    "-out",
                    &pem,
                    "-days",
                    "2",
                    "-extfile",
                    "ext.cnf",
                ],
            );
            Identity::from_pem(
                &std::fs::read(p.join(&pem)).unwrap(),
                &std::fs::read(p.join(&key)).unwrap(),
            )
            .unwrap()
        }
    }

    #[derive(Default)]
    pub(super) struct StubState {
        pub pending: u64,
        pub workers: Vec<Value>,
        pub idle: Vec<String>,
        pub claims: Vec<String>,
        /// Operations the server does not offer.
        pub not_offered: BTreeSet<String>,
        pub fail_status: Option<u16>,
        pub calls: Vec<(String, Value)>,
        /// `worker.enroll`: fingerprint to the scope it was enrolled for.
        pub enrolled: BTreeMap<String, Value>,
        /// `worker.revoke`: each fingerprint revoked, with the scope named, in order.
        pub revoked: Vec<(String, Value)>,
        /// `scheduler.preclaim`: the reply body. Unset, the server does not offer the op.
        pub preclaim: Option<Value>,
        /// How long `scheduler.pending` takes to answer.
        pub stall: Option<std::time::Duration>,
    }

    pub(super) struct Stub {
        pub state: Arc<Mutex<StubState>>,
        pub server: BlockingServer,
    }

    pub(super) fn stub(pki: &Pki, controller: &Identity, server_id: &Identity) -> Stub {
        let state = Arc::new(Mutex::new(StubState::default()));
        let st = Arc::clone(&state);
        let ctrl_fp = controller.fingerprint();
        let server = BlockingServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            server_id,
            &pki.trust(),
            move |peer, head, body| {
                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let stall = st.lock().unwrap().stall;
                if let Some(d) = stall.filter(|_| head.op == "scheduler.pending") {
                    std::thread::sleep(d);
                }
                let mut g = st.lock().unwrap();
                g.calls.push((head.op.clone(), req.clone()));
                let reply = |s: u16, v: Value| (s, v.to_string().into_bytes());
                if let Some(s) = g.fail_status {
                    return reply(s, json!({"error": "transient", "message": "down"}));
                }
                if g.not_offered.contains(&head.op) {
                    return reply(404, json!({"error": "unsupported_op", "message": "unknown worker API operation"}));
                }
                if peer.fingerprint != ctrl_fp {
                    return reply(403, json!({"error": "forbidden_caller", "message": "not a controller"}));
                }
                match head.op.as_str() {
                    "scheduler.pending" => reply(200, json!({"pending": g.pending})),
                    "scheduler.workers" => reply(200, json!({"workers": g.workers})),
                    "scheduler.idle" => reply(200, json!({"workers": g.idle})),
                    "scheduler.preclaim" => match g.preclaim.clone() {
                        Some(v) => reply(200, v),
                        None => reply(404, json!({"error": "unsupported_op", "message": "unknown worker API operation"})),
                    },
                    "worker.enroll" => {
                        let fp = req["fingerprint"].as_str().unwrap_or_default().to_owned();
                        let mut scope = req.clone();
                        scope.as_object_mut().unwrap().remove("fingerprint");
                        g.enrolled.insert(fp, scope);
                        reply(200, json!({"enrolled": true}))
                    }
                    "worker.revoke" => {
                        let fp = req["fingerprint"].as_str().unwrap_or_default().to_owned();
                        let mut scope = req.clone();
                        scope.as_object_mut().unwrap().remove("fingerprint");
                        let held = g.enrolled.get(&fp).cloned();
                        if held.as_ref().is_some_and(|h| *h != scope) {
                            return reply(403, json!({"error": "worker_binding_mismatch", "message": "not this binding"}));
                        }
                        let revoked = g.enrolled.remove(&fp).is_some();
                        g.revoked.push((fp, scope));
                        reply(200, json!({"revoked": revoked}))
                    }
                    "worker.drain" => {
                        let known = g.workers.iter().any(|w| {
                            w["worker_id"] == req["worker_id"] && w["incarnation"] == req["incarnation"]
                        });
                        if !known {
                            return reply(403, json!({"error": "worker_binding_mismatch", "message": "not enrolled under this incarnation"}));
                        }
                        for w in g.workers.iter_mut().filter(|w| w["worker_id"] == req["worker_id"]) {
                            w["state"] = json!("draining");
                        }
                        reply(200, json!({"state": "draining", "owned_claims": g.claims}))
                    }
                    "worker.finish" => {
                        if !g.claims.is_empty() && req["forced"] != json!(true) {
                            return reply(409, json!({"error": "not_accepting", "message": "live claims"}));
                        }
                        reply(200, json!({"abandoned": g.claims}))
                    }
                    _ => reply(404, json!({"error": "unsupported_op", "message": "unknown worker API operation"})),
                }
            },
        )
        .unwrap();
        Stub { state, server }
    }

    struct Fixture {
        _pki: Pki,
        stub: Stub,
        api: QuicQueueApi,
        client_id: Identity,
    }

    fn worker_row(id: &str, inc: &str, state: &str, age: Option<u64>) -> Value {
        json!({"worker_id": id, "incarnation": inc, "state": state, "slots": 2, "free_slots": 1,
               "report_age_secs": age, "reported_claims": ["t1"]})
    }

    fn fixture() -> Fixture {
        let pki = Pki::new();
        let server_id = pki.issue("server");
        let client_id = pki.issue("controller");
        let stub = stub(&pki, &client_id, &server_id);
        let client = QuicControllerClient::connect(
            stub.server.local_addr(),
            "localhost",
            &client_id,
            &pki.trust(),
            "tenant_a",
        )
        .unwrap();
        Fixture {
            api: QuicQueueApi::new(client, "render"),
            _pki: pki,
            stub,
            client_id,
        }
    }

    #[test]
    fn reads_map_through_the_transport_and_unobserved_facts_stay_unobserved() {
        let f = fixture();
        {
            let mut g = f.stub.state.lock().unwrap();
            g.pending = 7;
            g.workers = vec![
                worker_row("w1", "i1", "accepting", Some(3)),
                worker_row("w2", "i2", "starting", None),
            ];
        }
        match f.api.pending("render") {
            Observed::Known(v) => {
                assert_eq!(v.pending, 7);
                assert_eq!(v.oldest_pending_age_ms, None, "the API offers a count only");
            }
            other => panic!("{other:?}"),
        }
        match f.api.workers("render") {
            Observed::Known(ws) => {
                assert_eq!(ws.len(), 2);
                assert_eq!(ws[0].state, WorkerReg::Accepting);
                // 3 whole seconds is read as the upper bound of the second.
                assert_eq!(ws[0].report_age_ms, Some(3_999));
                assert_eq!(ws[0].reported_claims, vec!["t1".to_owned()]);
                assert_eq!(ws[1].report_age_ms, None);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(UNSUPPORTED[0].0, "oldest_pending_age");
    }

    #[test]
    fn idle_bounds_round_toward_fewer_idle_workers() {
        let f = fixture();
        f.stub.state.lock().unwrap().idle = vec!["w1".into()];
        assert!(
            matches!(f.api.idle_workers("render", 1_500, 15_999), Observed::Known(ids) if ids == ["w1"])
        );
        let g = f.stub.state.lock().unwrap();
        let (op, body) = g.calls.last().unwrap();
        assert_eq!(op, "scheduler.idle");
        assert_eq!(body["idle_after_secs"], 2, "idle rounds up");
        assert_eq!(body["stale_after_secs"], 15, "stale rounds down");
        assert_eq!(body["tenant"], "tenant_a");
    }

    #[test]
    fn an_operation_the_server_does_not_offer_is_refused_by_name_and_never_an_answer() {
        let f = fixture();
        f.stub
            .state
            .lock()
            .unwrap()
            .not_offered
            .insert("scheduler.idle".into());
        match f.api.idle_workers("render", 1_000, 5_000) {
            Observed::Unknown { operation } => {
                assert!(operation.contains("idle_workers"), "{operation}");
                assert!(operation.contains("unsupported operation"), "{operation}");
            }
            other => panic!("an unsupported operation must be unobserved, got {other:?}"),
        }
    }

    #[test]
    fn a_down_server_is_unavailable_and_an_unenrolled_caller_is_refused() {
        let f = fixture();
        f.stub.state.lock().unwrap().fail_status = Some(503);
        assert!(matches!(f.api.pending("render"), Observed::Unavailable));
        f.stub.state.lock().unwrap().fail_status = None;

        // A client whose certificate the server does not enroll gets the server's refusal by name.
        let pki2 = &f._pki;
        let other = pki2.issue("not-a-controller");
        let client = QuicControllerClient::connect(
            f.stub.server.local_addr(),
            "localhost",
            &other,
            &pki2.trust(),
            "tenant_a",
        )
        .unwrap();
        let api = QuicQueueApi::new(client, "render");
        match api.pending("render") {
            Observed::Unknown { operation } => {
                assert!(operation.contains("forbidden_caller"), "{operation}")
            }
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(api.begin_drain("w1", "i1"), Err(QueueRefusal::Unavailable(m)) if m.contains("forbidden_caller"))
        );
        let _ = &f.client_id;
    }

    #[test]
    fn another_agent_type_is_refused_by_name_without_a_call() {
        let f = fixture();
        let before = f.stub.state.lock().unwrap().calls.len();
        assert!(
            matches!(f.api.pending("other"), Observed::Unknown { operation } if operation.contains("bound to type render"))
        );
        assert!(matches!(f.api.workers("other"), Observed::Unknown { .. }));
        assert_eq!(f.stub.state.lock().unwrap().calls.len(), before);
    }

    #[test]
    fn drain_names_the_exact_incarnation_and_a_wrong_one_is_refused() {
        let f = fixture();
        {
            let mut g = f.stub.state.lock().unwrap();
            g.workers = vec![worker_row("w1", "i1", "accepting", Some(0))];
            g.claims = vec!["t1".into()];
        }
        assert_eq!(
            f.api.begin_drain("w1", "i1").unwrap(),
            vec!["t1".to_owned()]
        );
        // The wrong incarnation is refused by the server, and the adapter does not read it as drained.
        assert!(
            matches!(f.api.begin_drain("w1", "other"), Err(QueueRefusal::Unavailable(m)) if m.contains("worker_binding_mismatch"))
        );
        // A live claim refuses the unforced finish, and the forced finish hands the claims over.
        assert_eq!(
            f.api.finish_drain("w1", "i1", false),
            Err(QueueRefusal::NotAccepting)
        );
        assert_eq!(
            f.api.finish_drain("w1", "i1", true).unwrap(),
            vec!["t1".to_owned()]
        );
    }

    // ---- the runnable loop ------------------------------------------------------------------------------

    #[derive(Default)]
    pub(super) struct Inc {
        id: Option<IncarnationId>,
        lifecycle: Option<Lifecycle>,
        env: BTreeMap<String, String>,
        /// The pid the double reports as the incarnation's root, once a test names one.
        root_pid: Option<u32>,
        /// Each volume mount of the create: its path inside the job and the host directory behind it.
        mounts: Vec<(String, PathBuf)>,
    }
    pub(super) type Services = BTreeMap<String, (bool, Vec<Inc>)>;
    /// The provider double. The second field is the operator's volume registry: a volume name to its host
    /// directory, as fastenv's `register-volume` records it. A create naming a volume that is not registered fails.
    #[derive(Clone, Default)]
    pub(super) struct Dbl(
        pub(super) Arc<Mutex<Services>>,
        pub(super) Arc<Mutex<BTreeMap<String, PathBuf>>>,
        pub(super) Arc<Mutex<Stops>>,
    );

    /// The double's stop faults and its record of stop operations.
    #[derive(Default)]
    pub(super) struct Stops {
        /// How many of the next stops fail busy, leaving the incarnation `uncertain`, as the real server does when
        /// it cannot remove a killed cgroup.
        pub(super) busy: u32,
        /// As the real server's journal: the answer recorded for each request ID. A repeat of an ID is answered
        /// from it and does nothing.
        pub(super) answered: BTreeMap<String, OperationState>,
        /// How many stops ended a process.
        pub(super) ended: u32,
        /// The fault the next `faults` new request IDs meet.
        pub(super) fault: Option<StopFault>,
        pub(super) faults: u32,
        /// The request ID of every stop submitted, in order, repeats included.
        pub(super) asked: Vec<String>,
        /// The session each of those stops was sent under.
        pub(super) asked_under: Vec<String>,
        /// As the real journal, once a test names its clock: a session is opened by its first mutation, and every
        /// mutation under one older than 24 hours is refused `session-expired`.
        pub(super) session_clock: Option<Arc<StepClock>>,
        pub(super) sessions: BTreeMap<String, u64>,
        /// How many of the next mutations are refused `session-expired`, whatever their session's age.
        pub(super) expire: u32,
        /// The session and request ID of every mutation refused `session-expired`.
        pub(super) refused_expired: Vec<(String, String)>,
    }

    impl Stops {
        fn admit_session(&mut self, env: &Envelope) -> Result<(), BackendError> {
            let mut expired = false;
            if self.expire > 0 {
                self.expire -= 1;
                expired = true;
            }
            if let Some(clock) = &self.session_clock {
                let now = clock.now_ms();
                let opened = *self.sessions.entry(env.session.to_string()).or_insert(now);
                expired |= now - opened > SESSION_RETRY_WINDOW.as_millis() as u64;
            }
            if expired {
                self.refused_expired
                    .push((env.session.to_string(), env.request.to_string()));
                return Err(BackendError::Refused(Refusal::new(
                    "session",
                    "session-expired",
                    None,
                )));
            }
            Ok(())
        }
    }

    /// A stop the caller gets no answer to, as the real server and its socket client behave (`wire_server.rs`,
    /// `journal.rs`, `WireBackend`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum StopFault {
        /// The server cannot tell whether it ended the process. It records `unknown` for the request ID, for good,
        /// and the incarnation stays `stopping` with its process running.
        Unknown,
        /// The server ends the process and records `succeeded`. The caller never reads the reply, which the socket
        /// client reports as `unknown`.
        ReplyLost,
        /// As `ReplyLost`, reported as a backend error.
        ReplyLostAsError,
        /// As `StillRunning`, and from then on the provider lists nothing under the name, as it does for another
        /// principal's token or after it lost its journal.
        ReplyLostThenUnlisted,
        /// The caller loses the reply while the server still runs the stop: the ID stays `pending` and the
        /// incarnation `stopping`. The server admits another ID beside it.
        StillRunning,
        /// The ID is answered `pending`, and the query that reads it back loses its reply.
        PollLost,
        /// The request is never written: nothing is recorded and nothing happens.
        NotSent,
    }

    impl Dbl {
        /// The operator registers `name` over the host directory `dir`.
        pub(super) fn register_volume(&self, name: &str, dir: &Path) {
            self.1
                .lock()
                .unwrap()
                .insert(name.to_owned(), dir.to_path_buf());
        }
        /// The environment the replica with this incarnation was created with, exactly as the create named it.
        pub(super) fn created_env_of(&self, inc: &IncarnationId) -> BTreeMap<String, String> {
            let g = self.0.lock().unwrap();
            g.values()
                .flat_map(|(_, incs)| incs.iter())
                .find(|i| i.id.as_ref() == Some(inc))
                .map(|i| i.env.clone())
                .unwrap_or_default()
        }
        /// The environment as the replica's process uses it from this host: a value that names a path under one
        /// of the create's volume mounts is resolved to the volume's host directory, as the provider's mount
        /// resolves it inside the job. A path under no mount stays as it is, so a socket the create does not
        /// mount is not found.
        pub(super) fn env_of(&self, inc: &IncarnationId) -> BTreeMap<String, String> {
            let g = self.0.lock().unwrap();
            let Some(i) = g
                .values()
                .flat_map(|(_, incs)| incs.iter())
                .find(|i| i.id.as_ref() == Some(inc))
            else {
                return BTreeMap::new();
            };
            i.env
                .iter()
                .map(|(k, v)| {
                    let resolved = i.mounts.iter().find_map(|(at, host)| {
                        Path::new(v)
                            .strip_prefix(at)
                            .ok()
                            .map(|rest| host.join(rest).display().to_string())
                    });
                    (k.clone(), resolved.unwrap_or_else(|| v.clone()))
                })
                .collect()
        }
        /// The double reports this pid as the root of the incarnation's process tree while it runs.
        pub(super) fn set_root_pid(&self, inc: &IncarnationId, pid: u32) {
            let mut g = self.0.lock().unwrap();
            for i in g
                .values_mut()
                .flat_map(|(_, incs)| incs.iter_mut())
                .filter(|i| i.id.as_ref() == Some(inc))
            {
                i.root_pid = Some(pid);
            }
        }
        /// The next `n` new stop request IDs meet `fault`.
        pub(super) fn fail_stops(&self, fault: StopFault, n: u32) {
            let mut stops = self.2.lock().unwrap();
            stops.fault = Some(fault);
            stops.faults = n;
        }
        /// The provider lists nothing under this incarnation's service name, as it does for another principal's
        /// token or after it lost its journal.
        pub(super) fn forget(&self, inc: &IncarnationId) {
            self.0
                .lock()
                .unwrap()
                .retain(|_, (_, incs)| incs.iter().all(|i| i.id.as_ref() != Some(inc)));
        }
        /// The process of this incarnation dies.
        pub(super) fn crash(&self, inc: &IncarnationId) {
            let mut g = self.0.lock().unwrap();
            for i in g
                .values_mut()
                .flat_map(|(_, incs)| incs.iter_mut())
                .filter(|i| i.id.as_ref() == Some(inc))
            {
                i.lifecycle = Some(Lifecycle::Exited);
            }
        }
        pub(super) fn running(&self) -> Vec<(String, IncarnationId)> {
            let g = self.0.lock().unwrap();
            g.values()
                .flat_map(|(_, incs)| incs.iter())
                .filter(|i| i.lifecycle == Some(Lifecycle::Running))
                .map(|i| (i.env["MELT_WORKER_ID"].clone(), i.id.clone().unwrap()))
                .collect()
        }
    }
    impl DurableRecord for Dbl {
        fn current_generation(&self, _: &str, _: &Scope) -> Option<Generation> {
            Generation::new(1)
        }
        fn holds(&self, _: &str, _: &Scope, inc: &IncarnationId) -> bool {
            self.0
                .lock()
                .unwrap()
                .values()
                .any(|(_, v)| v.iter().any(|i| i.id.as_ref() == Some(inc)))
        }
        fn liveness(&self, _: &str, _: &Scope, inc: &IncarnationId) -> Liveness {
            let g = self.0.lock().unwrap();
            match g
                .values()
                .flat_map(|(_, v)| v.iter())
                .find(|i| i.id.as_ref() == Some(inc))
            {
                // As the real journal: only an ended incarnation is gone.
                Some(i)
                    if matches!(
                        i.lifecycle,
                        Some(Lifecycle::Exited | Lifecycle::Failed | Lifecycle::Removed)
                    ) =>
                {
                    Liveness::Gone
                }
                Some(i) if i.lifecycle == Some(Lifecycle::Uncertain) => Liveness::Unknown,
                Some(_) => Liveness::Live,
                None => Liveness::Unknown,
            }
        }
    }
    impl Backend for Dbl {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            Ok(Capabilities {
                provider: "test-double".into(),
                backend_version: 1,
                protocol_versions: vec![PROTOCOL_VERSION],
                tiers: vec!["grant".into()],
                profiles: vec!["native-worker".into()],
                credential_modes: vec!["none".into()],
                operations: ["create", "prepare", "activate", "stop", "remove"]
                    .map(String::from)
                    .to_vec(),
                egress_endpoints: vec![],
                network_admission: NetworkAdmission::None,
                ingress_endpoints: vec![],
                health_endpoints: vec![],
                job_endpoints: vec![],
                // As the real server declares, so a replica's `limits.disk_bytes` is admitted.
                disk: Some(fastenv::backend::DiskBound::Observed),
                durable_operations: true,
                generations: true,
                events: false,
                logs: false,
                bounds: Bounds::default(),
                incarnation_env: true,
                incarnation_root_pid: true,
                // As the real version 1 server on a delivering launcher: a prepare's `launch_env` reaches the job.
                launch_env: true,
                map_user: false,
                makes_mount_points: false,
            })
        }
        fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
            self.capabilities()?.admit(env)?;
            self.2.lock().unwrap().admit_session(env)?;
            let name = env.scope.service_id.to_string();
            let mut g = self.0.lock().unwrap();
            let state = match &env.body {
                Mutation::Create { spec } => {
                    // A volume is mounted from the directory the operator registered it over, as the real server
                    // mounts it (`wire_server.rs`). An unregistered volume fails the create.
                    let registry = self.1.lock().unwrap();
                    let mounts: Result<Vec<(String, PathBuf)>, String> = spec
                        .volumes
                        .iter()
                        .map(|v| {
                            registry
                                .get(&v.name)
                                .map(|dir| (v.path.clone(), dir.clone()))
                                .ok_or_else(|| format!("volume {} is not registered", v.name))
                        })
                        .collect();
                    match mounts {
                        Ok(mounts) => {
                            g.insert(
                                name,
                                (
                                    true,
                                    vec![Inc {
                                        env: spec.env.clone(),
                                        mounts,
                                        ..Inc::default()
                                    }],
                                ),
                            );
                            OperationState::Succeeded {
                                result: json!({"generation": 1}),
                            }
                        }
                        Err(reason) => OperationState::Failed { reason },
                    }
                }
                Mutation::Prepare | Mutation::PrepareLaunch { .. } => {
                    let n = g.values().map(|(_, v)| v.len()).sum::<usize>() as u64 + 1;
                    let id =
                        IncarnationId::parse(&format!("22222222-0000-4000-8000-{n:012x}")).unwrap();
                    let (_, incs) = g.get_mut(&name).unwrap();
                    let slot = incs.last_mut().unwrap();
                    slot.id = Some(id.clone());
                    slot.lifecycle = Some(Lifecycle::Prepared);
                    if let Mutation::PrepareLaunch { launch_env } = &env.body {
                        // The provider delivers it in the job's environment.
                        slot.env.extend(launch_env.clone());
                    }
                    OperationState::Succeeded {
                        result: json!({"incarnation": id.to_string()}),
                    }
                }
                Mutation::Activate => {
                    let want = env.incarnation.clone().unwrap();
                    for i in g
                        .get_mut(&name)
                        .unwrap()
                        .1
                        .iter_mut()
                        .filter(|i| i.id.as_ref() == Some(&want))
                    {
                        i.lifecycle = Some(Lifecycle::Running);
                    }
                    OperationState::Succeeded { result: json!({}) }
                }
                Mutation::Stop { .. } => {
                    let mut stops = self.2.lock().unwrap();
                    let request = env.request.to_string();
                    stops.asked.push(request.clone());
                    stops.asked_under.push(env.session.to_string());
                    if let Some(answer) = stops.answered.get(&request) {
                        answer.clone()
                    } else {
                        let fault = if stops.faults > 0 {
                            stops.faults -= 1;
                            stops.fault
                        } else {
                            None
                        };
                        if fault == Some(StopFault::NotSent) {
                            return Err(BackendError::NotSent("the socket is closed".into()));
                        }
                        let want = env.incarnation.clone().unwrap();
                        let i = g
                            .get_mut(&name)
                            .and_then(|(_, incs)| {
                                incs.iter_mut().find(|i| i.id.as_ref() == Some(&want))
                            })
                            .ok_or_else(|| {
                                BackendError::Refused(Refusal::new(
                                    "incarnation",
                                    "unknown-incarnation",
                                    None,
                                ))
                            })?;
                        // As the real journal: an ended incarnation takes no stop. One that is `stopping` or
                        // `uncertain` takes another, whatever became of the earlier one.
                        if matches!(
                            i.lifecycle,
                            Some(Lifecycle::Exited | Lifecycle::Failed | Lifecycle::Removed)
                        ) {
                            return Err(BackendError::Refused(Refusal::new(
                                "incarnation",
                                "incarnation-state",
                                None,
                            )));
                        }
                        let busy = fault.is_none() && stops.busy > 0;
                        i.lifecycle = Some(match fault {
                            Some(
                                StopFault::Unknown
                                | StopFault::StillRunning
                                | StopFault::PollLost
                                | StopFault::ReplyLostThenUnlisted,
                            ) => Lifecycle::Stopping,
                            _ if busy => Lifecycle::Uncertain,
                            _ => Lifecycle::Exited,
                        });
                        let answer = match fault {
                            Some(StopFault::Unknown) => OperationState::Unknown {
                                reason: "the target cannot be ended".into(),
                            },
                            Some(
                                StopFault::StillRunning
                                | StopFault::PollLost
                                | StopFault::ReplyLostThenUnlisted,
                            ) => OperationState::Pending,
                            _ if busy => {
                                stops.busy -= 1;
                                OperationState::Failed {
                                    reason: format!("cleanup-pending: inc-{want} could not be killed: Device or resource busy (os error 16)"),
                                }
                            }
                            _ => {
                                stops.ended += 1;
                                OperationState::Succeeded { result: json!({}) }
                            }
                        };
                        stops.answered.insert(request, answer.clone());
                        if fault == Some(StopFault::ReplyLostThenUnlisted) {
                            g.remove(&name);
                        }
                        match fault {
                            Some(
                                StopFault::ReplyLost
                                | StopFault::StillRunning
                                | StopFault::ReplyLostThenUnlisted,
                            ) => {
                                OperationState::Unknown {
                                    reason: "no reply after the request was sent: the peer closed before replying".into(),
                                }
                            }
                            Some(StopFault::ReplyLostAsError) => {
                                return Err(BackendError::Backend("the reply was lost".into()))
                            }
                            _ => answer,
                        }
                    }
                }
                Mutation::Remove => {
                    let want = env.incarnation.clone().unwrap();
                    for i in g
                        .get_mut(&name)
                        .unwrap()
                        .1
                        .iter_mut()
                        .filter(|i| i.id.as_ref() == Some(&want))
                    {
                        i.lifecycle = Some(Lifecycle::Exited);
                    }
                    OperationState::Succeeded { result: json!({}) }
                }
                other => OperationState::Failed {
                    reason: format!("no {}", other.op()),
                },
            };
            Ok(Operation {
                request: env.request.clone(),
                digest: env.body_digest(),
                state,
            })
        }
        fn operation(&self, _: &SessionId, _: &RequestId) -> Result<Operation, BackendError> {
            // Only a stop is ever answered `pending`, and the query for it loses its reply, as the socket client
            // reports that.
            Err(BackendError::NotSent(
                "the peer closed before replying".into(),
            ))
        }
        fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
            let g = self.0.lock().unwrap();
            let services = g.get(scope.service_id.as_str()).map(|(_, incs)| {
                let i = incs.last().unwrap();
                ServiceView {
                    // As the real server: the pid only while the incarnation runs.
                    root_pid: i
                        .root_pid
                        .filter(|_| i.lifecycle == Some(Lifecycle::Running)),
                    scope: scope.clone(),
                    generation: Generation::new(1),
                    incarnation: i.id.clone(),
                    lifecycle: i.lifecycle.unwrap_or(Lifecycle::Created),
                    health: HealthState::Unobserved,
                    exit: None,
                    note: None,
                    disk: None,
                }
            });
            Ok(Snapshot {
                revision: 0,
                cursor: Cursor(0),
                services: services.into_iter().collect(),
            })
        }
        fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
            Err(BackendError::Backend("none".into()))
        }
        fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
            Err(BackendError::Backend("none".into()))
        }
    }

    pub(super) fn resources(big: bool) -> Resources {
        let d = if big { 1 } else { 0 };
        Resources {
            memory_bytes: if big { 8 << 30 } else { 1 << 28 },
            cpu_millis: if big { 8_000 } else { 500 },
            pids: if big { 4_096 } else { 64 },
            containers: if big { 32 } else { 1 },
            pulls: 1 + 3 * d,
            expanded_bytes: if big { 1 << 34 } else { 1 << 28 },
            writable_bytes: if big { 1 << 34 } else { 1 << 28 },
            log_bytes: if big { 1 << 24 } else { 1 << 16 },
            records: if big { 1 << 16 } else { 256 },
            streams: if big { 16 } else { 2 },
            connections: if big { 64 } else { 4 },
            network_buffer_bytes: if big { 1 << 24 } else { 1 << 16 },
        }
    }

    pub(super) fn wire_config(selection: Selection, dir: &Path) -> WireConfig {
        let mut scale = ScaleConfig::new("render", 0, 2);
        scale.reconcile_interval_ms = 50;
        scale.renew_every_ms = 100;
        scale.idle_after_ms = 1_000;
        scale.stale_after_ms = 10_000;
        scale.drain_grace_ms = 5_000;
        scale.budgets.launch_ms = 1_000;
        scale.budgets.ready_ms = 5_000;
        WireConfig {
            selection,
            scale,
            deployment: "shop".into(),
            service: "render".into(),
            principal: "scheduler".into(),
            session: "aaaaaaaa-0000-4000-8000-000000000001".into(),
            generation: 1,
            template: ServiceSpec {
                image: ImageRef {
                    repository: "acme/worker".into(),
                    digest: format!("sha256:{}", "a".repeat(64)),
                },
                command: vec!["/worker".into()],
                env: BTreeMap::new(),
                network: NetworkSpec::default(),
                limits: Limits::default(),
                tier: "grant".into(),
                profile: "native-worker".into(),
                credentials: Credentials {
                    mode: "none".into(),
                },
                volumes: vec![],
                files: vec![],
                readiness: None,
                incarnation_env: None,
                image_user: None,
            },
            orphans: OrphanPolicy::Report,
            state_dir: dir.join("state"),
            secrets: BTreeMap::new(),
            lease_volume: None,
            fingerprint: String::new(),
            initial_task: None,
        }
    }

    fn native() -> Selection {
        melt_runtime::native::select(Some("fastenv"), Some("grant")).unwrap()
    }

    fn authority(dir: &Path, dbl: &Dbl, clock: Arc<dyn Clock>) -> Arc<Reservations> {
        authority_over(dir, Arc::new(dbl.clone()) as Arc<dyn DurableRecord>, clock)
    }

    fn authority_over(
        dir: &Path,
        record: Arc<dyn DurableRecord>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Reservations> {
        authority_leasing(dir, record, clock, 2_000)
    }

    fn authority_leasing(
        dir: &Path,
        record: Arc<dyn DurableRecord>,
        clock: Arc<dyn Clock>,
        lease_ms: u64,
    ) -> Arc<Reservations> {
        let config = DomainConfig {
            capacity: resources(true),
            control_plane: resources(false),
            headroom: resources(false),
        };
        let ledger = Ledger::open(&dir.join("admission"), config).unwrap();
        ledger
            .add_grant(DOMAIN, "grant-root", config.work_budget().unwrap())
            .unwrap();
        let settings = Settings {
            grant_node: "grant-root".into(),
            grant_limits: resources(true),
            lease_ms,
            renew_ms: 500,
            worker_max: [("render".to_owned(), 2)].into_iter().collect(),
        };
        let (r, _) = Reservations::open(
            &dir.join("controllers"),
            Arc::new(ledger),
            record,
            clock,
            settings,
        )
        .unwrap();
        Arc::new(r)
    }

    #[test]
    fn a_lapsed_lease_is_not_reported_as_another_controller() {
        let lapsed = TickReport {
            lapsed: Some("LeaseExpired { epoch: 1 }".into()),
            ..TickReport::default()
        };
        assert_eq!(
            event_lines("worker", &lapsed),
            ["worker: controller lease lapsed with no successor: LeaseExpired { epoch: 1 }"]
        );
        let fenced = TickReport {
            fenced: true,
            ..TickReport::default()
        };
        assert_eq!(
            event_lines("worker", &fenced),
            ["worker: fenced by another controller epoch"]
        );
    }

    #[test]
    fn the_legacy_selection_is_refused_and_nothing_falls_back() {
        let f = fixture();
        let dir = tmp("melt-sched-legacy");
        let dbl = Dbl::default();
        let client = QuicControllerClient::connect(
            f.stub.server.local_addr(),
            "localhost",
            &f.client_id,
            &f._pki.trust(),
            "tenant_a",
        )
        .unwrap();
        let err = wire(
            wire_config(Selection::Legacy, &dir.0),
            authority(&dir.0, &dbl, Arc::new(fastenv::journal::SystemClock)),
            Arc::new(dbl.clone()),
            client,
            Arc::new(fastenv::journal::SystemClock),
            None,
        )
        .err()
        .expect("legacy is refused");
        assert!(err.contains("legacy launcher is the default"), "{err}");
        assert!(
            dbl.0.lock().unwrap().is_empty(),
            "no provider call was made"
        );
        assert!(
            f.stub.state.lock().unwrap().calls.is_empty(),
            "no queue call was made"
        );
    }

    /// Wait, in real time, until every replica the double runs is registered in the stub under its exact
    /// incarnation. The deadline only bounds a hung worker thread: it fails loudly and never passes a run.
    fn wait_registered(st: &Mutex<StubState>, dbl: &Dbl) {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let running = dbl.running();
            let caught_up = {
                let g = st.lock().unwrap();
                running.iter().all(|(id, inc)| {
                    g.workers
                        .iter()
                        .any(|w| w["worker_id"] == *id && w["incarnation"] == inc.as_str())
                })
            };
            if caught_up {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the worker thread never registered {running:?} within 120 s of real time"
            );
            std::thread::yield_now();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // The scheduler and the authority run on the pass clock. On the wall clock, one reconcile pass slowed by host
    // load past the authority's 2 s controller lease fenced the start it had just launched: the replica was
    // adopted by lookup on the next pass and "started" was never reported. Controller time now moves once per
    // observed pass, and only after the worker thread has caught up with what the launcher started.
    #[test]
    fn one_loop_scales_up_from_zero_becomes_ready_drains_idle_and_stops_the_exact_incarnation() {
        let f = fixture();
        let dir = tmp("melt-sched-loop");
        let dbl = Dbl::default();
        let clock = StepClock::new();
        let client = QuicControllerClient::connect(
            f.stub.server.local_addr(),
            "localhost",
            &f.client_id,
            &f._pki.trust(),
            "tenant_a",
        )
        .unwrap();
        let mut wired = wire(
            wire_config(native(), &dir.0),
            authority(&dir.0, &dbl, Arc::clone(&clock) as Arc<dyn Clock>),
            Arc::new(dbl.clone()),
            client,
            Arc::clone(&clock) as Arc<dyn Clock>,
            None,
        )
        .unwrap();
        f.stub.state.lock().unwrap().pending = 1;
        let stop = Arc::new(AtomicBool::new(false));

        // The "worker": registers under the replica ID and incarnation the launcher started, then reports idle.
        let (st, d2, stop2) = (Arc::clone(&f.stub.state), dbl.clone(), Arc::clone(&stop));
        let worker = std::thread::spawn(move || {
            let mut registered = false;
            while !stop2.load(Ordering::SeqCst) {
                if !registered {
                    if let Some((replica, inc)) = d2.running().first().cloned() {
                        let mut g = st.lock().unwrap();
                        g.workers = vec![worker_row(&replica, inc.as_str(), "accepting", Some(0))];
                        g.pending = 0;
                        g.idle = vec![replica];
                        registered = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let seen = Arc::new(Mutex::new(TickReport::default()));
        let seen2 = Arc::clone(&seen);
        let stop3 = Arc::clone(&stop);
        let mut events: Vec<String> = Vec::new();
        let ticks = {
            let events = &mut events;
            run_loop(&mut wired, &stop, |r, _| {
                for s in &r.started {
                    events.push(format!("started {s}"));
                }
                for s in &r.ready {
                    events.push(format!("ready {s}"));
                }
                for s in &r.draining {
                    events.push(format!("draining {s}"));
                }
                for s in &r.stopped {
                    events.push(format!("stopped {s}"));
                }
                for s in &r.released {
                    events.push(format!("released {s}"));
                }
                *seen2.lock().unwrap() = r.clone();
                if events.iter().any(|e| e.starts_with("released")) {
                    stop3.store(true, Ordering::SeqCst);
                }
                wait_registered(&f.stub.state, &dbl);
                clock.advance();
            })
        };
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        assert!(ticks > 1);
        let order: Vec<&str> = events
            .iter()
            .map(|e| e.split(' ').next().unwrap())
            .collect();
        let pos = |w: &str| {
            order
                .iter()
                .position(|e| *e == w)
                .unwrap_or_else(|| panic!("{w} missing in {events:?}"))
        };
        assert!(
            pos("started") < pos("ready")
                && pos("ready") < pos("draining")
                && pos("draining") < pos("released"),
            "{events:?}"
        );
        // The idle drain went through the authenticated transport, naming the exact incarnation.
        let g = f.stub.state.lock().unwrap();
        let drain = g
            .calls
            .iter()
            .find(|(op, _)| op == "worker.drain")
            .expect("drained over the transport");
        assert!(drain.1["incarnation"]
            .as_str()
            .unwrap()
            .starts_with("22222222-"));
        // And the launcher stopped that incarnation. Nothing is left running.
        assert!(
            dbl.running().is_empty(),
            "the exact incarnation was stopped"
        );
    }

    // ---- the scheduler's stop bound (feature melt-deploy-stop-keeps-dependencies-while-the-scheduler-runs) --

    #[test]
    fn a_pass_in_progress_at_the_stop_request_uses_up_part_of_the_retire_bound() {
        // Many retiring passes long, so a bound counted from the end of the pass shows as more than one.
        const BOUND: Duration = Duration::from_secs(8);
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        // The replica stays held, so only the bound ends the retire.
        deps.refuse_stop = true;
        deps.stop_bound = Some(BOUND);
        let dir = tmp("melt-sched-bound-from-request");
        let spec = scaled_spec(&dir.0, "    scale: {min: 1, max: 1}\n");
        let mut configs = crate::native_deploy::wire_configs(&spec)
            .map_err(|r| r.join("\n"))
            .unwrap();
        configs.iter_mut().for_each(fast);

        let stop = Arc::new(AtomicBool::new(false));
        let asked = OnceLock::new();
        let (in_pass, pass_began) = std::sync::mpsc::channel::<()>();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let finished = Mutex::new(finished);
        // Passes observed after the one in progress: the loop has seen the request, so each is a retiring pass.
        let held_one = AtomicBool::new(false);
        let retiring = AtomicUsize::new(0);
        let observe = |_: &str, t: &TickReport, _: &[OrphanFinding]| {
            deps.clock.pass();
            if held_one.load(Ordering::SeqCst) {
                retiring.fetch_add(1, Ordering::SeqCst);
            } else if !t.started.is_empty() {
                held_one.store(true, Ordering::SeqCst);
                in_pass.send(()).unwrap();
                finished.lock().unwrap().recv().unwrap();
            }
        };
        let deadline = Deadline::arm(&stop);
        let out = std::thread::scope(|s| {
            let run = s.spawn(|| {
                crate::scheduler_wiring::run_scaled(configs, &deps, &stop, &asked, &observe)
            });
            pass_began.recv_timeout(RUN_DEADLINE).unwrap();
            asked.set(std::time::Instant::now()).unwrap();
            stop.store(true, Ordering::SeqCst);
            // The pass outlasts the bound. A longer sleep changes nothing.
            std::thread::sleep(BOUND + Duration::from_secs(1));
            finish.send(()).unwrap();
            run.join().unwrap()
        });
        deadline.check("the retire to give up");
        let why = out.expect_err("the replica the provider keeps is named");
        assert!(why.contains("replica/shop/render/1 is still held"), "{why}");
        assert_eq!(retiring.load(Ordering::SeqCst), 1, "{why}");
    }

    #[test]
    fn a_retire_whose_bound_has_passed_still_runs_one_retiring_pass() {
        let mut s = OneIdleReplica::new();
        let clock = Arc::clone(&s.clock);
        clock.advance();
        let mut passes = 0;
        let out = retire(
            &mut s.wired,
            Duration::ZERO,
            std::time::Instant::now(),
            || None,
            |_, _| {
                passes += 1;
                clock.advance();
            },
        );
        assert!(out.is_ok(), "{:?}", out.map_err(|e| e.lines));
        assert_eq!(passes, 1);
        assert_eq!(s.held(), 0);
        assert!(s.dbl.running().is_empty(), "{:?}", s.dbl.running());
    }

    // ---- a stop the provider cannot finish (feature melt-replica-stop-retry-uses-fresh-request) ------------

    /// One wired scheduler with one running replica that the next passes drain for being idle.
    struct OneIdleReplica {
        dbl: Dbl,
        clock: Arc<StepClock>,
        wired: Wired,
        incarnation: IncarnationId,
        _dir: Dir,
        _f: Fixture,
    }

    impl OneIdleReplica {
        fn new() -> OneIdleReplica {
            OneIdleReplica::with_stop_retry_every(
                melt_runtime::scheduler_controller::STOP_RETRY_EVERY,
            )
        }

        fn with_stop_retry_every(every: Duration) -> OneIdleReplica {
            let s = OneIdleReplica::leasing(2_000);
            s.wired.launcher.set_stop_retry_every(every);
            s
        }

        /// The replica under a controller lease of `lease_ms`. The provider double expires sessions by the same
        /// clock the scheduler runs on.
        fn leasing(lease_ms: u64) -> OneIdleReplica {
            let dir = tmp("melt-sched-busy-stop");
            let dbl = Dbl::default();
            let clock = StepClock::new();
            // The provider and the release gate are the production ones over the double.
            let seen = Arc::new(SeenIncarnations::open(&dir.0.join("incarnations.json")).unwrap());
            let record = Arc::new(ProviderRecord {
                backend: Arc::new(dbl.clone()),
                seen: Arc::clone(&seen),
            });
            let authority = authority_leasing(
                &dir.0,
                record,
                Arc::clone(&clock) as Arc<dyn Clock>,
                lease_ms,
            );
            let backend = Arc::new(RecordingBackend {
                inner: Arc::new(dbl.clone()),
                seen,
            });
            dbl.2.lock().unwrap().session_clock = Some(Arc::clone(&clock));
            let config = wire_config(native(), &dir.0);
            OneIdleReplica::wired(dir, dbl, clock, authority, backend, config)
        }

        /// The same replica with every provider call over a unix socket, through the backend and the release gate
        /// `melt deploy scheduler` builds (`production_deps`). With `redial` off the backend is the one it built
        /// before it dialled again.
        fn over_socket(redial: bool) -> (OneIdleReplica, SocketProvider) {
            OneIdleReplica::over_socket_timed(redial, Duration::from_secs(1), |_| {}, |_| {})
        }

        /// [`OneIdleReplica::over_socket`] with the provider's reply timeouts on a time scale of `second`. `faults`
        /// sets the provider up before the replica starts, `tune` the scheduler.
        fn over_socket_timed(
            redial: bool,
            second: Duration,
            faults: impl FnOnce(&SocketProvider),
            tune: impl FnOnce(&mut WireConfig),
        ) -> (OneIdleReplica, SocketProvider) {
            // A short name: a unix socket path is bounded.
            let dir = tmp("mss");
            let dbl = Dbl::default();
            let (socket, token_file) = (dir.0.join("s"), dir.0.join("token"));
            let provider = SocketProvider::serve(&socket, dbl.clone());
            std::fs::write(&token_file, "token").unwrap();
            let mut spec = scaled_spec(&dir.0, "    scale: {max: 2}\n");
            let c = spec.fastenv.as_mut().expect("a native spec");
            c.socket = socket;
            c.token = melt_runtime::fastenv_token::TokenSource::File(token_file);
            let keys = QueueKeys::take(queue_api(&spec).unwrap()).unwrap();
            let mut deps = production_deps_timed(&spec, keys, second).unwrap();
            if !redial {
                deps.backend = Arc::new(RecordingBackend {
                    inner: Arc::new(crate::native_deploy::connect(&spec).unwrap()),
                    seen: Arc::clone(&deps.backend.seen),
                });
            }
            let mut config = wire_config(native(), &dir.0);
            tune(&mut config);
            let authority = deps.authority(&config).unwrap();
            let backend = deps.backend();
            faults(&provider);
            let s = OneIdleReplica::wired(dir, dbl, StepClock::new(), authority, backend, config);
            (s, provider)
        }

        fn wired(
            dir: Dir,
            dbl: Dbl,
            clock: Arc<StepClock>,
            authority: Arc<Reservations>,
            backend: Arc<dyn Backend>,
            config: WireConfig,
        ) -> OneIdleReplica {
            let f = fixture();
            let client = QuicControllerClient::connect(
                f.stub.server.local_addr(),
                "localhost",
                &f.client_id,
                &f._pki.trust(),
                "tenant_a",
            )
            .unwrap();
            let mut wired = wire(
                config,
                authority,
                backend,
                client,
                Arc::clone(&clock) as Arc<dyn Clock>,
                None,
            )
            .unwrap();
            f.stub.state.lock().unwrap().pending = 1;
            let first = wired.scheduler.tick();
            assert_eq!(first.started.len(), 1, "{first:?}");
            let (replica, incarnation) = dbl.running().remove(0);
            {
                let mut g = f.stub.state.lock().unwrap();
                g.workers = vec![worker_row(
                    &replica,
                    incarnation.as_str(),
                    "accepting",
                    Some(0),
                )];
                g.pending = 0;
            }
            clock.advance();
            let ready = wired.scheduler.tick();
            assert_eq!(ready.ready, std::slice::from_ref(&replica), "{ready:?}");
            f.stub.state.lock().unwrap().idle = vec![replica];
            OneIdleReplica {
                dbl,
                clock,
                wired,
                incarnation,
                _dir: dir,
                _f: f,
            }
        }

        fn pass(&mut self) -> TickReport {
            self.clock.advance();
            self.wired.scheduler.tick()
        }

        fn held(&self) -> usize {
            self.wired.scheduler.held_replicas().unwrap().len()
        }

        fn state(&self) -> ReplicaState {
            self.wired.scheduler.held_replicas().unwrap()[0].state
        }

        /// Ten passes in which nothing is stopped or released. Returns the lines that report the stop by name.
        fn pass_held(&mut self) -> Vec<String> {
            let mut lines = Vec::new();
            for _ in 0..10 {
                let r = self.pass();
                assert!(r.stopped.is_empty() && r.released.is_empty(), "{r:?}");
                lines.extend(event_lines("render", &r));
            }
            lines.retain(|l| l.contains("failed 3 times"));
            lines
        }

        /// Pass until a stop reaches the provider, and return that pass.
        fn pass_to_first_stop(&mut self) -> TickReport {
            for _ in 0..10 {
                let r = self.pass();
                if !self.dbl.2.lock().unwrap().asked.is_empty() {
                    return r;
                }
            }
            panic!("no stop was asked in 10 passes");
        }
    }

    const ONE_REPLICA: &str = "replica/shop/render/1";

    /// What the socket provider does with the reply to the next stop, after the double has taken the stop.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ReplyFault {
        /// The connection is closed with no reply.
        Closed,
        /// As `Closed`, and the provider then answers nobody until `come_back`.
        ClosedAndAway,
        /// A reply over the frame bound: the client reads part of it, and the rest stays on the connection.
        Oversize,
    }

    #[derive(Default)]
    struct SocketState {
        next_stop_reply: Option<ReplyFault>,
        away: bool,
        /// The next request is read and its connection closed, with nothing done.
        hang_up: bool,
        /// Every request from now on is read and never answered, on a connection left open.
        silent: bool,
        /// The next stop is silent from its own line on, after the double has taken it.
        silent_from_next_stop: bool,
        /// How long the reply to the next mutation of this verb is held back.
        delay: Option<(&'static str, Duration)>,
        /// How many connections were accepted.
        connections: u32,
        /// The token has expired: every line, a new connection's first one included, is refused as the server's
        /// token gate refuses it, and a connection is closed after its third refusal.
        expired: bool,
    }

    /// The double behind a unix socket, one line asked and one answered, as the real server frames it. The client
    /// is the real `WireBackend` over `UnixTransport`.
    struct SocketProvider(Arc<Mutex<SocketState>>);

    impl SocketProvider {
        fn serve(socket: &Path, dbl: Dbl) -> SocketProvider {
            let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
            let state = Arc::new(Mutex::new(SocketState::default()));
            let shared = Arc::clone(&state);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    shared.lock().unwrap().connections += 1;
                    let (dbl, state) = (dbl.clone(), Arc::clone(&shared));
                    std::thread::spawn(move || serve_connection(stream, &dbl, &state));
                }
            });
            SocketProvider(state)
        }
        fn lose_next_stop_reply(&self, fault: ReplyFault) {
            self.0.lock().unwrap().next_stop_reply = Some(fault);
        }
        fn hang_up_on_the_next_request(&self) {
            self.0.lock().unwrap().hang_up = true;
        }
        fn come_back(&self) {
            self.0.lock().unwrap().away = false;
        }
        fn fall_silent_at_the_next_stop(&self) {
            self.0.lock().unwrap().silent_from_next_stop = true;
        }
        fn delay_next(&self, verb: &'static str, by: Duration) {
            self.0.lock().unwrap().delay = Some((verb, by));
        }
        fn connections(&self) -> u32 {
            self.0.lock().unwrap().connections
        }
        fn expire_the_token(&self) {
            self.0.lock().unwrap().expired = true;
        }
    }

    /// One connection, until it ends. Returning closes it.
    fn serve_connection(
        stream: std::os::unix::net::UnixStream,
        dbl: &Dbl,
        state: &Mutex<SocketState>,
    ) {
        use std::io::{BufRead as _, Write as _};
        let mut out = stream.try_clone().unwrap();
        let mut refusals = 0;
        for line in std::io::BufReader::new(stream).lines() {
            let Ok(line) = line else { return };
            if state.lock().unwrap().expired {
                let reply =
                    json!({"ok": false, "error": {"kind": "refused", "message": "grant-expired"}});
                refusals += 1;
                if writeln!(out, "{reply}").is_err()
                    || refusals >= fastenv::socket_grant::REFUSALS_BEFORE_CLOSE
                {
                    return;
                }
                continue;
            }
            {
                let mut s = state.lock().unwrap();
                if s.away || std::mem::take(&mut s.hang_up) {
                    return;
                }
                if s.silent {
                    continue;
                }
            }
            let mut v: Value = serde_json::from_str(&line).unwrap();
            v.as_object_mut().unwrap().remove("token");
            let answer = if v.get("hello").is_some() {
                Ok(
                    json!({"version": PROTOCOL_VERSION, "capabilities": dbl.capabilities().unwrap()}),
                )
            } else if v["query"] == "snapshot" {
                let scope = serde_json::from_value(v["scope"].take()).unwrap();
                dbl.snapshot(&scope).map(|s| json!(s))
            } else if v["query"] == "operation" {
                // As the real server: read by the request ID alone, whatever the session.
                let request: RequestId = serde_json::from_value(v["request"].take()).unwrap();
                let recorded = dbl
                    .2
                    .lock()
                    .unwrap()
                    .answered
                    .get(&request.to_string())
                    .cloned();
                recorded
                    .map(|state| {
                        json!(Operation {
                            request,
                            digest: String::new(),
                            state
                        })
                    })
                    .ok_or_else(|| BackendError::Backend("no such request".into()))
            } else {
                let env: Envelope = serde_json::from_value(v).unwrap();
                let held = {
                    let mut s = state.lock().unwrap();
                    match s.delay {
                        Some((verb, by)) if verb == env.body.op() => {
                            s.delay = None;
                            Some(by)
                        }
                        _ => None,
                    }
                };
                if let Some(by) = held {
                    std::thread::sleep(by);
                }
                if matches!(env.body, Mutation::Stop { .. }) {
                    let mut s = state.lock().unwrap();
                    if std::mem::take(&mut s.silent_from_next_stop) {
                        s.silent = true;
                        drop(s);
                        let _ = dbl.submit(&env);
                        continue;
                    }
                }
                let fault = match env.body {
                    Mutation::Stop { .. } => state.lock().unwrap().next_stop_reply.take(),
                    _ => None,
                };
                let answer = dbl.submit(&env).map(|op| json!(op));
                match fault {
                    None => answer,
                    Some(ReplyFault::Closed) => return,
                    Some(ReplyFault::ClosedAndAway) => {
                        state.lock().unwrap().away = true;
                        return;
                    }
                    Some(ReplyFault::Oversize) => {
                        let _ = writeln!(out, "{}", "x".repeat(MAX_FRAME_BYTES + 64));
                        continue;
                    }
                }
            };
            let reply = match answer {
                Ok(result) => json!({"ok": true, "result": result}),
                Err(BackendError::Refused(r)) => json!({"ok": false, "error":
                    {"kind": "refused", "message": r.to_string(), "refusal": r}}),
                Err(e) => {
                    json!({"ok": false, "error": {"kind": "failed", "message": e.to_string()}})
                }
            };
            if writeln!(out, "{reply}").is_err() {
                return;
            }
        }
    }

    #[test]
    fn a_stop_reply_lost_on_the_wire_frees_the_slot_of_a_gone_replica_in_that_pass() {
        for fault in [ReplyFault::Closed, ReplyFault::Oversize] {
            let (mut s, provider) = OneIdleReplica::over_socket(true);
            provider.lose_next_stop_reply(fault);
            let r = s.pass_to_first_stop();
            assert_eq!(r.released, [ONE_REPLICA], "{fault:?}: {r:?}");
            assert_eq!(s.held(), 0, "{fault:?}");
            assert_eq!(s.dbl.2.lock().unwrap().asked.len(), 1, "{fault:?}");
        }
    }

    #[test]
    fn a_stop_reply_lost_on_the_wire_is_followed_by_a_fresh_id_on_a_new_connection() {
        for fault in [ReplyFault::Closed, ReplyFault::Oversize] {
            let (mut s, provider) = OneIdleReplica::over_socket(true);
            s.dbl.fail_stops(StopFault::StillRunning, 1);
            provider.lose_next_stop_reply(fault);
            let r = s.pass_to_first_stop();
            assert!(r.released.is_empty(), "{fault:?}: {r:?}");
            assert!(
                r.observations.iter().any(|o| o.contains("still reports")),
                "{fault:?}: the state was read on a new connection: {r:?}"
            );
            let r = s.pass();
            assert_eq!(r.released, [ONE_REPLICA], "{fault:?}: {r:?}");
            let stops = s.dbl.2.lock().unwrap();
            assert_eq!(stops.asked.len(), 2, "{fault:?}");
            assert_ne!(stops.asked[0], stops.asked[1], "{fault:?}: a fresh id");
        }
    }

    #[test]
    fn a_provider_away_after_a_lost_stop_reply_is_dialled_again_when_it_returns() {
        let (mut s, provider) = OneIdleReplica::over_socket(true);
        s.dbl.fail_stops(StopFault::StillRunning, 1);
        provider.lose_next_stop_reply(ReplyFault::ClosedAndAway);
        s.pass_to_first_stop();
        for _ in 0..5 {
            let r = s.pass();
            assert!(r.released.is_empty(), "{r:?}");
        }
        assert_eq!(s.held(), 1, "nothing proves it gone");
        assert_eq!(s.state(), ReplicaState::Uncertain);
        provider.come_back();
        let r = s.pass();
        assert_eq!(r.released, [ONE_REPLICA], "{r:?}");
        assert_eq!(s.held(), 0);
    }

    #[test]
    fn a_read_on_a_dropped_connection_is_made_again_on_a_new_one() {
        let (s, provider) = OneIdleReplica::over_socket(true);
        provider.hang_up_on_the_next_request();
        let seen = s.wired.launcher.liveness(&s.incarnation);
        assert!(matches!(seen, Observed::Known(true)), "{seen:?}");
    }

    /// Feature `melt-worker-credential-refusal-reason-and-ready-wait`. The server closes a connection after its
    /// third refusal and refuses the dial that follows. The process check behind a replica's lease socket, over the
    /// scheduler's own redialing wire client, still names `grant-expired` on every call after that. Defeat run:
    /// with `RereadBackend::snapshot` answering `NotSent` for a refused redial, the fourth call names nothing.
    #[test]
    fn the_process_check_names_the_expired_token_after_the_server_has_closed_the_connection() {
        use crate::replica_credentials::{ProviderRefusal, ReplicaProcessBinding};
        let dir = tmp("mse");
        let (socket, token_file) = (dir.0.join("s"), dir.0.join("token"));
        let provider = SocketProvider::serve(&socket, Dbl::default());
        std::fs::write(&token_file, "token").unwrap();
        let mut spec = scaled_spec(&dir.0, "    scale: {max: 2}\n");
        let c = spec.fastenv.as_mut().expect("a native spec");
        c.socket = socket;
        c.token = melt_runtime::fastenv_token::TokenSource::File(token_file);
        let keys = QueueKeys::take(queue_api(&spec).unwrap()).unwrap();
        let deps = production_deps(&spec, keys).unwrap();
        let inc = "22222222-0000-4000-8000-000000000001";
        deps.backend.seen.note(
            inc,
            &Scope {
                deployment_id: DeploymentId::parse("shop").unwrap(),
                service_id: ServiceId::parse("render-r1").unwrap(),
            },
        );
        let binding = ProviderProcessBinding {
            backend: Arc::clone(&deps.backend.inner),
            seen: Arc::clone(&deps.backend.seen),
        };
        assert_eq!(
            binding.root_pid(inc),
            Ok(None),
            "a live token is not refused"
        );
        let before = provider.connections();
        provider.expire_the_token();
        for call in 1..=8 {
            assert_eq!(
                binding.root_pid(inc),
                Err(ProviderRefusal {
                    field: "request".into(),
                    reason: "grant-expired".into()
                }),
                "call {call}"
            );
        }
        assert!(provider.connections() > before, "the connection was closed");
    }

    // ---- the provider session and the reply timeouts (feature melt-scheduler-session-renewal-and-socket-timeout)

    const HOUR_MS: u64 = 60 * 60 * 1_000;

    /// A controller lease long enough that a clock moved by a day does not lapse it.
    const LONG_LEASE_MS: u64 = 48 * HOUR_MS;

    #[test]
    fn a_scheduler_past_23_hours_uses_a_new_session_and_still_stops_a_replica() {
        let mut s = OneIdleReplica::leasing(LONG_LEASE_MS);
        let first = wire_config(native(), &s._dir.0).session;
        assert!(s.dbl.2.lock().unwrap().sessions.contains_key(&first));
        // Past 23 hours, and past the 24 after which the provider refuses the first session.
        s.clock.0.fetch_add(24 * HOUR_MS + 1_000, Ordering::SeqCst);
        let mut r = s.pass();
        for _ in 0..10 {
            let stops = s.dbl.2.lock().unwrap();
            if !stops.asked.is_empty() || !stops.refused_expired.is_empty() {
                break;
            }
            drop(stops);
            r = s.pass();
        }
        assert_eq!(r.released, [ONE_REPLICA], "{r:?}");
        assert_eq!(s.held(), 0);
        let stops = s.dbl.2.lock().unwrap();
        assert_eq!(stops.asked_under.len(), 1, "{:?}", stops.asked_under);
        assert_ne!(stops.asked_under[0], first, "a new session");
        assert!(
            stops.refused_expired.is_empty(),
            "the session was renewed before the provider refused it: {:?}",
            stops.refused_expired
        );
    }

    #[test]
    fn a_session_is_kept_until_it_is_23_hours_old() {
        for (age, renewed) in [(23 * HOUR_MS - 10_000, false), (23 * HOUR_MS, true)] {
            let mut s = OneIdleReplica::leasing(LONG_LEASE_MS);
            let first = wire_config(native(), &s._dir.0).session;
            s.clock.0.fetch_add(age, Ordering::SeqCst);
            s.pass_to_first_stop();
            let stops = s.dbl.2.lock().unwrap();
            assert_eq!(stops.asked_under[0] != first, renewed, "age {age} ms");
        }
    }

    #[test]
    fn a_session_expired_refusal_opens_a_new_session_and_retries_once() {
        let mut s = OneIdleReplica::leasing(LONG_LEASE_MS);
        let first = wire_config(native(), &s._dir.0).session;
        s.dbl.2.lock().unwrap().expire = 1;
        for _ in 0..10 {
            if !s.pass().released.is_empty() {
                break;
            }
        }
        assert_eq!(s.held(), 0);
        let (opened, refused, retried) = {
            let stops = s.dbl.2.lock().unwrap();
            assert_eq!(stops.refused_expired.len(), 1);
            assert_eq!(stops.asked.len(), 1, "one retry: {:?}", stops.asked);
            (
                stops.asked_under[0].clone(),
                stops.refused_expired[0].clone(),
                stops.asked[0].clone(),
            )
        };
        assert_eq!(refused.0, first);
        assert_ne!(opened, first, "the retry is under a new session");
        assert_ne!(retried, refused.1, "and under a new request id");
        assert_eq!(
            s.wired.launcher.take_session_lines(),
            [format!(
                "scheduler: session {first} expired, opened {opened}"
            )]
        );

        // A provider that refuses the new session too is asked no third time in the pass.
        let mut s = OneIdleReplica::leasing(LONG_LEASE_MS);
        s.dbl.2.lock().unwrap().expire = u32::MAX;
        for _ in 0..10 {
            let r = s.pass();
            if !s.dbl.2.lock().unwrap().refused_expired.is_empty() {
                assert!(r.released.is_empty(), "{r:?}");
                break;
            }
        }
        assert_eq!(s.dbl.2.lock().unwrap().refused_expired.len(), 2);
        assert_eq!(s.held(), 1);
    }

    #[test]
    fn a_session_rotation_keeps_the_controller_lease_and_epoch() {
        let mut s = OneIdleReplica::leasing(LONG_LEASE_MS);
        s.dbl.2.lock().unwrap().busy = 1;
        let epoch = s.wired.scheduler.held_replicas().unwrap()[0].epoch;
        let first = wire_config(native(), &s._dir.0).session;
        s.clock.0.fetch_add(23 * HOUR_MS, Ordering::SeqCst);
        let mut reports = Vec::new();
        for _ in 0..40 {
            reports.push(s.pass());
            if s.held() == 1 {
                let held = s.wired.scheduler.held_replicas().unwrap();
                assert_eq!(held[0].epoch, epoch, "{held:?}");
            } else {
                break;
            }
        }
        assert_ne!(s.dbl.2.lock().unwrap().asked_under[0], first, "rotated");
        for r in &reports {
            assert!(!r.standby && !r.fenced && r.lapsed.is_none(), "{r:?}");
        }
        assert_eq!(s.held(), 0);
        // The next replica is reserved under the same epoch, and started under the new session.
        s._f.stub.state.lock().unwrap().pending = 1;
        let mut started = None;
        for _ in 0..200 {
            let r = s.pass();
            assert!(!r.standby && !r.fenced && r.lapsed.is_none(), "{r:?}");
            if !r.started.is_empty() {
                started = Some(s.wired.scheduler.held_replicas().unwrap());
                break;
            }
        }
        let held = started.expect("a second replica starts");
        assert_eq!(held[0].epoch, epoch, "{held:?}");
    }

    #[test]
    fn an_operation_is_read_back_after_a_rotation_on_a_new_connection() {
        let (mut s, provider) = OneIdleReplica::over_socket(true);
        s.dbl.fail_stops(StopFault::StillRunning, 1);
        s.pass_to_first_stop();
        let (session, request) = {
            let stops = s.dbl.2.lock().unwrap();
            (
                SessionId::parse(&stops.asked_under[0]).unwrap(),
                RequestId::parse(&stops.asked[0]).unwrap(),
            )
        };
        let before = provider.connections();
        s.clock.0.fetch_add(23 * HOUR_MS, Ordering::SeqCst);
        for _ in 0..10 {
            s.pass();
            if s.dbl.2.lock().unwrap().asked.len() > 1 {
                break;
            }
        }
        {
            let stops = s.dbl.2.lock().unwrap();
            assert_ne!(
                stops.asked_under.last(),
                stops.asked_under.first(),
                "rotated"
            );
        }
        assert!(provider.connections() > before, "the rotation dials again");
        let op = s
            .wired
            .launcher
            .backend()
            .operation(&session, &request)
            .unwrap();
        assert_eq!(op.request, request);
        assert!(matches!(op.state, OperationState::Pending), "{op:?}");
    }

    #[test]
    fn the_scheduler_prints_the_line_of_a_session_the_provider_expired() {
        let dir = tmp("melt-sched-session-line");
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        dbl.2.lock().unwrap().expire = 1;
        stb.state.lock().unwrap().pending = 1;
        let deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        let spec = scaled_spec(&dir.0, "    scale: {max: 1}\n");
        let stop = AtomicBool::new(false);
        let observe = |_: &str, _: &TickReport, _: &[OrphanFinding]| {};
        std::thread::scope(|s| {
            let run = s.spawn(|| {
                crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap()
            });
            let said = || {
                deps.reported.lock().unwrap().iter().any(|l| {
                    l.starts_with("scheduler: session ") && l.contains(" expired, opened ")
                })
            };
            for _ in 0..4_000 {
                if said() {
                    break;
                }
                deps.clock.pass();
            }
            stop.store(true, Ordering::SeqCst);
            run.join().unwrap();
            assert!(said(), "{:?}", deps.reported.lock().unwrap());
        });
    }

    #[test]
    fn a_stop_that_uses_its_full_grace_succeeds() {
        let second = Duration::from_millis(25);
        // Every other call is waited for 60 of these seconds, this stop its 100 s grace and 30 more.
        let (mut s, provider) = OneIdleReplica::over_socket_timed(
            true,
            second,
            |_| {},
            |c| c.scale.drain_grace_ms = 100_000,
        );
        provider.delay_next("stop", second * 100);
        let r = s.pass_to_first_stop();
        assert_eq!(r.released, [ONE_REPLICA], "{r:?}");
        assert_eq!(s.dbl.2.lock().unwrap().asked.len(), 1);
    }

    #[test]
    fn a_slow_prepare_within_its_own_timeout_succeeds() {
        let second = Duration::from_millis(25);
        // Longer than the 60 of these seconds every other call gets, well within the 630 of a prepare.
        let started = std::time::Instant::now();
        let (s, _provider) = OneIdleReplica::over_socket_timed(
            true,
            second,
            |p| p.delay_next("prepare", second * 100),
            |_| {},
        );
        assert!(started.elapsed() >= second * 100, "the prepare was held");
        assert_eq!(s.held(), 1);
        assert_eq!(s.state(), ReplicaState::Running);
    }

    #[test]
    fn a_silent_provider_ends_the_pass_with_an_unknown_answer() {
        let (mut s, provider) =
            OneIdleReplica::over_socket_timed(true, Duration::from_millis(25), |_| {}, |_| {});
        s.dbl.fail_stops(StopFault::StillRunning, 1);
        provider.fall_silent_at_the_next_stop();
        let (done, returned) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = s.pass_to_first_stop();
            let _ = done.send((r, s.held()));
        });
        let (r, held) = returned
            .recv_timeout(Duration::from_secs(30))
            .expect("the pass returns");
        assert!(r.released.is_empty(), "{r:?}");
        assert!(
            r.observations
                .iter()
                .any(|o| o.contains("stop outcome unknown") && o.contains("no reply within")),
            "{r:?}"
        );
        assert_eq!(held, 1);
    }

    #[test]
    fn the_scheduler_waits_longer_than_the_server_may_for_each_call() {
        let t = scheduler_read_timeouts(2_000, Duration::from_secs(1));
        let s = Duration::from_secs;
        assert_eq!(t.wait_for(None), s(60));
        assert_eq!(t.wait_for(Some(&Mutation::Activate)), s(60));
        assert_eq!(t.wait_for(Some(&Mutation::Prepare)), s(630));
        assert_eq!(
            t.wait_for(Some(&Mutation::Stop { grace_secs: 120 })),
            s(150)
        );
        assert_eq!(
            t.wait_for(Some(&Mutation::Stop { grace_secs: 9_000 })),
            s(630)
        );
        let slow = scheduler_read_timeouts(90_500, s(1));
        assert_eq!(slow.wait_for(None), s(121));
    }

    #[test]
    fn defeat_run_without_the_redial_a_lost_connection_holds_the_slot() {
        // A dropped connection answers no later read.
        let (s, provider) = OneIdleReplica::over_socket(false);
        provider.hang_up_on_the_next_request();
        for _ in 0..2 {
            let seen = s.wired.launcher.liveness(&s.incarnation);
            assert!(matches!(seen, Observed::Unknown { .. }), "{seen:?}");
        }
        // A gone replica is not seen to be gone, and a running one is asked nothing more.
        for running in [false, true] {
            let (mut s, provider) = OneIdleReplica::over_socket(false);
            if running {
                s.dbl.fail_stops(StopFault::StillRunning, 1);
            }
            provider.lose_next_stop_reply(ReplyFault::Closed);
            s.pass_to_first_stop();
            for _ in 0..10 {
                s.pass();
            }
            assert_eq!(s.held(), 1, "running {running}");
            assert_eq!(s.dbl.2.lock().unwrap().asked.len(), 1, "running {running}");
        }
        // After a reply over the frame bound the connection is out of step: the state is not read.
        let (mut s, provider) = OneIdleReplica::over_socket(false);
        provider.lose_next_stop_reply(ReplyFault::Oversize);
        let r = s.pass_to_first_stop();
        assert!(r.released.is_empty(), "{r:?}");
        assert!(
            r.observations.iter().any(|o| o.contains("was not read")),
            "{r:?}"
        );
    }

    // ---- a stop that gets no answer (feature melt-replica-stop-unknown-answer-retry) -----------------------

    #[test]
    fn a_stop_whose_reply_is_lost_frees_the_slot_in_that_pass_when_the_replica_is_gone() {
        for fault in [StopFault::ReplyLost, StopFault::ReplyLostAsError] {
            let mut s = OneIdleReplica::new();
            s.dbl.fail_stops(fault, 1);
            let r = s.pass_to_first_stop();
            assert_eq!(r.stopped, [ONE_REPLICA], "{fault:?}: {r:?}");
            assert_eq!(r.released, [ONE_REPLICA], "{fault:?}: {r:?}");
            assert_eq!(s.held(), 0, "{fault:?}");
            let stops = s.dbl.2.lock().unwrap();
            assert_eq!(stops.asked.len(), 1, "{fault:?}: one stop ended it");
            assert_eq!(stops.ended, 1, "{fault:?}");
        }
    }

    #[test]
    fn a_stop_whose_reply_is_lost_is_asked_again_under_a_fresh_id_while_the_replica_runs() {
        for fault in [
            StopFault::Unknown,
            StopFault::StillRunning,
            StopFault::PollLost,
        ] {
            let mut s = OneIdleReplica::new();
            s.dbl.fail_stops(fault, 1);
            let r = s.pass_to_first_stop();
            assert!(r.released.is_empty(), "{fault:?}: {r:?}");
            assert!(
                r.observations
                    .iter()
                    .any(|o| o.contains("stop outcome unknown")
                        && o.contains("still reports")
                        && o.contains("Stopping")),
                "{fault:?}: the state was read: {r:?}"
            );
            assert_eq!(s.held(), 1, "{fault:?}: it runs, so its slot is held");
            assert_eq!(s.state(), ReplicaState::Draining, "{fault:?}: one try");
            let r = s.pass();
            assert_eq!(r.released, [ONE_REPLICA], "{fault:?}: {r:?}");
            assert_eq!(s.held(), 0, "{fault:?}");
            let stops = s.dbl.2.lock().unwrap();
            assert_eq!(stops.asked.len(), 2, "{fault:?}");
            assert_ne!(stops.asked[0], stops.asked[1], "{fault:?}: a fresh id");
            assert_eq!(stops.ended, 1, "{fault:?}");
        }
    }

    #[test]
    fn a_stop_that_was_never_written_is_repeated_under_the_same_id() {
        let mut s = OneIdleReplica::new();
        s.dbl.fail_stops(StopFault::NotSent, 1);
        let r = s.pass_to_first_stop();
        assert!(r.released.is_empty(), "{r:?}");
        let r = s.pass();
        assert_eq!(r.released, [ONE_REPLICA], "{r:?}");
        let stops = s.dbl.2.lock().unwrap();
        assert_eq!(stops.asked.len(), 2);
        assert_eq!(stops.asked[0], stops.asked[1]);
    }

    #[test]
    fn a_replica_the_provider_lists_nothing_for_keeps_its_slot_and_is_reported_by_name() {
        let mut s = OneIdleReplica::new();
        s.dbl.forget(&s.incarnation);
        let reports = s.pass_held();
        assert_eq!(reports.len(), 1, "reported once: {reports:?}");
        let inc = s.incarnation.to_string();
        for part in [
            "render: stop of replica/shop/render/1 ",
            inc.as_str(),
            "not known to the provider",
            "capacity held",
        ] {
            assert!(reports[0].contains(part), "{part}: {}", reports[0]);
        }
        assert_eq!(s.held(), 1, "an empty answer proves nothing");
        assert!(s.dbl.2.lock().unwrap().asked.is_empty(), "no stop is sent");
    }

    #[test]
    fn an_empty_answer_after_a_lost_stop_reply_keeps_the_slot_and_is_reported_by_name() {
        let mut s = OneIdleReplica::new();
        s.dbl.fail_stops(StopFault::ReplyLostThenUnlisted, 1);
        let r = s.pass_to_first_stop();
        assert!(r.stopped.is_empty() && r.released.is_empty(), "{r:?}");
        assert!(
            r.observations
                .iter()
                .any(|o| o.contains("stop outcome unknown")
                    && o.contains("the provider lists nothing under the name")),
            "{r:?}"
        );
        let reports = s.pass_held();
        assert_eq!(reports.len(), 1, "reported once: {reports:?}");
        let inc = s.incarnation.to_string();
        for part in [
            "render: stop of replica/shop/render/1 ",
            inc.as_str(),
            "not known to the provider",
            "capacity held",
            "marked uncertain",
        ] {
            assert!(reports[0].contains(part), "{part}: {}", reports[0]);
        }
        assert_eq!(s.held(), 1, "an empty answer proves nothing");
        assert_eq!(s.state(), ReplicaState::Uncertain);
        assert_eq!(s.dbl.2.lock().unwrap().asked.len(), 1);
    }

    #[test]
    fn defeat_run_reading_an_empty_answer_as_gone_frees_the_slot() {
        for after_a_lost_reply in [false, true] {
            let mut s = OneIdleReplica::new();
            s.wired
                .launcher
                .set_defeat(melt_runtime::scheduler_launcher::LauncherDefeat::ReadEmptyAsGone);
            let r = if after_a_lost_reply {
                s.dbl.fail_stops(StopFault::ReplyLostThenUnlisted, 1);
                // The pass that lost the reply: a later one would be freed by the guard in `stop` alone.
                s.pass_to_first_stop()
            } else {
                s.dbl.forget(&s.incarnation);
                s.pass()
            };
            assert_eq!(
                r.released,
                [ONE_REPLICA],
                "lost reply {after_a_lost_reply}: {r:?}"
            );
            assert_eq!(s.held(), 0, "lost reply {after_a_lost_reply}");
        }
    }

    #[test]
    fn a_stop_unknown_after_three_tries_is_named_and_marked_uncertain() {
        // The interval is out of reach, so only the first tries can ask the provider, however slow the host.
        let mut s = OneIdleReplica::with_stop_retry_every(Duration::from_secs(86_400));
        s.dbl.fail_stops(StopFault::Unknown, u32::MAX);
        let mut lines = Vec::new();
        let mut asked_at_report = None;
        for _ in 0..20 {
            let r = s.pass();
            let said = event_lines("render", &r);
            let ids = s.dbl.2.lock().unwrap().answered.len();
            if said.iter().any(|l| l.contains("failed 3 times")) {
                asked_at_report = Some(ids);
            }
            if ids < 3 {
                assert_ne!(s.state(), ReplicaState::Uncertain, "marked too early");
            }
            lines.extend(said);
        }
        let reports: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("failed 3 times"))
            .collect();
        assert_eq!(reports.len(), 1, "reported once: {lines:?}");
        let inc = s.incarnation.to_string();
        for part in [
            "render: stop of replica/shop/render/1 ",
            inc.as_str(),
            "stop outcome unknown",
            "capacity held",
            "marked uncertain",
        ] {
            assert!(reports[0].contains(part), "{part}: {}", reports[0]);
        }
        assert_eq!(
            asked_at_report,
            Some(3),
            "three new requests, then the report"
        );
        assert_eq!(
            s.dbl.2.lock().unwrap().answered.len(),
            3,
            "no further request before the retry interval"
        );
        assert_eq!(s.held(), 1, "the replica runs, so its slot is held");
        assert_eq!(s.state(), ReplicaState::Uncertain, "and it is marked");
        // The replica goes by other means: the next pass sees it gone and frees the slot.
        s.dbl.crash(&s.incarnation);
        let r = s.pass();
        assert_eq!(r.released, [ONE_REPLICA], "{r:?}");
        assert_eq!(s.held(), 0);
    }

    #[test]
    fn after_three_unknown_tries_a_later_fresh_stop_frees_the_marked_replicas_slot() {
        let mut s = OneIdleReplica::with_stop_retry_every(Duration::from_millis(1));
        s.dbl.fail_stops(StopFault::Unknown, 5);
        let mut marked = false;
        for _ in 0..40 {
            s.pass();
            if s.held() == 0 {
                break;
            }
            marked |= s.state() == ReplicaState::Uncertain;
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(marked, "marked on the way");
        assert_eq!(s.held(), 0, "the sixth request succeeds and frees the slot");
        assert_eq!(s.dbl.2.lock().unwrap().answered.len(), 6);
    }

    #[test]
    fn a_stop_that_fails_busy_once_is_retried_with_success_and_the_slot_is_freed() {
        let mut s = OneIdleReplica::new();
        s.dbl.2.lock().unwrap().busy = 1;
        let mut seen = Vec::new();
        for _ in 0..10 {
            seen.push(s.pass());
            if s.held() == 0 {
                break;
            }
        }
        assert!(
            seen.iter().any(|r| r
                .observations
                .iter()
                .any(|o| o.contains("Device or resource busy"))),
            "the stop failed busy first: {seen:?}"
        );
        assert_eq!(s.held(), 0, "the slot is freed: {seen:?}");
        let stops = s.dbl.2.lock().unwrap();
        assert_eq!(stops.answered.len(), 2, "one busy stop, one new request");
        assert_eq!(stops.ended, 1);
        assert!(s.dbl.running().is_empty());
    }

    #[test]
    fn defeat_run_a_stop_asked_under_one_request_id_stays_busy_and_holds_the_slot() {
        let mut s = OneIdleReplica::new();
        s.wired
            .launcher
            .set_defeat(melt_runtime::scheduler_launcher::LauncherDefeat::ReuseStopRequest);
        s.dbl.2.lock().unwrap().busy = 1;
        for _ in 0..10 {
            s.pass();
        }
        assert_eq!(s.held(), 1, "the failed answer is read back for good");
        assert_eq!(s.dbl.2.lock().unwrap().answered.len(), 1);
    }

    #[test]
    fn a_stop_that_is_busy_every_time_is_reported_by_name_after_three_tries_and_holds_the_slot() {
        // The interval is out of reach, so only the first tries can ask the provider, however slow the host.
        let mut s = OneIdleReplica::with_stop_retry_every(Duration::from_secs(86_400));
        s.dbl.2.lock().unwrap().busy = u32::MAX;
        let mut lines = Vec::new();
        let mut asked_at_report = None;
        for _ in 0..20 {
            let r = s.pass();
            let said = event_lines("render", &r);
            if said.iter().any(|l| l.contains("failed 3 times")) {
                asked_at_report = Some(s.dbl.2.lock().unwrap().answered.len());
            }
            lines.extend(said);
        }
        let reports: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("failed 3 times"))
            .collect();
        assert_eq!(reports.len(), 1, "reported once: {lines:?}");
        let inc = s.incarnation.to_string();
        for part in [
            "render: stop of replica/shop/render/1 ",
            inc.as_str(),
            "Device or resource busy",
            "capacity held",
        ] {
            assert!(reports[0].contains(part), "{part}: {}", reports[0]);
        }
        assert_eq!(
            asked_at_report,
            Some(3),
            "three new requests, then the report"
        );
        assert_eq!(
            s.dbl.2.lock().unwrap().answered.len(),
            3,
            "no further request before the retry interval"
        );
        assert_eq!(s.held(), 1, "the replica is not gone, so its slot is held");
        assert_eq!(
            s.state(),
            ReplicaState::Draining,
            "a busy answer is an answer: the replica is not marked uncertain"
        );
        // The replica goes by other means: the next pass sees it gone and frees the slot.
        s.dbl.crash(&s.incarnation);
        let r = s.pass();
        assert_eq!(r.released, ["replica/shop/render/1"], "{r:?}");
        assert_eq!(s.held(), 0);
    }

    #[test]
    fn after_three_tries_a_stop_is_still_retried_once_the_interval_passes() {
        let mut s = OneIdleReplica::with_stop_retry_every(Duration::from_millis(1));
        s.dbl.2.lock().unwrap().busy = 5;
        for _ in 0..40 {
            s.pass();
            if s.held() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(s.held(), 0, "the sixth request succeeds and frees the slot");
        assert_eq!(s.dbl.2.lock().unwrap().answered.len(), 6);
    }

    #[test]
    fn defeat_run_without_the_unknown_stop_handling_the_slot_is_held() {
        let defeated = || {
            let s = OneIdleReplica::new();
            s.wired
                .launcher
                .set_defeat(melt_runtime::scheduler_launcher::LauncherDefeat::KeepUnansweredStop);
            s
        };
        // An unknown answer is read back under its one ID for good, and the replica is not marked.
        for fault in [
            StopFault::Unknown,
            StopFault::StillRunning,
            StopFault::PollLost,
        ] {
            let mut s = defeated();
            s.dbl.fail_stops(fault, 1);
            for _ in 0..10 {
                s.pass();
            }
            assert_eq!(s.held(), 1, "{fault:?}");
            assert_eq!(s.state(), ReplicaState::Draining, "{fault:?}");
            assert_eq!(s.dbl.2.lock().unwrap().answered.len(), 1, "{fault:?}");
        }
        // A lost reply does not free the slot in its own pass.
        let mut s = defeated();
        s.dbl.fail_stops(StopFault::ReplyLost, 1);
        let r = s.pass_to_first_stop();
        assert!(r.released.is_empty(), "{r:?}");
    }

    #[test]
    fn a_repeated_stop_of_a_stopped_replica_is_idempotent() {
        let mut s = OneIdleReplica::new();
        // The replica is bound and running. Both calls go to the launcher, before any release.
        let launcher = Arc::clone(&s.wired.launcher);
        s.dbl.2.lock().unwrap().busy = 1;
        launcher
            .stop(&s.incarnation)
            .expect_err("the first stop is busy");
        launcher.stop(&s.incarnation).expect("the retry stops it");
        launcher
            .stop(&s.incarnation)
            .expect("a repeat is a success");
        launcher.stop(&s.incarnation).expect("and again");
        {
            let stops = s.dbl.2.lock().unwrap();
            assert_eq!(stops.ended, 1);
            assert_eq!(
                stops.answered.len(),
                2,
                "a stopped replica is asked nothing more"
            );
        }
        // The scheduler then releases it with no further stop.
        for _ in 0..5 {
            s.pass();
        }
        assert_eq!(s.held(), 0);
        assert_eq!(s.dbl.2.lock().unwrap().answered.len(), 2);
    }

    // ---- the readiness wait (feature melt-worker-credential-refusal-reason-and-ready-wait) -----------------

    /// One replica of a deploy file's scaled service, wired from the file with no budget changed, over the provider
    /// double and the stub queue API. Its worker reports ready only 5 s after the scheduler reserved it, in the
    /// scheduler's own time, which here moves only by pass steps. Returns every event line of those passes and of
    /// the pass that sees the worker report, and the replicas that pass marked ready.
    fn worker_that_starts_in_5_s(scale: &str) -> (Vec<String>, Vec<String>) {
        const START_MS: u64 = 5_000;
        let dir = tmp("melt-sched-ready-wait");
        let spec = scaled_spec(&dir.0, scale);
        let config = crate::native_deploy::wire_configs(&spec)
            .map_err(|r| r.join("\n"))
            .unwrap()
            .remove(0);
        let dbl = Dbl::default();
        let clock = StepClock::new();
        let f = fixture();
        let client = QuicControllerClient::connect(
            f.stub.server.local_addr(),
            "localhost",
            &f.client_id,
            &f._pki.trust(),
            "tenant_a",
        )
        .unwrap();
        let auth = authority(&dir.0, &dbl, Arc::clone(&clock) as Arc<dyn Clock>);
        let mut wired = wire(
            config,
            auth,
            Arc::new(dbl.clone()),
            client,
            Arc::clone(&clock) as Arc<dyn Clock>,
            None,
        )
        .unwrap();
        f.stub.state.lock().unwrap().pending = 1;
        let first = wired.scheduler.tick();
        assert_eq!(first.started.len(), 1, "{first:?}");
        let (replica, incarnation) = dbl.running().remove(0);
        let mut lines = event_lines("render", &first);
        for _ in 0..START_MS / StepClock::STEP_MS {
            clock.pass();
            lines.extend(event_lines("render", &wired.scheduler.tick()));
        }
        f.stub.state.lock().unwrap().workers = vec![worker_row(
            &replica,
            incarnation.as_str(),
            "accepting",
            Some(0),
        )];
        clock.pass();
        let last = wired.scheduler.tick();
        lines.extend(event_lines("render", &last));
        (lines, last.ready)
    }

    #[test]
    fn a_worker_that_takes_5_s_to_start_is_not_failed_under_the_default_settings() {
        let (lines, ready) = worker_that_starts_in_5_s("    scale: {min: 0, max: 1}\n");
        assert_eq!(ready.len(), 1, "{lines:?}");
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("failed") || l.contains("stopp") || l.contains("not ready")),
            "{lines:?}"
        );
    }

    /// Defeat run of the test above: the same start under a 2 s budget, set in the deploy file, is failed, and the
    /// scheduler names the replica, the budget and the wait.
    #[test]
    fn a_worker_that_misses_the_deploy_files_ready_budget_is_reported_by_name() {
        let (lines, ready) =
            worker_that_starts_in_5_s("    scale: {min: 0, max: 1, ready_budget_ms: 2000}\n");
        assert!(ready.is_empty(), "{lines:?}");
        assert!(
            lines.contains(&"render: failed render".to_owned()),
            "{lines:?}"
        );
        let named: Vec<_> = lines.iter().filter(|l| l.contains("not ready")).collect();
        assert_eq!(named.len(), 1, "{lines:?}");
        assert!(
            named[0].starts_with("render: ")
                && named[0].ends_with(
                    " was not ready within the ready budget of 2000 ms (waited 2100 ms): stopping it"
                ),
            "{named:?}"
        );
    }

    // ---- melt deploy with scale: the loop over the double and the stub (feature melt-deploy-worker-scaling) ----

    thread_local! {
        /// A controller protection to turn off in the loops `run_scaled` wires on this thread. Defeat runs only.
        pub(super) static TEST_DROP_SOURCE_REFUSAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(super) static TEST_DEFEAT: std::cell::Cell<Option<melt_runtime::scheduler_controller::Defeat>> =
            const { std::cell::Cell::new(None) };
    }

    /// The scheduler's and the authority's clock in these tests. It moves only when [`StepClock::pass`] steps it,
    /// once per observed reconcile pass, so the controller's time is a pass count and host load cannot move it.
    pub(super) struct StepClock(AtomicU64);

    impl Clock for StepClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl StepClock {
        const STEP_MS: u64 = 100;
        pub(super) fn new() -> Arc<StepClock> {
            Arc::new(StepClock(AtomicU64::new(1_000_000)))
        }
        /// One pass of controller time. The short real pause lets the worker thread keep up with the passes.
        pub(super) fn pass(&self) {
            self.advance();
            std::thread::sleep(Duration::from_millis(5));
        }
        /// One pass of controller time, with no real pause. The caller waits on the state it needs instead.
        fn advance(&self) {
            self.0.fetch_add(Self::STEP_MS, Ordering::SeqCst);
        }
    }

    pub(super) struct TestDeps {
        pub(super) dbl: Dbl,
        pub(super) addr: std::net::SocketAddr,
        pub(super) client_id: Identity,
        pub(super) trust: melt_quic::Trust,
        pub(super) clock: Arc<StepClock>,
        /// The test authority's directory: `ca.pem` and `ca.key` are the worker CA, as `queue_api` names them.
        pub(super) pki_dir: PathBuf,
        /// When set, the provider every loop gets: the double behind a recorder that sees each create and
        /// activation.
        pub(super) watch: Option<Arc<Watch>>,
        /// The defeat run: replicas get a certificate and a socket and are never enrolled.
        pub(super) skip_enrollment: bool,
        /// The defeat run: sockets are served without the process gate (the scheduler uid alone).
        pub(super) skip_process_gate: bool,
        /// The provider double's answer to "which process is this incarnation": see [`TestBinding`].
        pub(super) binding: Arc<TestBinding>,
        /// When set, the credentials are bound the production way: through [`ProviderProcessBinding`] over the
        /// double's snapshot, which reports the root pid a test names with `Dbl::set_root_pid`. The `binding`
        /// above is then unused.
        pub(super) provider_seen: Option<Arc<SeenIncarnations>>,
        /// The credentials the last loop was wired with, for the assertions.
        pub(super) creds: Mutex<Option<Arc<crate::replica_credentials::QueueReplicaCredentials>>>,
        /// This process cannot supply an initial task source: `initial_task_source` refuses.
        pub(super) no_initial_source: bool,
        /// The provider cannot hand a job a launch environment (`Capabilities::launch_env` false).
        pub(super) no_launch_env: bool,
        /// The lines the loop reported through [`ScaleDeps::report`].
        pub(super) reported: Mutex<Vec<String>>,
        /// The provider refuses every replica stop ([`RefusesStop`]).
        pub(super) refuse_stop: bool,
        /// When set, how long ending the replicas may take, in place of [`replica_stop_bound`].
        pub(super) stop_bound: Option<Duration>,
        /// Set once the run reports every service wired ([`ScaleDeps::ready`]).
        pub(super) ready: AtomicBool,
        /// When set, the provider fails every prepare with this reason ([`RefusesPrepare`]).
        pub(super) refuse_prepare: Option<String>,
    }

    /// The double with a provider whose every prepare fails with one reason, as fastenv's did when its relay
    /// budget could not open a socket pair.
    struct RefusesPrepare(Dbl, String);

    impl Backend for RefusesPrepare {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            self.0.capabilities()
        }
        fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
            if matches!(env.body, Mutation::Prepare | Mutation::PrepareLaunch { .. }) {
                return Ok(Operation {
                    request: env.request.clone(),
                    digest: String::new(),
                    state: OperationState::Failed {
                        reason: self.1.clone(),
                    },
                });
            }
            self.0.submit(env)
        }
        fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
            self.0.operation(s, r)
        }
        fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
            self.0.snapshot(scope)
        }
        fn events(&self, scope: &Scope, c: Cursor) -> Result<EventStream, BackendError> {
            self.0.events(scope, c)
        }
        fn logs(&self, i: &IncarnationId, c: LogCursor) -> Result<LogStream, BackendError> {
            self.0.logs(i, c)
        }
    }

    /// The double with a provider that refuses every stop.
    struct RefusesStop(Dbl);

    impl Backend for RefusesStop {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            self.0.capabilities()
        }
        fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
            if matches!(env.body, Mutation::Stop { .. }) {
                return Err(BackendError::Refused(Refusal::new(
                    "op",
                    "provider-keeps-the-replica",
                    None,
                )));
            }
            self.0.submit(env)
        }
        fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
            self.0.operation(s, r)
        }
        fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
            self.0.snapshot(scope)
        }
        fn events(&self, scope: &Scope, c: Cursor) -> Result<EventStream, BackendError> {
            self.0.events(scope, c)
        }
        fn logs(&self, i: &IncarnationId, c: LogCursor) -> Result<LogStream, BackendError> {
            self.0.logs(i, c)
        }
    }

    /// The provider's process binding for the double, whose replicas have no process of their own. By default every
    /// incarnation is this test process. A test that runs a replica as a child process names its pid instead.
    pub(super) struct TestBinding {
        fallback: Mutex<Option<u32>>,
        roots: Mutex<std::collections::BTreeMap<String, u32>>,
    }

    impl TestBinding {
        pub(super) fn all_in(pid: u32) -> TestBinding {
            TestBinding {
                fallback: Mutex::new(Some(pid)),
                roots: Mutex::new(Default::default()),
            }
        }
        /// No incarnation has a process until `set` names one.
        pub(super) fn none_until_set(&self) {
            *self.fallback.lock().unwrap() = None;
        }
        pub(super) fn set(&self, incarnation: &IncarnationId, pid: u32) {
            self.roots
                .lock()
                .unwrap()
                .insert(incarnation.to_string(), pid);
        }
    }

    impl crate::replica_credentials::ReplicaProcessBinding for TestBinding {
        fn root_pid(
            &self,
            incarnation: &str,
        ) -> Result<Option<u32>, crate::replica_credentials::ProviderRefusal> {
            let named = self.roots.lock().unwrap().get(incarnation).copied();
            Ok(named.or(*self.fallback.lock().unwrap()))
        }
    }

    pub(super) fn test_deps(
        dbl: &Dbl,
        addr: std::net::SocketAddr,
        client_id: Identity,
        pki: &Pki,
    ) -> TestDeps {
        TestDeps {
            dbl: dbl.clone(),
            addr,
            client_id,
            trust: pki.trust(),
            clock: StepClock::new(),
            pki_dir: pki.dir.0.clone(),
            watch: None,
            skip_enrollment: false,
            skip_process_gate: false,
            binding: Arc::new(TestBinding::all_in(std::process::id())),
            provider_seen: None,
            creds: Mutex::new(None),
            no_initial_source: false,
            no_launch_env: false,
            reported: Mutex::new(Vec::new()),
            refuse_stop: false,
            stop_bound: None,
            ready: AtomicBool::new(false),
            refuse_prepare: None,
        }
    }

    /// The double behind a recorder. Each activation records whether the stub held an enrollment for that exact
    /// incarnation at that moment, and each create records the files and environment the replica would hold.
    pub(super) struct Watch {
        pub(super) inner: Dbl,
        pub(super) stub: Option<Arc<Mutex<StubState>>>,
        pub(super) log: Mutex<Vec<String>>,
        pub(super) created: Mutex<Vec<ServiceSpec>>,
    }

    impl Backend for Watch {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            self.inner.capabilities()
        }
        fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
            match &env.body {
                Mutation::Create { spec } => {
                    self.created.lock().unwrap().push(spec.clone());
                }
                Mutation::Activate => {
                    let inc = env.incarnation.as_ref().map(|i| i.to_string());
                    let enrolled = self.stub.as_ref().is_some_and(|st| {
                        st.lock().unwrap().enrolled.values().any(|b| {
                            b["incarnation"].as_str() == inc.as_deref()
                                && b["worker_id"].as_str().is_some()
                        })
                    });
                    self.log.lock().unwrap().push(format!(
                        "activate {} enrolled={enrolled}",
                        inc.unwrap_or_default()
                    ));
                }
                _ => {}
            }
            self.inner.submit(env)
        }
        fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
            self.inner.operation(s, r)
        }
        fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
            self.inner.snapshot(scope)
        }
        fn events(&self, scope: &Scope, c: Cursor) -> Result<EventStream, BackendError> {
            self.inner.events(scope, c)
        }
        fn logs(&self, i: &IncarnationId, c: LogCursor) -> Result<LogStream, BackendError> {
            self.inner.logs(i, c)
        }
    }

    /// The double with a provider that does not deliver a launch environment.
    struct NoLaunchEnv(Dbl);

    impl Backend for NoLaunchEnv {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            let mut c = self.0.capabilities()?;
            c.launch_env = false;
            Ok(c)
        }
        fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
            self.0.submit(env)
        }
        fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
            self.0.operation(s, r)
        }
        fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
            self.0.snapshot(scope)
        }
        fn events(&self, scope: &Scope, c: Cursor) -> Result<EventStream, BackendError> {
            self.0.events(scope, c)
        }
        fn logs(&self, i: &IncarnationId, c: LogCursor) -> Result<LogStream, BackendError> {
            self.0.logs(i, c)
        }
    }

    impl ScaleDeps for TestDeps {
        fn initial_task_source(
            &self,
            _cfg: &WireConfig,
        ) -> Result<Arc<dyn InitialTaskSource>, String> {
            if self.no_initial_source {
                return Err("this test process holds no queue connection for pre-claims".into());
            }
            Ok(Arc::new(QuicInitialTasks::new(self.queue()?)))
        }
        fn report(&self, line: &str) {
            self.reported.lock().unwrap().push(line.to_owned());
        }
        fn ready(&self) {
            self.ready.store(true, Ordering::SeqCst);
        }
        fn authority(&self, cfg: &WireConfig) -> Result<Arc<Reservations>, String> {
            // The production authority, over the double's durable record.
            open_authority(cfg, Arc::new(self.dbl.clone()), self.clock())
        }
        fn stop_bound(&self, scale: &ScaleConfig) -> Duration {
            self.stop_bound.unwrap_or_else(|| replica_stop_bound(scale))
        }
        fn backend(&self) -> Arc<dyn Backend> {
            if let Some(why) = &self.refuse_prepare {
                return Arc::new(RefusesPrepare(self.dbl.clone(), why.clone()));
            }
            if self.refuse_stop {
                return Arc::new(RefusesStop(self.dbl.clone()));
            }
            if self.no_launch_env {
                return Arc::new(NoLaunchEnv(self.dbl.clone()));
            }
            match (&self.watch, &self.provider_seen) {
                (Some(w), _) => Arc::clone(w) as Arc<dyn Backend>,
                (None, Some(seen)) => Arc::new(RecordingBackend {
                    inner: Arc::new(self.dbl.clone()),
                    seen: Arc::clone(seen),
                }),
                (None, None) => Arc::new(self.dbl.clone()),
            }
        }
        fn queue(&self) -> Result<QuicControllerClient, String> {
            QuicControllerClient::connect(
                self.addr,
                "localhost",
                &self.client_id,
                &self.trust,
                "tenant_a",
            )
            .map_err(|e| e.to_string())
        }
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::clone(&self.clock) as Arc<dyn Clock>
        }
        fn credentials(
            &self,
            cfg: &WireConfig,
        ) -> Result<Arc<dyn melt_runtime::scheduler_launcher::ReplicaCredentials>, String> {
            let read =
                |n: &str| std::fs::read_to_string(self.pki_dir.join(n)).map_err(|e| e.to_string());
            let ca = crate::replica_credentials::WorkerCa::from_pem(
                &read("ca.pem")?,
                &read("ca.key")?,
                &read("ca.pem")?,
            )?;
            let c = crate::replica_credentials::QueueReplicaCredentials::new(
                ca,
                Arc::new(self.queue()?),
                "tenant_a",
                &cfg.scale.agent_type,
                &cfg.state_dir,
            )?;
            // The test acts as the operator who registered the lease volume over its directory.
            let c = match &cfg.lease_volume {
                Some(lv) => {
                    self.dbl.register_volume(&lv.volume, &lv.volume_dir);
                    c.with_lease_volume(lv)?
                }
                None => c,
            };
            let c = c
                .with_process_binding(match &self.provider_seen {
                    Some(seen) => Arc::new(ProviderProcessBinding {
                        backend: Arc::new(self.dbl.clone()),
                        seen: Arc::clone(seen),
                    })
                        as Arc<dyn crate::replica_credentials::ReplicaProcessBinding>,
                    None => Arc::clone(&self.binding)
                        as Arc<dyn crate::replica_credentials::ReplicaProcessBinding>,
                })
                .with_secrets(&cfg.service, cfg.secrets.clone())?;
            if self.skip_enrollment {
                c.defeat_skip_enrollment();
            }
            if self.skip_process_gate {
                c.defeat_skip_process_gate();
            }
            let c = Arc::new(c);
            *self.creds.lock().unwrap() = Some(Arc::clone(&c));
            Ok(c)
        }
    }

    /// A provider that refuses the job token, and a count of every part of a service asked for.
    #[derive(Default)]
    struct RefusedToken {
        set_up: AtomicUsize,
    }

    impl RefusedToken {
        fn asked<T>(&self) -> Result<T, String> {
            self.set_up.fetch_add(1, Ordering::SeqCst);
            Err("a service was being set up".into())
        }
    }

    impl ScaleDeps for RefusedToken {
        fn token_refusal(&self) -> Option<String> {
            Some("grant-revoked".into())
        }
        fn authority(&self, _: &WireConfig) -> Result<Arc<Reservations>, String> {
            self.asked()
        }
        fn backend(&self) -> Arc<dyn Backend> {
            self.set_up.fetch_add(1, Ordering::SeqCst);
            Arc::new(Dbl::default())
        }
        fn queue(&self) -> Result<QuicControllerClient, String> {
            self.asked()
        }
        fn clock(&self) -> Arc<dyn Clock> {
            self.set_up.fetch_add(1, Ordering::SeqCst);
            Arc::new(fastenv::journal::SystemClock)
        }
        fn credentials(
            &self,
            _: &WireConfig,
        ) -> Result<Arc<dyn melt_runtime::scheduler_launcher::ReplicaCredentials>, String> {
            self.asked()
        }
    }

    #[test]
    fn a_scheduler_with_a_refused_token_exits_before_any_service_is_set_up() {
        let root = std::env::temp_dir().join(format!("melt-refused-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let spec = scaled_spec(&root, "    scale: {min: 1, max: 1}\n");
        let deps = RefusedToken::default();
        let r =
            scheduler_with(&spec, begin_run(&spec).unwrap(), &deps, &|_, _, _| {}, fast).unwrap();
        let out = r.lines.join("\n");
        assert_eq!(r.code, 1, "{out}");
        assert!(
            out.contains("the scheduler stopped: the job token was refused (grant-revoked)")
                && out.contains("No loop was started"),
            "{out}"
        );
        assert_eq!(deps.set_up.load(Ordering::SeqCst), 0, "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A native spec with one scaled service, `render`, whose service fields end with `scale`. Unless `scale`
    /// names its own, the service's lease volume is `render-lease` over `<root>/lease`, mounted at
    /// `/run/melt-lease`.
    pub(super) fn scaled_spec(root: &Path, scale: &str) -> crate::deploy::Spec {
        let scale = if scale.contains("lease_volume:") {
            scale.to_owned()
        } else {
            std::fs::create_dir_all(root.join("lease")).unwrap();
            format!(
                "    lease_volume: {{volume: render-lease, volume_dir: {}, path: /run/melt-lease}}\n{scale}",
                root.join("lease").display()
            )
        };
        crate::deploy::Spec::parse(&format!(
            "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}}\nqueue_api: {{address: '127.0.0.1:1', server_name: localhost, tenant: tenant_a, ca_file: /srv/ca.pem, cert_file: /srv/c.pem, key_file: /srv/c.key, worker_ca_file: /srv/ca.pem, worker_ca_key_file: /srv/ca.key}}\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: render\n    image: acme/worker:1@sha256:{}\n    entrypoint: [/worker]\n    profile: native-worker\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n{scale}",
            root.display(),
            "a".repeat(64)
        ))
        .unwrap()
    }

    /// Reconcile timings in pass-clock time: a pass every step. Scale bounds and drain grace stay as the spec
    /// mapped them. The ready budget is wide, so a worker thread slowed by host load is never timed out.
    pub(super) fn fast(c: &mut WireConfig) {
        c.scale.reconcile_interval_ms = StepClock::STEP_MS;
        c.scale.renew_every_ms = 1_000;
        c.scale.stale_after_ms = 10_000;
        c.scale.budgets.launch_ms = 1_000;
        c.scale.budgets.ready_ms = 600_000;
    }

    pub(super) fn row(id: &str, inc: &str) -> Value {
        json!({"worker_id": id, "incarnation": inc, "state": "accepting", "slots": 1, "free_slots": 1,
               "report_age_secs": 0, "reported_claims": []})
    }

    /// Workers: each running replica registers under its replica ID and incarnation, keeps the state the queue
    /// gave it, and leaves the registry when its process is gone. `idle` lists every running replica once set.
    pub(super) fn workers(
        st: Arc<Mutex<StubState>>,
        dbl: Dbl,
        idle: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let running = dbl.running();
                {
                    let mut g = st.lock().unwrap();
                    g.workers.retain(|w| {
                        running.iter().any(|(id, inc)| {
                            w["worker_id"] == *id && w["incarnation"] == inc.as_str()
                        })
                    });
                    for (id, inc) in &running {
                        if !g.workers.iter().any(|w| w["worker_id"] == *id) {
                            g.workers.push(row(id, inc.as_str()));
                        }
                    }
                    g.idle = if idle.load(Ordering::SeqCst) {
                        running.iter().map(|(id, _)| id.clone()).collect()
                    } else {
                        Vec::new()
                    };
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    }

    /// A wall-clock bound on one `run_scaled` test. If the run has not ended when it fires, it sets `stop`, so the
    /// loop returns and `check` fails by name instead of the test blocking forever.
    pub(super) struct Deadline {
        done: Option<std::sync::mpsc::Sender<()>>,
        fired: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    pub(super) const RUN_DEADLINE: Duration = Duration::from_secs(120);
    impl Deadline {
        pub(super) fn arm(stop: &Arc<AtomicBool>) -> Deadline {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let fired = Arc::new(AtomicBool::new(false));
            let (stop, f) = (Arc::clone(stop), Arc::clone(&fired));
            let thread = std::thread::spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    rx.recv_timeout(RUN_DEADLINE)
                {
                    f.store(true, Ordering::SeqCst);
                    stop.store(true, Ordering::SeqCst);
                }
            });
            Deadline {
                done: Some(tx),
                fired,
                thread: Some(thread),
            }
        }
        /// Call after `run_scaled` returns: fails, naming `waiting_for`, if the deadline ended the run.
        pub(super) fn check(mut self, waiting_for: &str) {
            self.disarm();
            assert!(
                !self.fired.load(Ordering::SeqCst),
                "run_scaled did not end within {RUN_DEADLINE:?}: still waiting for {waiting_for}"
            );
        }
        fn disarm(&mut self) {
            drop(self.done.take());
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
    impl Drop for Deadline {
        fn drop(&mut self) {
            self.disarm();
        }
    }

    /// A writer the test reads back: what a [`TickPrinter`] printed.
    #[derive(Clone, Default)]
    struct Printed(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Printed {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Printed {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// Feature `melt-scheduler-logs-why-a-replica-failed`: a replica start the provider refuses is printed with the
    /// provider's reason, and every printed line starts with a UTC timestamp. `melt deploy scheduler` prints through
    /// the same [`TickPrinter`] ([`stdout_printer`]).
    #[test]
    fn a_failed_start_prints_its_reason_with_a_timestamp() {
        let why = "relay-budget: a setup-time socketpair cannot be made: Too many open files (os error 24)";
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        deps.refuse_prepare = Some(why.to_owned());
        let dir = tmp("melt-sched-failed-start");
        let spec = scaled_spec(&dir.0, "    scale: {min: 1, max: 1}\n");

        let printed = Printed::default();
        let printer = TickPrinter::new(printed.clone(), std::time::SystemTime::now);
        let stop = Arc::new(AtomicBool::new(false));
        let passes = AtomicUsize::new(0);
        let observe = |svc: &str, r: &TickReport, f: &[OrphanFinding]| {
            printer.observe(svc, r, f);
            // The first pass starts the replica. A printer that leaves the reason out never prints it.
            if printed.text().contains(" failed: ") || passes.fetch_add(1, Ordering::SeqCst) >= 20 {
                stop.store(true, Ordering::SeqCst);
            }
            deps.clock.pass();
        };
        let deadline = Deadline::arm(&stop);
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap();
        deadline.check("a failed start to be printed");
        let text = printed.text();
        let line = text
            .lines()
            .find(|l| l.contains(": start of replica/") && l.contains(" failed: "))
            .unwrap_or_else(|| panic!("no failed start was printed:\n{text}"));
        assert!(
            line.contains("render: start of replica/")
                && line.ends_with(&format!("failed: prepare refused: {why}")),
            "{line}"
        );
        let stamp = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z ").unwrap();
        assert!(!text.is_empty());
        for l in text.lines() {
            assert!(stamp.is_match(l), "a line with no UTC timestamp: {l:?}");
        }
    }

    /// The same observation every pass inside one window is printed once. The first print after the window states
    /// how many repeats were held back.
    #[test]
    fn repeated_observations_are_rate_limited_with_a_count() {
        let start = std::time::UNIX_EPOCH + Duration::from_secs(1_765_411_379);
        let now = Arc::new(Mutex::new(start));
        let clock = {
            let now = Arc::clone(&now);
            move || *now.lock().unwrap()
        };
        let printed = Printed::default();
        let printer = TickPrinter::new(printed.clone(), clock);
        let report = TickReport {
            observations: vec![
                "start of replica/shop/render/7 failed: prepare refused: busy".into(),
            ],
            ..TickReport::default()
        };
        for _ in 0..10 {
            printer.observe("render", &report, &[]);
            *now.lock().unwrap() += Duration::from_secs(1);
        }
        let first = printed.text();
        assert_eq!(
            first.lines().collect::<Vec<_>>(),
            ["2025-12-11T00:02:59.000Z render: start of replica/shop/render/7 failed: prepare refused: busy"],
            "printed once in the window"
        );
        *now.lock().unwrap() = start + OBSERVATION_WINDOW;
        printer.observe("render", &report, &[]);
        let after: Vec<String> = printed.text()[first.len()..]
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            after,
            ["2025-12-11T00:03:59.000Z render: start of replica/shop/render/7 failed: prepare refused: busy (9 repeats held back)"],
        );
        // Another observation is not held back by the first one's window.
        printer.observe(
            "render",
            &TickReport {
                observations: vec!["queue unobserved".into()],
                ..TickReport::default()
            },
            &[],
        );
        assert!(printed.text().ends_with("render: queue unobserved\n"));
    }

    #[test]
    fn a_stamped_line_reads_back_as_the_line() {
        let t = std::time::UNIX_EPOCH + Duration::from_millis(951_782_400_123);
        assert_eq!(
            stamped(t, READY_LINE),
            format!("2000-02-29T00:00:00.123Z {READY_LINE}")
        );
        assert_eq!(unstamped(&stamped(t, READY_LINE)), READY_LINE);
        assert_eq!(unstamped(READY_LINE), READY_LINE);
    }

    #[test]
    fn melt_deploy_with_scale_raises_replicas_to_max_on_backlog_and_lowers_them_to_min_when_idle() {
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        let dir = tmp("melt-deploy-scale");
        let spec = scaled_spec(&dir.0, "    scale: {min: 1, max: 3, idle_after_secs: 1}\n");
        stb.state.lock().unwrap().pending = 10;

        let stop = Arc::new(AtomicBool::new(false));
        let idle = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&stb.state),
            dbl.clone(),
            Arc::clone(&idle),
            Arc::clone(&stop),
        );

        let peak = AtomicU64::new(0);
        let ready = Mutex::new(BTreeSet::new());
        let released = Mutex::new(Vec::new());
        let events = Mutex::new(Vec::new());
        let observe = |svc: &str, r: &TickReport, _: &[OrphanFinding]| {
            events.lock().unwrap().extend(event_lines(svc, r));
            peak.fetch_max(dbl.running().len() as u64, Ordering::SeqCst);
            ready.lock().unwrap().extend(r.ready.iter().cloned());
            if ready.lock().unwrap().len() >= 3 && peak.load(Ordering::SeqCst) == 3 {
                // The backlog is served: the queue empties and every worker reports idle.
                stb.state.lock().unwrap().pending = 0;
                idle.store(true, Ordering::SeqCst);
            }
            released.lock().unwrap().extend(r.released.iter().cloned());
            if released.lock().unwrap().len() >= 2 {
                stop.store(true, Ordering::SeqCst);
            }
            deps.clock.pass();
        };
        let deadline = Deadline::arm(&stop);
        let lines = crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap();
        deadline.check("the backlog to raise the replicas to max and two releases");
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let events = events.into_inner().unwrap();
        assert_eq!(
            peak.load(Ordering::SeqCst),
            3,
            "the backlog raised the replica set to max: {events:?}"
        );
        assert_eq!(
            dbl.running().len(),
            1,
            "idle lowered the replica set to min: {events:?}"
        );
        assert_eq!(released.into_inner().unwrap().len(), 2);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("render: scheduler loop stopped after")),
            "{lines:?}"
        );
        // The drains went over the authenticated transport, each naming an incarnation the launcher started.
        let g = stb.state.lock().unwrap();
        let drains: Vec<&Value> = g
            .calls
            .iter()
            .filter(|(op, _)| op == "worker.drain")
            .map(|(_, b)| b)
            .collect();
        assert_eq!(drains.len(), 2, "{events:?}");
        assert!(drains
            .iter()
            .all(|b| b["incarnation"].as_str().unwrap().starts_with("22222222-")));
        // Every replica was enrolled before it ran, and each one scaled down had its enrollment revoked, naming
        // the incarnation that was drained (feature melt-deploy-scaled-worker-credentials).
        let revoked: BTreeSet<&str> = g
            .revoked
            .iter()
            .map(|(_, b)| b["incarnation"].as_str().unwrap())
            .collect();
        let drained: BTreeSet<&str> = drains
            .iter()
            .map(|b| b["incarnation"].as_str().unwrap())
            .collect();
        assert_eq!(revoked, drained, "{events:?}");
        assert_eq!(
            g.enrolled.len(),
            1,
            "only the replica at min stays enrolled"
        );
    }

    // ---- replica credentials (feature melt-deploy-scaled-worker-credentials) -------------------------------

    /// Evidence class: ADVISORY. The provider is the in-process double behind a recorder, the API server is the
    /// stub, the authority is the production constructor, and the credentials are the production
    /// `QueueReplicaCredentials` with a real melt-cred lease socket and a real certificate signed by the test
    /// authority. The test acts as the replica: it reads its identity from its socket.
    #[test]
    fn a_scaled_replica_is_enrolled_before_it_starts_and_revoked_when_it_is_replaced() {
        use melt_worker::replica_lease::{identity_from_lease, ENV_CRED_SCOPE, ENV_CRED_SOCKET};
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let watch = Arc::new(Watch {
            inner: dbl.clone(),
            stub: Some(Arc::clone(&stb.state)),
            log: Mutex::new(Vec::new()),
            created: Mutex::new(Vec::new()),
        });
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        deps.watch = Some(Arc::clone(&watch));
        let dir = tmp("melt-cred");
        let spec = scaled_spec(&dir.0, "    scale: {min: 1, max: 1}\n");

        let stop = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&stop),
        );
        // (replica id, incarnation, fingerprint the replica read from its socket, its socket path)
        let seen: Mutex<Vec<(String, IncarnationId, String, String)>> = Mutex::new(Vec::new());
        let events = Mutex::new(Vec::new());
        let observe = |svc: &str, r: &TickReport, _: &[OrphanFinding]| {
            events.lock().unwrap().extend(event_lines(svc, r));
            for (id, inc) in dbl.running() {
                if r.ready.contains(&id) && !seen.lock().unwrap().iter().any(|s| s.1 == inc) {
                    // The replica: its environment names its socket and its scope, and it reads its identity.
                    let env = dbl.env_of(&inc);
                    let socket = env[ENV_CRED_SOCKET].clone();
                    let (identity, _trust) =
                        identity_from_lease(Path::new(&socket), &env[ENV_CRED_SCOPE]).unwrap();
                    seen.lock()
                        .unwrap()
                        .push((id, inc.clone(), identity.fingerprint(), socket));
                    if seen.lock().unwrap().len() == 1 {
                        // The first replica's process dies, so the scheduler replaces it.
                        dbl.crash(&inc);
                    } else {
                        stop.store(true, Ordering::SeqCst);
                    }
                }
            }
            deps.clock.pass();
        };
        let deadline = Deadline::arm(&stop);
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap();
        deadline.check("a replacement replica to become ready");
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let events = events.into_inner().unwrap();
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 2, "a replacement became ready: {events:?}");
        let (first, second) = (&seen[0], &seen[1]);
        assert_ne!(first.0, second.0, "the replacement is a new replica");
        assert_ne!(
            first.2, second.2,
            "each incarnation has its own certificate"
        );

        // Enrolled before start: every activation found its exact incarnation enrolled.
        let log = watch.log.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log.iter().all(|l| l.ends_with("enrolled=true")), "{log:?}");
        let g = stb.state.lock().unwrap();
        // The fingerprint the replica reads from its socket is the one enrolled for its exact scope.
        let scope_of = |fp: &str| g.enrolled.get(fp).cloned();
        let b = scope_of(&second.2).expect("the running replica is enrolled");
        assert_eq!(b["worker_id"], second.0.as_str());
        assert_eq!(b["incarnation"], second.1.as_str());
        assert_eq!(b["tenant"], "tenant_a");
        assert_eq!(b["agent_type"], "render");
        // Revoked on replace: the dead incarnation's fingerprint was revoked, for its own scope, and is gone.
        assert!(
            scope_of(&first.2).is_none(),
            "the replaced replica stays enrolled"
        );
        assert!(
            g.revoked
                .iter()
                .any(|(fp, b)| *fp == first.2 && b["incarnation"] == first.1.as_str()),
            "{:?}",
            g.revoked
        );
        assert!(
            !Path::new(&first.3).exists(),
            "the replaced replica's socket still serves"
        );
        assert!(Path::new(&second.3).exists());
        let creds = deps.creds.lock().unwrap().clone().unwrap();
        assert_eq!(
            creds.enrolled().keys().cloned().collect::<Vec<_>>(),
            vec![second.1.to_string()],
            "the record keeps only the live enrollment"
        );

        // No replica holds a secret file or a secret in its environment.
        for spec in watch.created.lock().unwrap().iter() {
            assert!(
                spec.files.is_empty(),
                "a replica got files: {:?}",
                spec.files
            );
            assert!(spec.env.contains_key(ENV_CRED_SOCKET));
            for (k, v) in &spec.env {
                assert!(
                    !k.ends_with("_PATH") && !v.contains("PRIVATE KEY") && !v.contains("BEGIN"),
                    "{k}={v}"
                );
            }
        }
    }

    #[test]
    fn a_scaled_service_with_a_secret_file_or_a_certificate_path_is_refused_by_name() {
        // A secret is no longer refused: it is leased (feature melt-deploy-replica-leases-product-scopes). The
        // certificate file variables of the file model, and the names the credential writes, stay refused.
        let dir = tmp("melt-cred-refuse");
        let secret = dir.0.join("tok");
        std::fs::write(&secret, "x").unwrap();
        let spec = scaled_spec(
            &dir.0,
            &format!(
                "    scale: {{max: 1}}\n    secrets: {{token: {}}}\n",
                secret.display()
            ),
        );
        let cfgs = crate::native_deploy::wire_configs(&spec).expect("a secret is leased");
        assert!(
            cfgs[0].template.files.is_empty(),
            "the template holds no secret file"
        );
        // A scope variable whose name ends like a secret (`..._TOKEN`) is already refused when the spec is parsed.
        for k in [
            "MELT_WORKER_KEY_PATH",
            "MELT_WORKER_CERT_PATH",
            "MELT_WORKER_CA_PATH",
            "MELT_CRED_SOCKET",
            "MELT_SECRET_SCOPE_MODEL",
        ] {
            let spec = scaled_spec(
                &dir.0,
                &format!("    scale: {{max: 1}}\n    env: {{{k}: /run/k.pem}}\n"),
            );
            let e = crate::native_deploy::wire_configs(&spec)
                .err()
                .expect("refused");
            assert!(
                e.iter().any(|r| r.starts_with(&format!(
                    "services.render.env.{k}: the replica's credential owns it"
                ))),
                "{k}: {e:?}"
            );
        }
        // A secret whose host file cannot be read is refused by name, before any replica is served.
        let spec = scaled_spec(
            &dir.0,
            &format!(
                "    scale: {{max: 1}}\n    secrets: {{gone: {}}}\n",
                dir.0.join("missing").display()
            ),
        );
        let e = crate::native_deploy::wire_configs(&spec)
            .err()
            .expect("refused");
        assert!(
            e.iter()
                .any(|r| r.starts_with("services.render.secrets.gone: cannot read")),
            "{e:?}"
        );
    }

    #[test]
    fn a_changed_secret_file_changes_the_scaled_services_fingerprint() {
        let dir = tmp("melt-cred-fp");
        let secret = dir.0.join("model-key");
        std::fs::write(&secret, "sk-one").unwrap();
        let spec = scaled_spec(
            &dir.0,
            &format!(
                "    scale: {{max: 1}}\n    secrets: {{model-key: {}}}\n",
                secret.display()
            ),
        );
        let fp = || {
            crate::native_deploy::wire_configs(&spec).unwrap()[0]
                .fingerprint
                .clone()
        };
        let first = fp();
        assert_eq!(first.len(), 64);
        assert_eq!(fp(), first, "the same secret keeps the fingerprint");
        std::fs::write(&secret, "sk-two").unwrap();
        let second = fp();
        assert_ne!(second, first, "a rotated secret changes the fingerprint");
        // The template is the same: only the secret's contents moved the fingerprint.
        let t = &crate::native_deploy::wire_configs(&spec).unwrap()[0].template;
        assert!(t.files.is_empty());
        assert!(!format!("{t:?}").contains("sk-two"));
        // A service without the secret has another fingerprint again.
        let bare = scaled_spec(&dir.0, "    scale: {max: 1}\n");
        assert_ne!(
            crate::native_deploy::wire_configs(&bare).unwrap()[0].fingerprint,
            second
        );
    }

    /// Every file under `root` whose bytes contain `needle`.
    pub(super) fn files_holding(root: &Path, needle: &[u8]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(t) = e.file_type() else { continue };
                if t.is_dir() {
                    stack.push(p);
                } else if t.is_file() {
                    if let Ok(b) = std::fs::read(&p) {
                        if b.windows(needle.len()).any(|w| w == needle) {
                            out.push(p);
                        }
                    }
                }
            }
        }
        out
    }

    /// Evidence class: ADVISORY. The provider double behind a recorder, the stub API server, the production
    /// authority and the production `QueueReplicaCredentials` with real melt-cred lease sockets. The test acts as
    /// each replica: it reads the scopes its environment names from its own socket.
    #[test]
    fn a_scaled_worker_leases_each_named_secret_from_its_own_socket_and_nothing_else() {
        use melt_cred::socket::LeaseClient;
        use melt_worker::replica_lease::{read_scope, ENV_CRED_SOCKET};
        const MODEL_KEY: &str = "sk-model-7f3a9c2e51d04b8e";
        const SOURCE_TOKEN: &str = "src-token-c81e0d4a9b7f2236";
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let watch = Arc::new(Watch {
            inner: dbl.clone(),
            stub: Some(Arc::clone(&stb.state)),
            log: Mutex::new(Vec::new()),
            created: Mutex::new(Vec::new()),
        });
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        deps.watch = Some(Arc::clone(&watch));
        // The secrets are host files outside the runtime root, as an operator keeps them.
        let host = tmp("melt-cred-host");
        std::fs::write(host.0.join("model-key"), MODEL_KEY).unwrap();
        std::fs::write(host.0.join("source-token"), SOURCE_TOKEN).unwrap();
        let dir = tmp("melt-cred-scopes");
        let spec = scaled_spec(
            &dir.0,
            &format!(
                "    scale: {{min: 2, max: 2}}\n    secrets: {{model-key: {}, source-token: {}}}\n",
                host.0.join("model-key").display(),
                host.0.join("source-token").display()
            ),
        );

        let stop = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&stop),
        );
        // What each replica read, as (replica id, incarnation, socket, model key, source token).
        type Seen = (String, IncarnationId, String, Vec<u8>, Vec<u8>);
        let seen: Mutex<Vec<Seen>> = Mutex::new(Vec::new());
        let crashed: Mutex<Option<Seen>> = Mutex::new(None);
        let refusals: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let events = Mutex::new(Vec::new());
        let observe = |svc: &str, r: &TickReport, _: &[OrphanFinding]| {
            events.lock().unwrap().extend(event_lines(svc, r));
            for (id, inc) in dbl.running() {
                if !r.ready.contains(&id) || seen.lock().unwrap().iter().any(|s| s.1 == inc) {
                    continue;
                }
                // The replica: its environment names its socket and the scope of each secret, never a value.
                let env = dbl.env_of(&inc);
                let socket = env[ENV_CRED_SOCKET].clone();
                let read = |var: &str| {
                    read_scope(Path::new(&socket), &env[var])
                        .map(|s| s.expose().to_vec())
                        .unwrap_or_else(|e| panic!("{var}: {e}"))
                };
                let entry = (
                    id,
                    inc.clone(),
                    socket.clone(),
                    read("MELT_SECRET_SCOPE_MODEL_KEY"),
                    read("MELT_SECRET_SCOPE_SOURCE_TOKEN"),
                );
                // A scope the service did not name is refused.
                if let Err(e) = read_scope(Path::new(&socket), "secret/unnamed") {
                    refusals.lock().unwrap().push(e);
                }
                seen.lock().unwrap().push(entry);
            }
            let n = seen.lock().unwrap().len();
            if n == 2 && crashed.lock().unwrap().is_none() {
                let g = seen.lock().unwrap();
                let (a, b) = (&g[0], &g[1]);
                // A lease taken on one replica's socket does not read on another's: each socket has its own store.
                let mut ca = LeaseClient::connect(Path::new(&a.2)).unwrap();
                let grant = ca
                    .issue("secret/model-key", Duration::from_secs(5))
                    .unwrap();
                let mut cb = LeaseClient::connect(Path::new(&b.2)).unwrap();
                assert!(
                    cb.read(&grant.id).is_err(),
                    "replica b read a lease taken on replica a's socket"
                );
                let _ = ca.revoke(&grant.id);
                // The first replica's process dies, so the scheduler stops it and starts another.
                dbl.crash(&a.1);
                *crashed.lock().unwrap() = Some(a.clone());
            } else if n == 3 {
                stop.store(true, Ordering::SeqCst);
            }
            deps.clock.pass();
        };
        let deadline = Deadline::arm(&stop);
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap();
        deadline.check("three replicas to become ready");
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let events = events.into_inner().unwrap();
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 3, "a replacement became ready: {events:?}");
        for s in &seen {
            assert_eq!(s.3, MODEL_KEY.as_bytes(), "{} read the model key", s.0);
            assert_eq!(
                s.4,
                SOURCE_TOKEN.as_bytes(),
                "{} read the source token",
                s.0
            );
        }
        let refusals = refusals.into_inner().unwrap();
        assert_eq!(
            refusals.len(),
            3,
            "a scope nobody named was leased: {refusals:?}"
        );

        // Once its incarnation stopped, the crashed replica's socket is gone and a lease on it fails.
        let a = crashed.into_inner().unwrap().unwrap();
        assert!(
            !Path::new(&a.2).exists(),
            "the stopped replica's socket still serves"
        );
        assert!(read_scope(Path::new(&a.2), "secret/model-key").is_err());
        assert!(Path::new(&seen[2].2).exists());

        // No create, no replica environment and no file under the runtime root holds a secret's bytes.
        let created = watch.created.lock().unwrap().clone();
        assert_eq!(created.len(), 3, "{events:?}");
        for spec in &created {
            assert!(
                spec.files.is_empty(),
                "a replica got files: {:?}",
                spec.files
            );
            assert_eq!(spec.env["MELT_SECRET_SCOPE_MODEL_KEY"], "secret/model-key");
            assert_eq!(
                spec.env["MELT_SECRET_SCOPE_SOURCE_TOKEN"],
                "secret/source-token"
            );
            let dump = format!("{spec:?}");
            for v in [MODEL_KEY, SOURCE_TOKEN] {
                assert!(!dump.contains(v), "a replica's create holds a secret");
            }
        }
        for v in [MODEL_KEY, SOURCE_TOKEN] {
            assert_eq!(files_holding(&dir.0, v.as_bytes()), Vec::<PathBuf>::new());
            for line in &events {
                assert!(!line.contains(v), "an event line holds a secret: {line}");
            }
        }
    }

    /// The replica process of the cross-replica tests. Run by the test below as a child of the test binary, so the
    /// kernel reports a pid of its own. Without `XH_SOCKETS` it does nothing, as in a normal test run.
    #[test]
    fn cross_replica_helper_process() {
        use melt_worker::replica_lease::read_scope;
        let Ok(spec) = std::env::var("XH_SOCKETS") else {
            return;
        };
        // `<who>@<socket>=<secret scope>` entries, tried in order.
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        for part in spec.split(';') {
            let (who, rest) = part.split_once('@').unwrap();
            let (socket, secret_scope) = rest.split_once('=').unwrap();
            for scope in ["queue-worker", secret_scope] {
                match read_scope(Path::new(socket), scope) {
                    Ok(b) => println!(
                        "XH {who} {scope} ok {}",
                        String::from_utf8_lossy(b.expose())
                    ),
                    Err(e) => println!("XH {who} {scope} refused {e}"),
                }
            }
        }
    }

    /// Two replicas of one scaled service, each with a root process of its own. Replica B's process tries replica
    /// A's socket and then its own. Returns one `XH <whose socket> <scope> ok <bytes> | refused <why>` line per try,
    /// and the secret's bytes.
    fn two_replicas_cross_read(defeat_no_gate: bool) -> (Vec<String>, &'static str) {
        let r = cross_read(defeat_no_gate, false);
        (r.lines, r.key)
    }

    /// The same run with the sockets bound through the provider's reported root pid, as production wires them.
    fn two_replicas_cross_read_via_provider(defeat_no_gate: bool) -> (Vec<String>, &'static str) {
        let r = cross_read(defeat_no_gate, true);
        (r.lines, r.key)
    }

    struct CrossRead {
        /// One `XH <whose socket> <scope> ok <bytes> | refused <why>` line per try.
        lines: Vec<String>,
        /// The secret's bytes.
        key: &'static str,
        /// Each replica's `MELT_CRED_SOCKET` as its create named it (the in-job path) and as its process resolves it
        /// on this host.
        paths: Vec<(String, String)>,
        /// The service's lease audit file, one parsed record per line.
        audit: Vec<Value>,
        /// Replica A's id, and the pid of replica B's process (the helper).
        a_replica: String,
        b_pid: u32,
    }

    /// The run, with the lease volume `scaled_spec` gives the service.
    fn cross_read(defeat_no_gate: bool, via_provider: bool) -> CrossRead {
        const MODEL_KEY: &str = "sk-model-5b19e0c47a2d83f6";
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        deps.skip_process_gate = defeat_no_gate;
        deps.binding.none_until_set();
        let seen_dir = tmp("melt-xrep-seen");
        if via_provider {
            deps.provider_seen = Some(Arc::new(
                SeenIncarnations::open(&seen_dir.0.join("seen.json")).unwrap(),
            ));
        }
        let host = tmp("melt-xrep-host");
        std::fs::write(host.0.join("model-key"), MODEL_KEY).unwrap();
        let dir = tmp("melt-xrep");
        let spec = scaled_spec(
            &dir.0,
            &format!(
                "    scale: {{min: 2, max: 2}}\n    secrets: {{model-key: {}}}\n",
                host.0.join("model-key").display()
            ),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&stop),
        );
        let out: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let paths: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        let who: Mutex<(String, u32)> = Mutex::new((String::new(), 0));
        let ran = AtomicBool::new(false);
        // `TickReport::ready` names only the replicas that became ready in that tick. The `workers` thread can publish
        // replica A's row before replica B's activate lands, and the step clock lets the next tick run at once, so A
        // and B can become ready in different ticks. The ids are kept across ticks, or the run waits forever.
        let became_ready: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        let observe = |_: &str, r: &TickReport, _: &[OrphanFinding]| {
            became_ready.lock().unwrap().extend(r.ready.iter().cloned());
            let ready: Vec<(String, IncarnationId)> = {
                let seen = became_ready.lock().unwrap();
                dbl.running()
                    .into_iter()
                    .filter(|(id, _)| seen.contains(id))
                    .collect()
            };
            if ready.len() == 2 && !ran.swap(true, Ordering::SeqCst) {
                let ((a_id, a), (_, b)) = (&ready[0], &ready[1]);
                let (env_a, env_b) = (dbl.env_of(a), dbl.env_of(b));
                for inc in [a, b] {
                    paths.lock().unwrap().push((
                        dbl.created_env_of(inc)[melt_worker::replica_lease::ENV_CRED_SOCKET]
                            .clone(),
                        dbl.env_of(inc)[melt_worker::replica_lease::ENV_CRED_SOCKET].clone(),
                    ));
                }
                // Replica A's process: any process that is not B's. Replica B's process: the helper.
                let mut a_proc = std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .unwrap();
                if via_provider {
                    dbl.set_root_pid(a, a_proc.id());
                } else {
                    deps.binding.set(a, a_proc.id());
                }
                let sockets = format!(
                    "A@{}={};B@{}={}",
                    env_a[melt_worker::replica_lease::ENV_CRED_SOCKET],
                    env_a["MELT_SECRET_SCOPE_MODEL_KEY"],
                    env_b[melt_worker::replica_lease::ENV_CRED_SOCKET],
                    env_b["MELT_SECRET_SCOPE_MODEL_KEY"],
                );
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "scheduler_wiring::tests::cross_replica_helper_process",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("XH_SOCKETS", sockets)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                if via_provider {
                    dbl.set_root_pid(b, child.id());
                } else {
                    deps.binding.set(b, child.id());
                }
                *who.lock().unwrap() = (a_id.clone(), child.id());
                {
                    use std::io::Write;
                    writeln!(child.stdin.take().unwrap(), "go").unwrap();
                }
                let o = child.wait_with_output().unwrap();
                assert!(o.status.success(), "the helper process failed");
                let text = String::from_utf8_lossy(&o.stdout).into_owned();
                out.lock().unwrap().extend(
                    // The first line follows the harness's `test <name> ...` prefix, so cut at the marker.
                    text.lines()
                        .filter_map(|l| l.find("XH ").map(|i| l[i..].to_owned())),
                );
                let _ = a_proc.kill();
                let _ = a_proc.wait();
                stop.store(true, Ordering::SeqCst);
            }
            deps.clock.pass();
        };
        let deadline = Deadline::arm(&stop);
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap();
        deadline.check("both replicas to become ready");
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let creds = deps.creds.lock().unwrap().clone().unwrap();
        let audit = std::fs::read_to_string(creds.audit_path())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let (a_replica, b_pid) = who.into_inner().unwrap();
        CrossRead {
            lines: out.into_inner().unwrap(),
            key: MODEL_KEY,
            paths: paths.into_inner().unwrap(),
            audit,
            a_replica,
            b_pid,
        }
    }

    /// Feature `melt-deploy-replica-lease-socket-on-provider-volume`. Evidence class: ADVISORY. Both replicas'
    /// sockets are in the one lease volume directory, which each replica mounts whole. Replica B's process (a real
    /// child) names replica A's in-job socket and gets no bytes for `queue-worker` or `secret/<name>`; it still
    /// leases its own. The double resolves each in-job path through the create's read-only mount.
    #[test]
    fn a_replica_cannot_lease_another_replicas_socket_through_the_shared_lease_volume() {
        let CrossRead {
            lines, key, paths, ..
        } = cross_read(false, false);
        assert_eq!(paths.len(), 2, "{paths:?}");
        let parent = |p: &str| Path::new(p).parent().unwrap().to_path_buf();
        for (in_job, host) in &paths {
            assert!(in_job.starts_with("/run/melt-lease/"), "{paths:?}");
            assert!(
                host.ends_with(&in_job["/run/melt-lease".len()..]),
                "{paths:?}"
            );
            assert_ne!(in_job, host, "the replica reached a host path: {paths:?}");
        }
        assert_eq!(
            parent(&paths[0].0),
            parent(&paths[1].0),
            "one mounted directory"
        );
        assert_eq!(parent(&paths[0].1), parent(&paths[1].1), "one volume_dir");
        assert_eq!(lines.len(), 4, "{lines:?}");
        let cross: Vec<_> = lines.iter().filter(|l| l.starts_with("XH A ")).collect();
        assert_eq!(cross.len(), 2, "{lines:?}");
        for l in &cross {
            assert!(l.contains(" refused "), "{lines:?}");
            assert!(!l.contains(key), "{lines:?}");
        }
        let own: Vec<_> = lines.iter().filter(|l| l.starts_with("XH B ")).collect();
        assert_eq!(own.len(), 2, "{lines:?}");
        assert!(own.iter().all(|l| l.contains(" ok ")), "{lines:?}");
        assert!(own.iter().any(|l| l.ends_with(key)), "{lines:?}");
    }

    /// Feature `melt-deploy-replica-lease-socket-on-provider-volume`. Evidence class: ADVISORY. The provider double
    /// behind a recorder, the stub API server, the production authority and the production
    /// `QueueReplicaCredentials` with a real lease socket. The double maps each read-only volume mount to the host
    /// directory the operator registered, and resolves the replica's in-job path through it. The replica is a real
    /// child process that leases its queue-worker certificate and a named secret through that path.
    #[test]
    fn a_scaled_replica_reaches_its_lease_socket_through_the_lease_volume() {
        const MODEL_KEY: &str = "sk-model-0d7e4a91c35b28f6";
        const IN_JOB: &str = "/run/melt-lease";
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let watch = Arc::new(Watch {
            inner: dbl.clone(),
            stub: Some(Arc::clone(&stb.state)),
            log: Mutex::new(Vec::new()),
            created: Mutex::new(Vec::new()),
        });
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        deps.watch = Some(Arc::clone(&watch));
        deps.binding.none_until_set();
        let host = tmp("melt-lv-host");
        std::fs::write(host.0.join("model-key"), MODEL_KEY).unwrap();
        // The lease directory is outside the runtime root, as an operator's registered volume is.
        let lease = tmp("melt-lv-dir");
        let dir = tmp("melt-lv");
        let spec = scaled_spec(
            &dir.0,
            &format!(
                "    scale: {{min: 1, max: 1}}\n    secrets: {{model-key: {}}}\n    lease_volume: {{volume: render-lease, volume_dir: {}, path: {IN_JOB}}}\n",
                host.0.join("model-key").display(),
                lease.0.display()
            ),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&stop),
        );
        let out: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let envs: Mutex<Vec<BTreeMap<String, String>>> = Mutex::new(Vec::new());
        let events = Mutex::new(Vec::new());
        let ran = AtomicBool::new(false);
        let observe = |svc: &str, r: &TickReport, _: &[OrphanFinding]| {
            events.lock().unwrap().extend(event_lines(svc, r));
            let ready: Vec<IncarnationId> = dbl
                .running()
                .into_iter()
                .filter(|(id, _)| r.ready.contains(id))
                .map(|(_, inc)| inc)
                .collect();
            if let (Some(inc), false) = (ready.first(), ran.load(Ordering::SeqCst)) {
                ran.store(true, Ordering::SeqCst);
                envs.lock().unwrap().push(dbl.created_env_of(inc));
                // The replica's process names the socket and the scope its environment names, through the mount.
                let env = dbl.env_of(inc);
                let sockets = format!(
                    "A@{}={}",
                    env[melt_worker::replica_lease::ENV_CRED_SOCKET],
                    env["MELT_SECRET_SCOPE_MODEL_KEY"],
                );
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "scheduler_wiring::tests::cross_replica_helper_process",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("XH_SOCKETS", sockets)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                deps.binding.set(inc, child.id());
                {
                    use std::io::Write;
                    writeln!(child.stdin.take().unwrap(), "go").unwrap();
                }
                let o = child.wait_with_output().unwrap();
                assert!(o.status.success(), "the helper process failed");
                let text = String::from_utf8_lossy(&o.stdout).into_owned();
                out.lock().unwrap().extend(
                    text.lines()
                        .filter_map(|l| l.find("XH ").map(|i| l[i..].to_owned())),
                );
                stop.store(true, Ordering::SeqCst);
            }
            deps.clock.pass();
        };
        let deadline = Deadline::arm(&stop);
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap();
        deadline.check("the replica to become ready");
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let events = events.into_inner().unwrap();
        let lines = out.into_inner().unwrap();

        // The replica's process read its certificate bundle and the secret's exact bytes through the in-job path of its environment.
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("XH A queue-worker ok ") && l.contains("cert_pem")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l == &format!("XH A secret/model-key ok {MODEL_KEY}")),
            "{lines:?}"
        );

        // The create carries exactly one volume mount: the lease volume, read-only, at its path. The socket the
        // replica is told about is under that path.
        let created = watch.created.lock().unwrap().clone();
        assert!(!created.is_empty(), "{events:?}");
        for spec in &created {
            assert_eq!(
                spec.volumes,
                vec![VolumeMount {
                    name: "render-lease".into(),
                    path: IN_JOB.into(),
                    read_only: true,
                    before_service: None,
                }],
                "the create's volume mounts"
            );
            let socket = &spec.env[melt_worker::replica_lease::ENV_CRED_SOCKET];
            assert!(
                socket.starts_with(&format!("{IN_JOB}/")),
                "MELT_CRED_SOCKET is the in-job path, not {socket}"
            );
        }

        // No create, replica environment or file under the runtime root (the authority's journal and records)
        // names a host path under volume_dir.
        let needle = lease.0.display().to_string();
        for spec in &created {
            assert!(
                !format!("{spec:?}").contains(&needle),
                "a create names the host directory: {spec:?}"
            );
        }
        let envs = envs.into_inner().unwrap();
        assert_eq!(envs.len(), 1);
        for env in &envs {
            assert!(
                !env.values().any(|v| v.contains(&needle)),
                "the replica's environment names the host directory: {env:?}"
            );
        }
        assert_eq!(
            files_holding(&dir.0, needle.as_bytes()),
            Vec::<PathBuf>::new()
        );
        for line in &events {
            assert!(
                !line.contains(&needle),
                "an event line names the host directory: {line}"
            );
        }
    }

    /// Evidence class: ADVISORY. The double provider, the stub API server, the production authority and the
    /// production `QueueReplicaCredentials` with real lease sockets. Replica B is a real child process. Each
    /// connection the process gate refuses leaves one `refused-peer` line in the lease audit file, naming replica A's
    /// socket and B's pid (feature `melt-deploy-scheduler-lease-audit-durable-sink`).
    #[test]
    fn a_replica_cannot_lease_any_scope_from_another_replicas_socket() {
        let CrossRead {
            lines,
            key,
            audit,
            a_replica,
            b_pid,
            ..
        } = cross_read(false, false);
        // B tried A's socket once per scope, on a connection of its own, and each was refused at the gate.
        let refused: Vec<_> = audit.iter().filter(|v| v["op"] == "refused-peer").collect();
        assert_eq!(
            refused.len(),
            2,
            "one line per refused connection: {audit:?}"
        );
        for v in &refused {
            assert_eq!(v["replica"], a_replica.as_str(), "{v}");
            assert_eq!(v["pid"], u64::from(b_pid), "{v}");
            assert!(v["scope"].is_null() && v["lease"].is_null(), "{v}");
        }
        // Nothing else happened on A's socket, and B's own leases were recorded on its own.
        assert!(
            audit
                .iter()
                .filter(|v| v["replica"] == a_replica.as_str())
                .all(|v| v["op"] == "refused-peer"),
            "{audit:?}"
        );
        assert_eq!(
            audit.len(),
            8,
            "two refusals and B's issue, read, revoke per scope: {audit:?}"
        );
        assert!(
            !audit.iter().any(|v| v.to_string().contains(key)),
            "{audit:?}"
        );
        assert_eq!(lines.len(), 4, "{lines:?}");
        let cross: Vec<_> = lines.iter().filter(|l| l.starts_with("XH A ")).collect();
        assert_eq!(cross.len(), 2, "{lines:?}");
        for l in &cross {
            assert!(l.contains(" refused "), "{lines:?}");
            assert!(!l.contains(key), "{lines:?}");
        }
        // Replica B still leases its own scopes.
        let own: Vec<_> = lines.iter().filter(|l| l.starts_with("XH B ")).collect();
        assert_eq!(own.len(), 2, "{lines:?}");
        assert!(own.iter().all(|l| l.contains(" ok ")), "{lines:?}");
        assert!(own.iter().any(|l| l.ends_with(key)), "{lines:?}");
    }

    /// Defeat run: with the process gate off (the scheduler uid alone, one directory), replica B reads replica A's
    /// secret from A's socket, which is the finding this feature closes.
    #[test]
    fn defeat_run_without_the_process_gate_replica_b_reads_replica_as_secret() {
        let (lines, key) = two_replicas_cross_read(true);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("XH A secret/model-key ok ") && l.ends_with(key)),
            "{lines:?}"
        );
    }

    /// Evidence class: ADVISORY. As above, but each socket is bound through `ProviderProcessBinding` over the
    /// provider's snapshot, which reports a root pid for a real child process (the double stands in for the
    /// fastenv server). The native test that the server's pid is the job's root needs the host grant and is in
    /// `crates/fastenv/tests/native_root_pid.rs`.
    #[test]
    fn a_replica_cannot_lease_from_another_replicas_socket_when_bound_by_the_providers_root_pid() {
        let (lines, key) = two_replicas_cross_read_via_provider(false);
        assert_eq!(lines.len(), 4, "{lines:?}");
        let cross: Vec<_> = lines.iter().filter(|l| l.starts_with("XH A ")).collect();
        assert_eq!(cross.len(), 2, "{lines:?}");
        for l in &cross {
            assert!(l.contains(" refused "), "{lines:?}");
            assert!(!l.contains(key), "{lines:?}");
        }
        let own: Vec<_> = lines.iter().filter(|l| l.starts_with("XH B ")).collect();
        assert_eq!(own.len(), 2, "{lines:?}");
        assert!(own.iter().all(|l| l.contains(" ok ")), "{lines:?}");
        assert!(own.iter().any(|l| l.ends_with(key)), "{lines:?}");
    }

    /// Defeat run: drop the binding (no process gate) and replica B reads replica A's secret.
    #[test]
    fn defeat_run_provider_bound_without_the_gate_replica_b_reads_replica_as_secret() {
        let (lines, key) = two_replicas_cross_read_via_provider(true);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("XH A secret/model-key ok ") && l.ends_with(key)),
            "{lines:?}"
        );
    }

    /// The binding reads the pid from the provider each time and names only the exact incarnation: an unknown
    /// incarnation, or one the provider reports no pid for, has no root.
    #[test]
    fn the_provider_binding_gives_no_root_for_an_unknown_or_unreported_incarnation() {
        use crate::replica_credentials::ReplicaProcessBinding;
        let dir = tmp("melt-xrep-binding");
        let seen = Arc::new(SeenIncarnations::open(&dir.0.join("seen.json")).unwrap());
        let b = ProviderProcessBinding {
            backend: Arc::new(Dbl::default()),
            seen,
        };
        assert_eq!(b.root_pid("inc-unknown"), Ok(None));
    }

    /// A provider that cannot name an incarnation's process serves no secret scope to a scaled service, by name.
    #[test]
    fn a_provider_without_a_process_binding_refuses_secrets_by_name() {
        let pki = Pki::new();
        let dir = tmp("melt-xrep-refuse");
        let pem = |n: &str| std::fs::read_to_string(pki.dir.0.join(n)).unwrap();
        let ca = crate::replica_credentials::WorkerCa::from_pem(
            &pem("ca.pem"),
            &pem("ca.key"),
            &pem("ca.pem"),
        )
        .unwrap();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let deps = test_deps(&Dbl::default(), stb.server.local_addr(), ctrl, &pki);
        let c = crate::replica_credentials::QueueReplicaCredentials::new(
            ca,
            Arc::new(deps.queue().unwrap()),
            "tenant_a",
            "render",
            &dir.0,
        )
        .unwrap();
        let secrets = std::collections::BTreeMap::from([(
            "model-key".to_owned(),
            crate::deploy::SecretSource::File(PathBuf::from("/x")),
        )]);
        let e = c.with_secrets("render", secrets).err().expect("refused");
        assert!(
            e.contains("incarnation-root-pid") && e.contains("model-key"),
            "{e}"
        );
    }

    struct DrainRun {
        /// Controller time from the drain beginning to the forced finish.
        gap_ms: u64,
        forced: Vec<(String, Vec<String>)>,
        /// The replica's process was running at every pass between the drain and the forced finish.
        held_while_claimed: bool,
        stopped_after_forced: bool,
        running_after: usize,
    }

    const GRACE_SECS: u64 = 2;

    fn drain_with_a_live_claim(
        defeat: Option<melt_runtime::scheduler_controller::Defeat>,
    ) -> DrainRun {
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        let dir = tmp("melt-deploy-drain");
        let spec = scaled_spec(&dir.0, &format!("    scale: {{min: 0, max: 1, idle_after_secs: 1}}\n    drain_grace: {GRACE_SECS}\n"));
        stb.state.lock().unwrap().pending = 1;
        let stop = Arc::new(AtomicBool::new(false));
        let idle = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&stb.state),
            dbl.clone(),
            Arc::clone(&idle),
            Arc::clone(&stop),
        );

        struct Seen {
            drain_at: Option<u64>,
            forced_at: Option<u64>,
            forced: Vec<(String, Vec<String>)>,
            held: bool,
            stopped_after_forced: bool,
        }
        let seen = Mutex::new(Seen {
            drain_at: None,
            forced_at: None,
            forced: vec![],
            held: true,
            stopped_after_forced: false,
        });
        let observe = |_: &str, r: &TickReport, _: &[OrphanFinding]| {
            // The controller's time of this pass: the clock moves only after the pass is observed.
            let now = deps.clock.now_ms();
            let mut s = seen.lock().unwrap();
            if !r.ready.is_empty() {
                // The worker took a task and still holds it when it is judged idle: a live claim at drain time.
                let mut g = stb.state.lock().unwrap();
                g.pending = 0;
                g.claims = vec!["t9".into()];
                idle.store(true, Ordering::SeqCst);
            }
            if !r.draining.is_empty() {
                s.drain_at = Some(now);
            }
            if s.drain_at.is_some()
                && s.forced_at.is_none()
                && r.forced.is_empty()
                && dbl.running().is_empty()
            {
                s.held = false;
            }
            if !r.forced.is_empty() {
                s.forced_at = Some(now);
                s.forced.extend(r.forced.iter().cloned());
            }
            if !r.stopped.is_empty() && s.forced_at.is_some() {
                s.stopped_after_forced = true;
            }
            if !r.released.is_empty() {
                stop.store(true, Ordering::SeqCst);
            }
            drop(s);
            deps.clock.pass();
        };
        TEST_DEFEAT.with(|d| d.set(defeat));
        let deadline = Deadline::arm(&stop);
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast).unwrap();
        deadline.check("the drained replica to be released");
        TEST_DEFEAT.with(|d| d.set(None));
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let s = seen.into_inner().unwrap();
        DrainRun {
            gap_ms: s.forced_at.unwrap() - s.drain_at.unwrap(),
            forced: s.forced,
            held_while_claimed: s.held,
            stopped_after_forced: s.stopped_after_forced,
            running_after: dbl.running().len(),
        }
    }

    /// The grace assertion of the drain test: never forced before `drain_grace`, in the controller's own time.
    fn grace_held(r: &DrainRun) -> bool {
        r.gap_ms >= GRACE_SECS * 1000
    }

    #[test]
    fn a_drain_with_a_live_claim_is_not_forced_before_drain_grace_and_is_forced_after_it() {
        let r = drain_with_a_live_claim(None);
        assert!(
            grace_held(&r),
            "forced {} ms after the drain began, before drain_grace",
            r.gap_ms
        );
        assert!(
            r.held_while_claimed,
            "nothing is stopped under a live claim before the grace"
        );
        assert_eq!(r.forced.len(), 1);
        assert!(
            r.forced[0].0.starts_with("replica/shop/render/"),
            "{:?}",
            r.forced
        );
        assert_eq!(
            r.forced[0].1,
            vec!["t9".to_owned()],
            "the abandoned claims are the ones reported"
        );
        assert!(
            r.stopped_after_forced,
            "the replica is stopped only after the forced finish"
        );
        assert_eq!(r.running_after, 0, "the replica set is at min");
    }

    #[test]
    fn defeat_run_without_the_drain_grace_wait_a_live_claim_is_abandoned_early() {
        let r = drain_with_a_live_claim(Some(
            melt_runtime::scheduler_controller::Defeat::NoDrainGrace,
        ));
        assert_eq!(r.forced.len(), 1, "the claim is still abandoned");
        assert!(
            !grace_held(&r),
            "with the grace removed the forced drain came {} ms after the drain began, so the grace assertion fails",
            r.gap_ms
        );
    }

    // ---- melt deploy returns, and the scheduler is its own process (feature melt-deploy-scaled-returns) --------
    //
    // Evidence class: ADVISORY (fixture). `melt deploy` runs against `native_job_fixture::FixtureProvider` on a unix
    // socket, so the real wire client and the real `Deployer` reconcile the unscaled service. The scheduler process
    // runs its real loop over the stateful provider double and the stub queue API on real mutual-TLS QUIC. The
    // runbook steps run through the real engine, whose `MELT_CMD` re-executes this test binary as the `melt deploy`
    // process. No fastenv server ran.

    use melt_runtime::native_job_fixture::{serve, FixtureProvider};

    /// A served fixture provider, a stub queue API and its PKI, and a native spec with one unscaled service and one
    /// scaled service (`min` 2, `max` 3), written to `<dir>/spec.yaml`.
    struct Returns {
        dir: Dir,
        pki: Pki,
        stb: Stub,
        client_id: Option<Identity>,
        provider: FixtureProvider,
        spec_path: PathBuf,
        spec: crate::deploy::Spec,
    }

    impl Returns {
        fn new(tag: &str) -> Returns {
            let dir = tmp(&format!("msr-{tag}"));
            let d = dir.0.display().to_string();
            std::fs::create_dir_all(dir.0.join("melt")).unwrap();
            std::fs::create_dir_all(dir.0.join("lease")).unwrap();
            std::fs::write(dir.0.join("fastenv.token"), "job-token\n").unwrap();
            let provider = FixtureProvider::new();
            provider.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
            serve(&dir.0.join("fastenv.sock"), Arc::new(provider.clone())).unwrap();
            let pki = Pki::new();
            let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
            let stb = stub(&pki, &ctrl, &server_id);
            let p = pki.dir.0.display().to_string();
            let text = format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: scaled}}\nqueue_api: {{address: '{addr}', server_name: localhost, tenant: tenant_a, ca_file: {p}/ca.pem, cert_file: {p}/controller.pem, key_file: {p}/controller.key, worker_ca_file: {p}/ca.pem, worker_ca_key_file: {p}/ca.key}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: api\n    image: registry.example/app:1@sha256:{h}\n    entrypoint: [/app, serve]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    health: {{kind: http, port: 9100, path: /healthz}}\n  - name: render\n    image: acme/worker:1@sha256:{h}\n    entrypoint: [/worker]\n    profile: native-worker\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    scale: {{min: 2, max: 3}}\n    lease_volume: {{volume: render-lease, volume_dir: {d}/lease, path: /run/melt-lease}}\n",
                addr = stb.server.local_addr(),
                h = "a".repeat(64),
            );
            let spec_path = dir.0.join("spec.yaml");
            std::fs::write(&spec_path, &text).unwrap();
            let spec = crate::deploy::Spec::parse(&text).unwrap();
            Returns {
                dir,
                pki,
                stb,
                client_id: Some(ctrl),
                provider,
                spec_path,
                spec,
            }
        }
    }

    /// Write the stop request `melt deploy stop` writes, and do nothing else of what it does.
    fn ask_to_stop(spec: &crate::deploy::Spec) {
        let stop_file = crate::native_deploy::stop_request(spec);
        std::fs::create_dir_all(stop_file.parent().unwrap()).unwrap();
        std::fs::write(stop_file, "stop\n").unwrap();
    }

    /// Run `melt deploy <spec.yaml>` on a thread. `Some` with the exit code and output when it returned within
    /// `secs`, `None` when it did not.
    fn deploy_within(spec_path: &Path, secs: u64) -> Option<(i32, String)> {
        let args = vec![spec_path.display().to_string()];
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::deploy::cli(&args));
        });
        rx.recv_timeout(Duration::from_secs(secs))
            .ok()
            .map(|r| r.expect("melt deploy runs"))
    }

    #[test]
    fn melt_deploy_of_a_scaled_spec_returns_0_and_the_scheduler_process_keeps_replicas_at_target() {
        let mut r = Returns::new("deploy");
        let (code, out) = deploy_within(&r.spec_path, 120)
            .expect("melt deploy of a scaled spec returned within 120 s");
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains("render: scaled, its replicas are kept by the scheduler process `melt deploy scheduler <spec.yaml>`"),
            "{out}"
        );

        // A stop request from an earlier run is not this process's: the scheduler must still keep the replicas.
        ask_to_stop(&r.spec);
        std::thread::sleep(Duration::from_millis(50));

        let dbl = Dbl::default();
        let deps = test_deps(
            &dbl,
            r.stb.server.local_addr(),
            r.client_id.take().unwrap(),
            &r.pki,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&r.stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&stop),
        );
        let peak = AtomicU64::new(0);
        let ready = Mutex::new(BTreeSet::new());
        let at_target = AtomicU64::new(0);
        let passes = AtomicU64::new(0);
        let asked = AtomicBool::new(false);
        let observe = |_: &str, t: &TickReport, _: &[OrphanFinding]| {
            let running = dbl.running().len() as u64;
            peak.fetch_max(running, Ordering::SeqCst);
            ready.lock().unwrap().extend(t.ready.iter().cloned());
            if ready.lock().unwrap().len() >= 2 && running == 2 {
                at_target.fetch_add(1, Ordering::SeqCst);
            }
            let n = passes.fetch_add(1, Ordering::SeqCst);
            // Thirty passes at target, or a bound on the run, and `melt deploy stop` asks the process to stop.
            if (at_target.load(Ordering::SeqCst) >= 30 || n >= 5_000)
                && !asked.swap(true, Ordering::SeqCst)
            {
                ask_to_stop(&r.spec);
            }
            deps.clock.pass();
        };
        let run = begin_run(&r.spec).unwrap();
        let report = scheduler_with(&r.spec, run, &deps, &observe, fast).unwrap();
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        assert_eq!(report.code, 0, "{:?}", report.lines);
        assert!(
            report
                .lines
                .iter()
                .any(|l| l.starts_with("render: scheduler loop stopped after")),
            "{:?}",
            report.lines
        );
        assert!(
            at_target.load(Ordering::SeqCst) >= 30,
            "the scheduler kept min replicas through thirty passes: peak {}, ready {:?}",
            peak.load(Ordering::SeqCst),
            ready.lock().unwrap()
        );
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "no backlog, so never above min"
        );
        assert!(
            dbl.running().is_empty(),
            "the stop request ends the replicas: {:?}",
            dbl.running()
        );
    }

    /// `melt deploy` of the scaled spec, then its scheduler on a thread until two replicas run, then `then` on this
    /// thread while it still runs. Returns what `then` returned, the scheduler's report and the double.
    fn with_a_running_scheduler<T>(
        r: &mut Returns,
        defeat_keep_replicas: bool,
        tune_deps: impl FnOnce(&mut TestDeps),
        then: impl FnOnce(&crate::deploy::Spec) -> T,
    ) -> (T, crate::deploy::Report, Dbl) {
        let (code, out) =
            deploy_within(&r.spec_path, 120).expect("melt deploy of a scaled spec returned");
        assert_eq!(code, 0, "{out}");
        let dbl = Dbl::default();
        let mut deps = test_deps(
            &dbl,
            r.stb.server.local_addr(),
            r.client_id.take().unwrap(),
            &r.pki,
        );
        tune_deps(&mut deps);
        let done = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&r.stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&done),
        );
        let ready = Mutex::new(BTreeSet::new());
        let spec = &r.spec;
        let out = std::thread::scope(|s| {
            let process = s.spawn(|| {
                TEST_KEEP_REPLICAS.with(|d| d.set(defeat_keep_replicas));
                let observe = |_: &str, t: &TickReport, _: &[OrphanFinding]| {
                    ready.lock().unwrap().extend(t.ready.iter().cloned());
                    deps.clock.pass();
                };
                scheduler_with(spec, begin_run(spec)?, &deps, &observe, fast)
            });
            let until = std::time::Instant::now() + Duration::from_secs(60);
            while (ready.lock().unwrap().len() < 2 || dbl.running().len() < 2)
                && std::time::Instant::now() < until
                && !process.is_finished()
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            let at_target = dbl.running().len();
            let out = then(spec);
            // A `then` that asked for no stop must not leave the thread running.
            let stop_file = crate::native_deploy::stop_request(spec);
            std::fs::create_dir_all(stop_file.parent().unwrap()).unwrap();
            if !process.is_finished() {
                std::fs::write(&stop_file, "stop\n").unwrap();
            }
            let report = process.join().unwrap().unwrap();
            (out, report, at_target)
        });
        done.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let (out, report, at_target) = out;
        assert_eq!(
            at_target, 2,
            "two replicas ran before the stop: {:?}",
            report.lines
        );
        (out, report, dbl)
    }

    #[test]
    fn melt_deploy_stop_ends_the_replicas_through_the_scheduler_and_leaves_none_held() {
        let mut r = Returns::new("stop-replicas");
        let (stop, scheduler, dbl) = with_a_running_scheduler(
            &mut r,
            false,
            |_| {},
            |spec| crate::native_deploy::stop(spec).unwrap(),
        );
        assert_eq!(stop.code, 0, "{:?}", stop.lines);
        assert!(dbl.running().is_empty(), "{:?}", dbl.running());
        assert!(r.provider.live().is_empty(), "{:?}", r.provider.live());
        assert_eq!(scheduler.code, 0, "{:?}", scheduler.lines);
        assert!(
            scheduler
                .lines
                .iter()
                .any(|l| l == "render: every replica is stopped and released"),
            "{:?}",
            scheduler.lines
        );
        assert!(
            stop.lines
                .iter()
                .any(|l| l.starts_with("no process of the spec runs")),
            "{:?}",
            stop.lines
        );
    }

    #[test]
    fn defeat_a_scheduler_that_keeps_its_replicas_makes_the_stop_name_each_and_exit_1() {
        let mut r = Returns::new("stop-keep");
        let (stop, scheduler, dbl) = with_a_running_scheduler(
            &mut r,
            true,
            |_| {},
            |spec| crate::native_deploy::stop_with(spec, &Procs(false)).unwrap(),
        );
        assert_eq!(scheduler.code, 0, "{:?}", scheduler.lines);
        assert_eq!(dbl.running().len(), 2, "the defeat left the replicas");
        // This job token sees no replica service (the double is not the socket's provider), and the host shows a process
        // for each, so none is proven gone.
        assert_eq!(stop.code, 1, "{:?}", stop.lines);
        for seq in [1, 2] {
            let id = format!("could not stop: replica/scaled/render/{seq}: ");
            assert!(
                stop.lines
                    .iter()
                    .any(|l| l.starts_with(&id)
                        && l.contains(&format!("sees no service render-r{seq}"))),
                "{:?}",
                stop.lines
            );
        }
        // With no scheduler running and a replica the token does see, the stop ends it by its incarnation.
        for seq in [1, 2] {
            run_replica_at(&r.provider, &format!("render-r{seq}"));
        }
        assert_eq!(r.provider.live().len(), 2);
        let again = crate::native_deploy::stop_with(&r.spec, &Procs(false)).unwrap();
        assert_eq!(again.code, 0, "{:?}", again.lines);
        assert!(r.provider.live().is_empty(), "{:?}", r.provider.live());
        assert!(
            again
                .lines
                .iter()
                .any(|l| l.starts_with("replica/scaled/render/1: stopped ")),
            "{:?}",
            again.lines
        );
    }

    /// The host's process evidence, as a test names it: every incarnation's process is gone, or every one runs.
    struct Procs(bool);

    impl crate::native_deploy::ProcessProbe for Procs {
        fn incarnation_gone(&self, _: &str) -> Result<bool, String> {
            Ok(self.0)
        }
    }

    #[test]
    fn a_stop_releases_a_held_replica_whose_process_is_gone_and_whose_service_its_token_cannot_see()
    {
        let mut r = Returns::new("stop-dead-held");
        let (stop, scheduler, dbl) = with_a_running_scheduler(
            &mut r,
            true,
            |_| {},
            |spec| crate::native_deploy::stop_with(spec, &Procs(true)).unwrap(),
        );
        assert_eq!(scheduler.code, 0, "{:?}", scheduler.lines);
        assert_eq!(dbl.running().len(), 2, "the defeat left the replicas");
        assert_eq!(stop.code, 0, "{:?}", stop.lines);
        for seq in [1, 2] {
            let id = format!("replica/scaled/render/{seq}: already gone, ");
            assert!(
                stop.lines.iter().any(|l| l.starts_with(&id)),
                "{:?}",
                stop.lines
            );
        }
        assert!(
            !stop.lines.iter().any(|l| l.starts_with("could not stop:")),
            "{:?}",
            stop.lines
        );
        assert_eq!(held_replicas_of(&r.spec), 0, "{:?}", stop.lines);
        // A second stop finds nothing held and still exits 0.
        let again = crate::native_deploy::stop_with(&r.spec, &Procs(true)).unwrap();
        assert_eq!(again.code, 0, "{:?}", again.lines);
    }

    #[test]
    fn defeat_a_held_replica_whose_process_still_runs_is_still_refused_and_stays_held() {
        let mut r = Returns::new("stop-live-held");
        let (stop, _, _) = with_a_running_scheduler(
            &mut r,
            true,
            |_| {},
            |spec| crate::native_deploy::stop_with(spec, &Procs(false)).unwrap(),
        );
        assert_eq!(stop.code, 1, "{:?}", stop.lines);
        for seq in [1, 2] {
            let id = format!("could not stop: replica/scaled/render/{seq}: ");
            assert!(
                stop.lines.iter().any(|l| l.starts_with(&id)
                    && l.contains("not proven stopped")
                    && l.contains("still runs on this host")),
                "{:?}",
                stop.lines
            );
        }
        assert_eq!(held_replicas_of(&r.spec), 2, "{:?}", stop.lines);
    }

    #[test]
    fn the_host_probe_reads_every_process_cgroup_and_never_calls_an_unreadable_host_gone() {
        use crate::native_deploy::{ProcCgroups, ProcessProbe};
        let dir = tmp("procs");
        let proc = dir.0.join("proc");
        let put = |pid: &str, cgroup: &str| {
            std::fs::create_dir_all(proc.join(pid)).unwrap();
            std::fs::write(proc.join(pid).join("cgroup"), cgroup).unwrap();
        };
        let selfs = |status: &str, mounts: &str| {
            std::fs::create_dir_all(proc.join("self")).unwrap();
            std::fs::write(proc.join("self/status"), status).unwrap();
            std::fs::write(proc.join("self/mountinfo"), mounts).unwrap();
        };
        let plain = "30 22 0:25 / /proc rw,relatime - proc proc rw\n";
        let probe = ProcCgroups::at(&proc);
        // No process is listed: nothing is proven.
        selfs("Name:\tx\nNSpid:\t77\n", plain);
        assert!(probe.incarnation_gone("abc").is_err());
        put("1", "0::/init.scope\n");
        put("2", "0::/user.slice/user-1000.slice/inc-other\n");
        assert_eq!(probe.incarnation_gone("abc"), Ok(true));
        put("3", "0::/user.slice/user-1000.slice/inc-abc\n");
        assert_eq!(probe.incarnation_gone("abc"), Ok(false));
        // A process in a cgroup below the incarnation's still belongs to it.
        std::fs::remove_dir_all(proc.join("3")).unwrap();
        put("4", "0::/user.slice/inc-abc/child/leaf\n");
        assert_eq!(probe.incarnation_gone("abc"), Ok(false));
        std::fs::remove_dir_all(proc.join("4")).unwrap();
        // An incarnation whose id only begins with the name is another one.
        put("5", "0::/user.slice/inc-abcd\n");
        assert_eq!(probe.incarnation_gone("abc"), Ok(true));
        // A proc mount that hides other users' processes proves nothing, in either spelling.
        for opt in [
            "hidepid=2",
            "hidepid=invisible",
            "hidepid=1",
            "hidepid=noaccess",
        ] {
            selfs(
                "NSpid:\t77\n",
                &format!("30 22 0:25 / /proc rw,relatime shared:1 - proc proc rw,{opt}\n"),
            );
            assert!(probe.incarnation_gone("abc").is_err(), "{opt}");
        }
        selfs(
            "NSpid:\t77\n",
            "30 22 0:25 / /proc rw - proc proc rw,hidepid=0\n",
        );
        assert_eq!(probe.incarnation_gone("abc"), Ok(true));
        // A scan from a nested pid namespace sees only part of the host.
        selfs("NSpid:\t77\t1\n", plain);
        assert!(probe.incarnation_gone("abc").is_err());
        // A host that cannot show its mount table or its own status is never read as gone.
        std::fs::remove_file(proc.join("self/mountinfo")).unwrap();
        selfs_status_only(&proc);
        assert!(probe.incarnation_gone("abc").is_err());
    }

    fn selfs_status_only(proc: &Path) {
        std::fs::write(proc.join("self/status"), "NSpid:\t77\n").unwrap();
        let _ = std::fs::remove_file(proc.join("self/mountinfo"));
    }

    /// A running process under `name` at the socket's provider.
    fn run_replica_at(provider: &FixtureProvider, name: &str) {
        let submit = |n: u32, incarnation: Option<IncarnationId>, body: Mutation| {
            let seq: u32 = name.bytes().map(u32::from).sum();
            let op = provider
                .submit(&Envelope {
                    protocol: PROTOCOL_VERSION,
                    session: SessionId::parse("00000000-0000-4000-8000-000000000001").unwrap(),
                    request: RequestId::parse(&format!("00000000-0000-4000-8000-{seq:08x}{n:04x}"))
                        .unwrap(),
                    scope: Scope {
                        deployment_id: DeploymentId::parse("scaled").unwrap(),
                        service_id: ServiceId::parse(name).unwrap(),
                    },
                    expected_generation: None,
                    incarnation,
                    body,
                })
                .unwrap();
            match op.state {
                OperationState::Succeeded { result } => result,
                other => panic!("{name}: {other:?}"),
            }
        };
        let spec: ServiceSpec =
            serde_json::from_value(provider.spec_json("api").expect("the api was created"))
                .unwrap();
        let spec = ServiceSpec {
            command: vec!["/worker".into()],
            volumes: Vec::new(),
            ..spec
        };
        submit(1, None, Mutation::Create { spec });
        let inc = submit(2, None, Mutation::Prepare)["incarnation"]
            .as_str()
            .and_then(|i| IncarnationId::parse(i).ok())
            .expect("prepared");
        submit(3, Some(inc), Mutation::Activate);
    }

    #[test]
    fn a_refused_replica_stop_makes_the_scheduler_exit_1_naming_it() {
        let mut r = Returns::new("stop-refused");
        let ((), scheduler, dbl) = with_a_running_scheduler(
            &mut r,
            false,
            |deps| {
                deps.refuse_stop = true;
                deps.stop_bound = Some(Duration::from_secs(5));
            },
            ask_to_stop,
        );
        assert_eq!(scheduler.code, 1, "{:?}", scheduler.lines);
        let out = scheduler.lines.join("\n");
        assert_eq!(
            dbl.running().len(),
            2,
            "the refusal left the replicas: {out}"
        );
        for (_, incarnation) in dbl.running() {
            assert!(
                out.contains(&format!("stop of {incarnation} for replica/scaled/render/")),
                "{out}"
            );
        }
        assert!(out.contains("provider-keeps-the-replica"), "{out}");
    }

    /// A scheduler that left its replicas at a stop (the defeat hook), then the replicas die: the scheduler's record
    /// still holds them. Then `melt deploy scheduler` starts with a stop request already pending. `held_at_the_end` is
    /// what the record holds when it exits, and the report is the second run's.
    fn a_second_scheduler_with_a_pending_stop_over_dead_replicas(
        tag: &str,
        end: fn(&Dbl, &IncarnationId),
    ) -> (crate::deploy::Report, usize, Dbl) {
        let mut r = Returns::new(tag);
        let (code, out) = deploy_within(&r.spec_path, 120).expect("melt deploy returned");
        assert_eq!(code, 0, "{out}");
        let dbl = Dbl::default();
        let deps = test_deps(
            &dbl,
            r.stb.server.local_addr(),
            r.client_id.take().unwrap(),
            &r.pki,
        );
        let done = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&r.stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&done),
        );
        let ready = Mutex::new(BTreeSet::new());
        let spec = &r.spec;
        let observe = |_: &str, t: &TickReport, _: &[OrphanFinding]| {
            ready.lock().unwrap().extend(t.ready.iter().cloned());
            deps.clock.pass();
        };
        // The first run starts two replicas and leaves them at the stop request.
        std::thread::scope(|s| {
            let first = s.spawn(|| {
                TEST_KEEP_REPLICAS.with(|d| d.set(true));
                scheduler_with(spec, begin_run(spec)?, &deps, &observe, fast)
            });
            let until = std::time::Instant::now() + Duration::from_secs(120);
            while (ready.lock().unwrap().len() < 2 || dbl.running().len() < 2)
                && std::time::Instant::now() < until
                && !first.is_finished()
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            let at_target = dbl.running().len();
            // The request is written before any assertion, so a failure never leaves the scheduler running.
            ask_to_stop(spec);
            let report = first.join().unwrap().unwrap();
            assert_eq!(at_target, 2, "{:?}", report.lines);
            assert_eq!(report.code, 0, "{:?}", report.lines);
        });
        let running = dbl.running();
        assert_eq!(running.len(), 2, "the first run left its replicas");
        for (_, inc) in &running {
            end(&dbl, inc);
        }
        // The second run is begun, and then the request is written: a pending request of this run.
        let run = begin_run(spec).unwrap();
        // The file's modification time is read from a coarser clock than the run's start, so a request written in
        // the same instant could read as older than the run.
        std::thread::sleep(Duration::from_millis(50));
        ask_to_stop(spec);
        let report = std::thread::scope(|s| {
            let second = s.spawn(|| {
                TEST_KEEP_REPLICAS.with(|d| d.set(false));
                scheduler_with(spec, run, &deps, &observe, fast)
            });
            second.join().unwrap().unwrap()
        });
        done.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let held = held_replicas_of(spec);
        (report, held, dbl)
    }

    /// How many replicas the scheduler's record of `spec` holds.
    fn held_replicas_of(spec: &crate::deploy::Spec) -> usize {
        let configs = crate::native_deploy::wire_configs(spec).unwrap();
        let c = &configs[0];
        let seen = Arc::new(SeenIncarnations::open(&c.state_dir.join("seen-held.json")).unwrap());
        let dbl = Dbl::default();
        let record = Arc::new(ProviderRecord {
            backend: Arc::new(dbl),
            seen,
        });
        let authority = open_authority(c, record, Arc::new(fastenv::journal::SystemClock)).unwrap();
        authority
            .replicas_of(&c.principal, &DeploymentId::parse(&c.deployment).unwrap())
            .len()
    }

    #[test]
    fn a_scheduler_started_with_a_pending_stop_releases_every_held_replica_whose_process_is_gone() {
        let (report, held, dbl) = a_second_scheduler_with_a_pending_stop_over_dead_replicas(
            "stop-pending-dead",
            Dbl::crash,
        );
        assert_eq!(report.code, 0, "{:?}", report.lines);
        assert_eq!(held, 0, "no replica is held: {:?}", report.lines);
        assert!(dbl.running().is_empty(), "{:?}", dbl.running());
        assert!(
            report
                .lines
                .iter()
                .any(|l| l == "render: every replica is stopped and released"),
            "{:?}",
            report.lines
        );
    }

    /// The `scheduler.left` record of `spec`.
    fn scheduler_left_of(spec: &crate::deploy::Spec) -> PathBuf {
        crate::native_deploy::stop_request(spec).with_file_name(SCHEDULER_LEFT)
    }

    #[test]
    fn a_scheduler_that_cannot_stop_a_replica_records_it_and_the_stop_names_the_reason() {
        let mut r = Returns::new("stop-left-reason");
        let (stop, scheduler, dbl) = with_a_running_scheduler(
            &mut r,
            false,
            |deps| {
                deps.refuse_stop = true;
                deps.stop_bound = Some(Duration::from_secs(5));
            },
            |spec| crate::native_deploy::stop_with(spec, &Procs(false)).unwrap(),
        );
        assert_eq!(scheduler.code, 1, "{:?}", scheduler.lines);
        let running = dbl.running();
        assert_eq!(running.len(), 2, "the refusal left the replicas");
        // The stop names the provider's answer and the operator verb that ends the incarnation, for each replica.
        assert_eq!(stop.code, 1, "{:?}", stop.lines);
        for seq in [1, 2] {
            let id = format!("could not stop: replica/scaled/render/{seq}: ");
            assert!(
                stop.lines.iter().any(|s| s.starts_with(&id)
                    && s.contains("still runs on this host")
                    && s.contains("provider-keeps-the-replica")),
                "{:?}",
                stop.lines
            );
        }
        for (_, inc) in &running {
            assert!(
                stop.lines
                    .iter()
                    .any(|s| s.starts_with("could not stop: replica/scaled/render/")
                        && s.contains(&format!("fastenv stop-incarnation {inc}"))),
                "{:?}",
                stop.lines
            );
        }
        // The scheduler recorded each replica it left, its incarnation and the provider's answer.
        let left = read_scheduler_left(&scheduler_left_of(&r.spec)).unwrap();
        assert_eq!(left.len(), 2, "{left:?}");
        for seq in [1, 2] {
            let id = format!("replica/scaled/render/{seq}");
            let l = left
                .iter()
                .find(|l| l.id == id)
                .unwrap_or_else(|| panic!("{id}: {left:?}"));
            assert!(
                running.iter().any(|(_, i)| i.to_string() == l.incarnation),
                "{l:?} {running:?}"
            );
            assert!(l.reason.contains("provider-keeps-the-replica"), "{l:?}");
        }
        assert_eq!(held_replicas_of(&r.spec), 2, "no live replica is released");
        // Once the incarnations are ended outside melt, as `fastenv stop-incarnation` does, the next stop releases
        // each as already gone and exits 0.
        for (_, inc) in &running {
            dbl.crash(inc);
        }
        let again = crate::native_deploy::stop_with(&r.spec, &Procs(true)).unwrap();
        assert_eq!(again.code, 0, "{:?}", again.lines);
        for seq in [1, 2] {
            let id = format!("replica/scaled/render/{seq}: already gone, ");
            assert!(
                again.lines.iter().any(|l| l.starts_with(&id)),
                "{:?}",
                again.lines
            );
        }
        assert_eq!(held_replicas_of(&r.spec), 0, "{:?}", again.lines);
        assert!(
            !scheduler_left_of(&r.spec).exists(),
            "a released replica leaves the record"
        );
    }

    #[test]
    fn a_scheduler_run_after_a_stop_that_left_a_live_replica_ends_it_on_the_next_stop() {
        let mut r = Returns::new("stop-left-rerun");
        let (code, out) = deploy_within(&r.spec_path, 120).expect("melt deploy returned");
        assert_eq!(code, 0, "{out}");
        let dbl = Dbl::default();
        let mut deps = test_deps(
            &dbl,
            r.stb.server.local_addr(),
            r.client_id.take().unwrap(),
            &r.pki,
        );
        deps.refuse_stop = true;
        deps.stop_bound = Some(Duration::from_secs(5));
        let done = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&r.stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&done),
        );
        let spec = &r.spec;
        // The first run cannot stop its replicas, so the stop that asks it exits 1.
        let (first, stop) = {
            let ready = Mutex::new(BTreeSet::new());
            let deps = &deps;
            let observe = |_: &str, t: &TickReport, _: &[OrphanFinding]| {
                ready.lock().unwrap().extend(t.ready.iter().cloned());
                deps.clock.pass();
            };
            std::thread::scope(|s| {
                let first =
                    s.spawn(|| scheduler_with(spec, begin_run(spec)?, deps, &observe, fast));
                let until = std::time::Instant::now() + Duration::from_secs(120);
                while (ready.lock().unwrap().len() < 2 || dbl.running().len() < 2)
                    && std::time::Instant::now() < until
                    && !first.is_finished()
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let stop = crate::native_deploy::stop_with(spec, &Procs(false)).unwrap();
                (first.join().unwrap().unwrap(), stop)
            })
        };
        assert_eq!(first.code, 1, "{:?}", first.lines);
        assert_eq!(stop.code, 1, "{:?}", stop.lines);
        assert_eq!(dbl.running().len(), 2, "{:?}", stop.lines);
        assert_eq!(held_replicas_of(spec), 2, "{:?}", stop.lines);
        assert!(scheduler_left_of(spec).exists());
        // The second run, whose stops the provider carries out, adopts the live replicas. The next stop ends them.
        deps.refuse_stop = false;
        let (second, again) = {
            let passes = AtomicUsize::new(0);
            let deps = &deps;
            let observe = |_: &str, _: &TickReport, _: &[OrphanFinding]| {
                passes.fetch_add(1, Ordering::SeqCst);
                deps.clock.pass();
            };
            std::thread::scope(|s| {
                let second = s.spawn(|| {
                    TEST_KEEP_REPLICAS.with(|d| d.set(false));
                    scheduler_with(spec, begin_run(spec)?, deps, &observe, fast)
                });
                let until = std::time::Instant::now() + Duration::from_secs(60);
                while passes.load(Ordering::SeqCst) < 3
                    && std::time::Instant::now() < until
                    && !second.is_finished()
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let again = crate::native_deploy::stop_with(spec, &Procs(false)).unwrap();
                (second.join().unwrap().unwrap(), again)
            })
        };
        done.store(true, Ordering::SeqCst);
        w.join().unwrap();
        assert_eq!(again.code, 0, "{:?} {:?}", again.lines, second.lines);
        assert_eq!(second.code, 0, "{:?}", second.lines);
        assert!(dbl.running().is_empty(), "{:?}", dbl.running());
        assert_eq!(held_replicas_of(spec), 0, "{:?}", again.lines);
        assert!(
            !scheduler_left_of(spec).exists(),
            "a scheduler that left nothing removes the record"
        );
    }

    #[test]
    fn melt_deploy_scheduler_refuses_a_spec_with_no_scaled_service_and_a_legacy_spec() {
        let r = Returns::new("refuse");
        let mut plain = r.spec.clone();
        plain.services.retain(|w| w.native.scale.is_none());
        let out = scheduler(&plain).unwrap();
        assert_eq!(out.code, 2, "{:?}", out.lines);
        assert!(
            out.lines[0].contains("no service that sets scale"),
            "{:?}",
            out.lines
        );
        let mut legacy = plain;
        legacy.provider = None;
        let out = scheduler(&legacy).unwrap();
        assert_eq!(out.code, 2, "{:?}", out.lines);
        assert!(out.lines[0].contains("native provider"), "{:?}", out.lines);
    }

    // ---- the scheduler outlives its token (feature fastenv-run-enrolled-renews-its-token) ----------------------
    //
    // Evidence class: ADVISORY (fixture). The scheduler is its own process, held and enrolled by the real
    // `run_enrolled` over fastenv's real operator socket, and wired by `production_deps` as `melt deploy scheduler`
    // is. Every line it sends passes the real socket grant gate (token, expiry, process binding, grant) before the
    // provider double answers it. The queue API is the stub. No fastenv server runs a job.

    const SCHEDULER_CHILD: &str = "MELT_SCHEDULER_CHILD_SPEC";
    /// When set, the file the child writes its report lines to.
    const SCHEDULER_CHILD_REPORT: &str = "MELT_SCHEDULER_CHILD_REPORT";
    /// When set, the milliseconds the child idles before it starts, as a loaded host makes its start slow.
    const SCHEDULER_CHILD_DELAY_MS: &str = "MELT_SCHEDULER_CHILD_DELAY_MS";
    /// How long a test waits for an event it means, such as the first replicas running. It is a failure bound only: a
    /// loaded host starts a process in seconds, and a test that waited for less than that tested the host. The slow part
    /// is the disk. The scheduler syncs its state files one after the other, about 35 times until two replicas run and
    /// about 28 times to replace one. On 23 December 2026 one sync took up to 1.2 seconds at a load near 20, so 60
    /// seconds for the first and 20 for the second timed the disk.
    const EVENT_BOUND: Duration = Duration::from_secs(180);
    /// The renewal interval the lapsed-token run gives the scheduler: the default of a scale block.
    const LAPSED_RENEW_MS: u64 = 5_000;
    /// The lifetime of each token a renewing run is given. The renewer asks for the next token when two thirds of it
    /// has passed, so a third of it is the margin a loaded host may eat before the old token lapses. At 6 seconds that
    /// margin was 2: in a full melt-cli run pinned to 4 CPUs the token lapsed and the scheduler exited 1, and with one
    /// starved CPU a renewal the operator issued on time reached the token file 9.1 seconds later (feature
    /// `melt-tests-hold-under-host-load`). At 30 seconds the margin is 10.
    const RENEW_TTL_SECS: u64 = 30;
    /// The lifetime of each token of the run that stores its tokens in CCSD. `run-enrolled` gives up on a store CCSD has
    /// not answered in 10 seconds, though CCSD still finishes it, and asks again two thirds of a lifetime later. At 30
    /// seconds that is the moment the stored token lapses, and the scheduler exits 1. At 45 it is 5 seconds before.
    const CCSD_RENEW_TTL_SECS: u64 = 45;
    /// The lifetime of the one token a run without renewal is given. The replicas must start under it, after a start
    /// that the slow-start defeat run delays by 8 seconds. At 20 seconds a full melt-cli run pinned to 4 CPUs started
    /// no replica before it lapsed (feature `melt-tests-hold-under-host-load`).
    const NO_RENEW_TTL_SECS: u64 = 40;

    /// Runs only when `run_enrolled` re-executes this binary with the spec to run: it is the `melt deploy scheduler`
    /// process, with the reconcile timings the other tests use. In an ordinary run it returns at once.
    #[test]
    fn child_scheduler() {
        let Ok(path) = std::env::var(SCHEDULER_CHILD) else {
            return;
        };
        let spec = crate::deploy::Spec::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
        let report = std::env::var_os(SCHEDULER_CHILD_REPORT);
        // A start made slow, as a loaded host makes it: the child idles before it starts its first pass.
        if let Some(ms) = std::env::var(SCHEDULER_CHILD_DELAY_MS)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            std::thread::sleep(Duration::from_millis(ms));
        }
        if report.is_some() {
            // A token run that does not end by itself ends here, so a failure never waits out the stop bound.
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_secs(60));
                std::process::exit(3);
            });
        }
        let tune = |c: &mut WireConfig| {
            fast(c);
            if report.is_some() {
                c.scale.renew_every_ms = LAPSED_RENEW_MS;
                // Longer than the run, so a drain under a live claim is still waiting when the token ends.
                c.scale.drain_grace_ms = 60_000;
            }
        };
        let run = QueueKeys::take(queue_api(&spec).unwrap())
            .and_then(|keys| production_deps(&spec, keys))
            .and_then(|deps| scheduler_with(&spec, begin_run(&spec)?, &deps, &|_, _, _| {}, tune));
        let code = match run {
            Ok(r) => {
                if let Some(path) = &report {
                    std::fs::write(path, r.lines.join("\n")).unwrap();
                }
                // A scheduler that ended with an error says why on the test's standard error, so a failure on a
                // loaded host can be read from the log. A run with a report path says it there.
                if r.code != 0 && report.is_none() {
                    eprintln!("child_scheduler exited {}: {}", r.code, r.lines.join(" | "));
                }
                r.code
            }
            Err(e) => {
                println!("{e}");
                1
            }
        };
        std::process::exit(code);
    }

    /// The operator's record of the scheduler principal: the replicas' lifecycle and nothing wider than the spec.
    fn scheduler_record() -> fastenv::watcher_token::Record {
        let replicas: Vec<String> = std::iter::once("render".to_owned())
            .chain((1..=32).map(|n| format!("render-r{n}")))
            .collect();
        let text = json!({
            "state_dir": "/unused",
            "controllers": {"scheduler": {
                "ops": ["capabilities", "create", "prepare", "activate", "stop", "remove", "status", "operation"],
                "deployments": ["scaled"], "services": replicas,
                "images": [format!("sha256:{}", "a".repeat(64))], "profiles": ["native-worker"],
                "mounts": ["render-lease"], "tiers": ["grant"],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
            }},
        })
        .to_string();
        let cfg = fastenv::wire_serve::OperatorConfig::parse(&text).expect("the record parses");
        fastenv::watcher_token::Record {
            controllers: cfg.controller_grants(),
            ..Default::default()
        }
    }

    /// A scaled spec whose provider double answers only through the real socket grant gate, and the real operator
    /// socket that enrolls the scheduler principal. Returns the spec's fixture, the double and the operator socket.
    fn behind_the_grant_gate(
        tag: &str,
    ) -> (Returns, Dbl, PathBuf, Arc<fastenv::socket_grant::Authority>) {
        behind_the_grant_gate_seeing(tag, Arc::default())
    }

    /// [`behind_the_grant_gate`], keeping every token a line presents in `seen`.
    fn behind_the_grant_gate_seeing(
        tag: &str,
        seen: Arc<Mutex<std::collections::BTreeSet<String>>>,
    ) -> (Returns, Dbl, PathBuf, Arc<fastenv::socket_grant::Authority>) {
        use fastenv::socket_grant::{Admit, StreamPeer};
        use fastenv::watcher_token;
        use fastenv::wire_server::{self, fixture};
        use melt_runtime::native_job_fixture::{serve_checked, LineCheck};

        let r = Returns::new(tag);
        let d = r.dir.0.clone();
        let dbl = Dbl::default();
        dbl.register_volume("render-lease", &d.join("lease"));

        let host = fixture::Host::new(&d.join("host")).unwrap();
        let mut cfg = wire_server::Config::new(
            d.join("state"),
            &fastenv::launcher::barrier::host_boot_id().unwrap(),
            host.cgroup_root().to_path_buf(),
            &host.reported_root(),
        );
        cfg.profiles = vec!["native-worker".into()];
        let server = wire_server::Server::open(
            cfg,
            Arc::new(fastenv::launcher::barrier::conformance::PlainHold {
                dir: d.join("host"),
                defeat: None,
            }),
            Box::new(host.probe()),
        )
        .unwrap();
        let v1 = fastenv::service::bind(&d.join("v1.sock")).unwrap();
        let serving = Arc::clone(&server);
        std::thread::spawn(move || {
            let _ = serving.serve(v1);
        });
        let operator = d.join("op").join("operator.sock");
        let listener = watcher_token::bind(&operator).unwrap();
        let serving = Arc::clone(&server);
        std::thread::spawn(move || {
            let _ = watcher_token::serve_record(listener, serving, scheduler_record());
        });
        // The provider double behind the real gate, on the socket the spec names.
        let authority = Arc::clone(server.authority());
        let operators = Arc::clone(&authority);
        serve_checked(&d.join("fastenv.sock"), Arc::new(dbl.clone()), move |s| {
            let peer = StreamPeer::of(s).expect("the peer is pinned");
            let mut conn = authority.connect(Box::new(peer), None);
            let seen = Arc::clone(&seen);
            let check: LineCheck = Box::new(move |line| {
                let token = serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|v| v["token"].as_str().map(str::to_owned));
                seen.lock().unwrap().extend(token);
                match conn.admit(line) {
                    Admit::Reply(v) => Some(v.to_string()),
                    Admit::Admitted(_) => None,
                }
            });
            check
        })
        .unwrap();

        (r, dbl, operator, operators)
    }

    /// Run the scheduler process under a token file, crash one replica 9 seconds after the first token expires, and
    /// say whether a new replica started within `within` of that. With `renew` the token lives [`RENEW_TTL_SECS`] and is
    /// renewed. Without it the token lives [`NO_RENEW_TTL_SECS`], so a start that a loaded host slows by many seconds
    /// still finds the token valid, and the scheduler ends itself when it lapses.
    fn replica_started_after_15s(
        tag: &str,
        renew: bool,
        within: Duration,
        start_delay_ms: u64,
    ) -> bool {
        use fastenv::watcher_token::{self, TokenDestination};

        let (r, dbl, operator, _) = behind_the_grant_gate(tag);
        let token_file = r.dir.0.join("fastenv.token");
        // The token `Returns` wrote is not the scheduler's.
        std::fs::remove_file(&token_file).unwrap();
        let mut argv = scheduler_argv(&r);
        // After `env`, so the child idles before it starts, as a loaded host makes it.
        argv.insert(1, format!("{SCHEDULER_CHILD_DELAY_MS}={start_delay_ms}"));
        replaced_after_15s(&r, &dbl, renew, within, &|| true, move |first_expiry| {
            let announce = |t: &watcher_token::IssuedToken| {
                first_expiry.store(t.expires_ms, Ordering::SeqCst);
            };
            let to = TokenDestination::File(&token_file);
            let principal = "scheduler";
            if renew {
                watcher_token::run_enrolled_renewing(
                    &operator,
                    principal,
                    Some(RENEW_TTL_SECS),
                    &to,
                    &argv,
                    announce,
                    &mut print_renewal,
                )
            } else {
                watcher_token::run_enrolled(
                    &operator,
                    principal,
                    Some(NO_RENEW_TTL_SECS),
                    &to,
                    &argv,
                    announce,
                )
            }
        })
    }

    /// Print each renewal and its time to the test's output, so a token that lapsed under load shows whether its
    /// renewal failed or came late.
    fn print_renewal(r: Result<&fastenv::watcher_token::IssuedToken, &str>) {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        eprintln!("{at}: renewal {:?}", r.map(|t| t.expires_ms));
    }

    /// This test binary as the `melt deploy scheduler` process of `r`'s spec ([`child_scheduler`]).
    fn scheduler_argv(r: &Returns) -> Vec<String> {
        vec![
            "env".into(),
            format!("{SCHEDULER_CHILD}={}", r.spec_path.display()),
            std::env::current_exe().unwrap().display().to_string(),
            "--exact".into(),
            child_name("child_scheduler"),
            "--nocapture".into(),
        ]
    }

    /// Run the scheduler `run` starts, crash one of its replicas 9 seconds after its first token expires, say whether a
    /// new replica started within `within` of that, and stop it. It exits 0 on request when `renew`, and 1 by itself
    /// when not. Once a new replica started, the stop waits for `then` too. `run` gets the cell that holds the expiry of
    /// the first token, in ms since the epoch, which it stores when the token is issued. The clock is the token's own: a
    /// slow start moves nothing but the first wait, which is for the replicas running and not for a number of seconds.
    fn replaced_after_15s(
        r: &Returns,
        dbl: &Dbl,
        renew: bool,
        within: Duration,
        then: &dyn Fn() -> bool,
        run: impl FnOnce(Arc<AtomicU64>) -> Result<i32, String> + Send + 'static,
    ) -> bool {
        use std::time::Instant;

        let done = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&r.stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&done),
        );
        let first_expiry = Arc::new(AtomicU64::new(0));
        let process = std::thread::spawn({
            let first_expiry = Arc::clone(&first_expiry);
            move || run(first_expiry)
        });
        let wait = |limit: Duration, what: &dyn Fn() -> bool| {
            let until = Instant::now() + limit;
            while !what() && Instant::now() < until && !process.is_finished() {
                std::thread::sleep(Duration::from_millis(20));
            }
            what()
        };
        // The first replicas start under the first token.
        let at_min = wait(EVENT_BOUND, &|| dbl.running().len() == 2);
        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        };
        let crash_at = first_expiry.load(Ordering::SeqCst) + 9_000;
        std::thread::sleep(Duration::from_millis(crash_at.saturating_sub(now_ms())));
        let before = dbl.running();
        if let Some((_, inc)) = before.first() {
            dbl.crash(inc);
        }
        let replaced = wait(within, &|| {
            dbl.running()
                .iter()
                .any(|(_, inc)| before.iter().all(|(_, b)| b != inc))
        });
        if replaced {
            wait(EVENT_BOUND, then);
        }
        // Stop the process before any assertion, so no failure leaves it running.
        let stop_file = crate::native_deploy::stop_request(&r.spec);
        std::fs::create_dir_all(stop_file.parent().unwrap()).unwrap();
        std::fs::write(&stop_file, "stop\n").unwrap();
        let code = process.join().unwrap();
        done.store(true, Ordering::SeqCst);
        w.join().unwrap();
        assert!(at_min, "no replica started under the first token: {code:?}");
        assert_eq!(before.len(), 2, "both replicas ran until the crash");
        // Without renewal the scheduler ends itself when its token lapses. With it, it runs until asked to stop.
        assert_eq!(code, Ok(if renew { 0 } else { 1 }));
        replaced
    }

    /// How a scheduler's token ends in [`token_over`].
    #[derive(Clone, Copy, PartialEq)]
    enum Over {
        Expires,
        Revoked,
        Unenrolled,
        /// Revoked while a pass waits on a queue API that does not answer for [`STALL`].
        RevokedMidPass,
    }

    const STALL: Duration = Duration::from_secs(20);

    /// Run the scheduler process with no renewal and a renewal interval of [`LAPSED_RENEW_MS`], end its token as `over`
    /// says, and assert that it exits 1 within that interval naming `reason`. With `stopping`, each replica holds a
    /// live claim and `melt deploy stop`'s request is written first, so the token ends while the replicas drain.
    fn token_over(tag: &str, over: Over, stopping: bool, reason: &str) {
        use fastenv::watcher_token;
        use std::time::{SystemTime, UNIX_EPOCH};

        let now_ms = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        };
        let (r, dbl, operator, authority) = behind_the_grant_gate(tag);
        let d = r.dir.0.clone();
        if stopping {
            r.stb.state.lock().unwrap().claims = vec!["t1".into()];
        }
        let done = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&r.stb.state),
            dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&done),
        );
        let report = d.join("report.txt");
        // The child's own output goes to a file: an abandoned pass ends the process before it writes a report.
        let printed = d.join("printed.txt");
        let argv: Vec<String> = vec![
            "sh".into(),
            "-c".into(),
            "out=$1; shift; exec \"$@\" >\"$out\" 2>&1".into(),
            "sh".into(),
            printed.display().to_string(),
            "env".into(),
            format!("{SCHEDULER_CHILD}={}", r.spec_path.display()),
            format!("{SCHEDULER_CHILD_REPORT}={}", report.display()),
            std::env::current_exe().unwrap().display().to_string(),
            "--exact".into(),
            child_name("child_scheduler"),
            "--nocapture".into(),
        ];
        let token_file = d.join("fastenv.token");
        std::fs::remove_file(&token_file).unwrap();
        // An expiring token lives long enough that a start a loaded host slows by many seconds still finds it valid.
        let ttl = if over == Over::Expires { 20 } else { 600 };
        let (tx, rx) = std::sync::mpsc::channel();
        let process = std::thread::spawn(move || {
            watcher_token::run_enrolled(
                &operator,
                "scheduler",
                Some(ttl),
                &watcher_token::TokenDestination::File(&token_file),
                &argv,
                |t| {
                    let _ = tx.send((t.token_id.clone(), t.expires_ms));
                },
            )
        });
        let (token_id, expires_ms) = rx.recv_timeout(EVENT_BOUND).expect("a token");
        let wait = |limit: Duration, what: &dyn Fn() -> bool| {
            let until = std::time::Instant::now() + limit;
            while !what() && std::time::Instant::now() < until && !process.is_finished() {
                std::thread::sleep(Duration::from_millis(20));
            }
            what()
        };
        let at_min = wait(EVENT_BOUND, &|| dbl.running().len() == 2);
        let mut draining = true;
        if stopping {
            ask_to_stop(&r.spec);
            draining = wait(EVENT_BOUND, &|| {
                let g = r.stb.state.lock().unwrap();
                g.calls.iter().any(|(op, _)| op == "worker.drain")
            });
        }
        if over == Over::RevokedMidPass {
            r.stb.state.lock().unwrap().stall = Some(STALL);
            std::thread::sleep(Duration::from_secs(1));
        }
        let over_at = match over {
            Over::Expires => expires_ms,
            Over::Revoked | Over::RevokedMidPass => {
                let at = now_ms();
                authority.revoke(&token_id, "test").expect("revoked");
                at
            }
            Over::Unenrolled => {
                let at = now_ms();
                authority.unenroll("scheduler");
                at
            }
        };
        // A scheduler that does not end by itself is asked to stop, so a failure leaves no process.
        // It ends within a renewal interval of the token's end, so this bound is only for a failure to. An expiring
        // token's bound runs from its expiry, so a slow start does not use it up.
        let bound = Duration::from_secs(30)
            + match over {
                Over::Expires => Duration::from_millis(expires_ms.saturating_sub(now_ms())),
                _ => Duration::ZERO,
            };
        let ended = wait(bound, &|| process.is_finished());
        let exited_ms = now_ms();
        if !ended {
            ask_to_stop(&r.spec);
        }
        let code = process.join().unwrap();
        done.store(true, Ordering::SeqCst);
        w.join().unwrap();
        assert!(at_min, "both replicas started under the token: {code:?}");
        assert!(draining, "the replicas were draining when the token ended");
        assert!(ended, "the scheduler did not exit by itself: {code:?}");
        assert_eq!(code, Ok(1), "the scheduler exits non-zero");
        let took = exited_ms.checked_sub(over_at).expect("it exits after");
        assert!(
            took < LAPSED_RENEW_MS,
            "the scheduler took {took} ms to exit"
        );
        assert_eq!(dbl.running().len(), 2, "the replicas are left");
        // An abandoned pass ends the process before the child writes its report.
        if over == Over::RevokedMidPass {
            let out = std::fs::read_to_string(printed).expect("the scheduler printed");
            assert!(
                out.contains(&format!(
                    "error: the scheduler stopped: the job token was refused ({reason})"
                )) && out.contains(
                    "A pass is still waiting, so the process ends now and its replicas are left as they are"
                ),
                "{out}"
            );
            return;
        }
        let out = std::fs::read_to_string(report).expect("the scheduler reported");
        assert!(
            out.contains(&format!(
                "the scheduler stopped: the job token was refused ({reason})"
            )),
            "{out}"
        );
    }

    #[test]
    fn a_scheduler_whose_renewal_is_refused_for_an_expired_token_exits_within_one_renewal_interval()
    {
        token_over("over-expired", Over::Expires, false, "grant-expired");
    }

    #[test]
    fn a_scheduler_with_a_revoked_token_exits_within_one_renewal_interval() {
        token_over("over-revoked", Over::Revoked, false, "grant-revoked");
    }

    #[test]
    fn a_scheduler_whose_enrollment_ended_exits_within_one_renewal_interval() {
        token_over("over-unenrolled", Over::Unenrolled, false, "not-enrolled");
    }

    #[test]
    fn a_scheduler_in_a_pass_that_does_not_answer_still_exits_within_one_renewal_interval() {
        token_over("over-stalled", Over::RevokedMidPass, false, "grant-revoked");
    }

    #[test]
    fn a_stopping_scheduler_whose_token_is_revoked_exits_within_one_renewal_interval() {
        token_over("over-stopping", Over::Revoked, true, "grant-revoked");
    }

    #[test]
    fn a_stopping_scheduler_whose_token_expires_exits_within_one_renewal_interval() {
        token_over("over-stop-expired", Over::Expires, true, "grant-expired");
    }

    /// The CCSD path of the deploy token.
    const TOKEN_PATH: &str = "/melt/fastenv/deploy-token";

    /// Point `r`'s spec at the CCSD static secret [`TOKEN_PATH`] at `socket` in place of its token file, and remove
    /// the file.
    fn token_from_ccsd(r: &mut Returns, socket: &Path) {
        let file = r.dir.0.join("fastenv.token");
        let text = std::fs::read_to_string(&r.spec_path).unwrap();
        let named = format!("token_file: {}", file.display());
        assert!(text.contains(&named));
        let text = text.replace(
            &named,
            &format!(
                "token_ccsd: {TOKEN_PATH}, ccsd_socket: {}",
                socket.display()
            ),
        );
        std::fs::write(&r.spec_path, &text).unwrap();
        r.spec = crate::deploy::Spec::parse(&text).unwrap();
        std::fs::remove_file(file).unwrap();
    }

    /// The `SecretStore` and `SecretRelease` records in the audit journal of `ccsd`.
    fn secret_audit(ccsd: &super::ccsd_secrets::Ccsd) -> (usize, usize) {
        use ccsd_core::audit::{Action as AuditAction, AuditRecord};
        let (mut stores, mut releases) = (0, 0);
        ccsd_core::journal::replay_readonly(&ccsd.dir.0.join("store/journal.log"), |_, signed| {
            if let Some(signed) = signed {
                let action = AuditRecord::decode(&signed.bytes).unwrap().action;
                stores += usize::from(action == AuditAction::SecretStore as u8);
                releases += usize::from(action == AuditAction::SecretRelease as u8);
            }
            Ok(())
        })
        .expect("read the ccsd journal");
        (stores, releases)
    }

    /// ADVISORY (fixture): the real `ccsd` on a scratch store, the real operator socket and grant gate, `run-enrolled
    /// --renew --ttl-secs 45` as a library call, and this binary as the scheduler process. The provider is the double.
    #[test]
    fn the_scheduler_takes_its_fastenv_token_from_ccsd_and_reads_no_token_file() {
        use fastenv::watcher_token::{self, TokenDestination};

        let ccsd = super::ccsd_secrets::Ccsd::start_releasing(Some(TOKEN_PATH));
        let presented = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let (mut r, dbl, operator, _) = behind_the_grant_gate_seeing("tkc", Arc::clone(&presented));
        token_from_ccsd(&mut r, &ccsd.socket);
        let log = r.dir.0.join("scheduler.log");
        // The shell becomes the scheduler, so its pid is the enrolled one, and keeps both output streams.
        let argv: Vec<String> = ["sh", "-c", r#"exec "$@" > "$0" 2>&1"#]
            .map(String::from)
            .into_iter()
            .chain([log.display().to_string()])
            .chain(scheduler_argv(&r))
            .collect();
        let socket = ccsd.socket.clone();
        // The first token and two renewals are the three versions asserted below.
        let renewals = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&renewals);
        let twice = || renewals.load(Ordering::SeqCst) >= 2;
        let printed = log.clone();
        let replaced = replaced_after_15s(&r, &dbl, true, EVENT_BOUND, &twice, move |first| {
            let code = watcher_token::run_enrolled_renewing(
                &operator,
                "scheduler",
                Some(CCSD_RENEW_TTL_SECS),
                &TokenDestination::Ccsd {
                    socket: &socket,
                    path: TOKEN_PATH,
                },
                &argv,
                |t| first.store(t.expires_ms, Ordering::SeqCst),
                &mut |r| {
                    counted.fetch_add(u64::from(r.is_ok()), Ordering::SeqCst);
                    print_renewal(r);
                },
            );
            // Printed here, so a failed assertion on the exit code still shows why the scheduler ended.
            eprintln!("{}", std::fs::read_to_string(&printed).unwrap_or_default());
            code
        });
        let output = std::fs::read_to_string(&log).unwrap();
        assert!(
            replaced,
            "no replica started after the first token expired: {output}"
        );

        // The repeated token question released nothing: a release follows a refusal of the token held.
        let (stores, releases) = secret_audit(&ccsd);
        println!("ccsd journal: {stores} SecretStore, {releases} SecretRelease records");
        assert!(stores >= 3, "{stores} versions stored: {output}");
        assert!(releases >= 2, "{releases} releases: {output}");
        assert!(
            releases <= stores + 2,
            "{releases} releases of {stores} stored versions: {output}"
        );

        // Every token the provider was shown, and no file holds one.
        let presented = presented.lock().unwrap().clone();
        assert!(presented.len() >= 2, "{} tokens presented", presented.len());
        assert!(!r.dir.0.join("fastenv.token").exists());
        for token in &presented {
            for dir in [&r.dir.0, &ccsd.dir.0] {
                assert_eq!(files_holding(dir, token.as_bytes()), Vec::<PathBuf>::new());
            }
        }
        // The scan finds a file that does hold one, so its empty answers mean something.
        let planted = r.dir.0.join("planted");
        let token = presented.iter().next().unwrap();
        std::fs::write(&planted, token).unwrap();
        assert_eq!(files_holding(&r.dir.0, token.as_bytes()), vec![planted]);
    }

    /// ADVISORY (fixture): `melt deploy plan` and `melt deploy` over the real `ccsd` and the provider double.
    #[test]
    fn a_refused_token_release_stops_the_plan_by_name() {
        const TOKEN: &str = "job-token-canary-5b0e91c7d2a44f13";
        let run = |tag: &str, release_rule: bool, socket: Option<&str>| {
            let ccsd =
                super::ccsd_secrets::Ccsd::start_releasing(release_rule.then_some(TOKEN_PATH));
            ccsd.client()
                .secret_store(ccsd.uid, TOKEN_PATH, TOKEN.as_bytes())
                .expect("secret store");
            let mut r = Returns::new(tag);
            let socket = match socket {
                Some(name) => r.dir.0.join(name),
                None => ccsd.socket.clone(),
            };
            token_from_ccsd(&mut r, &socket);
            let file = r.spec_path.display().to_string();
            [vec!["plan".to_owned(), file.clone()], vec![file]].map(|args| {
                let ran = crate::deploy::cli(&args);
                let (code, text) = ran.unwrap_or_else(|e| (-1, e));
                assert!(!text.contains(TOKEN), "{text}");
                (code, text, r.provider.effects().len())
            })
        };
        for (code, text, mutations) in run("tkn", false, None) {
            assert_eq!(code, 2, "{text}");
            assert!(
                text.contains("fastenv.token_ccsd") && text.contains("unauthorized peer"),
                "{text}"
            );
            assert_eq!(mutations, 0, "{text}");
        }
        for (code, text, mutations) in run("tkd", true, Some("nobody.sock")) {
            assert_eq!(code, 2, "{text}");
            assert!(text.contains("fastenv.ccsd_socket"), "{text}");
            assert_eq!(mutations, 0, "{text}");
        }
        // The control: with the rule and the daemon's socket, the plan is made.
        let [(code, text, _), _] = run("tkr", true, None);
        assert_eq!(code, 0, "{text}");
    }

    #[test]
    fn the_scheduler_outlives_its_first_token() {
        assert!(replica_started_after_15s("outlive", true, EVENT_BOUND, 0));
    }

    #[test]
    fn defeat_run_without_renew_the_scheduler_starts_no_replica_after_its_token_expires() {
        assert!(!replica_started_after_15s(
            "expire",
            false,
            Duration::from_secs(6),
            0
        ));
    }

    /// A start a loaded host slows by more seconds than the first token of the renewing run lives
    /// ([`RENEW_TTL_SECS`]) still ends with the replicas up, and the scheduler still outlives that token. The earlier
    /// tests waited 5 seconds for the first replicas, so a loaded host failed them with "no replica started under the
    /// first token".
    #[test]
    fn a_scheduler_that_starts_slowly_outlives_its_first_token() {
        assert!(replica_started_after_15s(
            "outlive-slow",
            true,
            EVENT_BOUND,
            (RENEW_TTL_SECS + 2) * 1000
        ));
    }

    /// A slow start without renewal: the replicas still come up under the [`NO_RENEW_TTL_SECS`] token, and none starts
    /// after it
    /// lapses.
    #[test]
    fn defeat_run_a_slow_start_without_renew_starts_no_replica_after_its_token_expires() {
        assert!(!replica_started_after_15s(
            "expire-slow",
            false,
            Duration::from_secs(6),
            8_000
        ));
    }

    // ---- the queue API keys come from CCSD (feature melt-scheduler-queue-api-keys-from-ccsd) --------------------
    //
    // Evidence class: ADVISORY (fixture). The scheduler is its own process, `melt deploy scheduler <spec.yaml>`
    // ([`child_melt`]), with its production wiring. It asks the real `ccsd` for both private keys over its socket. The
    // provider is the double, the queue API the stub. Both keys are made in this process's memory, reach CCSD over its
    // socket, and are written to no file by these tests.

    const CONTROLLER_KEY_PATH: &str = "/melt/queue/controller-key";
    const WORKER_CA_KEY_PATH: &str = "/melt/queue/worker-ca-key";

    /// A certificate authority made in memory: its certificate, its key, and what signs under it.
    fn memory_ca(
        name: &str,
    ) -> (
        String,
        Zeroizing<String>,
        rcgen::Issuer<'static, rcgen::KeyPair>,
    ) {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyUsagePurpose};
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.distinguished_name.push(DnType::CommonName, name);
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let cert = p.self_signed(&key).unwrap().pem();
        let pem = Zeroizing::new(key.serialize_pem());
        (cert, pem, rcgen::Issuer::new(p, key))
    }

    /// A certificate and key `issuer` signs, in memory.
    fn memory_leaf(
        issuer: &rcgen::Issuer<'static, rcgen::KeyPair>,
        name: &str,
        usage: rcgen::ExtendedKeyUsagePurpose,
    ) -> (String, Zeroizing<String>) {
        use rcgen::{CertificateParams, DnType};
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
        p.distinguished_name.push(DnType::CommonName, name);
        p.extended_key_usages = vec![usage];
        let cert = p.signed_by(&key, issuer).unwrap().pem();
        (cert, Zeroizing::new(key.serialize_pem()))
    }

    /// The byte strings a copy of the private key `pem` would show: the PEM whole, its base64 body in one piece, each
    /// of the two body lines that hold the private scalar, and the DER bytes, each line and the DER also as the list of
    /// numbers a byte slice prints.
    fn key_needles(pem: &str) -> Vec<Vec<u8>> {
        use base64::Engine as _;
        let body: Vec<&str> = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        assert!(body.len() >= 2 && body[0].len() == 64 && body[1].len() == 64);
        let joined = body.concat();
        let der = base64::engine::general_purpose::STANDARD
            .decode(&joined)
            .unwrap();
        // A parser error that quotes bytes writes them as a list of numbers.
        let numbers = |bytes: &[u8]| {
            let list = format!("{bytes:?}");
            list.as_bytes()[1..list.len() - 1].to_vec()
        };
        vec![
            pem.as_bytes().to_vec(),
            joined.into_bytes(),
            body[0].as_bytes().to_vec(),
            body[1].as_bytes().to_vec(),
            numbers(body[0].as_bytes()),
            numbers(body[1].as_bytes()),
            numbers(&der),
            der,
        ]
    }

    fn holds(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// Every regular file under `dir` with its bytes. A file that cannot be read fails the test, unless a running
    /// scheduler renamed or removed it since it was listed.
    fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let gone = |path: &Path, e: std::io::Error| {
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::NotFound,
                "{}: {e}",
                path.display()
            );
        };
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => out.extend(files_under(&path)),
                Ok(m) if m.is_file() => match std::fs::read(&path) {
                    Ok(bytes) => out.push((path, bytes)),
                    Err(e) => gone(&path, e),
                },
                Ok(_) => {}
                Err(e) => gone(&path, e),
            }
        }
        out
    }

    /// A test directory with a stub queue API, the provider double on the socket the spec names, and the real `ccsd`
    /// on a scratch store holding both private keys. Its policy releases only the paths in `released` to this UID.
    /// Only certificates, which are public, are written beside them.
    struct CcsdKeys {
        dir: Dir,
        ccsd: std::process::Child,
        /// The seal service that holds the store's KEK (feature `ccsd-software-seal-retired`).
        _seal: crate::dev_ccsd::tests::TestSeal,
        stb: Stub,
        dbl: Dbl,
        controller_key: Zeroizing<String>,
        worker_ca_key: Zeroizing<String>,
    }

    impl Drop for CcsdKeys {
        fn drop(&mut self) {
            let _ = self.ccsd.kill();
            let _ = self.ccsd.wait();
        }
    }

    impl CcsdKeys {
        fn new(tag: &str, released: &[&str]) -> CcsdKeys {
            use rcgen::ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
            use std::os::unix::fs::MetadataExt as _;
            let me = std::fs::metadata("/proc/self").unwrap().uid();
            let dir = tmp(&format!("mqk-{tag}"));
            let d = dir.0.clone();
            std::fs::create_dir_all(d.join("melt")).unwrap();
            std::fs::create_dir_all(d.join("lease")).unwrap();
            std::fs::write(d.join("fastenv.token"), "job-token\n").unwrap();

            let (ca, _, issuer) = memory_ca("queue-ca");
            let (worker_ca, worker_ca_key, _) = memory_ca("worker-ca");
            let (server, server_key) = memory_leaf(&issuer, "server", ServerAuth);
            let (controller, controller_key) = memory_leaf(&issuer, "controller", ClientAuth);
            std::fs::write(d.join("ca.pem"), &ca).unwrap();
            std::fs::write(d.join("worker-ca.pem"), worker_ca).unwrap();
            std::fs::write(d.join("controller.pem"), &controller).unwrap();
            let identity = |cert: &str, key: &str| {
                Identity::from_pem(cert.as_bytes(), key.as_bytes()).unwrap()
            };
            let pki = Pki {
                dir: Dir(d.join("pki")),
                ca: ca.into_bytes(),
            };
            let stb = stub(
                &pki,
                &identity(&controller, &controller_key),
                &identity(&server, &server_key),
            );
            let dbl = Dbl::default();
            dbl.register_volume("render-lease", &d.join("lease"));
            melt_runtime::native_job_fixture::serve(&d.join("fastenv.sock"), Arc::new(dbl.clone()))
                .unwrap();

            let programs = crate::dev_ccsd::tests::ccsd_bins();
            let socket = d.join("ccsd.sock");
            let log = std::fs::File::create(d.join("ccsd.log")).unwrap();
            let seal = crate::dev_ccsd::tests::TestSeal::start(&d);
            let ccsd = Command::new(programs.join("ccsd"))
                .arg("--socket")
                .arg(&socket)
                .args(["--allow-uid", &me.to_string(), "--admin", &me.to_string()])
                .arg("--store")
                .arg(d.join("ccsd-store"))
                .args(&seal.flags)
                .arg("--create-store")
                .stdin(std::process::Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap();
            let fx = CcsdKeys {
                dir,
                ccsd,
                _seal: seal,
                stb,
                dbl,
                controller_key,
                worker_ca_key,
            };
            let mut log = String::new();
            assert!(
                eventually(Duration::from_secs(30), || {
                    log = std::fs::read_to_string(d.join("ccsd.log")).unwrap();
                    log.contains("ccsd: listening on ")
                }),
                "ccsd did not listen: {log}"
            );
            let store_id = log
                .lines()
                .find(|l| l.contains("created store "))
                .and_then(|l| l.split_whitespace().next_back())
                .unwrap_or_else(|| panic!("ccsd printed no store id: {log}"));
            let rules: Vec<Value> = released
                .iter()
                .enumerate()
                .map(|(n, path)| {
                    json!({"id": format!("queue-key-{n}"), "kind": "allow", "actions": ["release"],
                           "uids": [me], "paths": [path], "tiers": [0],
                           "delivery_modes": ["socket-release"]})
                })
                .collect();
            let policy = json!({"mode": "development", "store_id": store_id, "policy_epoch": 1,
                                "roster_epoch": 1, "rules": rules});
            std::fs::write(d.join("policy.json"), policy.to_string()).unwrap();
            let applied = Command::new(programs.join("ccsd-ctl"))
                .arg("--socket")
                .arg(&socket)
                .args(["policy", "apply"])
                .arg(d.join("policy.json"))
                .output()
                .unwrap();
            assert!(applied.status.success(), "{applied:?}");
            fx.client().vault_init().unwrap();
            fx.store(CONTROLLER_KEY_PATH, &fx.controller_key);
            fx.store(WORKER_CA_KEY_PATH, &fx.worker_ca_key);
            fx
        }

        fn client(&self) -> melt_cred::ccsd::CcsdClient {
            melt_cred::ccsd::CcsdClient::connect(
                &self.dir.0.join("ccsd.sock"),
                Duration::from_secs(10),
            )
            .unwrap()
        }

        /// The administrator stores `secret` at `path` for this UID.
        fn store(&self, path: &str, secret: &str) {
            use std::os::unix::fs::MetadataExt as _;
            let me = std::fs::metadata("/proc/self").unwrap().uid();
            self.client()
                .secret_store(me, path, secret.as_bytes())
                .unwrap();
        }

        /// Write a spec of one scaled service whose `queue_api` takes both keys from the CCSD at `ccsd_socket`, and
        /// start `melt deploy scheduler` for it.
        fn scheduler(&self, ccsd_socket: &Path) -> (Process, crate::deploy::Spec) {
            let d = self.dir.0.display().to_string();
            let text = format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: scaled}}\nqueue_api: {{address: '{addr}', server_name: localhost, tenant: tenant_a, ca_file: {d}/ca.pem, cert_file: {d}/controller.pem, worker_ca_file: {d}/worker-ca.pem, ccsd_socket: {sock}, key_ccsd: {CONTROLLER_KEY_PATH}, worker_ca_key_ccsd: {WORKER_CA_KEY_PATH}}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: render\n    image: acme/worker:1@sha256:{h}\n    entrypoint: [/worker]\n    profile: native-worker\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    scale: {{min: 1, max: 1}}\n    lease_volume: {{volume: render-lease, volume_dir: {d}/lease, path: /run/melt-lease}}\n",
                addr = self.stb.server.local_addr(),
                sock = ccsd_socket.display(),
                h = "a".repeat(64),
            );
            let path = self.dir.0.join("spec.yaml");
            std::fs::write(&path, &text).unwrap();
            let spec = crate::deploy::Spec::parse(&text).unwrap();
            let words = format!("scheduler {}", path.display());
            (Process::melt_deploy(&words), spec)
        }

        /// How many releases of `path` CCSD's journal records, refused ones included.
        fn releases(&self, path: &str) -> usize {
            use ccsd_core::audit::{Action, AuditRecord};
            let digest = ccsd_core::runtime::secret_name_digest(path);
            let mut found = 0;
            let journal = self.dir.0.join("ccsd-store/journal.log");
            ccsd_core::journal::replay_readonly(&journal, |_, signed| {
                if let Some(signed) = signed {
                    let r = AuditRecord::decode(&signed.bytes).unwrap();
                    found +=
                        usize::from(r.action == Action::SecretRelease as u8 && r.detail == digest);
                }
                Ok(())
            })
            .unwrap();
            found
        }

        /// Neither key is in `bytes`.
        fn assert_no_key(&self, what: &str, bytes: &[u8]) {
            for (name, key) in [
                ("controller", &self.controller_key),
                ("worker CA", &self.worker_ca_key),
            ] {
                for needle in key_needles(key) {
                    assert!(!holds(bytes, &needle), "the {name} key is in {what}");
                }
            }
        }

        /// No file under the test's directory, the runtime root and CCSD's store in it, holds either key. The scan
        /// is shown to read those files and to find a body line of a certificate that is there.
        fn assert_no_file_holds_a_key(&self) {
            let d = &self.dir.0;
            let files = files_under(d);
            for (path, bytes) in &files {
                self.assert_no_key(&path.display().to_string(), bytes);
            }
            let cert = std::fs::read_to_string(d.join("controller.pem")).unwrap();
            let line = cert.lines().nth(1).unwrap().as_bytes();
            assert!(files
                .iter()
                .any(|(p, b)| p.ends_with("controller.pem") && holds(b, line)));
            for under in ["spec.yaml", "ccsd.log"] {
                assert!(files.iter().any(|(p, _)| p == &d.join(under)), "{under}");
            }
            assert!(
                files
                    .iter()
                    .any(|(p, _)| p.starts_with(d.join("ccsd-store"))),
                "CCSD's store was not scanned"
            );
        }
    }

    fn eventually(limit: Duration, mut what: impl FnMut() -> bool) -> bool {
        let until = std::time::Instant::now() + limit;
        while !what() {
            if std::time::Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// A `melt deploy` process: this binary re-executed as [`child_melt`], with its standard output and error kept in
    /// memory. It is killed on drop.
    struct Process {
        child: std::process::Child,
        out: Arc<Mutex<String>>,
        readers: Vec<std::thread::JoinHandle<()>>,
    }

    impl Process {
        fn melt_deploy(words: &str) -> Process {
            use std::io::BufRead as _;
            use std::process::Stdio;
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &child_melt_name(), "--nocapture"])
                .env("CHILD_MELT_ARGS", words)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let out = Arc::new(Mutex::new(String::new()));
            let pipes: [Box<dyn std::io::Read + Send>; 2] = [
                Box::new(child.stdout.take().unwrap()),
                Box::new(child.stderr.take().unwrap()),
            ];
            let readers = pipes
                .into_iter()
                .map(|pipe| {
                    let out = Arc::clone(&out);
                    std::thread::spawn(move || {
                        for line in std::io::BufReader::new(pipe).lines() {
                            let mut out = out.lock().unwrap();
                            out.push_str(&line.unwrap());
                            out.push('\n');
                        }
                    })
                })
                .collect();
            Process {
                child,
                out,
                readers,
            }
        }

        fn output(&self) -> String {
            self.out.lock().unwrap().clone()
        }

        fn exited(&mut self) -> bool {
            self.child.try_wait().unwrap().is_some()
        }

        /// The exit code and the whole output. A process still running after `limit` is killed: no exit code.
        fn finish(mut self, limit: Duration) -> (Option<i32>, String) {
            if !eventually(limit, || self.exited()) {
                let _ = self.child.kill();
            }
            let code = self.child.wait().unwrap().code();
            for r in self.readers.drain(..) {
                r.join().unwrap();
            }
            (code, self.output())
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn the_scheduler_takes_its_queue_api_keys_from_ccsd_and_reads_no_key_file() {
        use melt_cred::socket::LeaseClient;
        let fx = CcsdKeys::new("keys", &[CONTROLLER_KEY_PATH, WORKER_CA_KEY_PATH]);
        let d = fx.dir.0.clone();
        let done = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&fx.stb.state),
            fx.dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&done),
        );
        let (mut process, spec) = fx.scheduler(&d.join("ccsd.sock"));
        // A running replica was enrolled and its lease socket served before its activation.
        let started = eventually(Duration::from_secs(60), || {
            process.exited()
                || (process.output().lines().any(|l| unstamped(l) == READY_LINE)
                    && fx.dbl.running().len() == 1)
        });
        assert!(
            started && !process.exited(),
            "no replica of a ready scheduler: {}",
            process.output()
        );
        let pid = process.child.id();
        for file in ["cmdline", "environ"] {
            let bytes = std::fs::read(format!("/proc/{pid}/{file}")).unwrap();
            assert!(!bytes.is_empty(), "{file}");
            fx.assert_no_key(&format!("the scheduler's {file}"), &bytes);
        }

        // This test is the replica's process, so its lease socket answers it.
        let (worker_id, incarnation) = fx.dbl.running().remove(0);
        fx.dbl.set_root_pid(&incarnation, std::process::id());
        let env = fx.dbl.env_of(&incarnation);
        fx.assert_no_key("the replica's environment", format!("{env:?}").as_bytes());
        let mut lease =
            LeaseClient::connect(Path::new(&env[crate::replica_credentials::ENV_CRED_SOCKET]))
                .unwrap();
        let granted = lease
            .issue(
                crate::replica_credentials::CRED_SCOPE,
                Duration::from_secs(30),
            )
            .unwrap();
        let bundle: Value =
            serde_json::from_slice(lease.read(&granted.id).unwrap().expose()).unwrap();
        fx.assert_no_key("the replica's bundle", bundle.to_string().as_bytes());
        let cert = bundle["cert_pem"].as_str().unwrap();
        // The worker CA signed it: `openssl` checks the signature, and refuses it under the other authority.
        std::fs::write(d.join("replica.pem"), cert).unwrap();
        let verify = ["verify", "-purpose", "sslclient", "-CAfile"];
        openssl(
            &d,
            &[&verify[..], &["worker-ca.pem", "replica.pem"][..]].concat(),
        );
        let other = Command::new("openssl")
            .args(verify)
            .args(["ca.pem", "replica.pem"])
            .current_dir(&d)
            .output()
            .unwrap();
        assert!(!other.status.success(), "{other:?}");
        // And it is the certificate the one enrollment names. The enrollment came from the controller whose key CCSD
        // released: the stub refuses every other caller.
        let fingerprint = Identity::from_pem(
            cert.as_bytes(),
            bundle["key_pem"].as_str().unwrap().as_bytes(),
        )
        .unwrap()
        .fingerprint();
        {
            let g = fx.stb.state.lock().unwrap();
            assert_eq!(g.enrolled.len(), 1, "{:?}", g.enrolled);
            assert_eq!(g.enrolled[&fingerprint]["worker_id"], worker_id.as_str());
            assert_eq!(
                g.enrolled[&fingerprint]["incarnation"],
                incarnation.as_str()
            );
        }
        lease.revoke(&granted.id).unwrap();

        // The files are scanned while the replica runs, and again once the scheduler has ended.
        assert!(files_under(&d.join("melt"))
            .iter()
            .any(|(p, b)| p.ends_with("lease-audit.jsonl") && !b.is_empty()));
        fx.assert_no_file_holds_a_key();
        assert_eq!(fx.dbl.running().len(), 1);

        ask_to_stop(&spec);
        let (code, out) = process.finish(Duration::from_secs(90));
        done.store(true, Ordering::SeqCst);
        w.join().unwrap();
        assert_eq!(code, Some(0), "{out}");
        assert!(
            out.contains("render: every replica is stopped and released"),
            "{out}"
        );
        fx.assert_no_key("the scheduler's output", out.as_bytes());
        let audit = files_under(&d.join("melt"))
            .into_iter()
            .find(|(p, _)| p.ends_with("lease-audit.jsonl"))
            .expect("the lease audit file is under the runtime root");
        assert!(!audit.1.is_empty());
        fx.assert_no_file_holds_a_key();
        // The scheduler opened the queue connection more than once, and CCSD released each key to it once.
        for path in [CONTROLLER_KEY_PATH, WORKER_CA_KEY_PATH] {
            assert_eq!(fx.releases(path), 1, "{path}");
        }
    }

    /// A `melt deploy stop` asked while CCSD has not answered for a key waits for this scheduler, which heeds it and
    /// starts no replica. A scheduler that asks for its keys before it takes its lock lets that stop return, then
    /// reads the request as an earlier run's and keeps its replicas.
    #[test]
    fn a_stop_asked_during_the_key_release_waits_for_the_scheduler_and_starts_no_replica() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let fx = CcsdKeys::new("held", &[CONTROLLER_KEY_PATH, WORKER_CA_KEY_PATH]);
        // CCSD behind a socket that passes nothing on until the test opens it.
        let held = fx.dir.0.join("held.sock");
        let listener = UnixListener::bind(&held).unwrap();
        let (called, call) = std::sync::mpsc::channel();
        let open = Arc::new(AtomicBool::new(false));
        let (opened, daemon) = (Arc::clone(&open), fx.dir.0.join("ccsd.sock"));
        std::thread::spawn(move || {
            for caller in listener.incoming() {
                let caller = caller.unwrap();
                let _ = called.send(());
                eventually(Duration::from_secs(30), || opened.load(Ordering::SeqCst));
                let to = UnixStream::connect(&daemon).unwrap();
                let back = (to.try_clone().unwrap(), caller.try_clone().unwrap());
                for (mut from, mut to) in [(caller, to), back] {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(std::net::Shutdown::Write);
                    });
                }
            }
        });
        let (process, spec) = fx.scheduler(&held);
        call.recv_timeout(Duration::from_secs(30))
            .expect("the scheduler asks CCSD for a key");
        // A file's time is a few milliseconds coarse, so the request is made clearly after the run began.
        std::thread::sleep(Duration::from_millis(200));
        let asked = spec.clone();
        let stop = std::thread::spawn(move || crate::native_deploy::stop(&asked).unwrap());
        let returned = eventually(Duration::from_secs(2), || stop.is_finished());
        open.store(true, Ordering::SeqCst);
        let (code, out) = process.finish(Duration::from_secs(60));
        let stopped = stop.join().unwrap();
        assert!(
            !returned,
            "the stop returned while the scheduler still waited for CCSD: {:?}\n{out}",
            stopped.lines
        );
        assert_eq!(code, Some(0), "{out}");
        assert_eq!(stopped.code, 0, "{:?}", stopped.lines);
        assert!(!out.contains("render: started"), "{out}");
        assert!(fx.stb.state.lock().unwrap().enrolled.is_empty());
        assert!(fx.dbl.running().is_empty(), "{:?}", fx.dbl.running());
        fx.assert_no_key("the scheduler's output", out.as_bytes());
        fx.assert_no_file_holds_a_key();
    }

    #[test]
    fn defeat_run_without_the_worker_ca_release_rule_the_scheduler_refuses_that_key_by_name() {
        let fx = CcsdKeys::new("norule", &[CONTROLLER_KEY_PATH]);
        let (process, _) = fx.scheduler(&fx.dir.0.join("ccsd.sock"));
        let (code, out) = process.finish(Duration::from_secs(60));
        assert_eq!(code, Some(1), "{out}");
        assert!(
            out.contains(&format!(
                "queue_api.worker_ca_key_ccsd: ccsd {WORKER_CA_KEY_PATH}: unauthorized peer"
            )),
            "{out}"
        );
        assert!(!out.contains(READY_LINE), "{out}");
        assert!(fx.stb.state.lock().unwrap().calls.is_empty());
        assert!(fx.dbl.running().is_empty(), "{:?}", fx.dbl.running());
        fx.assert_no_key("the refusal", out.as_bytes());
        fx.assert_no_file_holds_a_key();
    }

    /// A secret that is no usable private key is refused by the exact line, so no byte of it follows. The two chosen
    /// shapes make the PEM parsers quote the key in their own errors: the controller's on one line, and the worker
    /// CA's with a blank line after its first body line. A CCSD that never answers is refused too.
    #[test]
    fn a_queue_api_key_ccsd_cannot_give_is_refused_by_field_name_with_no_key_byte() {
        let fx = CcsdKeys::new("badkey", &[CONTROLLER_KEY_PATH, WORKER_CA_KEY_PATH]);
        let refused = |socket: &Path, want: &str| {
            let (process, _) = fx.scheduler(socket);
            let (code, out) = process.finish(Duration::from_secs(60));
            assert_eq!(code, Some(1), "{want}: {out}");
            assert!(out.lines().any(|l| l.starts_with(want)), "{want}: {out}");
            assert!(!out.contains(READY_LINE), "{out}");
            fx.assert_no_key("the refusal", out.as_bytes());
            out
        };
        let no_key = "the secret is not a usable PEM private key";
        let one_line = fx.controller_key.lines().collect::<Vec<_>>().join(" ");
        let mut split: Vec<&str> = fx.worker_ca_key.lines().collect();
        split.insert(2, "");
        let split = split.join("\n");
        // The parser the worker CA's key goes to does quote the line in its own error.
        let quoted = rcgen::KeyPair::from_pem(&split).unwrap_err().to_string();
        assert!(
            quoted.contains(fx.worker_ca_key.lines().nth(1).unwrap()),
            "the parser no longer quotes the key, so pick another shape"
        );
        let garbage = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        for (path, field, good, bad) in [
            (
                CONTROLLER_KEY_PATH,
                "key_ccsd",
                &fx.controller_key,
                [one_line.as_str(), garbage],
            ),
            (
                WORKER_CA_KEY_PATH,
                "worker_ca_key_ccsd",
                &fx.worker_ca_key,
                [split.as_str(), garbage],
            ),
        ] {
            for secret in bad {
                fx.store(path, secret);
                let want = format!("error: queue_api.{field}: ccsd {path}: {no_key}");
                let out = refused(&fx.dir.0.join("ccsd.sock"), &want);
                assert!(out.lines().any(|l| l == want), "{out}");
            }
            fx.store(path, good);
        }

        let silent = fx.dir.0.join("silent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&silent).unwrap();
        refused(
            &silent,
            &format!("error: queue_api.key_ccsd: ccsd {CONTROLLER_KEY_PATH}: ccsd socket: "),
        );
        assert!(fx.stb.state.lock().unwrap().calls.is_empty());
        assert!(fx.dbl.running().is_empty(), "{:?}", fx.dbl.running());
        fx.assert_no_file_holds_a_key();
    }

    // ---- the runbook kinds run verify-postflight after `melt deploy` of a scaled spec ---------------------------

    /// The libtest name of [`child_melt`], so a child runs only that function.
    fn child_melt_name() -> String {
        child_name("child_melt")
    }

    /// The libtest name of the test `test` of this module.
    fn child_name(test: &str) -> String {
        let m = module_path!();
        let rest = m.split_once("::").map(|x| x.1).unwrap_or(m);
        format!("{rest}::{test}")
    }

    /// Runs only when a runbook step re-executes this binary with `CHILD_MELT_ARGS`: it is the `melt` process, with
    /// those words after `melt deploy`. `CHILD_MELT_DEFEAT=1` deploys with the scheduler loop in the foreground. In
    /// an ordinary run it returns at once. It is a process entry point and tests nothing.
    #[test]
    fn child_melt() {
        let Ok(words) = std::env::var("CHILD_MELT_ARGS") else {
            return;
        };
        let args: Vec<String> = words.split_whitespace().map(str::to_string).collect();
        let (code, out) = if std::env::var("CHILD_MELT_DEFEAT").as_deref() == Ok("1") {
            let text = std::fs::read_to_string(&args[0]).unwrap();
            let spec = crate::deploy::Spec::parse(&text).unwrap();
            let r = crate::native_deploy::deploy_with(
                &spec,
                crate::native_deploy::NativeDefeat::SchedulerInForeground,
            )
            .unwrap();
            (r.code, r.lines.join("\n"))
        } else {
            match crate::deploy::cli(&args) {
                Ok(r) => r,
                Err(e) => (2, e),
            }
        };
        println!("{out}");
        std::process::exit(code);
    }

    /// Run a runbook of `kind` on a dev node through its `verify-postflight` step. Its deploy step is `melt deploy
    /// <spec.yaml>` and its verify-postflight is `melt deploy status <spec.yaml>`, each this binary re-executed,
    /// with the engine's one-minute step timeout. Every other command passes. Returns the steps that passed, or the
    /// first step that did not, with its exit code.
    fn runbook_through_postflight(kind: &str, defeat: bool) -> Result<Vec<String>, String> {
        use melt_runbook::{exemplar, to_yaml};
        let r = Returns::new(&format!("rb-{kind}"));
        let d = r.dir.0.clone();
        std::fs::create_dir_all(d.join("app/crates")).unwrap();
        std::fs::write(d.join("app/crates/a.txt"), "one").unwrap();
        std::fs::write(d.join("app/Cargo.lock"), "lock").unwrap();
        melt_cred::keyfile::generate(&d.join("keys"), 1).unwrap();
        let deploy_step = if kind == "recovery" {
            "dev:restore-known-good"
        } else {
            "dev:deploy"
        };
        let exe = std::env::current_exe().unwrap().display().to_string();
        let child = format!(
            "{exe} --exact {} --nocapture --test-threads=1",
            child_melt_name()
        );
        let mut f = exemplar(kind);
        for s in &mut f.steps {
            if !s.env.contains_key("MELT_CMD") {
                continue;
            }
            let words = if s.id == deploy_step {
                s.timeout_minutes = Some(1);
                if defeat {
                    s.env.insert("CHILD_MELT_DEFEAT".into(), "1".into());
                }
                Some(r.spec_path.display().to_string())
            } else if s.id == "dev:verify-postflight" {
                s.timeout_minutes = Some(1);
                Some(format!("status {}", r.spec_path.display()))
            } else {
                None
            };
            match words {
                Some(w) => {
                    s.env.insert("MELT_CMD".into(), child.clone());
                    s.env.insert("CHILD_MELT_ARGS".into(), w);
                }
                None => {
                    s.env.insert("MELT_CMD".into(), "true".into());
                }
            }
        }
        std::fs::write(d.join("rb.yaml"), to_yaml(&f).unwrap()).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let get = |k: &str| -> Option<String> {
            match k {
                "MELT_ENV" => Some("dev".into()),
                "MELT_RUNBOOK" => Some(d.join("rb.yaml").display().to_string()),
                "MELT_DIGEST" => Some(digest.clone()),
                "MELT_KEYFILE" => Some(d.join("keys").display().to_string()),
                "MELT_STATE_DIR" => Some(d.join("state").display().to_string()),
                "MELT_REPOS" => Some(format!("app={}", d.join("app").display())),
                "PATH" => std::env::var("PATH").ok(),
                _ => None,
            }
        };
        let person = crate::runbook_run::Operator {
            id: "alice".into(),
            scopes: vec![],
            human: true,
        };
        let words = |w: &[&str]| w.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let mut passed = Vec::new();
        let mut out = Ok(());
        for s in &f.steps {
            let gate = s.env.get("MELT_STEP_KIND").map(String::as_str) == Some("gate");
            let code = if gate {
                let auth =
                    melt_runbook::auth::OperatorAuthority::from_keyfile(&d.join("keys")).unwrap();
                let now = (melt_runbook::engine::system_clock())();
                let proof = auth
                    .issue_approval(&melt_runbook::auth::ApprovalIssueRequest {
                        approval_id: format!("appr-{kind}-{}", s.id),
                        sub: "alice".into(),
                        kind: melt_auth::token::TokenKind::User,
                        scopes: vec![],
                        iat: now,
                        token_exp: now + 3600,
                        approval_exp: now + 3600,
                        target: melt_runbook::auth::ApprovalTarget {
                            action: "attest".into(),
                            runbook: f.name.clone(),
                            digest: digest.clone(),
                            step: s.id.clone(),
                            env: "dev".into(),
                        },
                        task_id: None,
                        on_behalf_of: None,
                        twin: None,
                    })
                    .unwrap();
                crate::runbook_run::execute(
                    &words(&[
                        "attest",
                        &s.id,
                        "--note",
                        "approved in the test",
                        "--proof",
                        &proof,
                    ]),
                    &get,
                    &person,
                )
            } else {
                crate::runbook_run::execute(&words(&["step", &s.id]), &get, &person)
            };
            match code {
                Ok(0) => passed.push(s.id.clone()),
                other => {
                    out = Err(format!("{} exited {other:?} after {passed:?}", s.id));
                    break;
                }
            }
            if s.id == "dev:verify-postflight" {
                break;
            }
        }
        // A deploy that kept its loop running is asked to stop, so no process outlives the test.
        ask_to_stop(&r.spec);
        // The deploy step was the real `melt deploy` process: the provider received the unscaled service, and never
        // a scaled one.
        if out.is_ok() {
            let services = r.provider.services();
            assert!(services.iter().any(|s| s == "api"), "{kind}: {services:?}");
            assert!(
                !services.iter().any(|s| s.starts_with("render")),
                "{kind}: {services:?}"
            );
        }
        out.map(|()| passed)
    }

    #[test]
    fn the_deployment_rebuild_and_recovery_kinds_run_verify_postflight_after_melt_deploy_of_a_scaled_spec(
    ) {
        for kind in ["deployment", "rebuild", "recovery"] {
            let passed =
                runbook_through_postflight(kind, false).unwrap_or_else(|e| panic!("{kind}: {e}"));
            assert_eq!(
                passed.last().map(String::as_str),
                Some("dev:verify-postflight"),
                "{kind}: {passed:?}"
            );
        }
    }

    #[test]
    fn defeat_a_deploy_that_blocks_on_the_scheduler_loop_times_the_runbook_out_before_verify_postflight(
    ) {
        let started = std::time::Instant::now();
        let e = runbook_through_postflight("deployment", true)
            .expect_err("a deploy that blocks on the loop never lets verify-postflight run");
        assert!(e.starts_with("dev:deploy exited"), "{e}");
        assert!(
            started.elapsed() >= Duration::from_secs(60),
            "the deploy step ended only at the engine's one-minute timeout: {e}"
        );
    }
}

/// The adapter against the real `melt-queue` registry on Postgres, over a real `WorkerApiServer` and mutual-TLS
/// QUIC. The Postgres harness starts a container. Where it cannot start, the test prints an explicit
/// `PREREQUISITE SKIPPED` line and passes, which is a skip and not evidence. Set `MELT_REQUIRE_REAL_QUEUE=1` to
/// make a missing prerequisite a failure.
#[cfg(test)]
mod real_queue_tests {
    use super::tests::Pki;
    use super::*;
    use melt_core::Redacted;
    use melt_data::init::{default_roles_for, run, InitPlan};
    use melt_pg::{ConnectOptions, Connection, Pool};
    use melt_queue::api::{ControllerBinding, WorkerApiHandler, WorkerApiServer, WorkerBinding};
    use melt_queue::registry::{ActivityReport, Registration, ReportedState};
    use melt_queue::{apply, NewTask, Queue};
    use melt_quic::Identity;
    use melt_runtime::testpg::{shared, Scope, DATABASE, USER};

    fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: user.into(),
            password: Redacted::new(pw.into()),
            database: db.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        }
    }

    fn real_pg() -> Option<Scope> {
        match std::panic::catch_unwind(|| shared().scope()) {
            Ok(s) => Some(s),
            Err(_) if std::env::var("MELT_REQUIRE_REAL_QUEUE").as_deref() == Ok("1") => {
                panic!("the Postgres harness is required and not usable")
            }
            Err(_) => {
                fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), "the Postgres harness cannot start here, so the real registry was not exercised");
                None
            }
        }
    }

    #[test]
    fn the_adapter_reads_and_drains_the_real_registry_over_authenticated_quic() {
        let Some(pg) = real_pg() else { return };
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            8,
        )));
        let handler = WorkerApiHandler::new(Arc::clone(&queue));

        let pki = Pki::new();
        let (server_id, ctrl_id, other_id) = (
            pki.issue("api"),
            pki.issue("controller"),
            pki.issue("stranger"),
        );
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &server_id,
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        handler.enroll_controller(
            ctrl_id.fingerprint(),
            ControllerBinding {
                tenant: "tenant_a".into(),
            },
        );
        let connect = |id: &Identity| {
            QuicQueueApi::new(
                QuicControllerClient::connect(
                    server.local_addr(),
                    "localhost",
                    id,
                    &pki.trust(),
                    "tenant_a",
                )
                .unwrap(),
                "render",
            )
        };
        let api = connect(&ctrl_id);

        // A type with no registered view cannot be counted. The API refuses, and the adapter reads that as
        // unobserved, never as zero pending.
        assert!(
            matches!(api.pending("render"), Observed::Unknown { operation } if operation.contains("no view"))
        );
        melt_queue::views::create_type_view(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
            "render",
            &pg.name("app_rw"),
        )
        .unwrap();
        // Empty registry, empty queue: the real API answers, and the answer is a known zero.
        queue
            .enqueue(&NewTask::new(
                "render",
                "run_step",
                &serde_json::json!({"item_id": "a"}),
                "k1",
            ))
            .unwrap();
        queue
            .enqueue(&NewTask::new(
                "render",
                "run_step",
                &serde_json::json!({"item_id": "b"}),
                "k2",
            ))
            .unwrap();
        assert!(matches!(api.pending("render"), Observed::Known(v) if v.pending == 2));
        assert!(matches!(api.workers("render"), Observed::Known(v) if v.is_empty()));

        // A worker registers under the replica ID and incarnation, then reports accepting and idle.
        queue
            .register_worker(&Registration {
                agent_type: "render",
                worker_id: "replica/shop/render/1",
                incarnation: "inc-1",
                slots: 1,
            })
            .unwrap();
        queue
            .report_activity(&ActivityReport {
                worker_id: "replica/shop/render/1",
                incarnation: "inc-1",
                seq: 1,
                state: ReportedState::Accepting,
                claim_ids: &[],
                free_slots: 1,
            })
            .unwrap();
        handler.enroll_worker(
            "worker-fingerprint",
            WorkerBinding {
                tenant: "tenant_a".into(),
                agent_type: "render".into(),
                worker_id: "replica/shop/render/1".into(),
                incarnation: "inc-1".into(),
            },
        );
        match api.workers("render") {
            Observed::Known(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(v[0].worker_id, "replica/shop/render/1");
                assert_eq!(v[0].state, WorkerReg::Accepting);
                assert!(v[0].report_age_ms.is_some());
            }
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(api.idle_workers("render", 0, 60_000), Observed::Known(ids) if ids == ["replica/shop/render/1"])
        );

        // A caller that is not an enrolled controller reads nothing and drains nothing.
        let stranger = connect(&other_id);
        assert!(
            matches!(stranger.pending("render"), Observed::Unknown { operation } if operation.contains("forbidden_caller"))
        );
        assert!(stranger
            .begin_drain("replica/shop/render/1", "inc-1")
            .is_err());

        // The wrong incarnation is refused by the real binding check, and the worker stays accepting.
        assert!(api
            .begin_drain("replica/shop/render/1", "inc-wrong")
            .is_err());
        assert!(
            matches!(api.workers("render"), Observed::Known(v) if v[0].state == WorkerReg::Accepting)
        );
        // The exact incarnation drains, and the unforced finish succeeds with no live claim.
        assert_eq!(
            api.begin_drain("replica/shop/render/1", "inc-1").unwrap(),
            Vec::<String>::new()
        );
        assert!(
            matches!(api.workers("render"), Observed::Known(v) if v[0].state == WorkerReg::Draining)
        );
        assert_eq!(
            api.finish_drain("replica/shop/render/1", "inc-1", false)
                .unwrap(),
            Vec::<String>::new()
        );
    }

    // ---- replica credentials against the real API server (feature melt-deploy-scaled-worker-credentials) -------

    /// What the replica saw: its registration's answer, and, when that was accepted, the answer to its next call
    /// after the scheduler revoked its enrollment.
    struct ReplicaRun {
        register: Result<(), melt_worker::ApiError>,
        after_revoke: Option<Result<(), melt_worker::ApiError>>,
        foreign_enroll: Result<(), melt_worker::ApiError>,
    }

    /// One scaled replica against the real `WorkerApiServer` on the real registry. The scheduler loop of
    /// `native_deploy::run_scaled`, over the provider double, starts it with the production credentials. The
    /// test then acts as the replica: it reads its identity from its melt-cred lease socket, connects over mutual
    /// TLS, and registers. `skip_enrollment` is the defeat run.
    fn replica_against_the_real_api(skip_enrollment: bool) -> Option<ReplicaRun> {
        use melt_worker::replica_lease::{
            identity_from_lease, ENV_CRED_SCOPE, ENV_CRED_SOCKET, ENV_TENANT,
        };
        use melt_worker::{Api, Lifecycle, QuicWorkerApi, WorkerIdentity};
        let pg = real_pg()?;
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let admin = || {
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap()
        };
        apply(&mut admin()).unwrap();
        melt_queue::views::create_type_view(&mut admin(), "render", &pg.name("app_rw")).unwrap();
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            8,
        )));
        let handler = WorkerApiHandler::new(Arc::clone(&queue));
        let pki = Pki::new();
        let (server_id, ctrl_id) = (pki.issue("api"), pki.issue("controller"));
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &server_id,
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        handler.enroll_controller(
            ctrl_id.fingerprint(),
            ControllerBinding {
                tenant: "tenant_a".into(),
            },
        );
        let dbl = super::tests::Dbl::default();
        let mut deps = super::tests::test_deps(&dbl, server.local_addr(), ctrl_id, &pki);
        deps.skip_enrollment = skip_enrollment;
        let dir = super::tests::tmp("melt-cred-real");
        let spec = super::tests::scaled_spec(&dir.0, "    scale: {min: 1, max: 1}\n");

        let stop = AtomicBool::new(false);
        /// The replica's client, its identity, and the answer to its first call.
        type Seen = (
            QuicWorkerApi,
            WorkerIdentity,
            Result<(), melt_worker::ApiError>,
        );
        let replica: Mutex<Option<Seen>> = Mutex::new(None);
        let observe = |_: &str, _: &TickReport, _: &[OrphanFinding]| {
            if replica.lock().unwrap().is_none() {
                if let Some((id, inc)) = dbl.running().first().cloned() {
                    let env = dbl.env_of(&inc);
                    let (identity, trust) = identity_from_lease(
                        std::path::Path::new(&env[ENV_CRED_SOCKET]),
                        &env[ENV_CRED_SCOPE],
                    )
                    .unwrap();
                    let who = WorkerIdentity {
                        worker_id: id.clone(),
                        incarnation: inc.to_string(),
                    };
                    let api = QuicWorkerApi::connect(
                        server.local_addr(),
                        "localhost",
                        &identity,
                        &trust,
                        WorkerScope {
                            tenant: env[ENV_TENANT].clone(),
                            agent_type: env["MELT_AGENT_TYPE"].clone(),
                            worker_id: id,
                            incarnation: inc.to_string(),
                        },
                    )
                    .unwrap();
                    // The replica's first queue API call.
                    let answer = api.register("render", &who, 1);
                    *replica.lock().unwrap() = Some((api, who, answer));
                    stop.store(true, Ordering::SeqCst);
                }
            }
            deps.clock.pass();
        };
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, super::tests::fast)
            .unwrap();
        let (api, who, register) = replica.into_inner().unwrap().expect("a replica started");

        // A controller of one tenant cannot enroll a certificate for another tenant's worker.
        let ctrl = deps.queue().unwrap();
        let foreign_enroll = ctrl.enroll_worker(
            &WorkerScope {
                tenant: "tenant_b".into(),
                agent_type: "render".into(),
                worker_id: "replica/other/render/1".into(),
                incarnation: "inc-x".into(),
            },
            &"a".repeat(64),
        );

        // The scheduler revokes the enrollment as it does once the incarnation stops. The replica's next call is
        // refused.
        let after_revoke = register.is_ok().then(|| {
            let creds = deps.creds.lock().unwrap().clone().unwrap();
            let (inc, e) = creds.enrolled().into_iter().next().expect("one enrollment");
            assert_eq!(inc, who.incarnation);
            let revoked = ctrl
                .revoke_worker(
                    &WorkerScope {
                        tenant: "tenant_a".into(),
                        agent_type: "render".into(),
                        worker_id: e.worker_id.clone(),
                        incarnation: inc,
                    },
                    &e.fingerprint,
                )
                .unwrap();
            assert!(revoked, "the real API held the enrollment");
            api.report_activity(&melt_worker::ActivityReport {
                agent_type: "render".into(),
                identity: who.clone(),
                seq: 1,
                state: Lifecycle::Accepting,
                claim_ids: vec![],
                free_slots: 1,
            })
            .map(|_| ())
        });
        Some(ReplicaRun {
            register,
            after_revoke,
            foreign_enroll,
        })
    }

    #[test]
    fn a_scaled_replicas_enrolled_certificate_reaches_the_real_api_and_is_refused_once_revoked() {
        let Some(run) = replica_against_the_real_api(false) else {
            return;
        };
        assert!(
            run.register.is_ok(),
            "the enrolled replica's first call: {:?}",
            run.register
        );
        match run.after_revoke {
            Some(Err(melt_worker::ApiError::Rejected(m))) => {
                assert!(m.contains("unauthenticated_peer"), "{m}")
            }
            other => panic!("a revoked replica's call must be refused: {other:?}"),
        }
        match run.foreign_enroll {
            Err(melt_worker::ApiError::Rejected(m)) => {
                assert!(m.contains("tenant_mismatch"), "{m}")
            }
            other => panic!("a foreign tenant's enrollment must be refused: {other:?}"),
        }
    }

    /// Defeat run: the same replica, never enrolled. Its first queue API call is refused before any `Queue` call.
    #[test]
    fn defeat_run_skipping_enrollment_the_replicas_first_queue_api_call_is_refused() {
        let Some(run) = replica_against_the_real_api(true) else {
            return;
        };
        match run.register {
            Err(melt_worker::ApiError::Rejected(m)) => {
                assert!(m.contains("unauthenticated_peer"), "{m}")
            }
            other => panic!("an unenrolled replica's first call must be refused: {other:?}"),
        }
    }
}

/// The in-process initial-task source over a real handler, with no payload source installed and no database
/// reached: it refuses by name (`no_source`), which the launcher records. The cases that touch Postgres are in
/// `melt-queue/tests/payload_launch.rs`.
#[cfg(test)]
mod initial_task_source {
    use super::*;
    use melt_core::Redacted;
    use melt_pg::{ConnectOptions, Pool};

    #[test]
    fn an_api_server_with_no_payload_source_refuses_the_launch_by_name() {
        let queue = Arc::new(melt_queue::Queue::new(Pool::new(
            ConnectOptions {
                host: "127.0.0.1".into(),
                port: 1,
                user: "nobody".into(),
                password: Redacted::new("pw".into()),
                database: "none".into(),
                timeout: Some(Duration::from_millis(50)),
                statement_timeout: None,
            },
            1,
        )));
        let source =
            InProcessInitialTasks::new(melt_queue::api::WorkerApiHandler::new(queue), "tenant_a");
        assert_eq!(
            source.preclaim("render", "replica/shop/render/1", "document", 60),
            Err(InitialRefusal::NoSource)
        );
        // The option is validated before a launch ever asks.
        let bad = InitialTaskOption {
            payload: "Bad Name".into(),
            lease_secs: 60,
        };
        assert!(bad.check().is_err());
    }
}

/// The deploy manifest key `scale.initial_task` (feature `melt-deploy-manifest-initial-task-key`): the key reaches
/// the launcher through the scheduler process's own source, the controller client's `scheduler.preclaim` call.
/// The wiring and the printed outcomes are proven over the provider double and a stub queue API (no database).
/// The zero-claim proof is in [`manifest_key_on_real_queue`], on a real queue and a real worker.
#[cfg(test)]
mod manifest_key {
    use super::tests::{fast, scaled_spec, stub, test_deps, tmp, Dbl, Pki};
    use super::*;
    use serde_json::{json, Value};

    const KEY: &str =
        "    scale: {min: 0, max: 1, initial_task: {payload: document, lease_secs: 60}}\n";
    const NO_KEY: &str = "    scale: {min: 0, max: 1}\n";

    struct Seen {
        reported: Vec<String>,
        calls: Vec<(String, Value)>,
        envs: Vec<BTreeMap<String, String>>,
    }

    /// One replica is launched from a spec with `scale_line` against a stub queue holding one pending task, and
    /// `shape` adjusts the deps and the stub. The loop stops once a replica started.
    fn launch(
        scale_line: &str,
        reply: Option<Value>,
        shape: impl FnOnce(&mut super::tests::TestDeps),
    ) -> Result<Seen, String> {
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        {
            let mut g = stb.state.lock().unwrap();
            g.pending = 1;
            g.preclaim = reply;
        }
        let dbl = Dbl::default();
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        shape(&mut deps);
        let dir = tmp("melt-manifest-key");
        let spec = scaled_spec(&dir.0, scale_line);
        let stop = AtomicBool::new(false);
        let observe = |_: &str, r: &TickReport, _: &[OrphanFinding]| {
            if !r.started.is_empty() {
                stop.store(true, Ordering::SeqCst);
            }
            deps.clock.pass();
        };
        crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast)?;
        let envs = dbl
            .running()
            .iter()
            .map(|(_, inc)| dbl.env_of(inc))
            .collect();
        let calls = stb.state.lock().unwrap().calls.clone();
        let reported = deps.reported.lock().unwrap().clone();
        Ok(Seen {
            reported,
            calls,
            envs,
        })
    }

    fn bundle(task: &str) -> Value {
        json!({"task_id": task, "value": format!("{{\"v\":1,\"task\":{{\"id\":\"{task}\"}}}}"), "sha256": "a".repeat(64), "inline": true})
    }

    #[test]
    fn a_spec_with_the_key_pre_claims_through_the_controller_client_and_the_launch_carries_the_task(
    ) {
        let seen = launch(KEY, Some(bundle("task-1")), |_| {}).unwrap();
        let pre: Vec<&Value> = seen
            .calls
            .iter()
            .filter(|(op, _)| op == "scheduler.preclaim")
            .map(|(_, b)| b)
            .collect();
        assert_eq!(pre.len(), 1, "{:?}", seen.calls);
        assert_eq!(pre[0]["payload"], "document");
        assert_eq!(pre[0]["lease_secs"], 60);
        assert_eq!(pre[0]["agent_type"], "render");
        assert_eq!(pre[0]["tenant"], "tenant_a");
        assert!(
            pre[0]["worker_id"]
                .as_str()
                .unwrap()
                .starts_with("replica/"),
            "{pre:?}"
        );
        // The replica holds the bundle in its environment.
        assert_eq!(seen.envs.len(), 1);
        assert!(
            seen.envs[0]["MELT_INITIAL_TASK"].contains("task-1"),
            "{:?}",
            seen.envs
        );
        // The outcome is printed by the scheduler, with the task and never the token or the bundle.
        assert!(
            seen.reported.iter().any(
                |l| l.starts_with("render: initial task carried to replica/")
                    && l.ends_with("task task-1")
            ),
            "{:?}",
            seen.reported
        );
    }

    #[test]
    fn a_spec_without_the_key_makes_no_preclaim_call_and_prints_no_outcome() {
        let seen = launch(NO_KEY, Some(bundle("task-1")), |_| {}).unwrap();
        assert!(
            seen.calls.iter().all(|(op, _)| op != "scheduler.preclaim"),
            "{:?}",
            seen.calls
        );
        assert!(!seen.envs[0].contains_key("MELT_INITIAL_TASK"));
        assert!(seen.reported.is_empty(), "{:?}", seen.reported);
    }

    #[test]
    fn each_launch_refusal_is_printed_by_name_and_the_launch_continues_as_register_then_claim() {
        for name in ["hash_mismatch", "over_bound", "no_source", "no_task"] {
            let seen = launch(KEY, Some(json!({ "refused": name })), |_| {}).unwrap();
            let line = seen
                .reported
                .iter()
                .find(|l| l.contains("initial task refused for replica/"))
                .unwrap_or_else(|| panic!("{name}: {:?}", seen.reported));
            assert!(line.contains(&format!(": {name},")), "{line}");
            assert!(line.contains("register-then-claim"), "{line}");
            assert_eq!(seen.envs.len(), 1, "{name}: the launch continued");
            assert!(!seen.envs[0].contains_key("MELT_INITIAL_TASK"), "{name}");
        }
        // No source reachable at all: the server does not offer the op.
        let seen = launch(KEY, None, |_| {}).unwrap();
        assert!(
            seen.reported.iter().any(|l| l.contains(": no_source,")),
            "{:?}",
            seen.reported
        );
        // A provider that cannot deliver a launch environment: found out first, nothing claimed.
        let seen = launch(KEY, Some(bundle("task-1")), |d| d.no_launch_env = true).unwrap();
        assert!(
            seen.reported.iter().any(|l| l.contains(": no_channel,")),
            "{:?}",
            seen.reported
        );
        assert!(
            seen.calls.iter().all(|(op, _)| op != "scheduler.preclaim"),
            "no_channel claims nothing: {:?}",
            seen.calls
        );
        assert_eq!(seen.envs.len(), 1);
    }

    #[test]
    fn a_scheduler_process_that_cannot_supply_a_source_refuses_the_option_by_name() {
        let e = launch(KEY, Some(bundle("task-1")), |d| d.no_initial_source = true)
            .err()
            .expect("the option is refused, not dropped");
        assert!(e.contains("services.render.scale.initial_task"), "{e}");
        assert!(e.contains("cannot supply an initial task source"), "{e}");
        assert!(e.contains("not dropped"), "{e}");
        // A spec without the key never asks for a source.
        launch(NO_KEY, None, |d| d.no_initial_source = true).expect("no key, no source needed");
    }

    /// Defeat run: with the source left out and its refusal swallowed, the option is dropped silently and the
    /// named-refusal test above fails (it expects the error this run does not give).
    #[test]
    fn defeat_run_with_the_source_left_out_and_swallowed_the_named_refusal_does_not_appear() {
        super::tests::TEST_DROP_SOURCE_REFUSAL.with(|d| d.set(true));
        let r = launch(KEY, Some(bundle("task-1")), |d| d.no_initial_source = true);
        super::tests::TEST_DROP_SOURCE_REFUSAL.with(|d| d.set(false));
        let seen = r.expect("the swallowed refusal lets the run go on");
        assert!(
            !seen.envs[0].contains_key("MELT_INITIAL_TASK"),
            "the option was dropped silently"
        );
        assert!(
            seen.reported.is_empty(),
            "and nothing was printed about it: {:?}",
            seen.reported
        );
    }

    #[test]
    fn the_key_reaches_the_wire_config_and_leaves_the_template_and_fingerprint_unchanged() {
        let dir = tmp("melt-manifest-key-cfg");
        let with = crate::native_deploy::wire_configs(&scaled_spec(&dir.0, KEY)).unwrap();
        let without = crate::native_deploy::wire_configs(&scaled_spec(&dir.0, NO_KEY)).unwrap();
        assert_eq!(
            with[0].initial_task,
            Some(InitialTaskOption {
                payload: "document".into(),
                lease_secs: 60
            })
        );
        assert_eq!(without[0].initial_task, None);
        // The key is outside what the provider sees and what the spec digest covers.
        assert_eq!(
            melt_runtime::native::spec_digest(&with[0].template),
            melt_runtime::native::spec_digest(&without[0].template)
        );
        assert_eq!(with[0].fingerprint, without[0].fingerprint);
    }
}

/// The proof on a real queue (Postgres, mutual-TLS QUIC, the real `WorkerApiServer` with a payload source) and a
/// real `melt_worker::Worker` over that transport: `run_scaled` from a spec with `scale.initial_task`, a queued
/// task, the scheduler launching a replica on the provider double, and that worker running its first task. The
/// pre-claim goes through the controller client to the real API server. Not a separate worker process, not the
/// fastenv native launcher: the double hands the launch environment to the test, which starts the worker with it.
#[cfg(test)]
mod manifest_key_on_real_queue {
    use super::tests::{fast, scaled_spec, test_deps, tmp, Dbl, Pki};
    use super::*;
    use melt_core::Redacted;
    use melt_data::init::{default_roles_for, run, InitPlan};
    use melt_pg::{ConnectOptions, Connection, Pool};
    use melt_queue::api::{ControllerBinding, WorkerApiHandler, WorkerApiServer};
    use melt_queue::payload::{PayloadKey, PayloadSource, SinkError, StoredPayload};
    use melt_queue::{apply, NewTask, Queue};
    use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
    use melt_worker::replica_lease::{
        identity_from_lease, ENV_CRED_SCOPE, ENV_CRED_SOCKET, ENV_TENANT,
    };
    use melt_worker::{
        Cancel, Handler, InitialTask, Outcome, Shutdown, Task, Worker, WorkerConfig,
    };
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::time::Instant;

    fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: user.into(),
            password: Redacted::new(pw.into()),
            database: db.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        }
    }

    /// One payload per task id, SHA-256 declared.
    #[derive(Default)]
    struct MemSource(Mutex<BTreeMap<String, Vec<u8>>>);

    impl PayloadSource for MemSource {
        fn open(&self, key: &PayloadKey) -> Result<Option<StoredPayload>, SinkError> {
            Ok(self.0.lock().unwrap().get(&key.task_id).map(|b| {
                let sha256 = Sha256::digest(b)
                    .iter()
                    .map(|x| format!("{x:02x}"))
                    .collect();
                StoredPayload {
                    length: b.len() as u64,
                    sha256,
                    body: Box::new(std::io::Cursor::new(b.clone())),
                }
            }))
        }
    }

    /// Records, for each task the worker runs, how many `worker.claim` calls the API server had seen from it.
    struct Counting {
        handler: Arc<WorkerApiHandler>,
        worker: String,
        ran: Mutex<Vec<(String, u64)>>,
    }

    impl Handler for Counting {
        fn handle(&self, task: &Task) -> Outcome {
            self.ran
                .lock()
                .unwrap()
                .push((task.id.clone(), self.handler.claim_calls_of(&self.worker)));
            Outcome::Done(Vec::new())
        }
        fn handle_with_output(
            &self,
            task: &Task,
            _cancel: &Cancel,
            _out: &melt_worker::PayloadOut<'_>,
        ) -> Outcome {
            self.handle(task)
        }
    }

    /// What one run saw.
    struct Run {
        task: String,
        /// The tasks the worker ran, in order, with the `worker.claim` calls it had made when each started.
        ran: Vec<(String, u64)>,
        /// The queue's own record of the task: status, attempts (one per claim), failures.
        row: (String, u32, u32),
        launch_env_had_bundle: bool,
        reported: Vec<String>,
    }

    /// `key`: the spec carries `scale.initial_task`. `drop_key`: the defeat run, the key dropped between the parse
    /// and the `WireConfig`. Returns `None` when the Postgres harness cannot start here.
    fn run_case(key: bool, drop_key: bool) -> Option<Run> {
        let pg = match std::panic::catch_unwind(|| shared().scope()) {
            Ok(s) => s,
            Err(_) if std::env::var("MELT_REQUIRE_REAL_QUEUE").as_deref() == Ok("1") => {
                panic!("the Postgres harness is required and not usable")
            }
            Err(_) => {
                fastenv::conformance::record_skip(
                    env!("CARGO_CRATE_NAME"),
                    "the Postgres harness cannot start here, so the real queue was not exercised",
                );
                return None;
            }
        };
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let admin = || {
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap()
        };
        apply(&mut admin()).unwrap();
        melt_queue::views::create_type_view(&mut admin(), "render", &pg.name("app_rw")).unwrap();
        let (app_user, app_db) = (pg.name("app_rw"), pg.name("superfield_app"));
        let (host, port) = (pg.host.to_string(), pg.port);
        let app = move || ConnectOptions {
            host: host.clone(),
            port,
            user: app_user.clone(),
            password: Redacted::new("pw".to_string()),
            database: app_db.clone(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        };
        let queue = Arc::new(Queue::new(Pool::new(app(), 8)));
        let handler =
            WorkerApiHandler::with_listen_connector(Arc::clone(&queue), None, move || {
                Connection::connect(&app())
            });
        let source = Arc::new(MemSource::default());
        handler.set_payload_source(Arc::clone(&source) as Arc<dyn PayloadSource>);
        let pki = Pki::new();
        let (server_id, ctrl_id) = (pki.issue("api"), pki.issue("controller"));
        let mut server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &server_id,
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        handler.enroll_controller(
            ctrl_id.fingerprint(),
            ControllerBinding {
                tenant: "tenant_a".into(),
            },
        );
        let task = queue
            .enqueue(&NewTask::new(
                "render",
                "make_doc",
                &json!({ "doc_id": "a" }),
                "a",
            ))
            .unwrap()
            .id;
        source
            .0
            .lock()
            .unwrap()
            .insert(task.clone(), b"the document the first task reads".to_vec());

        let dbl = Dbl::default();
        let deps = test_deps(&dbl, server.local_addr(), ctrl_id, &pki);
        let dir = tmp("melt-manifest-key-real");
        let spec = scaled_spec(
            &dir.0,
            if key {
                "    scale: {min: 0, max: 1, initial_task: {payload: document, lease_secs: 60}}\n"
            } else {
                "    scale: {min: 0, max: 1}\n"
            },
        );
        crate::native_deploy::DEFEAT_DROP_INITIAL_TASK.with(|d| d.set(drop_key));

        let stop = AtomicBool::new(false);
        let counting: Mutex<Option<Arc<Counting>>> = Mutex::new(None);
        let worker_stop = Shutdown::new();
        let worker_thread: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
        let had_bundle = AtomicBool::new(false);
        let observe = |_: &str, _: &TickReport, _: &[OrphanFinding]| {
            if counting.lock().unwrap().is_none() {
                if let Some((id, inc)) = dbl.running().first().cloned() {
                    // The provider delivers the launch environment: the worker starts with exactly it.
                    let env = dbl.env_of(&inc);
                    let (identity, trust) = identity_from_lease(
                        std::path::Path::new(&env[ENV_CRED_SOCKET]),
                        &env[ENV_CRED_SCOPE],
                    )
                    .unwrap();
                    let initial = env
                        .get("MELT_INITIAL_TASK")
                        .map(|v| InitialTask::parse(v).unwrap());
                    had_bundle.store(initial.is_some(), Ordering::SeqCst);
                    let api = Arc::new(
                        melt_worker::QuicWorkerApi::connect(
                            server.local_addr(),
                            "localhost",
                            &identity,
                            &trust,
                            WorkerScope {
                                tenant: env[ENV_TENANT].clone(),
                                agent_type: env["MELT_AGENT_TYPE"].clone(),
                                worker_id: id.clone(),
                                incarnation: inc.to_string(),
                            },
                        )
                        .unwrap(),
                    );
                    let c = Arc::new(Counting {
                        handler: Arc::clone(&handler),
                        worker: id.clone(),
                        ran: Mutex::new(Vec::new()),
                    });
                    let cfg = WorkerConfig {
                        agent_type: "render".into(),
                        worker_id: id,
                        max_concurrent: 1,
                        claim_secs: 60,
                        drain_secs: 2,
                        poll_ms: 100,
                        incarnation: Some(inc.to_string()),
                        report_ms: 100,
                    };
                    let w = Worker::new(cfg, api, Arc::clone(&c)).with_initial_task(initial);
                    let ws = worker_stop.clone();
                    *worker_thread.lock().unwrap() =
                        Some(std::thread::spawn(move || drop(w.run(&ws))));
                    *counting.lock().unwrap() = Some(c);
                }
            }
            if counting
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| !c.ran.lock().unwrap().is_empty())
            {
                stop.store(true, Ordering::SeqCst);
            }
            deps.clock.pass();
        };
        let out = crate::native_deploy::run_scaled(&spec, &deps, &stop, &observe, fast);
        crate::native_deploy::DEFEAT_DROP_INITIAL_TASK.with(|d| d.set(false));
        out.unwrap();
        let c = counting.into_inner().unwrap().expect("a replica started");
        // The task completes before the worker is stopped: its claim is then the queue's record.
        let row = || {
            let r = admin()
                .query(
                    &format!("select status, attempts::text, failures::text from task_queue where id = '{task}'::uuid"),
                    &[],
                )
                .unwrap();
            let r = &r.rows[0];
            (
                r[0].clone().unwrap(),
                r[1].as_deref().unwrap().parse::<u32>().unwrap(),
                r[2].as_deref().unwrap().parse::<u32>().unwrap(),
            )
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while row().0 != "completed" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        worker_stop.trigger();
        if let Some(t) = worker_thread.lock().unwrap().take() {
            let _ = t.join();
        }
        let ran = c.ran.lock().unwrap().clone();
        let reported = deps.reported.lock().unwrap().clone();
        server.shutdown();
        let row = row();
        Some(Run {
            task,
            ran,
            row,
            launch_env_had_bundle: had_bundle.load(Ordering::SeqCst),
            reported,
        })
    }

    /// With the key: the woken worker runs its first task with zero `worker.claim` calls, and the queue records
    /// exactly one claim (attempt 1, made by the pre-claim). The error is what the defeat run fails on.
    fn zero_claim(r: &Run) -> Result<(), String> {
        let (first, claims) = r.ran.first().ok_or("no task ran")?;
        if *first != r.task || *claims != 0 {
            return Err(format!(
                "the first task run was {first} after {claims} claim calls (the queued task is {})",
                r.task
            ));
        }
        if r.row != ("completed".into(), 1, 0) {
            return Err(format!("the queue recorded {:?}, not one claim", r.row));
        }
        Ok(())
    }

    #[test]
    fn melt_deploy_with_the_key_runs_the_first_task_with_zero_claim_calls_and_one_recorded_claim() {
        let Some(r) = run_case(true, false) else {
            return;
        };
        assert!(
            r.launch_env_had_bundle,
            "the launch carried MELT_INITIAL_TASK"
        );
        zero_claim(&r).unwrap();
        assert!(
            r.reported.iter().any(
                |l| l.starts_with("render: initial task carried to replica/")
                    && l.ends_with(&format!("task {}", r.task))
            ),
            "the outcome is printed: {:?}",
            r.reported
        );
    }

    #[test]
    fn the_same_spec_without_the_key_makes_one_worker_claim_call_and_the_queue_records_one_claim() {
        let Some(r) = run_case(false, false) else {
            return;
        };
        assert!(!r.launch_env_had_bundle);
        let (first, claims) = &r.ran[0];
        assert_eq!(*first, r.task);
        assert_eq!(*claims, 1, "register-then-claim: one worker.claim call");
        assert_eq!(r.row, ("completed".into(), 1, 0), "one claim recorded");
        assert!(r.reported.is_empty(), "{:?}", r.reported);
    }

    /// Defeat run: with the key dropped between the parse and the `WireConfig`, the worker claims and the
    /// zero-claim proof fails.
    #[test]
    fn defeat_run_with_the_key_dropped_between_parse_and_wire_config_the_zero_claim_proof_fails() {
        let Some(r) = run_case(true, true) else {
            return;
        };
        assert!(!r.launch_env_had_bundle, "the launch carried nothing");
        let err = zero_claim(&r).expect_err("with the key dropped the worker must claim");
        assert!(err.contains("claim calls"), "{err}");
    }
}

#[cfg(test)]
#[path = "scheduler_real_recovery.rs"]
mod real_recovery;

#[cfg(test)]
#[path = "scheduler_ccsd_secrets.rs"]
mod ccsd_secrets;
