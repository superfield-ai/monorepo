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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use forge_core::SandboxConfig;
use forge_flowd_proto_grpc::DurableStore;
use forge_flowd_protocol::{
    AttemptRecord, AttemptStatus, AttemptStep, AttemptStepStatus, BeginExecutionIntent,
    BeginExecutionOutcome, BuildProvenance, CandidateBinding, CandidateRequest, ExecutionBackend,
    ExecutionManifest, ExecutionSpec, ManifestStep, OperationId, ProtocolError, RegisteredProject,
    SecretReference, StepSubmissionOutcome, SubmitStepIntent,
};

/// How one manifest step is executed. The production runner confines the
/// step in the attempt's image; tests inject a local-process runner so the
/// attempt state machine is exercised on hosts without Docker.
pub trait StepRunner: Send + Sync {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
    ) -> Result<StepRun, String>;
}

/// What running one step produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRun {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub failed_command: Option<String>,
}

/// The production runner: the same confined `docker run` path the v1
/// daemon's `run_step_commands` uses, with the workspace as the only bind
/// mount and the attempt's label on every container.
#[derive(Debug, Default)]
pub struct ConfinedStepRunner;

impl StepRunner for ConfinedStepRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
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
            dry_run: false,
            session_token: None,
        };
        let result = crate::spawn::run_step_commands(&request, sandbox, workspace, label)?;
        Ok(StepRun {
            exit_code: result.exit_code,
            stdout: result.stdout,
            stderr: result.stderr,
            failed_command: result.failed_command,
        })
    }
}

/// In-memory engine state rebuilt from the durable store at startup.
#[derive(Default)]
struct EngineState {
    /// project_id -> the one active execution attempt holding its slot.
    reservations: HashMap<String, OperationId>,
}

