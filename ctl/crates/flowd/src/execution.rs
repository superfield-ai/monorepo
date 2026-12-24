//! Authority-owned execution attempts and provenance — the v2 engine
//! (`flowd-v2-execution-attempts-provenance`, `docs/flowd-transports.md`
//! §7.1/§8.1).
//!
//! ## What this module is
//!
//! [`AttemptEngine`] is flowd's half of the v2 execution surface. It
//! preserves the one-workflow, one-slot, shared-worktree sequential
//! semantics of `crates/ci/src/workflow.rs` — one admitted **execution
//! attempt** reserves one execution slot and owns one isolated shared
//! workspace for its whole lifetime, and only the next manifest step is ever
//! accepted — while moving the authoritative ownership from the client into
//! the daemon:
//!
//! - **Resolved, not echoed**: the project registry (policy.yaml
//!   `projects:`), the registered repository, the immutable source object,
//!   the workflow, commands, defaults, allowed parameters, environment
//!   references, mounts, network rules and runtime profile are all resolved
//!   by the engine. Caller-supplied hashes and rendered commands are
//!   expectations to compare, never trusted facts.
//! - **One slot, one workspace, one complete attempt**: a retry starts a
//!   fresh workspace and a complete attempt; a failed, cancelled or
//!   abandoned attempt cannot become passing by resubmitting a step.
//! - **Confined builders**: Dockerfile/dependency preparation runs in a
//!   separately confined builder without authority-host mounts, candidate
//!   hooks or filters, Docker control credentials, or push credentials;
//!   recipe, context, base image, result digest, entrypoint and platform
//!   are recorded.
//! - **Canonical evidence inputs**: both the caller intent and the resolved
//!   manifest are committed as restricted RFC 8785 JCS digests
//!   (`forge_flowd_protocol::jcs`), with explicit defaults, bounded
//!   integers, duplicate-key rejection and no secrets in public manifests.
//! - **Exact merge-candidate binding**: a protected gate tests the exact
//!   candidate object intended for the destination ref, fetched from the
//!   registered repository only (an allowed staging ref); arbitrary
//!   repository URLs, host paths and artifact uploads are refused by
//!   construction — the engine never accepts a repository from the caller.
//!
//! This feature *prepares evidence inputs*; signing cross-node receipts and
//! pushing protected refs belong to `flowd-v2-peer-receipts-protected-push`.
//!
//! ## Where the machine boundary is
//!
//! The engine is synchronous std code called from the tonic service (the
//! gRPC handlers call [`ExecutionBackend`]). All mutations go through the
//! durable store (file-per-object, atomic) before they are acknowledged, so
//! a crash between an effect and its reply is reconciled at startup
//! ([`AttemptEngine::reconcile`]) rather than forgotten.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use forge_core::SandboxConfig;
use forge_flowd_proto_grpc::DurableStore;
use forge_flowd_protocol::{
    AttemptRecord, AttemptState, AttemptStatus, AttemptStep, AttemptStepStatus,
    BeginExecutionIntent, BeginExecutionOutcome, BuildProvenance, CandidateBinding,
    CandidateRequest, ExecutionBackend, ExecutionManifest, ExecutionSpec, OperationId,
    ProtocolError, RegisteredProject, SecretReference, StepSubmissionOutcome, StopCause,
    SubmitStepIntent,
};

use crate::attempt_state::RuntimeSupervisor;
use crate::profile_limits::{ExecutionProfile, ExecutionProfiles, RuntimeCapabilities};

/// How one manifest step is executed. The production runner confines the
/// step in the attempt's image; tests inject a local-process runner so the
/// attempt state machine is exercised on hosts without Docker.
pub trait AttemptStepRuntime: Send + Sync {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
        max_output_bytes: u64,
    ) -> Result<StepRun, String>;

    /// Which hard limits this runtime can enforce
    /// (`crate::profile_limits::admit`). A local-process fake enforces
    /// nothing hard but also confines nothing shared, so it answers "all";
    /// the Docker runner probes the daemon.
    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities::enforcing_all()
    }

    /// What runs a step, for the attempt record (`StepRunFacts::runtime`). The prototype step runtime answers
    /// `fastenv_exec`.
    fn kind(&self) -> &'static str {
        "docker"
    }

    /// The runtime's own account of the step that just ended under `label`, as JSON text, taken once. `None`
    /// when the runtime writes none.
    fn take_account(&self, _label: &str) -> Option<String> {
        None
    }

    /// Refuse a step of a flow file that asks this runtime for something it never gives, by a stable name.
    /// `None` when the runtime decides such an ask at run time, as Docker does through the operator's grants.
    fn refuse_asks(
        &self,
        _step: &str,
        _secrets: &[String],
        _capabilities: &[String],
    ) -> Option<String> {
        None
    }
}

/// What running one step produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRun {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub failed_command: Option<String>,
    /// The runtime stopped the step because retained output exceeded the
    /// budget it was given.
    pub output_exhausted: bool,
}

/// The production runner: the same confined `docker run` path the v1
/// daemon's `run_step_commands` uses, with the workspace as the only bind
/// mount and the attempt's label on every container.
#[derive(Debug, Default)]
pub struct ConfinedStepRunner;

impl AttemptStepRuntime for ConfinedStepRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
        max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        confined_run(
            command,
            workspace,
            sandbox,
            env,
            label,
            max_output_bytes,
            None,
        )
    }

    /// Probed once per process: `docker info` does not change under a
    /// running daemon, and admission must not pay for it per attempt.
    fn capabilities(&self) -> RuntimeCapabilities {
        static PROBED: std::sync::OnceLock<RuntimeCapabilities> = std::sync::OnceLock::new();
        PROBED
            .get_or_init(RuntimeCapabilities::probe_docker)
            .clone()
    }
}

