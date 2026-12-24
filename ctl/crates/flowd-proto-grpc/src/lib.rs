//! gRPC server and protocol implementation for flowd v2.
#![allow(clippy::result_large_err)]

// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

pub mod pb {
    include!("pb/flowd.v2.rs");
    include!("pb/services.rs");
}

mod convert;
pub use convert::UnknownGateAction;
use convert::{execution_state_from_record, non_empty};
pub use flowd_authority::budgets;
pub use flowd_authority::budgets::{ControlPlaneBudgets, LimitExceeded};
pub use flowd_authority::durable;
pub mod session;
pub mod status;
pub use durable::{
    AuditRecord, DurableConfig, DurableError, DurableStore, Refusal, RequestPolicy, RunRequest,
    ValidatedRequest,
};
pub use forge_flowd_protocol::{
    BearerToken, CacheMount, CancelResult, CancellationResult, ExecutionSpec, ExecutionState,
    GateAction, LeaseRenewal, OneActionBinding, OperationEvent, OperationId, OperationResult,
    OperationState, OperationStatus, ProtocolError, ResourceLimits, ServerInfo, SessionConstraints,
    SessionContext, SessionInfo, StepState,
};
use pb::flowd_admin_server::{FlowdAdmin, FlowdAdminServer};
use pb::flowd_server::{Flowd, FlowdServer};
use pb::{
    BeginExecutionRequest, BeginExecutionResponse, CancelExecutionRequest, CancelExecutionResponse,
    CreateChildSessionRequest, CreateChildSessionResponse, EnrollControllerRequest,
    EnrollControllerResponse, GetExecutionRequest, GetExecutionResponse, GetServerInfoRequest,
    GetServerInfoResponse, PerformGateRequest, PerformGateResponse, RegisterWorkflowRequest,
    RegisterWorkflowResponse, RequestReuseRequest, RequestReuseResponse, ResolveWorkflowRequest,
    ResolveWorkflowResponse, RevokeSessionRequest, RevokeSessionResponse, RotateCredentialRequest,
    RotateCredentialResponse, SubmitRunRequest, SubmitRunResponse, WatchOperationRequest,
    WatchOperationResponse,
};
pub use session::{AuthorizedContext, SessionStore, StoredSession};
pub use status::{grpc_status, grpc_status_from_durable, grpc_status_from_refusal};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request as TonicRequest, Response as TonicResponse, Status};

/// In-memory operation store for the prototype.
#[derive(Debug, Clone, Default)]
pub struct OperationStore {
    operations: Arc<tokio::sync::RwLock<HashMap<String, StoredOperation>>>,
    event_senders: Arc<
        tokio::sync::RwLock<HashMap<String, tokio::sync::broadcast::Sender<pb::OperationEvent>>>,
    >,
}

#[derive(Debug, Clone)]
pub struct StoredOperation {
    pub operation_id: OperationId,
    pub spec: ExecutionSpec,
    pub status: OperationStatus,
    pub result: Option<OperationResult>,
    pub events: Vec<OperationEvent>,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub event_seq: u64,
}

impl OperationStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn create(
        &self,
        spec: ExecutionSpec,
    ) -> (
        OperationId,
        tokio::sync::broadcast::Receiver<pb::OperationEvent>,
    ) {
        let op_id = OperationId::new();
        let (tx, rx) = tokio::sync::broadcast::channel(100);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut ops = self.operations.write().await;
        ops.insert(
            op_id.to_string(),
            StoredOperation {
                operation_id: op_id,
                spec,
                status: OperationStatus::Accepted,
                result: None,
                events: vec![],
                created_at: now,
                started_at: None,
                finished_at: None,
                event_seq: 0,
            },
        );

        let mut senders = self.event_senders.write().await;
        senders.insert(op_id.to_string(), tx);

        (op_id, rx)
    }

    pub async fn create_with_id(
        &self,
        op_id: OperationId,
        spec: ExecutionSpec,
    ) -> tokio::sync::broadcast::Receiver<pb::OperationEvent> {
        let (tx, rx) = tokio::sync::broadcast::channel(100);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut ops = self.operations.write().await;
        ops.insert(
            op_id.to_string(),
            StoredOperation {
                operation_id: op_id,
                spec,
                status: OperationStatus::Accepted,
                result: None,
                events: vec![],
                created_at: now,
                started_at: None,
                finished_at: None,
                event_seq: 0,
            },
        );

        let mut senders = self.event_senders.write().await;
        senders.insert(op_id.to_string(), tx);

        rx
    }

    pub async fn get(&self, op_id: &OperationId) -> Option<StoredOperation> {
        self.operations
            .read()
            .await
            .get(&op_id.to_string())
            .cloned()
    }

    pub async fn update_status(&self, op_id: &OperationId, status: OperationStatus) {
        let mut ops = self.operations.write().await;
        if let Some(op) = ops.get_mut(&op_id.to_string()) {
            op.status = status;
            if status == OperationStatus::Running && op.started_at.is_none() {
                op.started_at = Some(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                );
            }
            if matches!(
                status,
                OperationStatus::Succeeded | OperationStatus::Failed | OperationStatus::Cancelled
            ) && op.finished_at.is_none()
            {
                op.finished_at = Some(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                );
            }
        }
    }

    pub async fn append_event(
        &self,
        op_id: &OperationId,
        kind: forge_flowd_protocol::EventKind,
        payload: serde_json::Value,
    ) {
        let mut ops = self.operations.write().await;
        if let Some(op) = ops.get_mut(&op_id.to_string()) {
            op.event_seq += 1;
            let event = OperationEvent {
                sequence: op.event_seq,
                timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                kind,
                payload,
            };
            op.events.push(event.clone());

            let senders = self.event_senders.read().await;
            if let Some(tx) = senders.get(&op_id.to_string()) {
                let _ = tx.send(event.into());
            }
        }
    }

    pub async fn set_result(&self, op_id: &OperationId, result: OperationResult) {
        let mut ops = self.operations.write().await;
        if let Some(op) = ops.get_mut(&op_id.to_string()) {
            op.result = Some(result);
        }
    }

    pub async fn get_sender(
        &self,
        op_id: &OperationId,
    ) -> Option<tokio::sync::broadcast::Sender<pb::OperationEvent>> {
        self.event_senders
            .read()
            .await
            .get(&op_id.to_string())
            .cloned()
    }
}

/// Authoritative server-side session descriptor for backwards-compatible setup.
#[derive(Debug, Clone)]
pub struct ServerSession {
    pub session_id: String,
    pub actions: Vec<String>,
    pub nbf: u64,
    pub exp: u64,
}

/// Concurrency limits with explicit rationale (docs/flowd-transports.md §8.3):
/// - Build/execution: 10 slots (bounds concurrent compile/docker containers)
/// - Control: 50 slots (small authenticated read/cancel RPCs have independent
///   capacity; the default of `control_plane.max_concurrent_control`, which
///   `with_control_plane_budgets` overrides)
/// - Watchers: 100 slots (bounded stream watchers)
pub const MAX_CONCURRENT_BUILDS: usize = 10;
/// The most of [`MAX_CONCURRENT_BUILDS`] one project may hold at once. One
/// flowd serves several consumer repositories, so no single project may take
/// every build slot: the rest stay free for the others
/// (`flowd-tenant-isolation-and-merge-lock-leak`).
pub const MAX_BUILDS_PER_PROJECT: usize = 7;
pub const MAX_CONCURRENT_CONTROL: usize = 50;
pub const MAX_CONCURRENT_WATCHERS: usize = 100;