/// The authority-owned execution engine.
pub struct AttemptEngine {
    projects: Arc<HashMap<String, RegisteredProject>>,
    durable: Arc<DurableStore>,
    repos_root: PathBuf,
    run_root: PathBuf,
    state: Mutex<EngineState>,
    /// Serialize submissions and cancellation for each attempt. Without
    /// this, cancellation could free a slot and delete a workspace while a
    /// submitted step was still running in it.
    attempt_locks: Mutex<HashMap<OperationId, Weak<Mutex<()>>>>,
    cancel_locks: Mutex<HashMap<OperationId, Weak<Mutex<()>>>>,
    step_runner: Arc<dyn StepRunner>,
    docker_ready: Arc<dyn Fn() -> bool + Send + Sync>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    watchdog_manager: Arc<crate::watchdog::WatchdogManager>,
    degraded: Arc<AtomicBool>,
    max_output_bytes: u64,
    receipt_key: Option<Arc<crate::receipt::ReceiptKey>>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Validate and convert policy.yaml `projects:` entries into the registry
/// map the engine resolves against. This is the only source of
/// repository/workflow facts; validation failures are load-time errors.
pub fn validate_registered_projects(
    entries: &[crate::config::RegisteredProjectYaml],
) -> Result<HashMap<String, RegisteredProject>, String> {
    let mut projects = HashMap::new();
    for entry in entries {
        if entry.project_id.trim().is_empty() {
            return Err("registered project with empty project_id".to_string());
        }
        if entry.repository.trim().is_empty() {
            return Err(format!("project {}: empty repository", entry.project_id));
        }
        if entry.gate_workflow.steps.is_empty() {
            return Err(format!(
                "project {}: gate_workflow has no steps (a gate must require at least one)",
                entry.project_id
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for step in &entry.gate_workflow.steps {
            if step.id.trim().is_empty() {
                return Err(format!(
                    "project {}: gate_workflow step with empty id",
                    entry.project_id
                ));
            }
            if !ids.insert(step.id.clone()) {
                return Err(format!(
                    "project {}: duplicate gate step id {}",
                    entry.project_id, step.id
                ));
            }
        }
        if let Some(adoption) = &entry.policy_adoption {
            if adoption.adopt_source_workflow
                && adoption.min_required_steps > entry.gate_workflow.steps.len()
            {
                return Err(format!(
                    "project {}: policy_adoption.min_required_steps {} exceeds the {} registered gate steps",
                    entry.project_id,
                    adoption.min_required_steps,
                    entry.gate_workflow.steps.len()
                ));
            }
        }
        for te in &entry.trusted_executors {
            if te.key_id.trim().is_empty() {
                return Err(format!(
                    "project {}: trusted_executor has empty key_id",
                    entry.project_id
                ));
            }
            let pk_bytes = crate::receipt::hex_decode(&te.public_key).map_err(|e| {
                format!(
                    "project {}: trusted_executor {} has invalid public key hex: {}",
                    entry.project_id, te.key_id, e
                )
            })?;
            if pk_bytes.len() != 32 {
                return Err(format!(
                    "project {}: trusted_executor {} public key must be 32 bytes (got {})",
                    entry.project_id,
                    te.key_id,
                    pk_bytes.len()
                ));
            }
        }
        for rk in &entry.revoked_keys {
            if rk.key_id.trim().is_empty() {
                return Err(format!(
                    "project {}: revoked_key has empty key_id",
                    entry.project_id
                ));
            }
        }
        let project = RegisteredProject {
            project_id: entry.project_id.clone(),
            repository: entry.repository.clone(),
            protected_destination: entry.protected_destination.clone(),
            allowed_staging_refs: entry.allowed_staging_refs.clone(),
            gate_workflow: forge_flowd_protocol::RegisteredWorkflow {
                name: entry.gate_workflow.name.clone(),
                steps: entry
                    .gate_workflow
                    .steps
                    .iter()
                    .map(|s| ManifestStep {
                        id: s.id.clone(),
                        command: s.command.clone(),
                        timeout_seconds: s.timeout_seconds,
                    })
                    .collect(),
            },
            policy_adoption: entry.policy_adoption.as_ref().map(|a| {
                forge_flowd_protocol::PolicyAdoptionRule {
                    adopt_source_workflow: a.adopt_source_workflow,
                    min_required_steps: a.min_required_steps,
                }
            }),
            execution_profile: entry.execution_profile.clone(),
            image: entry.image.clone(),
            builder_image: entry.builder_image.clone(),
            builder_platform: entry.builder_platform.clone(),
            secrets: entry
                .secrets
                .iter()
                .map(|s| forge_flowd_protocol::SecretSourceEntry {
                    name: s.name.clone(),
                    file: s.file.clone(),
                })
                .collect(),
            mounts: entry.mounts.clone(),
            network_rules: entry.network_rules.clone(),
            allowed_parameters: entry.allowed_parameters.clone(),
            defaults: entry.defaults.clone(),
            runtime_limits: entry.runtime_limits.clone(),
            policy_version: entry.policy_version.clone(),
            allow_submodules: entry.allow_submodules,
            trusted_executors: entry.trusted_executors.clone(),
            revoked_keys: entry.revoked_keys.clone(),
            receipt_freshness_seconds: entry.receipt_freshness_seconds,
            ancestry_rule: entry.ancestry_rule,
        };
        if projects.insert(entry.project_id.clone(), project).is_some() {
            return Err(format!("duplicate registered project {}", entry.project_id));
        }
    }
    Ok(projects)
}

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
        AttemptEngine {
            projects: Arc::new(projects),
            durable,
            repos_root,
            run_root,
            state: Mutex::new(EngineState::default()),
            attempt_locks: Mutex::new(HashMap::new()),
            cancel_locks: Mutex::new(HashMap::new()),
            step_runner: Arc::new(ConfinedStepRunner),
            docker_ready: Arc::new(forge_sandbox::docker_available),
            clock: Arc::new(now_secs),
            watchdog_manager,
            degraded: Arc::new(AtomicBool::new(false)),
            max_output_bytes: crate::output::DEFAULT_MAX_OUTPUT_BYTES,
            receipt_key: None,
        }
    }

    /// Inject a dedicated Ed25519 receipt signing key (§7.2).
    pub fn with_receipt_key(mut self, key: Arc<crate::receipt::ReceiptKey>) -> Self {
        self.receipt_key = Some(key);
        self
    }

    /// The durable store this engine journals through.
    pub fn durable(&self) -> &Arc<DurableStore> {
        &self.durable
    }

    /// Inject a step runner (tests). The default is [`ConfinedStepRunner`].
    pub fn with_step_runner(mut self, runner: Arc<dyn StepRunner>) -> Self {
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

    /// Rebuild the in-memory reservation table from durable attempt
    /// records and mark interrupted attempts `Reconciling`: a crashed
    /// daemon must not forget the slot a still-running (or still-owned)
    /// attempt holds (§8.2, "Durable reservations prevent restart from
    /// forgetting the resources already in use"). Returns how many attempts
    /// were reconciled.
    pub fn reconcile(&self) -> Result<usize, String> {
        let now = (self.clock)();
        let _triggered = self.watchdog_manager.reconcile_watchdogs(now)?;
        let docker_available = (self.docker_ready)();
        if !docker_available {
            self.set_degraded(true);
        }

        let attempts = self
            .durable
            .list_attempts()
            .map_err(|e| format!("cannot read attempt records: {}", e))?;
        let mut attempts = attempts;
        attempts.sort_by_key(|a| a.created_at);
        let mut reconciled = 0;
        for mut record in attempts {
            if record.status.is_terminal() {
                continue;
            }
            let mut state = self.state.lock().unwrap();
            if let Some(existing) = state.reservations.get(&record.project_id) {
                // Two live attempts for one project slot: the older one
                // keeps the slot, the later one is abandoned — a duplicate
                // that cannot pass.
                if *existing != record.execution_id {
                    record.status = AttemptStatus::Abandoned;
                    record.failure_reason = Some(format!(
                        "abandoned at startup: another attempt ({}) holds the project's one slot",
                        existing
                    ));
                    record.finished_at = Some(now);
                    record.updated_at = now;
                    if let Err(e) = self.durable.save_attempt(&record) {
                        return Err(format!("cannot save abandoned attempt: {}", e));
                    }
                    drop(state);
                    self.transition_operation(
                        record.execution_id,
                        forge_flowd_protocol::OperationStatus::Failed,
                    );
                    reconciled += 1;
                    continue;
                }
            } else {
                state
                    .reservations
                    .insert(record.project_id.clone(), record.execution_id);
            }
            drop(state);

            // Check if attempt absolute deadline expired while flowd was offline
            if let Some(deadline) = record.absolute_deadline {
                if now >= deadline {
                    record.status = AttemptStatus::Failed;
                    record.failure_reason = Some(format!(
                        "attempt deadline expired at {}; terminated during reconciliation",
                        deadline
                    ));
                    record.finished_at = Some(now);
                    record.updated_at = now;
                    let _ = self.durable.save_attempt(&record);
                    self.cleanup_attempt(&mut record);
                    reconciled += 1;
                    continue;
                }
            }

            // If docker is unavailable, capacity is degraded: keep in Reconciling, retain reservation
            if !docker_available {
                record.degraded = true;
                record.status = AttemptStatus::Reconciling;
                record.updated_at = now;
                self.durable
                    .save_attempt(&record)
                    .map_err(|e| format!("cannot save reconciled attempt: {}", e))?;
                reconciled += 1;
                continue;
            }

            if record.status == AttemptStatus::Cancelling {
                // Confirm container termination during reconciliation
                let label = format!("flowd.execution={}", record.execution_id);
                if let Ok(containers) = crate::spawn::containers_with_label(&label) {
                    for c in containers {
                        let _ = crate::spawn::remove_container(&c);
                    }
                }
                record.status = AttemptStatus::Cancelled;
                record.failure_reason =
                    Some("cancelled; confirmed stopped during reconciliation".to_string());
                record.finished_at = Some(now);
                record.updated_at = now;
                self.durable
                    .save_attempt(&record)
                    .map_err(|e| format!("cannot save reconciled attempt: {}", e))?;
                self.cleanup_attempt(&mut record);
            } else if record.status != AttemptStatus::Reconciling {
                record.status = AttemptStatus::Reconciling;
                record.updated_at = now;
                self.durable
                    .save_attempt(&record)
                    .map_err(|e| format!("cannot save reconciled attempt: {}", e))?;
            }
            reconciled += 1;
        }
        Ok(reconciled)
    }

    fn project(&self, project_id: &str) -> Result<&RegisteredProject, ProtocolError> {
        self.projects.get(project_id).ok_or_else(|| {
            ProtocolError::PolicyDenied(format!("project not registered: {}", project_id))
        })
    }

    fn attempt_lock(&self, execution_id: OperationId) -> Arc<Mutex<()>> {
        let mut locks = self.attempt_locks.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&execution_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(execution_id, Arc::downgrade(&lock));
        lock
    }

    fn cancel_lock(&self, execution_id: OperationId) -> Arc<Mutex<()>> {
        let mut locks = self.cancel_locks.lock().unwrap();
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
    fn reserve_slot(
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
            return Err(ProtocolError::ResourceExhausted(format!(
                "one execution slot per project: attempt {} still holds the {} slot; retry with backoff",
                existing, project_id
            )));
        }
        state
            .reservations
            .insert(project_id.to_string(), execution_id);
        Ok(())
    }

    fn release_slot(&self, project_id: &str, execution_id: OperationId) {
        let mut state = self.state.lock().unwrap();
        if state.reservations.get(project_id) == Some(&execution_id) {
            state.reservations.remove(project_id);
        }
    }

    fn load(&self, execution_id: OperationId) -> Result<AttemptRecord, ProtocolError> {
        self.durable
            .load_attempt(&execution_id)
            .map_err(|e| ProtocolError::Unavailable(format!("durable store: {}", e)))?
            .ok_or_else(|| {
                ProtocolError::InvalidRequest(format!("execution not found: {}", execution_id))
            })
    }

    fn save(&self, record: &AttemptRecord) -> Result<(), ProtocolError> {
        self.durable
            .save_attempt(record)
            .map_err(|e| ProtocolError::Unavailable(format!("durable store: {}", e)))
    }

    /// Transition the execution's operation record (the one the handler
    /// durably admitted) and write an event, so the operation journal and
    /// the attempt record tell the same story.
    fn transition_operation(
        &self,
        execution_id: OperationId,
        status: forge_flowd_protocol::OperationStatus,
    ) {
        let _ = self
            .durable
            .transition_operation_status(&execution_id, status);
    }

    fn append_event(&self, execution_id: OperationId, payload: serde_json::Value) {
        let _ = self.durable.append_event(
            &execution_id,
            forge_flowd_protocol::EventKind::StateChange,
            payload,
        );
    }

    fn clone_path(&self, project_id: &str) -> PathBuf {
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
    fn resolve_source(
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
        // Candidate hooks never run with the authority's identity: the
        // worktree's hooks are pointed at /dev/null regardless of what the
        // candidate's tree or the clone's config carries.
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
        // Submodules are dependency fetching inside the authority's
        // checkout; refused unless the execution policy explicitly allows
        // them.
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

    fn remove_workspace(&self, project_id: &str, execution_id: OperationId) -> Result<(), String> {
        // Derive both paths from authority-owned identifiers. A caller-owned
        // developer workspace is never a cleanup target, even if its string
        // happens to share a prefix with run_root.
        let workspace = self
            .run_root
            .join("attempts")
            .join(execution_id.to_string());
        let clone = self.clone_path(project_id);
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

    fn apply_runtime_limits(
        sandbox: &mut SandboxConfig,
        limits: &forge_flowd_protocol::ResourceLimits,
    ) {
        if let Some(millicores) = limits.cpu_millicores {
            sandbox.cpus = format!("{:.2}", millicores as f64 / 1000.0);
        }
        if let Some(bytes) = limits.memory_bytes {
            sandbox.memory = format!("{}b", bytes);
        }
        if let Some(disk) = limits.disk_bytes {
            sandbox
                .docker_args
                .push(format!("--storage-opt=size={}b", disk));
        }
    }

    fn step_sandbox(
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
        Self::apply_runtime_limits(&mut sandbox, &project.runtime_limits);
        sandbox
    }

    /// Resolve the secret *values* for the manifest's references from the
    /// registered protected sources. The manifest itself carries only the
    /// references; the values are read at run time and never recorded.
    fn secret_env(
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

    /// Resolve the execution manifest from registered policy and the
    /// verified source (under an explicit adoption rule, and never
    /// removing a required check), then compare the caller's expectations
    /// against it.
    #[allow(clippy::too_many_arguments)]
    fn resolve_manifest(
        &self,
        project: &RegisteredProject,
        spec: &ExecutionSpec,
        workspace: &str,
        gate_eligible: bool,
        build: Option<BuildProvenance>,
        candidate: Option<CandidateBinding>,
        source_oid: &str,
        object_format: &str,
    ) -> Result<ExecutionManifest, ProtocolError> {
        let steps = self.resolve_steps(project, workspace, gate_eligible)?;
        let required_step_ids: Vec<String> = steps.iter().map(|s| s.id.clone()).collect();

        let manifest = ExecutionManifest {
            project_id: project.project_id.clone(),
            repository: project.repository.clone(),
            source_oid: source_oid.to_string(),
            object_format: object_format.to_string(),
            workflow: project.gate_workflow.name.clone(),
            gate_eligible,
            required_step_ids,
            steps,
            defaults: project.defaults.clone(),
            allowed_parameters: project.allowed_parameters.clone(),
            environment: project
                .secrets
                .iter()
                .map(|s| SecretReference {
                    name: s.name.clone(),
                })
                .collect(),
            mounts: project.mounts.clone(),
            network_rules: project.network_rules.clone(),
            execution_profile: project.execution_profile.clone(),
            runtime_limits: project.runtime_limits.clone(),
            policy_version: project.policy_version.clone(),
            build,
            candidate,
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

    /// Resolve the ordered step list. Without an explicit policy-adoption
    /// rule the registered gate workflow is the only source of steps and
    /// commands. With one, the verified source's `ci.workflow` may
    /// contribute, but it can never silently remove a required check.
    fn resolve_steps(
        &self,
        project: &RegisteredProject,
        workspace: &str,
        gate_eligible: bool,
    ) -> Result<Vec<ManifestStep>, ProtocolError> {
        let registered = &project.gate_workflow.steps;
        let adopt = project
            .policy_adoption
            .as_ref()
            .is_some_and(|a| a.adopt_source_workflow && gate_eligible);
        if !adopt {
            return Ok(registered.clone());
        }
        let config = forge_core::config::ProjectConfig::load(Path::new(workspace))
            .map_err(|e| {
                ProtocolError::ExecutionFailed(format!(
                    "cannot read candidate .forgectl.yaml for policy adoption: {}",
                    e
                ))
            })?
            .ok_or_else(|| {
                ProtocolError::PolicyDenied(
                    "policy adoption is enabled but the candidate has no .forgectl.yaml with \
                     ci.workflow"
                        .to_string(),
                )
            })?;
        let source_steps: Vec<ManifestStep> = config
            .ci
            .workflow
            .iter()
            .map(|step| ManifestStep {
                id: step.name.clone(),
                command: step.run.clone(),
                timeout_seconds: None,
            })
            .collect();
        let rule = project.policy_adoption.as_ref().unwrap();
        if source_steps.len() < rule.min_required_steps {
            return Err(ProtocolError::PolicyDenied(format!(
                "candidate ci.workflow has {} steps but policy adoption requires at least {}",
                source_steps.len(),
                rule.min_required_steps
            )));
        }
        for required in registered {
            if !source_steps.iter().any(|s| s.id == required.id) {
                return Err(ProtocolError::PolicyDenied(format!(
                    "candidate ci.workflow would silently remove the required check {}",
                    required.id
                )));
            }
        }
        Ok(source_steps)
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
        Ok(CandidateBinding {
            destination_ref: request.destination_ref.clone(),
            staging_ref: request.staging_ref.clone(),
            candidate_oid: request.candidate_oid.clone(),
            object_format,
            verified_at: request.now,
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
        let tag = format!("flowd-builder/{:016x}", fnv1a(&recipe));
        let label = format!("flowd.builder={}", execution_id);
        let mut sandbox = SandboxConfig {
            image: project.builder_image.clone(),
            network: manifest_network(&project.network_rules),
            nested_containers: true,
            ..SandboxConfig::default()
        };
        Self::apply_runtime_limits(&mut sandbox, &project.runtime_limits);
        let command = format!(
            "docker build -f {} -t {} {} && docker inspect --format 'FLOWD_BUILD_DIGEST={{{{.Id}}}}' {}",
            dockerfile_path.display(),
            tag,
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
        let run = self
            .step_runner
            .run(&command, Path::new(workspace), &sandbox, &[], &label);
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

    /// Finalize a terminal attempt: remove the flowd-owned workspace,
    /// release the project's one slot, and settle the operation journal.
    fn cleanup_attempt(&self, record: &mut AttemptRecord) {
        if record.manifest.gate_eligible {
            if let Err(e) = self.remove_workspace(&record.project_id, record.execution_id) {
                record.status = AttemptStatus::Unknown;
                record.failure_reason = Some(format!("cleanup failed: {}", e));
                let _ = self.save(record);
            }
        }
        self.release_slot(&record.project_id, record.execution_id);
        match record.status {
            AttemptStatus::Succeeded => {
                if let Some(rk) = &self.receipt_key {
                    let now = (self.clock)();
                    if let Ok(receipt) = rk.sign_attempt(record, now, true) {
                        record.receipt = Some(receipt);
                        let _ = self.save(record);
                    }
                }
                self.transition_operation(
                    record.execution_id,
                    forge_flowd_protocol::OperationStatus::Succeeded,
                );
            }
            AttemptStatus::Cancelled => {
                self.transition_operation(
                    record.execution_id,
                    forge_flowd_protocol::OperationStatus::Cancelled,
                );
            }
            AttemptStatus::Unknown => {
                self.transition_operation(
                    record.execution_id,
                    forge_flowd_protocol::OperationStatus::Unknown,
                );
            }
            _ => {
                self.transition_operation(
                    record.execution_id,
                    forge_flowd_protocol::OperationStatus::Failed,
                );
            }
        }
        self.append_event(
            record.execution_id,
            serde_json::json!({
                "state": record.status.as_str(),
                "manifest_digest": record.manifest_digest,
            }),
        );
    }
}

fn manifest_network(network_rules: &[String]) -> String {
    network_rules
        .first()
        .cloned()
        .unwrap_or_else(|| forge_sandbox::DEFAULT_SANDBOX_NETWORK.to_string())
}

/// Parse the recipe's `FROM [--platform=<p>] <image> [AS <name>]` and the
/// exec-form `ENTRYPOINT ["a", "b"]` line — the provenance inputs a pinned
/// digest alone cannot prove (§7.1: "A pinned resulting image digest alone
/// does not prove that an approved recipe, context, base image, entrypoint,
/// or test command produced the result").
fn parse_dockerfile(
    recipe: &[u8],
    default_platform: &str,
) -> Option<(String, String, Vec<String>)> {
    let text = std::str::from_utf8(recipe).ok()?;
    let mut base_image = None;
    let mut platform = default_platform.to_string();
    let mut entrypoint = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if base_image.is_none() {
            if let Some(rest) = line
                .strip_prefix("FROM")
                .or_else(|| line.strip_prefix("from"))
                .map(str::trim_start)
            {
                let mut tokens = rest.split_whitespace();
                while let Some(token) = tokens.next() {
                    if let Some(value) = token.strip_prefix("--platform=") {
                        platform = value.to_string();
                    } else if token == "--platform" {
                        if let Some(value) = tokens.next() {
                            platform = value.to_string();
                        }
                    } else if token.eq_ignore_ascii_case("as") {
                        break;
                    } else {
                        base_image = Some(token.to_string());
                        break;
                    }
                }
            }
            continue;
        }
        if entrypoint.is_empty() {
            if let Some(rest) = line
                .strip_prefix("ENTRYPOINT")
                .or_else(|| line.strip_prefix("entrypoint"))
                .map(str::trim_start)
            {
                if let Some(args) = parse_exec_form(rest) {
                    entrypoint = args;
                }
            }
        }
    }
    Some((base_image?, platform, entrypoint))
}

/// Parse `["a", "b"]` — the exec form Dockerfile entrypoint.
fn parse_exec_form(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    if !s.starts_with('[') || !s.ends_with(']') {
        return None;
    }
    let inner = &s[1..s.len() - 1];
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut args = Vec::new();
    for part in split_quoted(inner) {
        args.push(part);
    }
    Some(args)
}

fn split_quoted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_string {
                    in_string = false;
                    out.push(std::mem::take(&mut current));
                } else {
                    in_string = true;
                }
            }
            '\\' if in_string => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ',' if !in_string => {
                let trimmed = current.trim().to_string();
                if !trimmed.is_empty() {
                    out.push(trimmed);
                }
                current.clear();
            }
            _ if in_string => current.push(c),
            _ => current.push(c),
        }
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        out.push(trimmed);
    }
    out
}

/// FNV-1a, 64-bit — content-addressing the built image tag by the recipe
/// bytes, the same non-cryptographic choice `forge_sandbox::resolve_image`
/// already makes (a tag needs to change when the recipe does, not to resist
/// forgery).
fn fnv1a(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

impl ExecutionBackend for AttemptEngine {
    fn begin(
        &self,
        intent: &BeginExecutionIntent,
        execution_id: OperationId,
        preparation_operation_id: OperationId,
    ) -> Result<BeginExecutionOutcome, ProtocolError> {
        let spec = &intent.spec;
        let project = self.project(&spec.project_id)?;
        self.reserve_slot(&project.project_id, execution_id)?;

        let result = self.begin_inner(project, intent, execution_id, preparation_operation_id);
        match result {
            Ok(outcome) => Ok(outcome),
            Err(e) => {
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

        // Absolute attempt deadline check
        if let Some(deadline) = record.absolute_deadline {
            if now >= deadline {
                record.status = AttemptStatus::Failed;
                record.failure_reason = Some(format!(
                    "attempt deadline exceeded (horizon: {}, now: {})",
                    deadline, now
                ));
                record.finished_at = Some(now);
                record.updated_at = now;
                for step in &mut record.steps {
                    if !step.status.is_terminal() {
                        step.status = AttemptStepStatus::Skipped;
                    }
                }
                let _ = self.save(&record);
                self.cleanup_attempt(&mut record);
                return Err(ProtocolError::StalePrecondition(
                    record.failure_reason.clone().unwrap_or_default(),
                ));
            }
        }

        // Lease: a bounded lease covers gaps between submissions as well as
        // execution; an expired lease abandons the attempt, which can never
        // pass.
        if let Some(until) = record.lease_until {
            if now > until {
                record.status = AttemptStatus::Abandoned;
                record.failure_reason = Some(format!(
                    "abandoned: lease expired at {}; a retry must start a fresh complete attempt",
                    until
                ));
                record.finished_at = Some(now);
                record.updated_at = now;
                for step in &mut record.steps {
                    if !step.status.is_terminal() {
                        step.status = AttemptStepStatus::Skipped;
                    }
                }
                let _ = self.save(&record);
                self.cleanup_attempt(&mut record);
                return Err(ProtocolError::StalePrecondition(
                    record.failure_reason.clone().unwrap_or_default(),
                ));
            }
        }

        // Only the next manifest step is accepted — never an arbitrary
        // replacement command, never a skipped one.
        let next_index = record.next_step_index().ok_or_else(|| {
            ProtocolError::StalePrecondition("the attempt has no pending steps".to_string())
        })?;
        let expected = record.steps[next_index].step_id.clone();
        if intent.step_id != expected {
            return Err(ProtocolError::StalePrecondition(format!(
                "only the next manifest step is accepted: expected {}, got {}",
                expected, intent.step_id
            )));
        }
        if !matches!(
            record.status,
            AttemptStatus::Ready | AttemptStatus::RunningStep | AttemptStatus::Reconciling
        ) {
            return Err(ProtocolError::StalePrecondition(format!(
                "the attempt is {}, not accepting steps",
                record.status
            )));
        }

        let project = self.project(&record.project_id)?;
        let step = record.steps[next_index].clone();
        record.steps[next_index].operation_id = intent.operation_id;

        // Run the step in the attempt's isolated shared workspace.
        record.status = AttemptStatus::RunningStep;
        record.steps[next_index].status = AttemptStepStatus::Running;
        record.steps[next_index].started_at = Some(now);
        record.updated_at = now;

        let sandbox = self.step_sandbox(project, &record.manifest);
        let env = match self.secret_env(project, &record.manifest) {
            Ok(env) => env,
            Err(why) => {
                record.steps[next_index].status = AttemptStepStatus::Failed;
                record.steps[next_index].finished_at = Some(now);
                record.status = AttemptStatus::Failed;
                record.failure_reason = Some(why.clone());
                record.finished_at = Some(now);
                record.updated_at = now;
                let _ = self.save(&record);
                self.cleanup_attempt(&mut record);
                return Err(ProtocolError::ExecutionFailed(why));
            }
        };
        let label = format!("flowd.execution={}", record.execution_id);

        let step_timeout = record
            .manifest
            .steps
            .get(next_index)
            .and_then(|s| s.timeout_seconds)
            .unwrap_or(record.manifest.defaults.max_runtime_seconds);
        let step_deadline = now
            .saturating_add(step_timeout)
            .min(record.absolute_deadline.unwrap_or(u64::MAX));
        let wd = self
            .watchdog_manager
            .arm(
                record.execution_id,
                crate::watchdog::WatchdogRuntimeKind::DockerContainer,
                label.clone(),
                step_deadline,
                now,
            )
            .map_err(ProtocolError::ExecutionFailed)?;
        record.active_watchdog_id = Some(wd.watchdog_id.clone());
        self.save(&record)?;

        let run = self.step_runner.run(
            &step.command,
            Path::new(&record.workspace),
            &sandbox,
            &env,
            &label,
        );

        let _ = self.watchdog_manager.disarm(&wd.watchdog_id);
        record.active_watchdog_id = None;

        // Continuous scrubbing of output
        let secret_values: Vec<String> = env
            .iter()
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
            .collect();
        let mut scrubber = crate::output::SecretScrubber::from_strings(&secret_values);
        let run = match run {
            Ok(mut r) => {
                let s_out = scrubber.scrub_chunk(r.stdout.as_bytes());
                let s_err = scrubber.scrub_chunk(r.stderr.as_bytes());
                let rem = scrubber.finish();
                let mut all_scrubbed = s_out;
                all_scrubbed.extend_from_slice(&s_err);
                all_scrubbed.extend_from_slice(&rem);
                r.stdout = String::from_utf8_lossy(&all_scrubbed).to_string();
                Ok(r)
            }
            Err(e) => Err(e),
        };

        let step_bytes = run
            .as_ref()
            .map(|r| (r.stdout.len() + r.stderr.len()) as u64)
            .unwrap_or(0);
        record.output_bytes = record.output_bytes.saturating_add(step_bytes);

        if record.output_bytes > self.max_output_bytes {
            let msg = format!(
                "{}: exceeded maximum allowed output limit of {} bytes",
                crate::output::OUTPUT_LIMIT_EXCEEDED,
                self.max_output_bytes
            );
            record.steps[next_index].status = AttemptStepStatus::Failed;
            record.steps[next_index].finished_at = Some(now);
            record.status = AttemptStatus::Failed;
            record.failure_reason = Some(msg.clone());
            record.finished_at = Some(now);
            record.updated_at = now;
            let _ = self.save(&record);
            self.cleanup_attempt(&mut record);
            return Err(ProtocolError::ExecutionFailed(msg));
        }

        let (step_status, failure_reason) = match &run {
            Ok(run) if run.exit_code == Some(0) => (AttemptStepStatus::Succeeded, None),
            Ok(run) => (
                AttemptStepStatus::Failed,
                Some(format!(
                    "step {} failed (exit {}){}",
                    step.step_id,
                    run.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                    run.failed_command
                        .as_ref()
                        .map(|c| format!(": command failed: {}", c))
                        .unwrap_or_default()
                )),
            ),
            Err(why) => (
                AttemptStepStatus::Failed,
                Some(format!("step {} could not run: {}", step.step_id, why)),
            ),
        };

        record.steps[next_index].status = step_status;
        record.steps[next_index].finished_at = Some(now);
        record.steps[next_index].exit_code = run.as_ref().ok().and_then(|r| r.exit_code);
        record.steps[next_index].failed_command =
            run.as_ref().ok().and_then(|r| r.failed_command.clone());
        if step_status == AttemptStepStatus::Succeeded && next_index + 1 == record.steps.len() {
            // Final required-step success starts finalization; only a
            // complete sequential attempt can pass.
            record.status = AttemptStatus::Finalizing;
            record.updated_at = now;
            self.save(&record)?;
            record.status = AttemptStatus::Succeeded;
            record.finished_at = Some(now);
        } else if step_status == AttemptStepStatus::Succeeded {
            record.status = AttemptStatus::Ready;
        } else {
            record.status = AttemptStatus::Failed;
            record.failure_reason = failure_reason;
            record.finished_at = Some(now);
        }
        // Each completed step extends the lease.
        record.lease_until = Some(now.saturating_add(record.manifest.defaults.lease_seconds));
        record.updated_at = now;
        self.save(&record)?;

        // Settle the step's own durable operation.
        if let Some(op) = intent.operation_id {
            let op_status =
                if record.status.is_passing() || step_status == AttemptStepStatus::Succeeded {
                    forge_flowd_protocol::OperationStatus::Succeeded
                } else {
                    forge_flowd_protocol::OperationStatus::Failed
                };
            self.transition_operation(op, op_status);
        }

        let terminal = record.status.is_terminal();
        if terminal {
            self.cleanup_attempt(&mut record);
        }
        // A terminal attempt has nothing left to submit; a live one names
        // the steps that still stand between it and a passing result.
        let remaining: Vec<String> = if terminal {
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

    fn cancel_attempt(&self, execution_id: OperationId) -> Result<AttemptStatus, ProtocolError> {
        let cancel_lock = self.cancel_lock(execution_id);
        let _cancel_guard = cancel_lock.lock().unwrap();
        let now = (self.clock)();
        let mut record = self.load(execution_id)?;
        if record.status.is_terminal() {
            return Ok(record.status);
        }

        // Idempotent cancellation: transition to Cancelling first while terminating
        record.status = AttemptStatus::Cancelling;
        record.updated_at = now;
        self.save(&record)?;

        // Disarm active watchdog if armed
        if let Some(wd_id) = &record.active_watchdog_id {
            let _ = self.watchdog_manager.disarm(wd_id);
        }

        // Stop target containers/processes
        let label = format!("flowd.execution={}", execution_id);
        let builder_label = format!("flowd.builder={}", execution_id);

        let mut stopped = true;
        for target_label in [&label, &builder_label] {
            if let Ok(containers) = crate::spawn::containers_with_label(target_label) {
                for c in &containers {
                    let _ = crate::spawn::remove_container(c);
                }
                // Verify containers stopped and removed
                if let Ok(remaining) = crate::spawn::containers_with_label(target_label) {
                    if !remaining.is_empty() {
                        stopped = false;
                    }
                }
            }
        }

        if !stopped {
            record.status = AttemptStatus::Reconciling;
            record.degraded = true;
            self.set_degraded(true);
            self.save(&record)?;
            return Err(ProtocolError::Unavailable(
                "unable to confirm container termination; reservation retained and executor marked degraded".to_string(),
            ));
        }

        record.status = AttemptStatus::Cancelled;
        record.failure_reason =
            Some("cancelled by CancelExecution; invalidated for passing evidence".to_string());
        record.finished_at = Some(now);
        record.updated_at = now;
        for step in &mut record.steps {
            if !step.status.is_terminal() {
                step.status = AttemptStepStatus::Skipped;
            }
        }
        self.save(&record)?;
        self.cleanup_attempt(&mut record);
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
        intent: &BeginExecutionIntent,
        execution_id: OperationId,
        preparation_operation_id: OperationId,
    ) -> Result<BeginExecutionOutcome, ProtocolError> {
        let now = (self.clock)();
        let spec = &intent.spec;

        // A developer mutable-workspace run is labeled non-gating: it may
        // never satisfy a protected gate. Its source object is not
        // verified — the workspace is the caller's own, and the label is
        // what keeps it out of gate evidence.
        let gate_eligible = intent.workspace.is_none();
        let (workspace, object_format) = match &intent.workspace {
            Some(path) => (path.clone(), "developer-workspace".to_string()),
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
        let build = if project.image.starts_with(forge_sandbox::DOCKERFILE_PREFIX) && gate_eligible
        {
            Some(self.run_confined_builder(project, execution_id, &workspace, &project.image)?)
        } else {
            None
        };

        let manifest = self.resolve_manifest(
            project,
            spec,
            &workspace,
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
            absolute_deadline: Some(
                now.saturating_add(manifest.defaults.max_attempt_duration_seconds),
            ),
            active_watchdog_id: None,
            output_bytes: 0,
            degraded: false,
            receipt: None,
        };
        self.save(&record)?;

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
}