/// Run one attempt command in its container. `approve` sees the final argv first.
pub(crate) fn confined_run(
    command: &str,
    workspace: &Path,
    sandbox: &SandboxConfig,
    env: &[(String, String)],
    label: &str,
    max_output_bytes: u64,
    approve: Option<crate::spawn::ApproveArgv<'_>>,
) -> Result<StepRun, String> {
    let request = forge_core::bound::wire::RunStepRequest {
        protocol: 1,
        kind: "run_step".to_string(),
        step_id: "manifest-step".to_string(),
        capabilities: Vec::new(),
        secrets: Vec::new(),
        sandbox: Some(sandbox.clone()),
        commands: vec![command.to_string()],
        workdir: workspace.display().to_string(),
        env: env.to_vec(),
        cache: Vec::new(),
        cache_root: None,
        run_id: label.to_string(),
        project: String::new(),
        sha: String::new(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: None,
        // A manifest step is flowd's own work, not a client's run: there
        // is no caller trace to join.
        traceparent: None,
    };
    let result = crate::spawn::run_attempt_commands(
        &request,
        sandbox,
        workspace,
        label,
        max_output_bytes,
        approve,
    )?;
    Ok(StepRun {
        exit_code: result.exit_code,
        stdout: result.stdout,
        stderr: result.stderr,
        failed_command: result.failed_command,
        output_exhausted: result.output_exhausted,
    })
}

/// In-memory engine state rebuilt from the durable store at startup.
#[derive(Default)]
pub(crate) struct EngineState {
    /// project_id -> the one active execution attempt holding its slot.
    pub(crate) reservations: HashMap<String, OperationId>,
}

/// The authority-owned execution engine.
pub struct AttemptEngine {
    projects: Arc<HashMap<String, RegisteredProject>>,
    pub(crate) durable: Arc<DurableStore>,
    repos_root: PathBuf,
    pub(crate) run_root: PathBuf,
    pub(crate) state: Mutex<EngineState>,
    /// Serialize submissions and cancellation for each attempt. Without
    /// this, cancellation could free a slot and delete a workspace while a
    /// submitted step was still running in it.
    attempt_locks: Mutex<HashMap<OperationId, Weak<Mutex<()>>>>,
    pub(crate) step_runner: Arc<dyn AttemptStepRuntime>,
    pub(crate) docker_ready: Arc<dyn Fn() -> bool + Send + Sync>,
    pub(crate) clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub(crate) watchdog_manager: Arc<crate::watchdog::WatchdogManager>,
    /// The independent watchdog (`execution-watchdog`): armed before any
    /// runtime exists, renewed per step, disarmed on stop. The default is
    /// an in-process core with no enforcement; `main.rs` installs the
    /// real one (`crate::watchdog::production_watchdog`).
    pub(crate) attempt_watchdog: Arc<dyn crate::watchdog::AttemptWatchdog>,
    degraded: Arc<AtomicBool>,
    max_output_bytes: u64,
    pub(crate) receipt_key: Option<Arc<crate::receipt::ReceiptKey>>,
    /// Where confirmation of runtime termination comes from
    /// (`crate::attempt_state`). Production asks Docker by label.
    pub(crate) supervisor: Arc<dyn RuntimeSupervisor>,
    /// How long an attempt may stay `Reconciling` before it is `Unknown`.
    pub(crate) reconcile_budget_seconds: u64,
    /// How often [`AttemptEngine::start_reaper`]'s thread wakes to abandon
    /// expired leases. Production keeps the default; tests shorten it so a
    /// "lease expired, slot freed" assertion is not a race against a fixed
    /// sleep under a loaded CI host.
    pub(crate) reaper_interval: std::time::Duration,
    /// Attempts whose running step was asked to stop (`execution_cancel.rs`).
    cancel_requested: Mutex<HashSet<OperationId>>,
    /// Set by `start_reaper` or `arm_background_cancel`: lets a cancel hand
    /// workspace teardown to a background thread (`execution_cancel.rs`).
    self_ref: std::sync::OnceLock<Weak<AttemptEngine>>,
    /// Runs at the start of `remove_workspace` (tests slow removal down).
    #[cfg(test)]
    workspace_removal_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The install profile this node qualified for (`crate::profile`),
    /// stamped on every attempt record this engine creates.
    pub(crate) install_profile: forge_flowd_protocol::InstallProfile,
    /// The operator's `workflow_registration` entries, and the versions calls registered under them
    /// (`crate::workflow_versions`).
    pub(crate) registration_grants: Vec<crate::workflow_versions::RegistrationGrant>,
    pub(crate) versions: crate::workflow_versions::VersionStore,
    /// The operator's `workflow_secrets` entries. Without one, a registered version gets no secret.
    pub(crate) workflow_secret_grants: Vec<crate::workflow_versions::WorkflowSecretGrant>,
    /// The operator's `check_reuse` entries (`crate::check_reuse`).
    pub(crate) reuse_grants: Vec<crate::check_reuse::ReuseGrant>,
    /// The operator's `attempt_readers` entries (`crate::attempt_readers`).
    pub(crate) attempt_readers: Vec<crate::attempt_readers::AttemptReaders>,
    /// The operator's `hosted_projects` rule (`crate::hosted_projects`). `None` without one: nothing is admitted late.
    pub(crate) hosted: Option<crate::hosted_projects::HostedProjects>,
    /// Set only by the closed-account profile (`crate::closed_account`).
    pub(crate) protection: Option<Arc<crate::closed_account::ProtectionGuard>>,
    /// The projects whose `mode: enforce` was admitted at load (`crate::reuse_enforce`). Empty today.
    pub(crate) reuse_enforced: Vec<crate::reuse_enforce::EnforcedProject>,
    /// The commit this daemon was built from, an input of every reuse fingerprint.
    pub(crate) build_stamp: String,
    /// The configured execution profiles (`crate::profile_limits`); a
    /// project's `execution_profile` must name one of these at admission.
    profiles: ExecutionProfiles,
    /// Where manifest cache mounts live; `None` mounts no cache.
    cache_root: Option<PathBuf>,
    pub(crate) build_store: Option<crate::build_store_mounts::BuildStoreMounts>,
    /// `step_runtime.sharp_selection` ([`crate::sharp_selection`]). `None` runs every step of every run.
    pub(crate) sharp_selection: Option<crate::sharp_selection::SharpSelection>,
    /// `forgectl-ci-image-named-build-contexts`: the node's grant of named
    /// build contexts (flowd config `build_contexts`), name to host directory.
    build_context_grants: std::collections::BTreeMap<String, String>,
    /// Every call the gate run port received (tests).
    #[cfg(test)]
    pub(crate) gate_port_calls: std::sync::atomic::AtomicUsize,
    /// A defense a test takes away (tests).
    #[cfg(test)]
    pub(crate) gate_hooks: Mutex<GateHooks>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

include!("execution_validation.rs");
include!("execution_cancel.rs");
include!("gate_lane_ports.rs");

impl AttemptEngine {
    /// Build an engine over `projects` (from policy.yaml) with the durable
    /// store, the flowd-owned private-clone root and the flowd-owned
    /// attempt-workspace root.
    pub fn new(
        projects: HashMap<String, RegisteredProject>,
        durable: Arc<DurableStore>,
        repos_root: PathBuf,
        run_root: PathBuf,
    ) -> Self {
        let watchdog_manager =
            Arc::new(crate::watchdog::WatchdogManager::new(durable.storage_dir()));
        let attempt_watchdog: Arc<dyn crate::watchdog::AttemptWatchdog> = Arc::new(
            crate::watchdog::LocalAttemptWatchdog::in_dir(durable.storage_dir())
                .expect("local watchdog registry"),
        );
        let versions = crate::workflow_versions::VersionStore::new(
            durable.storage_dir().join("workflow-versions"),
        );
        AttemptEngine {
            registration_grants: Vec::new(),
            workflow_secret_grants: Vec::new(),
            reuse_grants: Vec::new(),
            attempt_readers: Vec::new(),
            hosted: None,
            protection: None,
            reuse_enforced: Vec::new(),
            build_stamp: forge_core::GIT_COMMIT.to_string(),
            versions,
            projects: Arc::new(projects),
            durable,
            repos_root,
            run_root,
            state: Mutex::new(EngineState::default()),
            attempt_locks: Mutex::new(HashMap::new()),
            step_runner: Arc::new(ConfinedStepRunner),
            cancel_requested: Mutex::new(HashSet::new()),
            self_ref: std::sync::OnceLock::new(),
            #[cfg(test)]
            workspace_removal_hook: Mutex::new(None),
            docker_ready: Arc::new(forge_sandbox::docker_available),
            clock: Arc::new(now_secs),
            watchdog_manager,
            attempt_watchdog,
            degraded: Arc::new(AtomicBool::new(false)),
            max_output_bytes: crate::output::DEFAULT_MAX_OUTPUT_BYTES,
            receipt_key: None,
            supervisor: Arc::new(crate::attempt_state::DockerRuntimeSupervisor),
            reconcile_budget_seconds: crate::attempt_state::DEFAULT_RECONCILE_BUDGET_SECONDS,
            reaper_interval: std::time::Duration::from_secs(5),
            install_profile: forge_flowd_protocol::InstallProfile::default(),
            profiles: ExecutionProfiles::default(),
            cache_root: None,
            build_store: None,
            sharp_selection: None,
            build_context_grants: Default::default(),
            #[cfg(test)]
            gate_port_calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            gate_hooks: Mutex::new(GateHooks::default()),
        }
    }

    /// Run Sharp's trace for a run that names a trunk commit ([`crate::sharp_selection`]).
    pub fn with_sharp_selection(
        mut self,
        selection: Option<crate::sharp_selection::SharpSelection>,
    ) -> Self {
        self.sharp_selection = selection;
        self
    }

    /// Bind each owner's store of compiled crates into every step ([`crate::build_store_mounts`]).
    pub fn with_build_store(
        mut self,
        store: Option<crate::build_store_mounts::BuildStoreMounts>,
    ) -> Self {
        self.build_store = store;
        self
    }

    /// Mount manifest caches under `cache_root`, partitioned by project and
    /// trust profile. Without it no cache is mounted.
    pub fn with_cache_root(mut self, cache_root: PathBuf) -> Self {
        self.cache_root = Some(cache_root);
        self
    }

    /// Grant named build contexts to `dockerfile:` image builds.
    pub fn with_build_context_grants(
        mut self,
        grants: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.build_context_grants = grants;
        self
    }

    /// Install the configured execution profiles (`execution_profiles:`).
    pub fn with_execution_profiles(mut self, profiles: ExecutionProfiles) -> Self {
        self.profiles = profiles;
        self
    }

    /// The profile a record was admitted under. Admission guarantees the
    /// name resolves; a record from before profiles existed gets the
    /// built-in default rather than no limit.
    pub(crate) fn profile_for(&self, name: &str) -> ExecutionProfile {
        self.profiles
            .get(name)
            .cloned()
            .unwrap_or_else(crate::profile_limits::ci_small)
    }

    /// Remove an attempt's delivered secret files (idempotent).
    pub(crate) fn remove_secret_dir(&self, execution_id: OperationId) {
        crate::secret_delivery::remove_dir_for(&self.run_root, execution_id);
    }

    /// Set how often the background reaper wakes (tests). Default 5s.
    pub fn with_reaper_interval(mut self, interval: std::time::Duration) -> Self {
        self.reaper_interval = interval;
        self
    }

    /// Inject a dedicated Ed25519 receipt signing key (§7.2).
    pub fn with_receipt_key(mut self, key: Arc<crate::receipt::ReceiptKey>) -> Self {
        self.receipt_key = Some(key);
        self
    }

    /// Record the install profile this node qualified for at startup
    /// (`protected-install-profile`); every attempt record carries it.
    pub fn with_install_profile(mut self, profile: forge_flowd_protocol::InstallProfile) -> Self {
        self.install_profile = profile;
        self
    }

    /// Run every attempt under the closed-account profile: its own step runner, and a verdict before each signature.
    pub fn with_protection(mut self, guard: Arc<crate::closed_account::ProtectionGuard>) -> Self {
        self.step_runner = Arc::new(crate::closed_account::ClosedStepRunner::new(
            Arc::clone(&guard),
            self.run_root.clone(),
            self.repos_root.clone(),
        ));
        self.protection = Some(guard);
        self
    }

    /// State the commit this daemon was built from (tests). Production keeps the build's own stamp.
    pub fn with_build_stamp(mut self, stamp: &str) -> Self {
        self.build_stamp = stamp.to_string();
        self
    }

    /// Take the operator's `workflow_registration`, `check_reuse` and `attempt_readers` entries. Without one, no call
    /// registers a workflow, no reuse is predicted, and only its owner reads an attempt.
    pub fn with_policy(mut self, policy: &crate::config::PolicyConfig) -> Self {
        self.registration_grants = policy.workflow_registration.clone();
        self.workflow_secret_grants = policy.workflow_secrets.clone();
        self.reuse_grants = policy.check_reuse.clone();
        self.attempt_readers = policy.attempt_readers.clone();
        // Plan: forge prototype plan, owner decision 21 (23 December 2026): hosted projects (`crate::hosted_projects`).
        // Intent: the engine admits a project that a trusted host started after flowd did.
        // Approach: the rule travels with the rest of the policy. Absent, `hosted` stays `None`.
        // Status: implemented, compile only, untested.
        self.hosted = policy
            .hosted_projects
            .clone()
            .map(crate::hosted_projects::HostedProjects::new);
        self
    }

    /// The durable store this engine journals through.
    pub fn durable(&self) -> &Arc<DurableStore> {
        &self.durable
    }

    /// Inject a step runner (tests). The default is [`ConfinedStepRunner`].
    pub fn with_step_runner(mut self, runner: Arc<dyn AttemptStepRuntime>) -> Self {
        self.step_runner = runner;
        self
    }

    /// Inject the Docker-availability probe (tests). The default asks the
    /// host's docker.
    pub fn with_docker_probe(mut self, probe: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.docker_ready = probe;
        self
    }

    /// Inject a clock (tests). The default is wall time.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    /// Inject a watchdog manager (tests).
    pub fn with_watchdog_manager(mut self, wm: Arc<crate::watchdog::WatchdogManager>) -> Self {
        self.watchdog_manager = wm;
        self
    }

    /// Install the independent attempt watchdog (`main.rs`, tests).
    pub fn with_attempt_watchdog(
        mut self,
        watchdog: Arc<dyn crate::watchdog::AttemptWatchdog>,
    ) -> Self {
        self.attempt_watchdog = watchdog;
        self
    }

    /// The independent attempt watchdog in use.
    pub fn attempt_watchdog(&self) -> &Arc<dyn crate::watchdog::AttemptWatchdog> {
        &self.attempt_watchdog
    }

    /// Set maximum allowed output bytes.
    pub fn with_max_output_bytes(mut self, bytes: u64) -> Self {
        self.max_output_bytes = bytes;
        self
    }

    /// Whether the executor runtime is currently marked degraded.
    pub fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
    }

    /// Mark the executor degraded or healthy.
    pub fn set_degraded(&self, val: bool) {
        self.degraded.store(val, Ordering::SeqCst);
    }

    /// Reference to the watchdog manager.
    pub fn watchdog_manager(&self) -> &Arc<crate::watchdog::WatchdogManager> {
        &self.watchdog_manager
    }

    pub(crate) fn project(&self, project_id: &str) -> Result<&RegisteredProject, ProtocolError> {
        if let Some(project) = self.projects.get(project_id) {
            return Ok(project);
        }
        // Plan: forge prototype plan, owner decision 21 (23 December 2026): hosted projects (`crate::hosted_projects`).
        // Intent: a project of `projects:` always wins. Only a miss asks the hosted rule.
        // Approach: the rule answers `None` for an id that cannot be a hosted project's, and the refusal is the old one.
        // Status: implemented, compile only, untested.
        match self.hosted.as_ref().and_then(|h| h.admit(project_id)) {
            Some(Ok(project)) => Ok(project),
            Some(Err(why)) => Err(ProtocolError::PolicyDenied(format!(
                "project not registered: {project_id}: {why}"
            ))),
            None => Err(ProtocolError::PolicyDenied(format!(
                "project not registered: {}",
                project_id
            ))),
        }
    }

    /// Whether `projects:` of policy.yaml registers `project_id` (`crate::hosted_projects` asks).
    pub(crate) fn is_static_project(&self, project_id: &str) -> bool {
        self.projects.contains_key(project_id)
    }

    pub(crate) fn attempt_lock(&self, execution_id: OperationId) -> Arc<Mutex<()>> {
        let mut locks = self.attempt_locks.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&execution_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(execution_id, Arc::downgrade(&lock));
        lock
    }

    /// Reserve the project's one execution slot. The reservation is
    /// in-memory; the durable record written later is what survives a
    /// restart (`reconcile`).
    pub(crate) fn reserve_slot(
        &self,
        project_id: &str,
        execution_id: OperationId,
    ) -> Result<(), ProtocolError> {
        if self.is_degraded() {
            return Err(ProtocolError::ResourceExhausted(
                "executor runtime capacity is degraded or uncertain; new admissions refused until reconciliation"
                    .to_string(),
            ));
        }
        let mut state = self.state.lock().unwrap();
        if let Some(existing) = state.reservations.get(project_id) {
            // An attempt whose outcome is unknown holds the slot until its runtime is confirmed gone. Waiting alone
            // may never free it, so the refusal names the call that asks for it.
            let unknown = self
                .load(*existing)
                .is_ok_and(|r| r.state() == AttemptState::Unknown);
            let how = if unknown {
                "; its outcome is unknown, and CancelExecution of that attempt ends it once its runtime is confirmed gone"
            } else {
                ""
            };
            return Err(ProtocolError::ResourceExhausted(format!(
                "one execution slot per project: attempt {} still holds the {} slot; retry with backoff{how}",
                existing, project_id
            )));
        }
        state
            .reservations
            .insert(project_id.to_string(), execution_id);
        Ok(())
    }

    pub(crate) fn release_slot(&self, project_id: &str, execution_id: OperationId) {
        let mut state = self.state.lock().unwrap();
        if state.reservations.get(project_id) == Some(&execution_id) {
            state.reservations.remove(project_id);
        }
    }

    pub(crate) fn load(&self, execution_id: OperationId) -> Result<AttemptRecord, ProtocolError> {
        self.durable
            .load_attempt(&execution_id)
            .map_err(|e| ProtocolError::Unavailable(format!("durable store: {}", e)))?
            .ok_or_else(|| {
                ProtocolError::InvalidRequest(format!("execution not found: {}", execution_id))
            })
    }

    pub(crate) fn save(&self, record: &AttemptRecord) -> Result<(), ProtocolError> {
        self.durable
            .save_attempt(record)
            .map_err(|e| ProtocolError::Unavailable(format!("durable store: {}", e)))
    }

    /// Transition the execution's operation record (the one the handler
    /// durably admitted) and write an event, so the operation journal and
    /// the attempt record tell the same story.
    pub(crate) fn transition_operation(
        &self,
        execution_id: OperationId,
        status: forge_flowd_protocol::OperationStatus,
    ) {
        let _ = self
            .durable
            .transition_operation_status(&execution_id, status);
    }

    pub(crate) fn append_event(&self, execution_id: OperationId, payload: serde_json::Value) {
        let _ = self.durable.append_event(
            &execution_id,
            forge_flowd_protocol::EventKind::StateChange,
            payload,
        );
    }

    pub(crate) fn clone_path(&self, project_id: &str) -> PathBuf {
        self.repos_root.join(project_id)
    }

    /// The registered repository's clone. A missing clone is created with
    /// `git clone --bare` from the *registered* repository — never from
    /// anything the caller nominated.
    fn ensure_clone(&self, project: &RegisteredProject) -> Result<PathBuf, ProtocolError> {
        let clone = self.clone_path(&project.project_id);
        if !clone.exists() {
            std::fs::create_dir_all(&self.repos_root).map_err(|e| {
                ProtocolError::ExecutionFailed(format!(
                    "cannot create repos root {}: {}",
                    self.repos_root.display(),
                    e
                ))
            })?;
            let result = forge_git::run_in(
                "git",
                &[
                    "clone",
                    "--bare",
                    &project.repository,
                    clone.to_str().unwrap_or_default(),
                ],
                None,
            );
            if !result.exit_ok {
                return Err(ProtocolError::ExecutionFailed(format!(
                    "cannot clone registered repository {}: {}",
                    project.repository, result.stderr
                )));
            }
        }
        Ok(clone)
    }

    /// Fetch every ref of the registered repository into the private clone,
    /// so a source object that has not been seen yet can be resolved.
    fn fetch_registered(&self, project: &RegisteredProject) -> Result<(), ProtocolError> {
        let clone = self.clone_path(&project.project_id);
        let result = forge_git::run_in(
            "git",
            &[
                "-C",
                clone.to_str().unwrap_or_default(),
                "fetch",
                &project.repository,
                "+refs/heads/*:refs/flowd/remote/*",
            ],
            None,
        );
        if !result.exit_ok {
            return Err(ProtocolError::ExecutionFailed(format!(
                "cannot fetch registered repository {}: {}",
                project.repository, result.stderr
            )));
        }
        Ok(())
    }

    fn valid_oid(oid: &str) -> bool {
        oid.len() == 40 || oid.len() == 64
    }

    fn object_format(&self, clone: &Path, oid: &str) -> Result<String, ProtocolError> {
        if oid.len() == 64 {
            return Ok("sha256".to_string());
        }
        if oid.len() == 40 {
            return Ok("sha1".to_string());
        }
        let result = forge_git::run_in(
            "git",
            &[
                "-C",
                clone.to_str().unwrap_or_default(),
                "rev-parse",
                "--show-object-format",
            ],
            None,
        );
        if result.exit_ok {
            let format = result.stdout.trim().to_string();
            if format == "sha256" {
                return Ok("sha256".to_string());
            }
        }
        Ok("sha1".to_string())
    }

    /// Verify that the immutable source object exists in the registered
    /// repository (fetching first when needed) and return its object format.
    pub(crate) fn resolve_source(
        &self,
        project: &RegisteredProject,
        oid: &str,
    ) -> Result<String, ProtocolError> {
        if !Self::valid_oid(oid) || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ProtocolError::InvalidRequest(format!(
                "source object id is not a git object id: {}",
                oid
            )));
        }
        let clone = self.ensure_clone(project)?;
        let clone_str = clone.to_str().unwrap_or_default();
        let cat = forge_git::run_in(
            "git",
            &[
                "-C",
                clone_str,
                "cat-file",
                "-e",
                &format!("{}^{{commit}}", oid),
            ],
            None,
        );
        if !cat.exit_ok {
            // The object may simply not have been fetched yet.
            self.fetch_registered(project)?;
            let retry = forge_git::run_in(
                "git",
                &[
                    "-C",
                    clone_str,
                    "cat-file",
                    "-e",
                    &format!("{}^{{commit}}", oid),
                ],
                None,
            );
            if !retry.exit_ok {
                return Err(ProtocolError::InvalidRequest(format!(
                    "source object {} not found in the registered repository {}",
                    oid, project.repository
                )));
            }
        }
        self.object_format(&clone, oid)
    }

    /// Create the attempt's isolated shared workspace: a detached worktree
    /// of the exact source object in flowd's own execution storage, with
    /// candidate hooks disabled and submodules refused unless policy
    /// explicitly allows them.
    fn create_workspace(
        &self,
        project: &RegisteredProject,
        execution_id: OperationId,
        oid: &str,
    ) -> Result<(String, String), ProtocolError> {
        let clone = self.clone_path(&project.project_id);
        let workspace = self
            .run_root
            .join("attempts")
            .join(execution_id.to_string());
        std::fs::create_dir_all(workspace.parent().unwrap_or(&self.run_root)).map_err(|e| {
            ProtocolError::ExecutionFailed(format!(
                "cannot create attempts root {}: {}",
                self.run_root.display(),
                e
            ))
        })?;
        let result = forge_git::run_in(
            "git",
            &[
                "-C",
                clone.to_str().unwrap_or_default(),
                "worktree",
                "add",
                "--detach",
                workspace.to_str().unwrap_or_default(),
                oid,
            ],
            None,
        );
        if !result.exit_ok {
            return Err(ProtocolError::ExecutionFailed(format!(
                "cannot create attempt workspace for {}: {}",
                oid, result.stderr
            )));
        }
        let hooks = forge_git::run_in(
            "git",
            &[
                "-C",
                workspace.to_str().unwrap_or_default(),
                "config",
                "core.hooksPath",
                "/dev/null",
            ],
            None,
        );
        if !hooks.exit_ok {
            return Err(ProtocolError::ExecutionFailed(
                "cannot disable candidate hooks in the attempt workspace".to_string(),
            ));
        }
        if workspace.join(".gitmodules").exists() && !project.allow_submodules {
            let _ = forge_git::git_worktree_remove_in(
                clone.to_str().unwrap_or_default(),
                workspace.to_str().unwrap_or_default(),
            );
            return Err(ProtocolError::PolicyDenied(
                "the candidate declares submodules and the execution policy does not allow them: \
                 submodule fetching is disabled in preparation"
                    .to_string(),
            ));
        }
        let object_format = self.object_format(&clone, oid)?;
        Ok((workspace.display().to_string(), object_format))
    }

    pub(crate) fn remove_workspace(
        &self,
        project_id: &str,
        execution_id: OperationId,
    ) -> Result<(), String> {
        #[cfg(test)]
        {
            let hook = self.workspace_removal_hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        let workspace = self
            .run_root
            .join("attempts")
            .join(execution_id.to_string());
        let clone = self.clone_path(project_id);
        // Git run inside the workspace would obey what a step wrote there.
        if self.protection.is_some() {
            if workspace.exists() {
                std::fs::remove_dir_all(&workspace)
                    .map_err(|e| format!("failed to remove workspace directory: {e}"))?;
            }
            forge_git::git_worktree_prune_in(clone.to_str().unwrap_or_default());
            return Ok(());
        }
        if workspace.join(".git").exists() {
            let res = forge_git::git_worktree_remove_in(
                clone.to_str().unwrap_or_default(),
                workspace.to_str().unwrap_or_default(),
            );
            if !res {
                return Err("failed to remove git worktree".to_string());
            }
            forge_git::git_worktree_prune_in(clone.to_str().unwrap_or_default());
        }
        if workspace.exists() {
            std::fs::remove_dir_all(&workspace)
                .map_err(|e| format!("failed to remove workspace directory: {}", e))?;
        }
        Ok(())
    }

    /// The step image: the built image when preparation built one, else the
    /// registered image (which for a gate run is a plain tag by
    /// construction — a `dockerfile:` spec always goes through the
    /// builder).
    fn step_image(&self, project: &RegisteredProject, manifest: &ExecutionManifest) -> String {
        manifest
            .build
            .as_ref()
            .map(|b| b.result_image.clone())
            .unwrap_or_else(|| project.image.clone())
    }

    pub(crate) fn step_sandbox(
        &self,
        project: &RegisteredProject,
        manifest: &ExecutionManifest,
    ) -> SandboxConfig {
        let network = manifest
            .network_rules
            .first()
            .cloned()
            .unwrap_or_else(|| forge_sandbox::DEFAULT_SANDBOX_NETWORK.to_string());
        let mut sandbox = SandboxConfig {
            image: self.step_image(project, manifest),
            network,
            ..SandboxConfig::default()
        };
        let profile = self.profile_for(&manifest.execution_profile);
        crate::profile_limits::apply_to_sandbox(&profile, &project.runtime_limits, &mut sandbox);
        sandbox.docker_args.extend(self.clone_mount(project));
        sandbox
    }

    /// The project's own clone, read-only at its own path, so git works in the attempt's worktree. flowd computes it
    /// from its registry and never from the workspace's `.git`, which a step can rewrite.
    fn clone_mount(&self, project: &RegisteredProject) -> Vec<String> {
        match self.clone_path(&project.project_id).canonicalize() {
            Ok(clone) => vec!["-v".to_string(), format!("{0}:{0}:ro", clone.display())],
            Err(_) => Vec::new(),
        }
    }

    /// Resolve the secret *values* for the manifest's references from the
    /// registered protected sources. The manifest itself carries only the
    /// references; the values are read at run time and never recorded.
    pub(crate) fn secret_env(
        &self,
        project: &RegisteredProject,
        manifest: &ExecutionManifest,
    ) -> Result<Vec<(String, String)>, String> {
        let mut env = Vec::new();
        for reference in &manifest.environment {
            let source = project
                .secrets
                .iter()
                .find(|s| s.name == reference.name)
                .ok_or_else(|| {
                    format!(
                        "secret reference {} is not registered for project {}",
                        reference.name, project.project_id
                    )
                })?;
            let value = std::fs::read_to_string(&source.file).map_err(|e| {
                format!("cannot read secret source {}: {}", source.file.display(), e)
            })?;
            env.push((reference.name.clone(), value.trim_end().to_string()));
        }
        Ok(env)
    }

    /// Resolve the execution manifest from registered policy and the pinned
    /// gate flow file read from the expected trunk object (never from the
    /// candidate), then compare the caller's expectations against it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_manifest(
        &self,
        project: &RegisteredProject,
        spec: &ExecutionSpec,
        gate_eligible: bool,
        build: Option<BuildProvenance>,
        candidate: Option<CandidateBinding>,
        source_oid: &str,
        object_format: &str,
    ) -> Result<ExecutionManifest, ProtocolError> {
        // A registered version holds only the secrets its steps declare and the operator granted it.
        let mut step_secrets = std::collections::BTreeMap::new();
        let (pin, flow) = if spec.workflow_version.is_empty() {
            let trunk_oid = self.expected_trunk(project, spec, candidate.as_ref())?;
            let flow = crate::flow_pin::resolve(
                &self.clone_path(&project.project_id),
                trunk_oid.as_deref(),
                &project.gate_flow,
            )?;
            (project.gate_flow.clone(), flow)
        } else {
            let version = self.registered_flow(&project.project_id, &spec.workflow_version)?;
            step_secrets = version.step_secrets;
            (version.pin, version.flow)
        };
        let steps = flow.steps;
        let required_step_ids: Vec<String> = steps.iter().map(|s| s.id.clone()).collect();

        let manifest = ExecutionManifest {
            project_id: project.project_id.clone(),
            repository: project.repository.clone(),
            source_oid: source_oid.to_string(),
            object_format: object_format.to_string(),
            workflow: pin.name,
            gate_eligible,
            required_step_ids,
            steps,
            defaults: project.defaults.clone(),
            allowed_parameters: project.allowed_parameters.clone(),
            environment: project
                .secrets
                .iter()
                .filter(|s| {
                    spec.workflow_version.is_empty()
                        || step_secrets.values().flatten().any(|name| name == &s.name)
                })
                .map(|s| SecretReference {
                    name: s.name.clone(),
                    version_id: project.pinned_policy.as_ref().and_then(|p| {
                        p.secrets
                            .iter()
                            .find(|r| r.name == s.name)
                            .and_then(|r| r.version_id.clone())
                    }),
                })
                .collect(),
            mounts: project.mounts.clone(),
            network_rules: project.network_rules.clone(),
            execution_profile: project.execution_profile.clone(),
            runtime_limits: project.runtime_limits.clone(),
            policy_version: project.policy_version.clone(),
            policy_revision: match &project.pinned_policy {
                Some(p) => p.revision().map_err(|e| {
                    ProtocolError::InvalidRequest(format!("pinned policy canonicalization: {e}"))
                })?,
                None => String::new(),
            },
            image: project
                .pinned_policy
                .as_ref()
                .map(|p| p.image.clone())
                .unwrap_or_default(),
            build,
            candidate,
            application: project
                .application
                .as_ref()
                .map(|a| a.application.clone())
                .unwrap_or_default(),
            flow_path: pin.path,
            workflow_version: spec.workflow_version.clone(),
            step_secrets,
            flow_digest: flow.digest,
            ..ExecutionManifest::default()
        };

        let manifest_digest = manifest.digest().map_err(|e| {
            ProtocolError::InvalidRequest(format!("manifest canonicalization failed: {}", e))
        })?;

        // Caller hashes and rendered commands are expectations to compare,
        // never trusted facts (§7.1).
        if !spec.workflow_digest.is_empty() && spec.workflow_digest != manifest_digest {
            return Err(ProtocolError::InvalidRequest(format!(
                "caller workflow_digest is an expectation, not a fact: expected {}, resolved {}",
                spec.workflow_digest, manifest_digest
            )));
        }
        if !spec.commands.is_empty() {
            let resolved: Vec<&str> = manifest.steps.iter().map(|s| s.command.as_str()).collect();
            if spec.commands != resolved {
                return Err(ProtocolError::InvalidRequest(
                    "caller commands are expectations to compare, never trusted facts: they do \
                     not match the authority-resolved manifest commands"
                        .to_string(),
                ));
            }
        }
        if !spec.execution_profile.is_empty() && spec.execution_profile != project.execution_profile
        {
            return Err(ProtocolError::InvalidRequest(format!(
                "caller execution_profile {} does not match the registered profile {}",
                spec.execution_profile, project.execution_profile
            )));
        }
        for secret in &spec.secrets {
            if !manifest.environment.iter().any(|r| &r.name == secret) {
                return Err(ProtocolError::InvalidRequest(format!(
                    "caller secret request {} is not among the registered secret references",
                    secret
                )));
            }
        }
        Ok(manifest)
    }

    /// The trunk object the pinned gate flow file is read from. Never the
    /// candidate's tree.
    ///
    /// * A merge candidate: the destination's tip that candidate verification
    ///   recorded (`CandidateBinding::destination_oid`).
    /// * An application graph attempt: the registered source object, which the
    ///   operator named in `policy.yaml` (`application.source_oids`).
    /// * Any other attempt: the tip of the project's protected destination,
    ///   fetched here from the registered repository.
    ///
    /// `None` when there is none (a destination with no tip). The caller
    /// refuses that by name, because there is no trunk file to read.
    fn expected_trunk(
        &self,
        project: &RegisteredProject,
        spec: &ExecutionSpec,
        candidate: Option<&CandidateBinding>,
    ) -> Result<Option<String>, ProtocolError> {
        if project.application.is_some() {
            return Ok(Some(spec.source_oid.to_ascii_lowercase()));
        }
        if let Some(binding) = candidate {
            return Ok(binding.destination_oid.clone());
        }
        let clone = self.ensure_clone(project)?;
        Ok(self.destination_tip(&clone, project, &project.protected_destination))
    }

    /// The tip commit of `destination_ref` in the registered repository, or
    /// `None` when the destination cannot be fetched or has no tip.
    fn destination_tip(
        &self,
        clone: &Path,
        project: &RegisteredProject,
        destination_ref: &str,
    ) -> Option<String> {
        let clone_str = clone.to_str().unwrap_or_default();
        let fetch = forge_git::run_in(
            "git",
            &[
                "-C",
                clone_str,
                "fetch",
                &project.repository,
                destination_ref,
            ],
            None,
        );
        if !fetch.exit_ok {
            return None;
        }
        let rev = forge_git::run_in(
            "git",
            &[
                "-C",
                clone_str,
                "rev-parse",
                "--verify",
                "FETCH_HEAD^{commit}",
            ],
            None,
        );
        rev.exit_ok.then(|| rev.stdout.trim().to_string())
    }

    /// Verify the exact candidate object intended for the destination ref,
    /// fetched from the registered repository only. The caller may have
    /// published the candidate to an allowed staging ref; arbitrary
    /// repository URLs, host paths and artifact uploads are refused by
    /// construction (the repository is always the registered one).
    fn verify_candidate_inner(
        &self,
        project: &RegisteredProject,
        request: &CandidateRequest,
    ) -> Result<CandidateBinding, ProtocolError> {
        if request.destination_ref != project.protected_destination {
            return Err(ProtocolError::PolicyDenied(format!(
                "destination ref {} is not the project's protected destination {}",
                request.destination_ref, project.protected_destination
            )));
        }
        if !project
            .allowed_staging_refs
            .iter()
            .any(|r| r == &request.staging_ref)
        {
            return Err(ProtocolError::PolicyDenied(format!(
                "staging ref {} is not an allowed staging ref for project {}",
                request.staging_ref, project.project_id
            )));
        }
        if !Self::valid_oid(&request.candidate_oid)
            || !request.candidate_oid.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(ProtocolError::InvalidRequest(format!(
                "candidate object id is not a git object id: {}",
                request.candidate_oid
            )));
        }
        let clone = self.ensure_clone(project)?;
        let clone_str = clone.to_str().unwrap_or_default();
        let fetch = forge_git::run_in(
            "git",
            &[
                "-C",
                clone_str,
                "fetch",
                &project.repository,
                &request.staging_ref,
            ],
            None,
        );
        if !fetch.exit_ok {
            return Err(ProtocolError::ExecutionFailed(format!(
                "cannot fetch candidate staging ref {} from the registered repository: {}",
                request.staging_ref, fetch.stderr
            )));
        }
        let rev = forge_git::run_in(
            "git",
            &[
                "-C",
                clone_str,
                "rev-parse",
                "--verify",
                "FETCH_HEAD^{commit}",
            ],
            None,
        );
        if !rev.exit_ok {
            return Err(ProtocolError::ExecutionFailed(format!(
                "staging ref {} does not resolve to a commit",
                request.staging_ref
            )));
        }
        let resolved = rev.stdout.trim().to_string();
        if resolved != request.candidate_oid {
            return Err(ProtocolError::StalePrecondition(format!(
                "candidate moved: staging ref {} is now at {}, but the gate would test {} — \
                 the evidence must bind the exact object later offered to the gate",
                request.staging_ref, resolved, request.candidate_oid
            )));
        }
        let object_format = self.object_format(&clone, &request.candidate_oid)?;
        // `signed-receipts`: the destination's tip at verification time is
        // the expected trunk the receipt binds. A destination that cannot be
        // fetched (no tip yet) leaves the binding empty; the gate's own CAS
        // against the live ref still applies.
        let destination_oid = self.destination_tip(&clone, project, &request.destination_ref);
        Ok(CandidateBinding {
            destination_ref: request.destination_ref.clone(),
            staging_ref: request.staging_ref.clone(),
            candidate_oid: request.candidate_oid.clone(),
            object_format,
            verified_at: request.now,
            destination_oid,
        })
    }

    /// Run the confined builder for a `dockerfile:` image spec and record
    /// recipe, context, base image, result digest, entrypoint and platform.
    ///
    /// The build runs inside a separately confined builder container (the
    /// registered `builder_image`, with the nested-engine grant) with the
    /// workspace as the only mount: no authority-host mounts, no candidate
    /// hooks or filters, no Docker control credentials (never the host
    /// socket), no push credentials. When provenance cannot be established
    /// — Docker absent, an unparseable recipe, or a build that never
    /// reports its result digest — preparation refuses.
    fn run_confined_builder(
        &self,
        project: &RegisteredProject,
        execution_id: OperationId,
        workspace: &str,
        image_spec: &str,
    ) -> Result<BuildProvenance, ProtocolError> {
        if !(self.docker_ready)() {
            return Err(ProtocolError::ExecutionFailed(
                "confined builder requires docker on the authority host, and docker did not \
                 answer; there is no unconfined builder fallback — refusing to build the image \
                 without confinement"
                    .to_string(),
            ));
        }
        let Some(rest) = image_spec.strip_prefix(forge_sandbox::DOCKERFILE_PREFIX) else {
            return Err(ProtocolError::InvalidRequest(format!(
                "image spec {} is not a dockerfile: spec",
                image_spec
            )));
        };
        let (dockerfile_rel, context_rel) = match rest.split_once(':') {
            Some((path, context)) => (path.to_string(), context.to_string()),
            None => {
                let parent = Path::new(rest)
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| ".".to_string());
                (rest.to_string(), parent)
            }
        };
        let dockerfile_path = Path::new(workspace).join(&dockerfile_rel);
        let recipe = std::fs::read(&dockerfile_path).map_err(|e| {
            ProtocolError::ExecutionFailed(format!(
                "cannot read Dockerfile {} in the verified source: {}",
                dockerfile_path.display(),
                e
            ))
        })?;
        let recipe_digest = {
            let hex = forge_flowd_proto_grpc::durable::types::hex_encode(
                &forge_flowd_proto_grpc::durable::types::sha256_digest(&recipe),
            );
            format!("sha256:{}", hex)
        };
        let (base_image, platform, entrypoint) =
            parse_dockerfile(&recipe, &project.builder_platform).ok_or_else(|| {
                ProtocolError::ExecutionFailed(format!(
                    "builder provenance cannot be established: Dockerfile {} has no parseable \
                     FROM line",
                    dockerfile_path.display()
                ))
            })?;
        // Refused by name before the builder runs: a context the node does not
        // grant, or a granted directory that is missing.
        let contexts = forge_sandbox::resolve_build_contexts(
            &project.image_contexts,
            &self.build_context_grants,
        )
        .map_err(ProtocolError::ExecutionFailed)?;
        let tag_input = forge_sandbox::build_contexts::tag_input(&recipe, &contexts)
            .map_err(ProtocolError::ExecutionFailed)?;
        let tag = format!("flowd-builder/{:016x}", fnv1a(&tag_input));
        let label = format!("flowd.builder={}", execution_id);
        let mut sandbox = SandboxConfig {
            image: project.builder_image.clone(),
            network: manifest_network(&project.network_rules),
            nested_containers: true,
            ..SandboxConfig::default()
        };
        let profile = self.profile_for(&project.execution_profile);
        crate::profile_limits::apply_to_sandbox(&profile, &project.runtime_limits, &mut sandbox);
        sandbox.docker_args.extend(self.clone_mount(project));
        #[cfg(test)]
        tests::tamper_builder_sandbox(&mut sandbox);
        if let Some(why) = forge_sandbox::identity::builder_credential_violation(&sandbox, &[]) {
            return Err(ProtocolError::ExecutionFailed(format!(
                "confined builder refused: {why}"
            )));
        }
        // Deterministically named and attempt-labeled like the step
        // container, so the startup sweep can attribute it.
        sandbox
            .docker_args
            .extend(crate::runtime_identity::docker_args(
                &crate::runtime_identity::builder_name(
                    crate::reconcile::instance_id(),
                    execution_id,
                ),
                execution_id,
            ));
        // The granted directories are visible in the builder, read-only, at
        // the same path the nested `docker build` names them by.
        for c in &contexts {
            sandbox
                .docker_args
                .extend(["-v".to_string(), format!("{0}:{0}:ro", c.dir.display())]);
        }
        let context_args = forge_sandbox::build_contexts::build_context_args(&contexts).join(" ");
        let command = format!(
            "docker build -f {} -t {} {} {} && docker inspect --format 'FLOWD_BUILD_DIGEST={{{{.Id}}}}' {}",
            dockerfile_path.display(),
            tag,
            context_args,
            Path::new(workspace).join(&context_rel).display(),
            tag
        );
        let now = (self.clock)();
        let builder_deadline = now.saturating_add(600);
        let wd = self
            .watchdog_manager
            .arm(
                execution_id,
                crate::watchdog::WatchdogRuntimeKind::DockerContainer,
                label.clone(),
                builder_deadline,
                now,
            )
            .map_err(ProtocolError::ExecutionFailed)?;
        let run = self.step_runner.run(
            &command,
            Path::new(workspace),
            &sandbox,
            &[],
            &label,
            crate::profile_limits::output_budget(&profile, self.max_output_bytes),
        );
        let _ = self.watchdog_manager.disarm(&wd.watchdog_id);
        let run = run.map_err(ProtocolError::ExecutionFailed)?;
        let digest_line = run
            .stdout
            .lines()
            .chain(run.stderr.lines())
            .find_map(|line| line.trim().strip_prefix("FLOWD_BUILD_DIGEST="));
        let result_digest = match digest_line {
            Some(line) if line.starts_with("sha256:") => Some(line.to_string()),
            _ => {
                return Err(ProtocolError::ExecutionFailed(
                    "builder provenance cannot be established: the confined builder did not \
                     report a result digest — refusing to record an image whose content is \
                     unproven"
                        .to_string(),
                ))
            }
        };
        Ok(BuildProvenance {
            recipe_digest,
            context: context_rel,
            base_image,
            result_image: tag,
            result_digest,
            entrypoint,
            platform,
        })
    }
}