/// Build slots held per project, so one consumer cannot take all of
/// [`MAX_CONCURRENT_BUILDS`].
#[derive(Debug)]
pub struct ProjectBuildShares {
    share: usize,
    held: std::sync::Mutex<HashMap<String, usize>>,
}

/// One project build slot. Dropping it returns the slot to the project's share.
#[derive(Debug)]
pub struct ProjectBuildPermit {
    shares: Arc<ProjectBuildShares>,
    project: String,
}

impl ProjectBuildShares {
    pub fn new(share: usize) -> Arc<Self> {
        Arc::new(ProjectBuildShares {
            share,
            held: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Take one slot of `project`'s share, or refuse by name when the project
    /// already holds its whole share.
    pub fn try_acquire(self: &Arc<Self>, project: &str) -> Result<ProjectBuildPermit, Status> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let count = held.entry(project.to_string()).or_insert(0);
        if *count >= self.share {
            return Err(Status::resource_exhausted(format!(
                "per-project build share exhausted: project {project} already holds {} of \
                 the {MAX_CONCURRENT_BUILDS} build slots",
                self.share
            )));
        }
        *count += 1;
        Ok(ProjectBuildPermit {
            shares: Arc::clone(self),
            project: project.to_string(),
        })
    }

    /// Slots `project` holds now.
    pub fn held_by(&self, project: &str) -> usize {
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.get(project).copied().unwrap_or(0)
    }

    /// The most slots one project may hold.
    pub fn share(&self) -> usize {
        self.share
    }
}

impl Drop for ProjectBuildPermit {
    fn drop(&mut self) {
        let mut held = self.shares.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = held.get_mut(&self.project) {
            *n -= 1;
            if *n == 0 {
                held.remove(&self.project);
            }
        }
    }
}

/// Open `WatchOperation` streams per session, decremented by
/// [`WatcherGuard`] when a stream task ends.
type WatcherCounts = Arc<std::sync::Mutex<HashMap<String, u32>>>;

/// Holds one `control_plane.max_watchers_per_session` slot for the life of
/// a watch stream's task.
struct WatcherGuard {
    counts: WatcherCounts,
    session_id: String,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.counts.lock() {
            if let Some(n) = counts.get_mut(&self.session_id) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    counts.remove(&self.session_id);
                }
            }
        }
    }
}

/// The `OperationResult` a finished gate call is recorded as, and the terminal
/// status it moves the operation to. A success keeps its output JSON in
/// `stdout`. A refusal or failure keeps `{"error_kind", "message"}` there, so a
/// replay answers with the same status the first call did.
fn encode_gate_result(
    outcome: &Result<serde_json::Value, ProtocolError>,
    duration_ms: u64,
) -> (OperationResult, OperationStatus) {
    match outcome {
        Ok(output) => (
            OperationResult {
                exit_code: Some(0),
                stdout: serde_json::to_string(output).unwrap_or_default(),
                stderr: String::new(),
                duration_ms,
            },
            OperationStatus::Succeeded,
        ),
        Err(err) => {
            let (kind, message, status) = match err {
                ProtocolError::PolicyDenied(m) => {
                    ("policy_denied", m.clone(), OperationStatus::Failed)
                }
                ProtocolError::ExecutionFailed(m) => {
                    ("execution_failed", m.clone(), OperationStatus::Failed)
                }
                other => ("other", other.to_string(), OperationStatus::Failed),
            };
            (
                OperationResult {
                    exit_code: Some(1),
                    stdout: serde_json::json!({ "error_kind": kind, "message": message })
                        .to_string(),
                    stderr: message,
                    duration_ms,
                },
                status,
            )
        }
    }
}

/// The reply a recorded gate result stands for: the inverse of
/// [`encode_gate_result`].
fn gate_response_from_result(
    result: &OperationResult,
) -> Result<TonicResponse<PerformGateResponse>, Status> {
    if result.exit_code == Some(0) {
        return Ok(TonicResponse::new(PerformGateResponse {
            output_json: result.stdout.clone(),
            error: None,
        }));
    }
    let recorded: serde_json::Value = serde_json::from_str(&result.stdout).unwrap_or_default();
    let message = recorded
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or(&result.stderr)
        .to_string();
    Err(match recorded.get("error_kind").and_then(|v| v.as_str()) {
        Some("policy_denied") => Status::permission_denied(message),
        _ => Status::internal(message),
    })
}

/// gRPC service implementation.
#[derive(Clone)]
pub struct FlowdService {
    server_info: ServerInfo,
    session_store: SessionStore,
    execution: Option<Arc<dyn forge_flowd_protocol::ExecutionBackend>>,
    gate_backend: Option<Arc<dyn forge_flowd_protocol::GateBackend>>,
    /// Execution admission. Never touched by a control RPC: the control
    /// handlers below acquire only `control_semaphore`, so a saturated
    /// build pool cannot starve reads/cancels and vice versa
    /// (`docs/technical/control-plane-budgets.md`).
    build_semaphore: Arc<tokio::sync::Semaphore>,
    /// Each project's share of the build slots.
    project_builds: Arc<ProjectBuildShares>,
    /// `control_plane.max_concurrent_control` permits, its own counter.
    control_semaphore: Arc<tokio::sync::Semaphore>,
    watcher_semaphore: Arc<tokio::sync::Semaphore>,
    budgets: ControlPlaneBudgets,
    watchers: WatcherCounts,
}

impl FlowdService {
    pub fn new(installation: &str) -> Self {
        Self::new_with_session_store(installation, SessionStore::new(installation))
    }