fn manifest_network(network_rules: &[String]) -> String {
    network_rules
        .first()
        .cloned()
        .unwrap_or_else(|| forge_sandbox::DEFAULT_SANDBOX_NETWORK.to_string())
}

include!("execution_dockerfile.rs");

impl ExecutionBackend for AttemptEngine {
    fn register_workflow(
        &self,
        registration: &forge_flowd_protocol::forge_host::WorkflowRegistration,
        file: &[u8],
    ) -> Result<forge_flowd_protocol::forge_host::RegisteredWorkflow, ProtocolError> {
        self.register_version(registration, file)
    }

    fn list_workflows(
        &self,
        project_id: &str,
        session_id: &str,
    ) -> Result<forge_flowd_protocol::forge_host::RegisteredWorkflows, ProtocolError> {
        self.list_versions(project_id, session_id)
    }

    fn reuse_predictions(
        &self,
        project_id: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ReusePredictions, ProtocolError> {
        self.shadow_predictions(project_id)
    }

    fn request_reuse(
        &self,
        request: &forge_flowd_protocol::forge_host::ReuseRequest,
    ) -> Result<forge_flowd_protocol::forge_host::ReuseAnswer, ProtocolError> {
        self.decide_reuse(request)
    }

    fn resolve_workflow(
        &self,
        project_id: &str,
        version: &str,
        source_oid: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ResolvedWorkflow, ProtocolError> {
        self.resolve_version(project_id, version, source_oid)
    }

    fn begin(
        &self,
        intent: &BeginExecutionIntent,
        execution_id: OperationId,
        preparation_operation_id: OperationId,
    ) -> Result<BeginExecutionOutcome, ProtocolError> {
        let spec = &intent.spec;
        let project = self.project(&spec.project_id)?;
        if let Some(app) = &project.application {
            admit_application_begin(project, app, intent)?;
        }
        if !spec.workflow_version.is_empty() {
            self.admit_registered_begin(intent)?;
        }
        // Admission: the registered profile must exist and this runtime
        // must be able to enforce its hard limits — refused by name,
        // never run under weaker limits.
        let profile = crate::profile_limits::admit(
            &self.profiles,
            &project.execution_profile,
            &self.step_runner.capabilities(),
        )
        .map_err(ProtocolError::PolicyDenied)?;
        self.reserve_slot(&project.project_id, execution_id)?;

        // `execution-watchdog`: the independent watchdog holds the attempt
        // (its deterministic runtime name, its immutable horizon) before
        // any container — builder or step — can exist. No `Armed`, no
        // runtime: the refusal is by name and the slot is given back.
        let now = (self.clock)();
        let max_deadline = crate::profile_limits::attempt_deadline(
            &profile,
            project.defaults.max_attempt_duration_seconds,
            now,
        );
        let runtime_name = crate::runtime_identity::runtime_name_here(execution_id);
        if let Err(why) =
            self.attempt_watchdog
                .arm(&execution_id.to_string(), &runtime_name, max_deadline)
        {
            self.release_slot(&project.project_id, execution_id);
            self.transition_operation(execution_id, forge_flowd_protocol::OperationStatus::Failed);
            self.transition_operation(
                preparation_operation_id,
                forge_flowd_protocol::OperationStatus::Failed,
            );
            return Err(ProtocolError::ExecutionFailed(format!(
                "refusing to start attempt {execution_id}: no watchdog Armed ack ({why})"
            )));
        }

        let result = self.begin_inner(
            project,
            &profile,
            intent,
            execution_id,
            preparation_operation_id,
            max_deadline,
        );
        match result {
            Ok(outcome) => Ok(outcome),
            Err(e) => {
                // Not confirmed by flowd: the watchdog probes (and enforces)
                // itself, so a half-created builder cannot outlive this.
                let _ = self
                    .attempt_watchdog
                    .disarm(&execution_id.to_string(), false);
                if intent.workspace.is_none() {
                    let _ = self.remove_workspace(&project.project_id, execution_id);
                }
                self.release_slot(&project.project_id, execution_id);
                self.transition_operation(
                    execution_id,
                    forge_flowd_protocol::OperationStatus::Failed,
                );
                self.transition_operation(
                    preparation_operation_id,
                    forge_flowd_protocol::OperationStatus::Failed,
                );
                Err(e)
            }
        }
    }

    fn submit_step(
        &self,
        intent: &SubmitStepIntent,
    ) -> Result<StepSubmissionOutcome, ProtocolError> {
        let attempt_lock = self.attempt_lock(intent.execution_id);
        let _attempt_guard = attempt_lock.lock().unwrap();
        let now = (self.clock)();
        let mut record = self.load(intent.execution_id)?;
        if record.session_id != intent.session_id {
            return Err(ProtocolError::PolicyDenied(
                "this session does not own the execution attempt".to_string(),
            ));
        }

        let state = record.state();
        if state.is_terminal()
            || state.is_uncertain()
                && !matches!(
                    state,
                    AttemptState::Reconciling {
                        resumable: true,
                        ..
                    }
                )
            || matches!(
                state,
                AttemptState::Stopping { .. }
                    | AttemptState::Running { .. }
                    | AttemptState::Finalizing
            )
        {
            return Err(ProtocolError::StalePrecondition(format!(
                "the attempt is {}, not accepting steps",
                state
            )));
        }

        // Absolute attempt deadline: leaves through Stopping, settles as
        // TimedOut only once termination and cleanup are confirmed.
        if let Some(deadline) = record.absolute_deadline {
            if now >= deadline {
                let reason = format!(
                    "attempt deadline exceeded (horizon: {}, now: {})",
                    deadline, now
                );
                self.stop(
                    &mut record,
                    StopCause::DeadlineExceeded,
                    Some(reason.clone()),
                    now,
                )?;
                return Err(ProtocolError::StalePrecondition(reason));
            }
        }

        // Lease: a bounded lease covers gaps between submissions as well as
        // execution; an expired lease abandons the attempt, which can never
        // pass.
        if let Some(until) = record.lease_until {
            if now > until {
                let reason = format!(
                    "abandoned: lease expired at {}; a retry must start a fresh complete attempt",
                    until
                );
                self.stop(
                    &mut record,
                    StopCause::LeaseExpired,
                    Some(reason.clone()),
                    now,
                )?;
                return Err(ProtocolError::StalePrecondition(reason));
            }
        }

        // Only the next manifest step is accepted — never an arbitrary
        // replacement command, never a skipped one. The reducer says which
        // step is next, from a replay of the attempt's event log; flowd keeps
        // no step-choosing code of its own (`gate_lane_ports.rs`).
        let flow = gate_flow(&record).map_err(ProtocolError::ExecutionFailed)?;
        let expected = self
            .gate_next_step(&flow, intent.execution_id)?
            .ok_or_else(|| {
                ProtocolError::StalePrecondition("the attempt has no pending steps".to_string())
            })?;
        if intent.step_id != expected {
            return Err(ProtocolError::StalePrecondition(format!(
                "only the next manifest step is accepted: expected {}, got {}",
                expected, intent.step_id
            )));
        }
        let next_index = record
            .steps
            .iter()
            .position(|s| s.step_id == expected)
            .ok_or_else(|| {
                ProtocolError::StalePrecondition(format!(
                    "the event log names step {expected}, and the record has no such step"
                ))
            })?;
        // The record is a projection of the log. A `Ready` record that stands
        // at another step than the log's is not continued.
        if let AttemptState::Ready { next_step } = state {
            if next_step != next_index {
                return Err(ProtocolError::StalePrecondition(format!(
                    "the record expects step index {next_step}, and the event log is at step {expected}"
                )));
            }
        }
        // A resumable Reconciling attempt (nothing was running when the
        // daemon restarted) continues from Ready(next).
        if matches!(state, AttemptState::Reconciling { .. }) {
            self.advance(
                &mut record,
                AttemptState::Ready {
                    next_step: next_index,
                },
                now,
            )?;
        }

        let project = self.project(&record.project_id)?;
        let step = record.steps[next_index].clone();
        let profile = self.profile_for(&record.execution_profile);

        // One command through the shared driver. The port is the confined
        // spawn; the log is the durable record of the sequence.
        let (driven, result) = {
            let mut port = GateRunPort::new(self, &mut record, project, now)
                .with_operation(intent.operation_id);
            let driven = self.drive_gate_step(&flow, intent.execution_id, &mut port);
            (driven, port.take_result())
        };
        // The step may have run for longer than the lease. flowd held the
        // attempt for all of that time (the attempt lock, and the reaper leaves
        // a running step alone), so the time after the step is read from the
        // clock again. With the time of the submission, a step longer than
        // `lease_seconds` left a lease that was already over, and the reaper
        // abandoned an attempt whose step had just passed.
        let now = (self.clock)();

        // The driver could not record the step, or the port could not report
        // it: the step may or may not have run. Reconcile; never guess.
        let ended = match driven.ended {
            Ok(ended) => ended,
            Err(error) => {
                return match result {
                    Some(GateStepResult::Errored(e)) => Err(e),
                    Some(GateStepResult::Lost(why)) => {
                        self.step_outcome_lost(&mut record, &step.step_id, &why, now)
                    }
                    _ => {
                        self.step_outcome_lost(&mut record, &step.step_id, &error.to_string(), now)
                    }
                }
            }
        };

        let run = match result {
            // Refused before anything ran: the same stop and the same text as
            // when flowd checked these itself.
            Some(GateStepResult::Refused(why)) => {
                self.stop(&mut record, StopCause::StepFailed, Some(why.clone()), now)?;
                return Err(ProtocolError::ExecutionFailed(why));
            }
            Some(GateStepResult::NotStarted(why)) => {
                self.stop(&mut record, StopCause::Interrupted, Some(why.clone()), now)?;
                return Err(ProtocolError::ExecutionFailed(why));
            }
            Some(GateStepResult::Cancelled) => {
                return self.finish_cancelled_step(&mut record, next_index, &step.step_id, now);
            }
            Some(GateStepResult::OutputLimit(msg)) => {
                record.steps[next_index].status = AttemptStepStatus::Failed;
                self.shadow_end(intent.execution_id, &step.step_id, false);
                self.stop(
                    &mut record,
                    StopCause::OutputLimitExceeded,
                    Some(msg.clone()),
                    now,
                )?;
                return Err(ProtocolError::ExecutionFailed(msg));
            }
            Some(GateStepResult::Ran(run)) => run,
            // `Waiting`, an adoption, or no result at all is not a step that
            // ran to an end in this call.
            _ => {
                return self.step_outcome_lost(
                    &mut record,
                    &step.step_id,
                    "the driver returned without a recorded result",
                    now,
                )
            }
        };

        // What the reducer concluded for the step is what the attempt does.
        let passed = driven
            .state
            .flow
            .executed
            .iter()
            .rev()
            .find(|e| e.step_id == step.step_id)
            .is_some_and(|e| e.conclusion == forge_flow_model::types::StepConclusion::Success);
        let step_status = if passed {
            AttemptStepStatus::Succeeded
        } else {
            AttemptStepStatus::Failed
        };
        record.steps[next_index].status = step_status;
        self.shadow_end(intent.execution_id, &step.step_id, passed);
        // Each completed step extends the lease, counted from the step's end.
        // The caller has `lease_seconds` from now to submit the next step. A
        // caller that is gone submits nothing, and the reaper abandons the
        // attempt then.
        record.lease_until = Some(now.saturating_add(record.manifest.defaults.lease_seconds));

        match (&ended, passed) {
            (None, true) => {
                // The reducer issued the next step. It must be the manifest's
                // next one; anything else is a log this record cannot follow.
                let next = driven.next.as_ref().map(|c| c.key.step_id.clone());
                let next_at = next
                    .as_deref()
                    .and_then(|id| record.steps.iter().position(|s| s.step_id == id));
                match next_at {
                    Some(at) if at == next_index + 1 => {
                        self.advance(&mut record, AttemptState::Ready { next_step: at }, now)?;
                    }
                    _ => {
                        let why = format!(
                            "the reducer issued {} after step {}, which is not the manifest's next step",
                            next.as_deref().unwrap_or("nothing"),
                            step.step_id
                        );
                        self.stop(&mut record, StopCause::Interrupted, Some(why.clone()), now)?;
                        return Err(ProtocolError::ExecutionFailed(why));
                    }
                }
            }
            (Some(Ended::Done { .. }), true) if next_index + 1 == record.steps.len() => {
                // Final required-step success starts finalization; only a
                // complete sequential attempt can pass.
                self.advance(&mut record, AttemptState::Finalizing, now)?;
                self.finalize(&mut record, now)?;
            }
            (Some(Ended::Done { .. } | Ended::Refused { .. }), false) => {
                // A failed step ends the whole attempt; a retry is a new
                // attempt with a fresh workspace.
                let reason = format!(
                    "step {} failed (exit {}){}",
                    step.step_id,
                    run.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                    run.failed_command
                        .as_ref()
                        .map(|c| format!(": command failed: {}", c))
                        .unwrap_or_default()
                );
                let reason = match crate::profile_limits::annotate_exit(run.exit_code, &profile) {
                    Some(limit) => format!("{reason}; {limit}"),
                    None => reason,
                };
                // The bound the step runtime ended the step for, by its stable name (`step_fastenv::stop_of`).
                let stop = record
                    .step_runs
                    .iter()
                    .rev()
                    .find(|f| f.step_id == step.step_id)
                    .and_then(|f| crate::step_fastenv::stop_of(&f.account_json));
                let reason = match stop {
                    Some((name, why)) => format!("{name}: {why}. {reason}"),
                    None => reason,
                };
                // A limit the step reached and was not ended for. It is said after the step's own exit.
                let reached = record
                    .step_runs
                    .iter()
                    .rev()
                    .find(|f| f.step_id == step.step_id)
                    .and_then(|f| crate::step_fastenv::reached_of(&f.account_json));
                let reason = match reached {
                    Some((name, why)) => format!("{reason}; {name}: {why}"),
                    None => reason,
                };
                self.stop(&mut record, StopCause::StepFailed, Some(reason), now)?;
            }
            _ => {
                let why = format!(
                    "the reducer ended the attempt unexpectedly after step {}",
                    step.step_id
                );
                self.stop(&mut record, StopCause::Interrupted, Some(why.clone()), now)?;
                return Err(ProtocolError::ExecutionFailed(why));
            }
        }

        // Settle the step's own durable operation.
        if let Some(op) = intent.operation_id {
            let op_status = if step_status == AttemptStepStatus::Succeeded {
                forge_flowd_protocol::OperationStatus::Succeeded
            } else {
                forge_flowd_protocol::OperationStatus::Failed
            };
            self.transition_operation(op, op_status);
        }

        // A terminal attempt has nothing left to submit; a live one names
        // the steps that still stand between it and a passing result.
        let remaining: Vec<String> = if record.state().is_terminal() {
            Vec::new()
        } else {
            record
                .steps
                .iter()
                .skip_while(|s| s.status.is_terminal())
                .map(|s| s.step_id.clone())
                .collect()
        };
        Ok(StepSubmissionOutcome {
            step_id: step.step_id,
            exit_code: record.steps[next_index].exit_code,
            step_status,
            attempt_status: record.status,
            remaining_step_ids: remaining,
        })
    }

    fn get_attempt(&self, execution_id: OperationId) -> Result<AttemptRecord, ProtocolError> {
        self.load(execution_id)
    }

    fn may_read_attempts(&self, project_id: &str, session_id: &str) -> bool {
        self.reads_attempts_of(project_id, session_id)
    }

    /// Request termination. Cancellation's acknowledgment is not proof of
    /// termination: the attempt is `Cancelled` only once the supervisor
    /// confirms the runtime is gone and cleanup is done; otherwise it stays
    /// `Reconciling` with its slot held and the executor marked degraded.
    /// A cancel of a step that is running right now answers `RunningStep`
    /// (stopping) without waiting for the step's teardown.
    fn cancel_attempt(&self, execution_id: OperationId) -> Result<AttemptStatus, ProtocolError> {
        if self.cancel_already_stopping(execution_id) {
            return Ok(AttemptStatus::RunningStep);
        }
        let requested = self.request_cancel_of_running(execution_id);
        let attempt_lock = self.attempt_lock(execution_id);
        let _attempt_guard = match attempt_lock.try_lock() {
            Ok(guard) => guard,
            // The running submission holds the lock and finishes the
            // attempt as `Cancelled` itself (`execution_cancel.rs`); never
            // wait on its teardown inside a control RPC.
            Err(std::sync::TryLockError::WouldBlock) if requested => {
                return Ok(AttemptStatus::RunningStep);
            }
            Err(std::sync::TryLockError::WouldBlock) => attempt_lock.lock().unwrap(),
            Err(std::sync::TryLockError::Poisoned(e)) => panic!("attempt lock poisoned: {e}"),
        };
        let now = (self.clock)();
        let mut record = self.load(execution_id)?;
        if record.state() == AttemptState::Unknown {
            // The one call that ends an attempt whose outcome is unknown: the supervisor is asked to end the
            // runtime again, and the attempt ends only when the runtime is confirmed gone.
            let settled = self.resolve_unknown(&mut record, true, now)?;
            if !settled.is_terminal() || settled == AttemptState::Unknown {
                return Err(ProtocolError::Unavailable(format!(
                    "attempt {execution_id} stays unknown: its runtime cannot be confirmed gone, so it keeps the \
                     project's slot. Cancel again later. If the runtime never ends, the operator of the flowd host \
                     must end it"
                )));
            }
            return Ok(record.status);
        }
        if record.state().is_terminal() {
            return Ok(record.status);
        }
        if self.defer_cancel_teardown(&mut record, now)? {
            return Ok(AttemptStatus::RunningStep);
        }
        let settled = self.stop(
            &mut record,
            StopCause::Cancelled,
            Some("cancelled by CancelExecution; invalidated for passing evidence".to_string()),
            now,
        )?;
        if !settled.is_terminal() {
            return Err(ProtocolError::Unavailable(
                "unable to confirm container termination; reservation retained and executor marked degraded".to_string(),
            ));
        }
        Ok(record.status)
    }

    fn verify_candidate(
        &self,
        request: &CandidateRequest,
    ) -> Result<CandidateBinding, ProtocolError> {
        let project = self.project(&request.project_id)?;
        self.verify_candidate_inner(project, request)
    }
}

impl AttemptEngine {
    fn begin_inner(
        &self,
        project: &RegisteredProject,
        profile: &ExecutionProfile,
        intent: &BeginExecutionIntent,
        execution_id: OperationId,
        preparation_operation_id: OperationId,
        armed_deadline: u64,
    ) -> Result<BeginExecutionOutcome, ProtocolError> {
        let now = (self.clock)();
        let spec = &intent.spec;
        if self.protection.is_some() {
            crate::closed_account::refuse_job(project, profile.uid, profile.gid)
                .map_err(ProtocolError::PolicyDenied)?;
        }

        // A developer mutable-workspace run is labeled non-gating: it may
        // never satisfy a protected gate. Its source object is not
        // verified — the workspace is the caller's own, and the label is
        // what keeps it out of gate evidence.
        // An application graph attempt is never gate eligible either.
        // Neither is a run of a registered version: only the operator's pin is this project's gate.
        let gate_eligible = intent.workspace.is_none()
            && project.application.is_none()
            && spec.workflow_version.is_empty();
        let (workspace, object_format) = match &intent.workspace {
            Some(path) => {
                let p = Path::new(path);
                let is_isolated = p.starts_with(&self.run_root);
                let is_handle =
                    p.iter().count() == 1 && !path.contains('/') && !path.contains('\\');
                if !is_isolated && !is_handle {
                    return Err(ProtocolError::InvalidRequest(format!(
                        "workspace must be an authority-issued handle or strictly isolated root, got: {}",
                        path
                    )));
                }
                (path.clone(), "developer-workspace".to_string())
            }
            None => {
                let _ = self.resolve_source(project, &spec.source_oid)?;
                self.create_workspace(project, execution_id, &spec.source_oid)?
            }
        };

        // Exact merge-candidate binding, when the caller prepared one.
        let candidate = match (
            &intent.destination_ref,
            &intent.staging_ref,
            &intent.candidate_oid,
        ) {
            (Some(destination), Some(staging), Some(oid)) => Some(self.verify_candidate_inner(
                project,
                &CandidateRequest {
                    project_id: project.project_id.clone(),
                    destination_ref: destination.clone(),
                    staging_ref: staging.clone(),
                    candidate_oid: oid.clone(),
                    now,
                },
            )?),
            (None, None, None) => None,
            _ => {
                return Err(ProtocolError::InvalidRequest(
                    "candidate binding requires destination_ref, staging_ref and candidate_oid together"
                        .to_string(),
                ))
            }
        };
        if let Some(binding) = &candidate {
            if spec.source_oid != binding.candidate_oid {
                return Err(ProtocolError::StalePrecondition(format!(
                    "the tested source object {} differs from the candidate object {} intended for {}",
                    spec.source_oid, binding.candidate_oid, binding.destination_ref
                )));
            }
        }

        // Confined builder for a dockerfile: image spec.
        let build = if project.image.starts_with(forge_sandbox::DOCKERFILE_PREFIX)
            && intent.workspace.is_none()
        {
            Some(self.run_confined_builder(project, execution_id, &workspace, &project.image)?)
        } else {
            None
        };

        let manifest = self.resolve_manifest(
            project,
            spec,
            gate_eligible,
            build,
            candidate,
            &spec.source_oid,
            &object_format,
        )?;
        let manifest_digest = manifest.digest().map_err(|e| {
            ProtocolError::InvalidRequest(format!("manifest canonicalization failed: {}", e))
        })?;
        let intent_digest = intent.intent_digest().map_err(|e| {
            ProtocolError::InvalidRequest(format!("intent canonicalization failed: {}", e))
        })?;

        let ready_digest = manifest_digest.clone();
        let steps: Vec<AttemptStep> = manifest
            .steps
            .iter()
            .map(|s| AttemptStep {
                step_id: s.id.clone(),
                command: s.command.clone(),
                status: AttemptStepStatus::Pending,
                exit_code: None,
                started_at: None,
                finished_at: None,
                failed_command: None,
                operation_id: None,
            })
            .collect();

        let record = AttemptRecord {
            execution_id,
            preparation_operation_id,
            session_id: intent.session_id.clone(),
            project_id: project.project_id.clone(),
            status: AttemptStatus::Ready,
            intent_digest,
            manifest: manifest.clone(),
            manifest_digest,
            workspace: workspace.clone(),
            slot: 1,
            steps,
            created_at: now,
            updated_at: now,
            started_at: Some(now),
            finished_at: None,
            failure_reason: None,
            lease_until: Some(now.saturating_add(manifest.defaults.lease_seconds)),
            // The profile's whole-attempt deadline, preparation through
            // cleanup, never later than the project's own horizon: the
            // exact horizon the watchdog was armed with in `begin`.
            absolute_deadline: Some(armed_deadline),
            active_watchdog_id: None,
            output_bytes: 0,
            degraded: false,
            receipt: None,
            profile: self.install_profile,
            execution_profile: profile.name.clone(),
            stop_cause: None,
            lifecycle: Some(AttemptState::Ready { next_step: 0 }),
            lifecycle_history: vec![
                AttemptState::Preparing,
                AttemptState::Ready { next_step: 0 },
            ],
            // Persisted with Preparing → Ready, before any step container
            // is created (`runtime-name-reconcile`).
            runtime_name: Some(crate::runtime_identity::runtime_name_here(execution_id)),
            step_runs: Vec::new(),
            // Sharp's trace is asked for by a run of a registered version only. The operator's pinned gate runs
            // whole, as before (`crate::sharp_selection`).
            selection: (!spec.selection_base_oid.is_empty() && !spec.workflow_version.is_empty())
                .then(|| forge_flowd_protocol::SelectionState {
                    base_oid: spec.selection_base_oid.clone(),
                    force_full: spec.selection_force_full.clone(),
                    ..Default::default()
                }),
        };
        if let Some(guard) = &self.protection {
            let own_workspace = intent.workspace.is_none();
            guard.began(
                execution_id,
                crate::closed_account::weak_boundary(project, own_workspace),
            );
        }
        // The attempt's first event, before the record: the reducer issues the
        // first step. A record with no log is stopped at reconcile.
        self.start_gate_log(&record)?;
        self.save(&record)?;
        self.shadow_begin(project, &record);

        // Preparation succeeded; the attempt accepts the first required
        // step.
        self.transition_operation(
            preparation_operation_id,
            forge_flowd_protocol::OperationStatus::Succeeded,
        );
        self.transition_operation(execution_id, forge_flowd_protocol::OperationStatus::Running);
        self.append_event(
            execution_id,
            serde_json::json!({
                "state": "ready",
                "manifest_digest": ready_digest,
                "gate_eligible": gate_eligible,
                "workspace": workspace,
                "execution_profile": profile.name,
            }),
        );

        Ok(BeginExecutionOutcome {
            execution_id,
            preparation_operation_id,
            manifest_digest: ready_digest,
            required_step_ids: manifest.required_step_ids,
            workspace,
            gate_eligible,
        })
    }
}

#[cfg(test)]
mod tests {
    include!("execution_tests.rs");
    include!("execution_builder_tests.rs");
    include!("execution_application_tests.rs");
    include!("execution_cancel_tests.rs");
    include!("attempt_state_tests.rs");
    include!("profile_limits_tests.rs");
    include!("runtime_identity_tests.rs");
    include!("secret_identity_tests.rs");
    include!("secret_identity_wiring_tests.rs");
    include!("pinned_policy_wiring_tests.rs");
    include!("flow_pin_tests.rs");
    include!("gate_lane_ports_tests.rs");
}