    pub fn new_with_session_store(installation: &str, session_store: SessionStore) -> Self {
        let budgets = session_store.durable().config().control_plane.clone();
        FlowdService {
            server_info: ServerInfo {
                protocol_version: 2,
                build_version: env!("CARGO_PKG_VERSION").to_string(),
                installation: installation.to_string(),
                profiles: vec!["ci-unprivileged".to_string()],
                profile: forge_flowd_protocol::InstallProfile::default(),
                workflow_format_versions: forge_flowd_protocol::ExecutorCapabilities::current()
                    .workflow_format_versions,
                build_commit: String::new(),
            },
            session_store,
            execution: None,
            gate_backend: None,
            build_semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_BUILDS)),
            project_builds: ProjectBuildShares::new(MAX_BUILDS_PER_PROJECT),
            control_semaphore: Arc::new(tokio::sync::Semaphore::new(
                budgets.max_concurrent_control as usize,
            )),
            watcher_semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_WATCHERS)),
            budgets,
            watchers: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Apply the operator's `control_plane:` block (`control-plane-budgets`).
    /// Re-sizes the control semaphore; the build semaphore is untouched, so
    /// control capacity stays reserved separately from execution slots.
    pub fn with_control_plane_budgets(mut self, budgets: ControlPlaneBudgets) -> Self {
        self.control_semaphore = Arc::new(tokio::sync::Semaphore::new(
            budgets.max_concurrent_control as usize,
        ));
        self.budgets = budgets;
        self
    }

    pub fn control_plane_budgets(&self) -> &ControlPlaneBudgets {
        &self.budgets
    }

    /// One `control_plane.max_concurrent_control` permit, or the named
    /// refusal. Only the control semaphore is consulted — never
    /// `build_semaphore`, which is what keeps control admission from ever
    /// consuming an execution slot.
    fn control_permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, Status> {
        let limit = u64::from(self.budgets.max_concurrent_control);
        self.control_semaphore.try_acquire().map_err(|_| {
            Status::resource_exhausted(
                LimitExceeded::new(
                    "max_concurrent_control",
                    limit,
                    limit + 1,
                    "in-flight control RPCs",
                )
                .to_string(),
            )
        })
    }

    /// `control_plane.max_metadata_bytes` and
    /// `control_plane.max_request_body_bytes`, refused by name. tonic's own
    /// decoder limit (`create_server`) is only the memory backstop above
    /// this check.
    fn check_request_budgets<T: prost::Message>(
        budgets: &ControlPlaneBudgets,
        req: &TonicRequest<T>,
    ) -> Result<(), Status> {
        let mut metadata_bytes = 0u64;
        for entry in req.metadata().iter() {
            metadata_bytes += match entry {
                tonic::metadata::KeyAndValueRef::Ascii(k, v) => {
                    (k.as_str().len() + v.as_encoded_bytes().len()) as u64
                }
                tonic::metadata::KeyAndValueRef::Binary(k, v) => {
                    (k.as_str().len() + v.as_encoded_bytes().len()) as u64
                }
            };
        }
        budgets::check(
            "max_metadata_bytes",
            budgets.max_metadata_bytes,
            metadata_bytes,
            "bytes",
        )
        .map_err(|limit| Status::invalid_argument(limit.to_string()))?;
        budgets::check(
            "max_request_body_bytes",
            budgets.max_request_body_bytes,
            req.get_ref().encoded_len() as u64,
            "bytes",
        )
        .map_err(|limit| Status::invalid_argument(limit.to_string()))
    }

    /// Admission for one control RPC: a control permit (never a build
    /// slot), then the request-size budgets.
    fn admit_control<T: prost::Message>(
        &self,
        req: &TonicRequest<T>,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, Status> {
        let permit = self.control_permit()?;
        Self::check_request_budgets(&self.budgets, req)?;
        Ok(permit)
    }

    /// `control_plane.control_rpc_deadline_secs`, enforced server-side
    /// around the whole handler. Named: a client sees which budget fired,
    /// not a bare DEADLINE_EXCEEDED.
    async fn with_control_deadline<T, F>(&self, fut: F) -> Result<T, Status>
    where
        F: std::future::Future<Output = Result<T, Status>>,
    {
        let deadline = self.budgets.control_rpc_deadline();
        match tokio::time::timeout(deadline, fut).await {
            Ok(result) => result,
            Err(_) => Err(Status::deadline_exceeded(format!(
                "{} exceeded: control RPC did not complete within {} s",
                budgets::key_name("control_rpc_deadline_secs"),
                self.budgets.control_rpc_deadline_secs
            ))),
        }
    }

    /// Take one `control_plane.max_watchers_per_session` slot for
    /// `session_id`, or the named refusal.
    fn register_watcher(&self, session_id: &str) -> Result<WatcherGuard, Status> {
        let limit = u64::from(self.budgets.max_watchers_per_session);
        let mut counts = self
            .watchers
            .lock()
            .map_err(|_| Status::internal("watcher registry poisoned"))?;
        let current = u64::from(*counts.get(session_id).unwrap_or(&0));
        budgets::check("max_watchers_per_session", limit, current + 1, "watchers")
            .map_err(|limit| Status::resource_exhausted(limit.to_string()))?;
        *counts.entry(session_id.to_string()).or_insert(0) += 1;
        Ok(WatcherGuard {
            counts: Arc::clone(&self.watchers),
            session_id: session_id.to_string(),
        })
    }

    /// Open watch streams `session_id` currently holds.
    pub fn watchers_for_session(&self, session_id: &str) -> u32 {
        self.watchers
            .lock()
            .map(|c| *c.get(session_id).unwrap_or(&0))
            .unwrap_or(0)
    }

    pub fn with_durable(installation: &str, durable: Arc<DurableStore>) -> Self {
        Self::new_with_session_store(installation, SessionStore::with_durable(durable))
    }

    pub fn with_session_store(mut self, session_store: SessionStore) -> Self {
        self.session_store = session_store;
        self
    }

    /// Attach the authority-owned execution backend
    /// (`flowd-v2-execution-attempts-provenance`). Without one, the
    /// execution methods refuse outright: the service never invents an
    /// executor.
    /// `flowd-stale-executor-refused`: the build commit this daemon reports
    /// in `GetServerInfo`, the same stamp its `--version` banner prints, so a
    /// client can tell an executor older than itself and refuse by name.
    pub fn with_build_commit(mut self, commit: &str) -> Self {
        self.server_info.build_commit = commit.to_string();
        self
    }

    pub fn with_execution_backend(
        mut self,
        execution: Arc<dyn forge_flowd_protocol::ExecutionBackend>,
    ) -> Self {
        self.execution = Some(execution);
        self
    }

    pub fn with_gate_backend(
        mut self,
        gate_backend: Arc<dyn forge_flowd_protocol::GateBackend>,
    ) -> Self {
        self.gate_backend = Some(gate_backend);
        self
    }

    /// Record the install profile this node qualified for at startup
    /// (`protected-install-profile`), reported through `GetServerInfo`.
    pub fn with_install_profile(mut self, profile: forge_flowd_protocol::InstallProfile) -> Self {
        self.server_info.profile = profile;
        self
    }

    pub fn execution_backend(&self) -> Option<&Arc<dyn forge_flowd_protocol::ExecutionBackend>> {
        self.execution.as_ref()
    }

    pub fn build_semaphore(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.build_semaphore
    }

    pub fn project_builds(&self) -> &Arc<ProjectBuildShares> {
        &self.project_builds
    }

    pub fn control_semaphore(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.control_semaphore
    }

    pub fn watcher_semaphore(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.watcher_semaphore
    }

    /// Map a backend [`ProtocolError`] onto the gRPC status that preserves
    /// the distinct cause families §8.4 names.
    pub fn status_from_protocol_error(err: forge_flowd_protocol::ProtocolError) -> Status {
        match err {
            forge_flowd_protocol::ProtocolError::Unauthenticated(m) => Status::unauthenticated(m),
            forge_flowd_protocol::ProtocolError::WrongIdentity { expected, got } => {
                Status::unauthenticated(format!(
                    "wrong identity: expected {}, got {}",
                    expected, got
                ))
            }
            forge_flowd_protocol::ProtocolError::PolicyDenied(m) => Status::permission_denied(m),
            forge_flowd_protocol::ProtocolError::InvalidRequest(m) => {
                if m.starts_with("execution not found") {
                    Status::not_found(m)
                } else {
                    Status::invalid_argument(m)
                }
            }
            forge_flowd_protocol::ProtocolError::ResourceExhausted(m) => {
                Status::resource_exhausted(m)
            }
            forge_flowd_protocol::ProtocolError::StalePrecondition(m) => {
                Status::failed_precondition(m)
            }
            forge_flowd_protocol::ProtocolError::Unavailable(m) => Status::unavailable(m),
            forge_flowd_protocol::ProtocolError::ExecutionFailed(m) => Status::internal(m),
            forge_flowd_protocol::ProtocolError::Cancelled(m) => Status::cancelled(m),
            forge_flowd_protocol::ProtocolError::UnknownOutcome(m) => Status::unknown(m),
            forge_flowd_protocol::ProtocolError::Protocol(m) => Status::internal(m),
            forge_flowd_protocol::ProtocolError::MessageTooLarge(m) => Status::invalid_argument(m),
            forge_flowd_protocol::ProtocolError::ResultExpired(m) => Status::failed_precondition(m),
            forge_flowd_protocol::ProtocolError::UnsupportedProtocol(m) => Status::unimplemented(m),
            forge_flowd_protocol::ProtocolError::Cancelling(m) => {
                Status::failed_precondition(format!("cancelling: {m}"))
            }
        }
    }

    /// The canonical admission digest of a submitted intent: restricted
    /// RFC 8785 JCS, never a generic JSON serializer whose key ordering is
    /// unspecified (acceptance criterion of the manifest format).
    fn intent_canonical_digest(
        spec: &ExecutionSpec,
        workspace: &str,
        destination_ref: &str,
        staging_ref: &str,
        candidate_oid: &str,
    ) -> Result<String, Status> {
        // Every caller-controlled field that can change the admitted effect
        // belongs in the idempotency and one-action binding. In particular,
        // a different candidate must not replay a previous admission merely
        // because the execution spec happened to match.
        let value = serde_json::json!({
            "spec": spec,
            "workspace": workspace,
            "destination_ref": destination_ref,
            "staging_ref": staging_ref,
            "candidate_oid": candidate_oid,
        });
        let canonical = forge_flowd_protocol::jcs::canonicalize_restricted(&value)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        Ok(forge_flowd_protocol::jcs::digest(&canonical))
    }

    fn execution_backend_required(
        &self,
    ) -> Result<&Arc<dyn forge_flowd_protocol::ExecutionBackend>, Status> {
        self.execution
            .as_ref()
            .ok_or_else(|| Status::unimplemented("execution backend not configured on this flowd"))
    }

    pub fn session_store(&self) -> &SessionStore {
        &self.session_store
    }

    pub fn register_session(&self, token: impl Into<String>, session: ServerSession) {
        self.session_store.register_simple_session(
            &token.into(),
            &session.session_id,
            session.actions,
            session.exp,
        );
    }

    pub fn with_session(self, token: impl Into<String>, session: ServerSession) -> Self {
        self.register_session(token, session);
        self
    }

    /// tonic's decoder limit is set to twice `max_request_body_bytes`: it is
    /// the memory backstop, while `check_request_budgets` gives every body
    /// between the budget and the backstop its named refusal.
    pub fn create_server(self) -> FlowdServer<Self> {
        let backstop = Self::decoder_backstop(&self.budgets);
        FlowdServer::new(self).max_decoding_message_size(backstop)
    }

    /// `2 * control_plane.max_request_body_bytes`, saturating to `usize`.
    pub fn decoder_backstop(budgets: &ControlPlaneBudgets) -> usize {
        usize::try_from(budgets.max_request_body_bytes.saturating_mul(2)).unwrap_or(usize::MAX)
    }

    pub fn extract_bearer_token<T>(req: &TonicRequest<T>) -> Result<String, Status> {
        let auth_header = req.metadata().get("authorization").ok_or_else(|| {
            Status::unauthenticated("missing bearer credential in authorization metadata")
        })?;

        let auth_str = auth_header
            .to_str()
            .map_err(|_| Status::unauthenticated("invalid authorization header encoding"))?;

        let token = auth_str.strip_prefix("Bearer ").ok_or_else(|| {
            Status::unauthenticated("authorization header must use Bearer scheme")
        })?;

        Ok(token.to_string())
    }

    #[allow(clippy::result_large_err)]
    pub fn authenticate<T>(
        &self,
        req: &TonicRequest<T>,
        required_action: &str,
    ) -> Result<AuthorizedContext, Status> {
        let token = Self::extract_bearer_token(req)?;
        self.session_store
            .authenticate_and_authorize(&token, required_action, None)
    }

    pub fn convert_error(err: ProtocolError) -> pb::ProtocolError {
        let (code, message, expected, got) = match err {
            ProtocolError::Unauthenticated(msg) => (
                pb::ProtocolErrorCode::Unauthenticated,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::WrongIdentity { expected, got } => (
                pb::ProtocolErrorCode::WrongIdentity,
                "wrong identity".to_string(),
                expected,
                got,
            ),
            ProtocolError::PolicyDenied(msg) => (
                pb::ProtocolErrorCode::PolicyDenied,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::InvalidRequest(msg) => (
                pb::ProtocolErrorCode::InvalidRequest,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::ResourceExhausted(msg) => (
                pb::ProtocolErrorCode::ResourceExhausted,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::StalePrecondition(msg) => (
                pb::ProtocolErrorCode::StalePrecondition,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::Unavailable(msg) => (
                pb::ProtocolErrorCode::Unavailable,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::ExecutionFailed(msg) => (
                pb::ProtocolErrorCode::ExecutionFailed,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::Cancelled(msg) => (
                pb::ProtocolErrorCode::CancelledError,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::UnknownOutcome(msg) => (
                pb::ProtocolErrorCode::UnknownOutcome,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::Protocol(msg) => (
                pb::ProtocolErrorCode::Protocol,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::MessageTooLarge(msg) => (
                pb::ProtocolErrorCode::MessageTooLarge,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::ResultExpired(msg) => (
                pb::ProtocolErrorCode::ResultExpired,
                msg,
                String::new(),
                String::new(),
            ),
            ProtocolError::UnsupportedProtocol(msg) => (
                pb::ProtocolErrorCode::Protocol,
                format!("unsupported protocol: {msg}"),
                String::new(),
                String::new(),
            ),
            ProtocolError::Cancelling(msg) => (
                pb::ProtocolErrorCode::CancelledError,
                format!("cancelling: {msg}"),
                String::new(),
                String::new(),
            ),
        };
        pb::ProtocolError {
            code: code as i32,
            message,
            expected,
            got,
        }
    }
}

/// gRPC administrative service implementation for controller enrollment and revocation.
#[derive(Debug, Clone)]
pub struct FlowdAdminService {
    session_store: SessionStore,
    budgets: ControlPlaneBudgets,
}

impl FlowdAdminService {
    pub fn new(session_store: SessionStore) -> Self {
        let budgets = session_store.durable().config().control_plane.clone();
        FlowdAdminService {
            session_store,
            budgets,
        }
    }

    pub fn with_control_plane_budgets(mut self, budgets: ControlPlaneBudgets) -> Self {
        self.budgets = budgets;
        self
    }

    pub fn create_server(self) -> FlowdAdminServer<Self> {
        let backstop = FlowdService::decoder_backstop(&self.budgets);
        FlowdAdminServer::new(self).max_decoding_message_size(backstop)
    }

    pub fn extract_bearer_token<T>(req: &TonicRequest<T>) -> Result<String, Status> {
        FlowdService::extract_bearer_token(req)
    }
}

#[tonic::async_trait]
impl FlowdAdmin for FlowdAdminService {
    async fn enroll_controller(
        &self,
        request: TonicRequest<EnrollControllerRequest>,
    ) -> Result<TonicResponse<EnrollControllerResponse>, Status> {
        FlowdService::check_request_budgets(&self.budgets, &request)?;
        let token = FlowdService::extract_bearer_token(&request)?;
        let inner = request.into_inner();

        let actions = inner.actions;
        let project_id = if inner.project_id.is_empty() {
            None
        } else {
            Some(inner.project_id)
        };
        let constraints = inner.constraints.map(|c| c.into()).unwrap_or_default();
        let may_delegate = inner.may_delegate;
        let duration_seconds = inner.duration_seconds;
        let absolute_duration_seconds = inner.absolute_duration_seconds;

        let (info, cred_id, bearer_token) = self.session_store.enroll_controller(
            &token,
            &inner.requested_session_id,
            actions,
            project_id,
            constraints,
            may_delegate,
            duration_seconds,
            absolute_duration_seconds,
        )?;

        Ok(TonicResponse::new(EnrollControllerResponse {
            session: Some(info.into()),
            credential_id: cred_id,
            bearer_token: bearer_token.as_str().to_string(),
            error: None,
        }))
    }

    async fn revoke_session(
        &self,
        request: TonicRequest<RevokeSessionRequest>,
    ) -> Result<TonicResponse<RevokeSessionResponse>, Status> {
        FlowdService::check_request_budgets(&self.budgets, &request)?;
        let token = FlowdService::extract_bearer_token(&request)?;
        let inner = request.into_inner();

        let (session_id, revoked_at, descendant_count) =
            self.session_store
                .revoke_session(&token, &inner.session_id, inner.emergency)?;

        Ok(TonicResponse::new(RevokeSessionResponse {
            session_id,
            revoked_at,
            descendant_count,
            error: None,
        }))
    }
}

#[tonic::async_trait]
impl Flowd for FlowdService {
    async fn get_server_info(
        &self,
        request: TonicRequest<GetServerInfoRequest>,
    ) -> Result<TonicResponse<GetServerInfoResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            self.authenticate(&request, "server.info")?;

            Ok(TonicResponse::new(GetServerInfoResponse {
                info: Some(self.server_info.clone().into()),
                error: None,
            }))
        })
        .await
    }

    async fn submit_run(
        &self,
        request: TonicRequest<SubmitRunRequest>,
    ) -> Result<TonicResponse<SubmitRunResponse>, Status> {
        // Execution RPC: size budgets apply, the control deadline and the
        // control permit do not (a step runs for minutes on a build slot).
        Self::check_request_budgets(&self.budgets, &request)?;
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();
        // A per-step submission names an admitted attempt and a manifest
        // step. It carries no spec of its own (`ctl/docs/flowd-transports.md`
        // 7.1.1): the attempt's resolved manifest is the only scope. A spec
        // that is present is still validated as before.
        let execution_id_pb = inner.execution_id.ok_or_else(|| {
            Status::invalid_argument(
                "submit_run requires an execution_id: use begin_execution first",
            )
        })?;
        let spec: ExecutionSpec = inner.spec.map(Into::into).unwrap_or_default();
        let idempotency_key = inner.idempotency_key;

        let canonical_digest = {
            let json = serde_json::to_string(&spec).unwrap_or_default();
            session::hex_encode(&session::sha256_digest(json.as_bytes()))
        };

        let execution_id: OperationId = execution_id_pb.into();
        let step_id = inner.step_id;
        let backend = self.execution_backend_required()?.clone();

        // The domain validates the decoded step request and admits it
        // under one lock; the adapter only relays the outcome.
        let (_validated, op_id, recovered, session_id) = self.session_store.admit_run_request(
            &token,
            "run.submit",
            &format!("{}:step:{}", idempotency_key, step_id),
            &canonical_digest,
            RunRequest {
                spec,
                step_id: Some(step_id.clone()),
                ..RunRequest::default()
            },
            false,
        )?;
        if recovered {
            let backend_clone = backend.clone();
            let record =
                tokio::task::spawn_blocking(move || backend_clone.get_attempt(execution_id))
                    .await
                    .map_err(|e| Status::internal(format!("task join error: {}", e)))?
                    .map_err(Self::status_from_protocol_error)?;

            let step = record.steps.into_iter().find(|s| s.step_id == step_id);
            let exit_code = step.and_then(|s| s.exit_code).unwrap_or(-1);

            return Ok(TonicResponse::new(SubmitRunResponse {
                operation_id: Some(op_id.into()),
                error: None,
                step_exit_code: exit_code,
                attempt_terminal: record.status.is_terminal(),
                attempt_status: record.status.as_str().to_string(),
                remaining_step_ids: record.manifest.required_step_ids,
            }));
        }
        let intent = forge_flowd_protocol::SubmitStepIntent {
            execution_id,
            step_id,
            session_id,
            now: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            operation_id: Some(op_id),
        };
        let backend_clone = backend.clone();
        let outcome = tokio::task::spawn_blocking(move || backend_clone.submit_step(&intent))
            .await
            .map_err(|e| Status::internal(format!("task join error: {}", e)))?
            .map_err(Self::status_from_protocol_error)?;
        Ok(TonicResponse::new(SubmitRunResponse {
            operation_id: Some(op_id.into()),
            error: None,
            step_exit_code: outcome.exit_code.unwrap_or(-1),
            attempt_terminal: outcome.attempt_status.is_terminal(),
            attempt_status: outcome.attempt_status.as_str().to_string(),
            remaining_step_ids: outcome.remaining_step_ids,
        }))
    }

    async fn perform_gate(
        &self,
        request: TonicRequest<PerformGateRequest>,
    ) -> Result<TonicResponse<PerformGateResponse>, Status> {
        Self::check_request_budgets(&self.budgets, &request)?;
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();
        let action: GateAction = inner
            .action
            .ok_or_else(|| Status::invalid_argument("missing gate action"))?
            .try_into()
            .map_err(|e: convert::UnknownGateAction| {
                let commit = &self.server_info.build_commit;
                let build = if commit.is_empty() {
                    String::new()
                } else {
                    format!(" (daemon build {commit})")
                };
                Status::invalid_argument(format!("{e}{build}"))
            })?;
        let idempotency_key = inner.idempotency_key;

        let canonical_digest = {
            let json = serde_json::to_string(&action).unwrap_or_default();
            session::hex_encode(&session::sha256_digest(json.as_bytes()))
        };

        let backend = self
            .gate_backend
            .as_ref()
            .ok_or_else(|| Status::unimplemented("gate backend not configured on this flowd"))?;

        // The action's own project, when it names one, is checked against the
        // session's binding by the authority, so a session bound to project A
        // is refused for project B here and the refusal is audited by the
        // authority. An action that names none runs as the session's project.
        let admitted = self.session_store.admit_gate_operation(
            &token,
            action.named_project(),
            &idempotency_key,
            &canonical_digest,
        )?;
        let op_id = admitted.operation_id;
        let durable = self.session_store.durable_arc();

        // A replay (same session, same key, same action) returns the first
        // recorded result and runs nothing.
        if admitted.recovered {
            let state = durable
                .get_operation(&op_id)
                .map_err(grpc_status_from_durable)?
                .ok_or_else(|| Status::not_found(format!("operation '{op_id}' not found")))?;
            return match state.result {
                Some(result) => gate_response_from_result(&result),
                None => Err(Status::aborted(
                    "this gate request was admitted earlier and has no recorded result yet \
                     (still running, or interrupted): it is not run again, use a new idempotency key to retry",
                )),
            };
        }

        let gate_session = forge_flowd_protocol::GateSession {
            session_id: admitted.session_id,
            uid: admitted.uid,
            project: admitted.project_id,
        };
        let _ = durable.transition_operation_status(&op_id, OperationStatus::Running);
        let started = std::time::Instant::now();
        let outcome = tokio::task::spawn_blocking({
            let action = action.clone();
            let backend = backend.clone();
            move || backend.perform_gate(&gate_session, &action)
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        let duration_ms = started.elapsed().as_millis() as u64;
        let (result, terminal) = encode_gate_result(&outcome, duration_ms);
        // The gate has already run. A failure to record it must not hide the
        // outcome from the caller, so it is logged and the outcome returned.
        if let Err(e) = durable.set_operation_result(&op_id, result) {
            eprintln!("flowd: could not record gate result for operation {op_id}: {e}");
        }
        if let Err(e) = durable.transition_operation_status(&op_id, terminal) {
            eprintln!("flowd: could not complete gate operation {op_id}: {e}");
        }

        let output = outcome.map_err(Self::status_from_protocol_error)?;
        Ok(TonicResponse::new(PerformGateResponse {
            output_json: serde_json::to_string(&output).unwrap_or_default(),
            error: None,
        }))
    }

    type WatchOperationStream = ReceiverStream<Result<WatchOperationResponse, Status>>;

    /// Stream an operation's events. Setup is a control RPC (permit, size
    /// budgets, deadline); the stream itself holds one
    /// `control_plane.max_watchers_per_session` slot and one
    /// `MAX_CONCURRENT_WATCHERS` permit until it ends, and re-checks the
    /// caller's session every `control_plane.watch_authz_recheck_millis`,
    /// ending the stream with the authority's refusal once the session is
    /// revoked or expired.
    async fn watch_operation(
        &self,
        request: TonicRequest<WatchOperationRequest>,
    ) -> Result<TonicResponse<Self::WatchOperationStream>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let auth_ctx = self.authenticate(&request, "operation.read")?;
            let inner = request.get_ref();
            let op_id: OperationId = inner
                .operation_id
                .clone()
                .ok_or_else(|| Status::invalid_argument("missing operation id"))?
                .into();
            let from_sequence = inner.from_sequence;
            let durable = self.session_store.durable_arc();
            let owner = durable
                .get_operation_session_id(&op_id)
                .map_err(grpc_status_from_durable)?
                .ok_or_else(|| Status::not_found(format!("operation '{}' not found", op_id)))?;
            durable
                .check_read_scope(&auth_ctx.session_id, &owner)
                .map_err(grpc_status)?;

            let guard = self.register_watcher(&auth_ctx.session_id)?;
            let stream_permit = Arc::clone(&self.watcher_semaphore)
                .try_acquire_owned()
                .map_err(|_| {
                    Status::resource_exhausted(format!(
                        "MAX_CONCURRENT_WATCHERS exceeded: {} streams already open",
                        MAX_CONCURRENT_WATCHERS
                    ))
                })?;

            // Subscribe before replaying so no event can fall between the
            // replay and the live feed.
            let mut live = durable.get_or_create_event_channel(&op_id);
            let (replay, _gap) = durable
                .get_events_after(&op_id, from_sequence)
                .map_err(grpc_status_from_durable)?;
            let is_terminal = {
                let durable = Arc::clone(&durable);
                move || {
                    durable
                        .get_operation(&op_id)
                        .ok()
                        .flatten()
                        .map(|op| op.status.is_terminal())
                        .unwrap_or(true)
                }
            };

            let (tx, rx) = tokio::sync::mpsc::channel::<Result<WatchOperationResponse, Status>>(16);
            let recheck = self.budgets.watch_authz_recheck();
            let session_store = self.session_store.clone();
            let session_id = auth_ctx.session_id.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let _stream_permit = stream_permit;
                let mut last_seq = replay.last().map(|e| e.sequence).unwrap_or(0);
                let terminal = is_terminal();
                if !replay.is_empty() || terminal {
                    let batch = WatchOperationResponse {
                        events: replay.into_iter().map(Into::into).collect(),
                        more: !terminal,
                        error: None,
                    };
                    if tx.send(Ok(batch)).await.is_err() || terminal {
                        return;
                    }
                }
                let mut ticker = tokio::time::interval(recheck);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        _ = ticker.tick() => {
                            if let Err(status) = session_store.check_session_alive(&session_id) {
                                let _ = tx.send(Err(status)).await;
                                return;
                            }
                        }
                        received = live.recv() => {
                            let events: Vec<OperationEvent> = match received {
                                Ok(event) => vec![event],
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    match durable.get_events_after(&op_id, last_seq + 1) {
                                        Ok((events, _)) => events,
                                        Err(e) => {
                                            let _ = tx.send(Err(grpc_status_from_durable(e))).await;
                                            return;
                                        }
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                            };
                            let fresh: Vec<OperationEvent> =
                                events.into_iter().filter(|e| e.sequence > last_seq).collect();
                            if fresh.is_empty() {
                                continue;
                            }
                            last_seq = fresh.last().map(|e| e.sequence).unwrap_or(last_seq);
                            let terminal = is_terminal();
                            let batch = WatchOperationResponse {
                                events: fresh.into_iter().map(Into::into).collect(),
                                more: !terminal,
                                error: None,
                            };
                            if tx.send(Ok(batch)).await.is_err() || terminal {
                                return;
                            }
                        }
                        _ = tx.closed() => return,
                    }
                }
            });
            Ok(TonicResponse::new(ReceiverStream::new(rx)))
        })
        .await
    }

    async fn begin_execution(
        &self,
        request: TonicRequest<BeginExecutionRequest>,
    ) -> Result<TonicResponse<BeginExecutionResponse>, Status> {
        // Execution RPC: a build slot, never a control permit.
        let _build_permit = self
            .build_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("build/execution capacity exhausted"))?;
        Self::check_request_budgets(&self.budgets, &request)?;
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();
        let spec: ExecutionSpec = inner
            .spec
            .ok_or_else(|| Status::invalid_argument("missing execution spec"))?
            .into();
        // A project's own share of the build slots: one consumer never takes
        // every slot (`flowd-tenant-isolation-and-merge-lock-leak`).
        let _project_permit = self.project_builds.try_acquire(&spec.project_id)?;
        let idempotency_key = inner.idempotency_key;
        let backend = self.execution_backend_required()?.clone();

        // Canonical intent digest: restricted RFC 8785 JCS — the versioned
        // normalization including defaults; never a generic serializer.
        let canonical_digest = Self::intent_canonical_digest(
            &spec,
            &inner.workspace,
            &inner.destination_ref,
            &inner.staging_ref,
            &inner.candidate_oid,
        )?;

        // Authority validation and durable admission under one lock: the
        // domain refuses host paths, docker arguments, environment
        // forwarding, caller-supplied success and altered digests by name,
        // then reserves one execution slot (run capacity) and the session
        // quota, or returns RESOURCE_EXHAUSTED without creating pending
        // work. Identical retries recover the original admission.
        let (validated, execution_id, recovered, session_id) =
            self.session_store.admit_run_request(
                &token,
                "run.submit",
                &idempotency_key,
                &canonical_digest,
                RunRequest {
                    spec,
                    workspace: inner.workspace,
                    destination_ref: inner.destination_ref,
                    staging_ref: inner.staging_ref,
                    candidate_oid: inner.candidate_oid,
                    step_id: None,
                },
                true,
            )?;
        let spec = validated.spec().clone();

        if recovered {
            let backend_clone = backend.clone();
            let record =
                tokio::task::spawn_blocking(move || backend_clone.get_attempt(execution_id))
                    .await
                    .map_err(|e| Status::internal(format!("task join error: {}", e)))?
                    .map_err(Self::status_from_protocol_error)?;
            return Ok(TonicResponse::new(BeginExecutionResponse {
                execution_id: Some(execution_id.into()),
                preparation_operation_id: Some(record.preparation_operation_id.into()),
                resolved_manifest_digest: record.manifest_digest,
                required_step_ids: record.manifest.required_step_ids,
                error: None,
            }));
        }

        // Preparation is itself a durably admitted operation, admitted as
        // control (no second run slot: the attempt holds the one).
        let prep_key = format!("{}:prep", idempotency_key);
        let preparation = self.session_store.admit_operation(
            &token,
            "run.submit",
            Some(&spec.project_id),
            &prep_key,
            &canonical_digest,
            false,
        );
        let (preparation_operation_id, _, _) = match preparation {
            Ok(admission) => admission,
            Err(status) => {
                let _ = self
                    .session_store
                    .durable()
                    .transition_operation_status(&execution_id, OperationStatus::Refused);
                return Err(status);
            }
        };

        // The intent is built only from what the authority validated.
        let validated = validated.into_request();
        let intent = forge_flowd_protocol::BeginExecutionIntent {
            spec: validated.spec,
            idempotency_key: idempotency_key.clone(),
            workspace: non_empty(validated.workspace),
            destination_ref: non_empty(validated.destination_ref),
            staging_ref: non_empty(validated.staging_ref),
            candidate_oid: non_empty(validated.candidate_oid),
            session_id,
            now: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };
        let backend_clone = backend.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            backend_clone.begin(&intent, execution_id, preparation_operation_id)
        })
        .await
        .map_err(|e| Status::internal(format!("task join error: {}", e)))?;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                // The engine may reject before it takes a project slot (in
                // particular RESOURCE_EXHAUSTED). An admitted operation must
                // not remain pending or keep session capacity in that case.
                for id in [execution_id, preparation_operation_id] {
                    let _ = self
                        .session_store
                        .durable()
                        .transition_operation_status(&id, OperationStatus::Refused);
                }
                return Err(Self::status_from_protocol_error(error));
            }
        };

        Ok(TonicResponse::new(BeginExecutionResponse {
            execution_id: Some(outcome.execution_id.into()),
            preparation_operation_id: Some(outcome.preparation_operation_id.into()),
            resolved_manifest_digest: outcome.manifest_digest,
            required_step_ids: outcome.required_step_ids,
            error: None,
        }))
    }

    async fn get_execution(
        &self,
        request: TonicRequest<GetExecutionRequest>,
    ) -> Result<TonicResponse<GetExecutionResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let auth_ctx = self.authenticate(&request, "operation.read")?;
            let execution_id: OperationId = request
                .get_ref()
                .execution_id
                .clone()
                .ok_or_else(|| Status::invalid_argument("missing execution id"))?
                .into();
            let backend = self.execution_backend_required()?.clone();

            let reader = backend.clone();
            let record = tokio::task::spawn_blocking(move || backend.get_attempt(execution_id))
                .await
                .map_err(|e| Status::internal(format!("task join error: {}", e)))?
                .map_err(Self::status_from_protocol_error)?;
            // The operator may let one more session read this project's attempts. Every other call stays the owner's.
            if !reader.may_read_attempts(&record.project_id, &auth_ctx.session_id) {
                self.session_store
                    .authorize_attempt_access(&auth_ctx.session_id, &record.session_id)?;
            }
            Ok(TonicResponse::new(GetExecutionResponse {
                state: Some(execution_state_from_record(record)),
                error: None,
            }))
        })
        .await
    }

    async fn cancel_execution(
        &self,
        request: TonicRequest<CancelExecutionRequest>,
    ) -> Result<TonicResponse<CancelExecutionResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let auth_ctx = self.authenticate(&request, "operation.cancel")?;
            let execution_id: OperationId = request
                .get_ref()
                .execution_id
                .clone()
                .ok_or_else(|| Status::invalid_argument("missing execution id"))?
                .into();
            let backend = self.execution_backend_required()?.clone();

            let backend_clone = backend.clone();
            let record =
                tokio::task::spawn_blocking(move || backend_clone.get_attempt(execution_id))
                    .await
                    .map_err(|e| Status::internal(format!("task join error: {}", e)))?
                    .map_err(Self::status_from_protocol_error)?;
            self.session_store
                .authorize_attempt_access(&auth_ctx.session_id, &record.session_id)?;
            let status = tokio::task::spawn_blocking(move || backend.cancel_attempt(execution_id))
                .await
                .map_err(|e| Status::internal(format!("task join error: {}", e)))?
                .map_err(Self::status_from_protocol_error)?;
            let result = match status {
                // `RunningStep`: the running step was told to stop and its
                // own submission ends the attempt as `Cancelled`.
                forge_flowd_protocol::AttemptStatus::Cancelled
                | forge_flowd_protocol::AttemptStatus::RunningStep => CancellationResult::Stopping,
                forge_flowd_protocol::AttemptStatus::Succeeded
                | forge_flowd_protocol::AttemptStatus::Failed
                | forge_flowd_protocol::AttemptStatus::Abandoned => CancellationResult::Completed,
                _ => CancellationResult::TooLate,
            };
            Ok(TonicResponse::new(CancelExecutionResponse {
                result: Some(
                    CancelResult {
                        operation_id: execution_id,
                        result,
                    }
                    .into(),
                ),
                error: None,
            }))
        })
        .await
    }

    async fn create_child_session(
        &self,
        request: TonicRequest<CreateChildSessionRequest>,
    ) -> Result<TonicResponse<CreateChildSessionResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let inner = request.get_ref().clone();

            let actions = inner.actions;
            let project_id = if inner.project_id.is_empty() {
                None
            } else {
                Some(inner.project_id)
            };
            let constraints = inner.constraints.map(|c| c.into()).unwrap_or_default();
            let may_delegate = inner.may_delegate;
            let duration_seconds = inner.duration_seconds;
            let one_action_digest = if inner.one_action_request_digest.is_empty() {
                None
            } else {
                Some(inner.one_action_request_digest)
            };

            let (info, cred_id, bearer_token) = self.session_store.create_child_session(
                &token,
                actions,
                project_id,
                constraints,
                may_delegate,
                duration_seconds,
                one_action_digest,
            )?;

            Ok(TonicResponse::new(CreateChildSessionResponse {
                session: Some(info.into()),
                credential_id: cred_id,
                bearer_token: bearer_token.as_str().to_string(),
                error: None,
            }))
        })
        .await
    }

    async fn rotate_credential(
        &self,
        request: TonicRequest<RotateCredentialRequest>,
    ) -> Result<TonicResponse<RotateCredentialResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let overlap_seconds = request.get_ref().overlap_seconds;

            let (session_id, cred_id, bearer_token, old_exp) = self
                .session_store
                .rotate_credential(&token, overlap_seconds)?;

            Ok(TonicResponse::new(RotateCredentialResponse {
                session_id,
                new_credential_id: cred_id,
                new_bearer_token: bearer_token.as_str().to_string(),
                old_credential_expires_at: old_exp,
                error: None,
            }))
        })
        .await
    }

    async fn revoke_session(
        &self,
        request: TonicRequest<RevokeSessionRequest>,
    ) -> Result<TonicResponse<RevokeSessionResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let inner = request.get_ref();

            let (session_id, revoked_at, descendant_count) =
                self.session_store
                    .revoke_session(&token, &inner.session_id, inner.emergency)?;

            Ok(TonicResponse::new(RevokeSessionResponse {
                session_id,
                revoked_at,
                descendant_count,
                error: None,
            }))
        })
        .await
    }

    async fn register_workflow(
        &self,
        request: TonicRequest<RegisterWorkflowRequest>,
    ) -> Result<TonicResponse<RegisterWorkflowResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let inner = request.get_ref().clone();
            let backend = self.execution_backend_required()?.clone();
            // The request is its own idempotency key: the same bytes give the same version.
            let key = {
                let digest = session::sha256_digest(&prost::Message::encode_to_vec(&inner));
                format!("workflow.register:{}", session::hex_encode(&digest))
            };
            let (operation_id, recovered, registered_by) = self.session_store.admit_operation(
                &token,
                "workflow.register",
                Some(&inner.project_id),
                &key,
                &key,
                false,
            )?;
            let registration = forge_flowd_protocol::forge_host::WorkflowRegistration {
                project_id: inner.project_id,
                flow: forge_flowd_protocol::GateFlowPin {
                    name: inner.name,
                    path: inner.path,
                    digest: inner.digest,
                },
                registered_by,
            };
            let outcome = tokio::task::spawn_blocking(move || {
                backend.register_workflow(&registration, &inner.file)
            })
            .await
            .map_err(|e| Status::internal(format!("task join error: {e}")))?;
            if !recovered {
                let end = match &outcome {
                    Ok(_) => OperationStatus::Succeeded,
                    Err(_) => OperationStatus::Refused,
                };
                let durable = self.session_store.durable();
                let _ = durable.transition_operation_status(&operation_id, end);
            }
            let held = outcome.map_err(Self::status_from_protocol_error)?;
            Ok(TonicResponse::new(RegisterWorkflowResponse {
                version: held.flow.digest,
                created: held.created,
                registered_by: held.registered_by,
                registered_at: held.registered_at,
                step_ids: held.step_ids,
            }))
        })
        .await
    }

    async fn list_workflows(
        &self,
        request: TonicRequest<pb::ListWorkflowsRequest>,
    ) -> Result<TonicResponse<pb::ListWorkflowsResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let project_id = request.get_ref().project_id.clone();
            let caller = self.session_store.authenticate_and_authorize(
                &token,
                "workflow.register",
                Some(&project_id),
            )?;
            let backend = self.execution_backend_required()?.clone();
            let listed = tokio::task::spawn_blocking(move || {
                backend.list_workflows(&project_id, &caller.session_id)
            })
            .await
            .map_err(|e| Status::internal(format!("task join error: {e}")))?
            .map_err(Self::status_from_protocol_error)?;
            let workflows = listed.workflows.into_iter();
            Ok(TonicResponse::new(pb::ListWorkflowsResponse {
                workflows: workflows
                    .map(|w| pb::ListedWorkflow {
                        name: w.flow.name,
                        path: w.flow.path,
                        version: w.flow.digest,
                        registered_by: w.registered_by,
                        registered_at: w.registered_at,
                        step_ids: w.step_ids,
                    })
                    .collect(),
                more: listed.more,
            }))
        })
        .await
    }

    async fn read_reuse_predictions(
        &self,
        request: TonicRequest<pb::ReadReusePredictionsRequest>,
    ) -> Result<TonicResponse<pb::ReadReusePredictionsResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let project_id = request.get_ref().project_id.clone();
            // Whoever may run the checks may read what was predicted about them.
            let runs = self.session_store.authenticate_and_authorize(
                &token,
                "run.submit",
                Some(&project_id),
            );
            let backend = self.execution_backend_required()?.clone();
            if let Err(refused) = runs {
                // So may a session that reads this project's attempts, as in `resolve_workflow`: the plan service
                // holds `operation.read` and no `run.submit`, and a prediction says less than the attempt it is
                // about. Without this the hosted plan's `read-reuse-predictions` was refused for every project
                // (seen on the forge demo, 23 December 2026). Compile only, untested.
                self.session_store
                    .authenticate_and_authorize(&token, "operation.read", Some(&project_id))
                    .ok()
                    .filter(|who| backend.may_read_attempts(&project_id, &who.session_id))
                    .ok_or(refused)?;
            }
            let read = tokio::task::spawn_blocking(move || backend.reuse_predictions(&project_id))
                .await
                .map_err(|e| Status::internal(format!("task join error: {e}")))?
                .map_err(Self::status_from_protocol_error)?;
            Ok(TonicResponse::new(pb::ReadReusePredictionsResponse {
                predictions_json: serde_json::to_string(&read)
                    .map_err(|e| Status::internal(e.to_string()))?,
            }))
        })
        .await
    }

    async fn request_reuse(
        &self,
        request: TonicRequest<RequestReuseRequest>,
    ) -> Result<TonicResponse<RequestReuseResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let inner = request.get_ref().clone();
            if inner.idempotency_key.is_empty() {
                return Err(Status::invalid_argument("missing idempotency key"));
            }
            let backend = self.execution_backend_required()?.clone();
            let digest = session::hex_encode(&session::sha256_digest(
                &prost::Message::encode_to_vec(&inner),
            ));
            let (execution_id, recovered, _) = self.session_store.admit_operation(
                &token,
                "run.submit",
                Some(&inner.project_id),
                &inner.idempotency_key,
                &digest,
                false,
            )?;
            let durable = self.session_store.durable_arc();
            // A repeat gets the first answer back. A second receipt for one request could make two greens.
            if recovered {
                let answer = durable
                    .get_operation(&execution_id)
                    .map_err(grpc_status_from_durable)?
                    .and_then(|op| op.result)
                    .and_then(|r| serde_json::from_str(&r.stdout).ok())
                    .ok_or_else(|| {
                        Status::aborted("this request has no recorded answer, so it must run")
                    })?;
                return Ok(TonicResponse::new(reuse_response(answer)));
            }
            let end = |status| {
                let _ = durable.transition_operation_status(&execution_id, status);
            };
            let outcome = tokio::task::spawn_blocking(move || {
                backend.request_reuse(&forge_flowd_protocol::forge_host::ReuseRequest {
                    execution_id,
                    project_id: inner.project_id,
                    source_oid: inner.source_oid,
                    workflow_version: inner.workflow_version,
                })
            })
            .await
            .map_err(|e| Status::internal(format!("task join error: {e}")))?;
            let answer = match outcome {
                Ok(answer) => answer,
                Err(e) => {
                    end(OperationStatus::Refused);
                    return Err(Self::status_from_protocol_error(e));
                }
            };
            // The answer is on disk before the caller sees it. An answer that cannot be kept is not given.
            let kept = OperationResult {
                exit_code: Some(0),
                stdout: serde_json::to_string(&answer).unwrap_or_default(),
                stderr: String::new(),
                duration_ms: 0,
            };
            if let Err(e) = durable.set_operation_result(&execution_id, kept) {
                end(OperationStatus::Failed);
                return Err(grpc_status_from_durable(e));
            }
            end(OperationStatus::Running);
            end(OperationStatus::Succeeded);
            Ok(TonicResponse::new(reuse_response(answer)))
        })
        .await
    }

    async fn resolve_workflow(
        &self,
        request: TonicRequest<ResolveWorkflowRequest>,
    ) -> Result<TonicResponse<ResolveWorkflowResponse>, Status> {
        let _control_permit = self.admit_control(&request)?;
        self.with_control_deadline(async {
            let token = Self::extract_bearer_token(&request)?;
            let inner = request.get_ref().clone();
            // Whoever may run the version may ask what to pin.
            let project = Some(inner.project_id.as_str());
            let runs = self
                .session_store
                .authenticate_and_authorize(&token, "run.submit", project);
            let backend = self.execution_backend_required()?.clone();
            if let Err(refused) = runs {
                // So may a session the operator lets read this project's attempts: it compares one with this answer.
                self.session_store
                    .authenticate_and_authorize(&token, "operation.read", project)
                    .ok()
                    .filter(|who| backend.may_read_attempts(&inner.project_id, &who.session_id))
                    .ok_or(refused)?;
            }
            let resolved = tokio::task::spawn_blocking(move || {
                backend.resolve_workflow(&inner.project_id, &inner.version, &inner.source_oid)
            })
            .await
            .map_err(|e| Status::internal(format!("task join error: {e}")))?
            .map_err(Self::status_from_protocol_error)?;
            Ok(TonicResponse::new(ResolveWorkflowResponse {
                manifest_digest: resolved.manifest_digest,
                required_step_ids: resolved.required_step_ids,
                policy_version: resolved.policy_version,
            }))
        })
        .await
    }
}

fn reuse_response(answer: forge_flowd_protocol::forge_host::ReuseAnswer) -> RequestReuseResponse {
    RequestReuseResponse {
        receipt_json: answer
            .receipt
            .map(|r| serde_json::to_string(&r).unwrap_or_default())
            .unwrap_or_default(),
        manifest_digest: answer.manifest_digest,
        rerun_because: answer.rerun_because,
    }
}

#[cfg(test)]
mod tests;
