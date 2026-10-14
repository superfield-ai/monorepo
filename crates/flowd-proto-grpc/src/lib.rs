//! gRPC server and protocol implementation for flowd v2.
#![allow(clippy::result_large_err)]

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
    CancelOperationRequest, CancelOperationResponse, CreateChildSessionRequest,
    CreateChildSessionResponse, EnrollControllerRequest, EnrollControllerResponse,
    GetExecutionRequest, GetExecutionResponse, GetOperationRequest, GetOperationResponse,
    GetServerInfoRequest, GetServerInfoResponse, LookupRequestRequest, LookupRequestResponse,
    PerformGateRequest, PerformGateResponse, PreviewRunRequest, PreviewRunResponse,
    RenewOperationLeaseRequest, RenewOperationLeaseResponse, RevokeSessionRequest,
    RevokeSessionResponse, RotateCredentialRequest, RotateCredentialResponse, SubmitRunRequest,
    SubmitRunResponse, WatchOperationRequest, WatchOperationResponse,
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
pub const MAX_CONCURRENT_CONTROL: usize = 50;
pub const MAX_CONCURRENT_WATCHERS: usize = 100;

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

    async fn preview_run(
        &self,
        _request: TonicRequest<PreviewRunRequest>,
    ) -> Result<TonicResponse<PreviewRunResponse>, Status> {
        Err(Status::unimplemented("unsupported"))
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
        let spec: ExecutionSpec = inner
            .spec
            .ok_or_else(|| Status::invalid_argument("missing execution spec"))?
            .into();
        let idempotency_key = inner.idempotency_key;

        let canonical_digest = {
            let json = serde_json::to_string(&spec).unwrap_or_default();
            session::hex_encode(&session::sha256_digest(json.as_bytes()))
        };

        if let Some(execution_id_pb) = inner.execution_id {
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
            return Ok(TonicResponse::new(SubmitRunResponse {
                operation_id: Some(op_id.into()),
                error: None,
                step_exit_code: outcome.exit_code.unwrap_or(-1),
                attempt_terminal: outcome.attempt_status.is_terminal(),
                attempt_status: outcome.attempt_status.as_str().to_string(),
                remaining_step_ids: outcome.remaining_step_ids,
            }));
        }

        Err(Status::unimplemented(
            "submit_run without execution_id is no longer supported in v2",
        ))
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

        let (_op_id, _recovered, _session_id) = self.session_store.admit_operation(
            &token,
            "gate.perform",
            None,
            &idempotency_key,
            &canonical_digest,
            false,
        )?;

        let backend = self
            .gate_backend
            .as_ref()
            .ok_or_else(|| Status::unimplemented("gate backend not configured on this flowd"))?;

        let output = tokio::task::spawn_blocking({
            let action = action.clone();
            let backend = backend.clone();
            move || backend.perform_gate(&action)
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .map_err(Self::status_from_protocol_error)?;

        Ok(TonicResponse::new(PerformGateResponse {
            output_json: serde_json::to_string(&output).unwrap_or_default(),
            error: None,
        }))
    }

    async fn get_operation(
        &self,
        _request: TonicRequest<GetOperationRequest>,
    ) -> Result<TonicResponse<GetOperationResponse>, Status> {
        Err(Status::unimplemented("unsupported"))
    }

    async fn lookup_request(
        &self,
        _request: TonicRequest<LookupRequestRequest>,
    ) -> Result<TonicResponse<LookupRequestResponse>, Status> {
        Err(Status::unimplemented("unsupported"))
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

    async fn cancel_operation(
        &self,
        _request: TonicRequest<CancelOperationRequest>,
    ) -> Result<TonicResponse<CancelOperationResponse>, Status> {
        Err(Status::unimplemented("unsupported"))
    }

    async fn renew_operation_lease(
        &self,
        _request: TonicRequest<RenewOperationLeaseRequest>,
    ) -> Result<TonicResponse<RenewOperationLeaseResponse>, Status> {
        Err(Status::unimplemented("unsupported"))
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

            let record = tokio::task::spawn_blocking(move || backend.get_attempt(execution_id))
                .await
                .map_err(|e| Status::internal(format!("task join error: {}", e)))?
                .map_err(Self::status_from_protocol_error)?;
            self.session_store
                .authorize_attempt_access(&auth_ctx.session_id, &record.session_id)?;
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
                forge_flowd_protocol::AttemptStatus::Cancelled => CancellationResult::Stopping,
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
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn gate_rpc_without_backend_fails() {
        let store = SessionStore::new("test");
        let svc = FlowdService::new_with_session_store("test", store.clone());
        let token = "test-token";
        store.register_simple_session(token, "s-1", vec!["gate.perform".to_string()], 9999999999);
        let mut req = tonic::Request::new(pb::PerformGateRequest {
            action: Some(pb::GateAction {
                r#type: pb::GateActionType::MergeFeature as i32,
                feature_id: "f1".to_string(),
                ..Default::default()
            }),
            idempotency_key: "idempotency_key".to_string(),
        });
        req.metadata_mut().insert(
            "authorization",
            tonic::metadata::MetadataValue::try_from(format!("Bearer {}", token)).unwrap(),
        );
        let resp = svc.perform_gate(req).await;
        assert!(resp.is_err());
        assert_eq!(resp.unwrap_err().code(), tonic::Code::Unimplemented);
    }
    use super::*;

    #[test]
    fn execution_intent_digest_binds_candidate_and_workspace_fields() {
        let spec = ExecutionSpec {
            project_id: "ctl".to_string(),
            source_oid: "a".repeat(40),
            ..ExecutionSpec::default()
        };
        let digest = FlowdService::intent_canonical_digest(
            &spec,
            "",
            "refs/heads/main",
            "refs/heads/staging/one",
            &"a".repeat(40),
        )
        .unwrap();
        assert_ne!(
            digest,
            FlowdService::intent_canonical_digest(
                &spec,
                "",
                "refs/heads/main",
                "refs/heads/staging/two",
                &"a".repeat(40),
            )
            .unwrap()
        );
        assert_ne!(
            digest,
            FlowdService::intent_canonical_digest(
                &spec,
                "workspace-123",
                "refs/heads/main",
                "refs/heads/staging/one",
                &"a".repeat(40),
            )
            .unwrap()
        );
    }

    #[test]
    fn session_context_conversion_roundtrip() {
        let sc = SessionContext {
            session_id: "sess-12345".to_string(),
        };
        let pb_sc: pb::SessionContext = sc.clone().into();
        assert_eq!(pb_sc.session_id, "sess-12345");
        let back: SessionContext = pb_sc.into();
        assert_eq!(back, sc);
    }

    #[test]
    fn convert_error_unauthenticated() {
        let err = ProtocolError::Unauthenticated("missing token".to_string());
        let pb_err = FlowdService::convert_error(err);
        assert_eq!(pb_err.code, pb::ProtocolErrorCode::Unauthenticated as i32);
        assert_eq!(pb_err.message, "missing token");
    }

    #[test]
    fn gate_action_conversion_roundtrip() {
        let action = GateAction::MergeFeature {
            feature_id: "feat-auth-1".to_string(),
            args: serde_json::json!({}),
        };
        let pb_action: pb::GateAction = action.clone().into();
        assert_eq!(pb_action.r#type, pb::GateActionType::MergeFeature as i32);
        let back: GateAction = pb_action.try_into().unwrap();
        assert_eq!(back, action);
    }

    #[test]
    fn service_auth_checks() {
        let svc = FlowdService::new("test-inst").with_session(
            "valid-token-secret",
            ServerSession {
                session_id: "sess-1".to_string(),
                actions: vec!["server.info".to_string()],
                nbf: 0,
                exp: u64::MAX,
            },
        );

        // 1. Missing header
        let req1 = TonicRequest::new(GetServerInfoRequest {});
        let err1 = svc.authenticate(&req1, "server.info").unwrap_err();
        assert_eq!(err1.code(), tonic::Code::Unauthenticated);
        assert!(err1.message().contains("missing bearer credential"));

        // 2. Invalid scheme
        let mut req2 = TonicRequest::new(GetServerInfoRequest {});
        req2.metadata_mut()
            .insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());
        let err2 = svc.authenticate(&req2, "server.info").unwrap_err();
        assert_eq!(err2.code(), tonic::Code::Unauthenticated);
        assert!(err2.message().contains("must use Bearer scheme"));

        // 3. Unknown token
        let mut req3 = TonicRequest::new(GetServerInfoRequest {});
        req3.metadata_mut()
            .insert("authorization", "Bearer wrong-token".parse().unwrap());
        let err3 = svc.authenticate(&req3, "server.info").unwrap_err();
        assert_eq!(err3.code(), tonic::Code::Unauthenticated);
        assert!(err3
            .message()
            .contains("invalid or unknown bearer credential"));

        // 4. Valid token, correct action
        let mut req4 = TonicRequest::new(GetServerInfoRequest {});
        req4.metadata_mut().insert(
            "authorization",
            "Bearer valid-token-secret".parse().unwrap(),
        );
        let session = svc.authenticate(&req4, "server.info").unwrap();
        assert_eq!(session.session_id, "sess-1");

        // 5. Valid token, missing action
        let mut req5 = TonicRequest::new(GetServerInfoRequest {});
        req5.metadata_mut().insert(
            "authorization",
            "Bearer valid-token-secret".parse().unwrap(),
        );
        let err5 = svc.authenticate(&req5, "run.submit").unwrap_err();
        assert_eq!(err5.code(), tonic::Code::PermissionDenied);
    }

    // ----------------------------------------------------------------------
    // `control-plane-budgets`: the limits this adapter enforces.
    // ----------------------------------------------------------------------

    use forge_flowd_protocol::{
        AttemptRecord, AttemptStatus, BeginExecutionIntent, BeginExecutionOutcome,
        CandidateBinding, CandidateRequest, ExecutionBackend, ExecutionManifest,
    };
    use tokio_stream::StreamExt;

    const SESSION: &str = "sess-budgets";
    const TOKEN: &str = "budgets-token";

    /// `get_attempt` takes `delay`; `cancel_attempt` acks at once.
    struct StubBackend {
        delay: std::time::Duration,
    }

    impl ExecutionBackend for StubBackend {
        fn begin(
            &self,
            _: &BeginExecutionIntent,
            _: OperationId,
            _: OperationId,
        ) -> Result<BeginExecutionOutcome, ProtocolError> {
            Err(ProtocolError::Unavailable("stub".to_string()))
        }
        fn submit_step(
            &self,
            _: &forge_flowd_protocol::SubmitStepIntent,
        ) -> Result<forge_flowd_protocol::StepSubmissionOutcome, ProtocolError> {
            Err(ProtocolError::Unavailable("stub".to_string()))
        }
        fn get_attempt(&self, execution_id: OperationId) -> Result<AttemptRecord, ProtocolError> {
            std::thread::sleep(self.delay);
            Ok(AttemptRecord {
                execution_id,
                preparation_operation_id: OperationId::new(),
                session_id: SESSION.to_string(),
                project_id: "ctl".to_string(),
                status: AttemptStatus::RunningStep,
                intent_digest: String::new(),
                manifest: ExecutionManifest::default(),
                manifest_digest: String::new(),
                workspace: String::new(),
                slot: 1,
                steps: Vec::new(),
                created_at: 0,
                updated_at: 0,
                started_at: None,
                finished_at: None,
                failure_reason: None,
                lease_until: None,
                absolute_deadline: None,
                active_watchdog_id: None,
                output_bytes: 0,
                degraded: false,
                receipt: None,
                profile: Default::default(),
                execution_profile: String::new(),
                stop_cause: None,
                lifecycle: None,
                lifecycle_history: Vec::new(),
                runtime_name: None,
            })
        }
        fn cancel_attempt(&self, _: OperationId) -> Result<AttemptStatus, ProtocolError> {
            Ok(AttemptStatus::Cancelled)
        }
        fn verify_candidate(
            &self,
            _: &CandidateRequest,
        ) -> Result<CandidateBinding, ProtocolError> {
            Err(ProtocolError::Unavailable("stub".to_string()))
        }
    }

    fn service(budgets: ControlPlaneBudgets) -> (FlowdService, SessionStore) {
        let store = SessionStore::new("budgets");
        store.register_simple_session(
            TOKEN,
            SESSION,
            vec![
                "server.info".to_string(),
                "operation.read".to_string(),
                "operation.cancel".to_string(),
            ],
            u64::MAX,
        );
        let svc = FlowdService::new_with_session_store("budgets", store.clone())
            .with_execution_backend(Arc::new(StubBackend {
                delay: std::time::Duration::ZERO,
            }))
            .with_control_plane_budgets(budgets);
        (svc, store)
    }

    fn authed<T>(message: T) -> TonicRequest<T> {
        let mut request = TonicRequest::new(message);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
        request
    }

    fn operation(store: &SessionStore, key: &str) -> OperationId {
        store
            .admit_operation(TOKEN, "operation.read", None, key, "digest", false)
            .unwrap()
            .0
    }

    /// `control_plane.max_request_body_bytes`: a body at the budget passes
    /// this check, one byte over is refused by key.
    #[tokio::test]
    async fn request_body_is_accepted_at_the_limit_and_refused_by_name_past_it() {
        let (svc, _) = service(ControlPlaneBudgets {
            max_request_body_bytes: 64,
            max_output_event_bytes: 64,
            ..Default::default()
        });
        let body = |len: usize| pb::CreateChildSessionRequest {
            actions: vec!["x".repeat(len)],
            ..Default::default()
        };
        // field tag (1) + length prefix (1) + payload = 64 bytes.
        let at_limit = authed(body(62));
        assert_eq!(prost::Message::encoded_len(at_limit.get_ref()), 64);
        let err = svc.create_child_session(at_limit).await.unwrap_err();
        assert!(
            !err.message().contains("control_plane."),
            "{}",
            err.message()
        );

        let err = svc
            .create_child_session(authed(body(63)))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message()
                .starts_with("control_plane.max_request_body_bytes exceeded: 65 bytes"),
            "{}",
            err.message()
        );
    }

    /// `control_plane.max_metadata_bytes`, counted as key + value bytes.
    #[tokio::test]
    async fn metadata_is_accepted_at_the_limit_and_refused_by_name_past_it() {
        let (svc, _) = service(ControlPlaneBudgets {
            max_metadata_bytes: 256,
            ..Default::default()
        });
        let with_header = |len: usize| {
            let mut request = authed(GetServerInfoRequest {});
            request
                .metadata_mut()
                .insert("x-pad", "p".repeat(len).parse().unwrap());
            request
        };
        let auth_bytes = "authorization".len() + format!("Bearer {TOKEN}").len();
        let pad_at_limit = 256 - auth_bytes - "x-pad".len();
        svc.get_server_info(with_header(pad_at_limit))
            .await
            .expect("metadata exactly at the budget is accepted");
        let err = svc
            .get_server_info(with_header(pad_at_limit + 1))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message()
                .starts_with("control_plane.max_metadata_bytes exceeded: 257 bytes"),
            "{}",
            err.message()
        );
    }

    /// `control_plane.max_watchers_per_session`: the second stream opens,
    /// the third is refused by key, and closing a stream frees its slot.
    #[tokio::test]
    async fn watchers_per_session_are_accepted_at_the_limit_and_refused_by_name_past_it() {
        let (svc, store) = service(ControlPlaneBudgets::default());
        let op = operation(&store, "watch");
        let watch = || {
            authed(pb::WatchOperationRequest {
                operation_id: Some(op.into()),
                from_sequence: 0,
            })
        };
        let first = svc.watch_operation(watch()).await.unwrap().into_inner();
        let second = svc.watch_operation(watch()).await.unwrap().into_inner();
        assert_eq!(svc.watchers_for_session(SESSION), 2);
        let err = svc.watch_operation(watch()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
        assert!(
            err.message()
                .starts_with("control_plane.max_watchers_per_session exceeded: 3 watchers"),
            "{}",
            err.message()
        );

        drop(first);
        drop(second);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while svc.watchers_for_session(SESSION) != 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(svc.watchers_for_session(SESSION), 0);
        svc.watch_operation(watch())
            .await
            .expect("a freed slot is reusable");
    }

    /// A watch delivers appended events live and ends on the terminal
    /// state change.
    #[tokio::test]
    async fn watch_streams_events_until_terminal() {
        let (svc, store) = service(ControlPlaneBudgets::default());
        let op = operation(&store, "stream");
        let mut stream = svc
            .watch_operation(authed(pb::WatchOperationRequest {
                operation_id: Some(op.into()),
                from_sequence: 0,
            }))
            .await
            .unwrap()
            .into_inner();
        store
            .durable()
            .append_event(
                &op,
                forge_flowd_protocol::EventKind::Stdout,
                serde_json::json!("hello"),
            )
            .unwrap();
        let batch = stream.next().await.unwrap().unwrap();
        assert_eq!(batch.events.len(), 1);
        assert!(batch.more);
        store
            .durable()
            .transition_operation_status(&op, OperationStatus::Running)
            .unwrap();
        store
            .durable()
            .transition_operation_status(&op, OperationStatus::Succeeded)
            .unwrap();
        let mut saw_terminal = false;
        while let Some(item) = stream.next().await {
            if !item.unwrap().more {
                saw_terminal = true;
                break;
            }
        }
        assert!(saw_terminal);
    }

    /// `control_plane.watch_authz_recheck_millis`: a session that expires
    /// under an open watch ends the stream with the authority's refusal
    /// within a couple of recheck ticks, not at the next event.
    #[tokio::test]
    async fn watch_rechecks_authorization_on_the_configured_interval() {
        let store = SessionStore::new("recheck");
        // The session is live when the watch opens, however slow the host
        // is: it expires only when the test expires it below, not when a
        // one-second wall-clock window happens to close.
        store.register_simple_session(TOKEN, SESSION, vec!["operation.read".to_string()], u64::MAX);
        let svc = FlowdService::new_with_session_store("recheck", store.clone())
            .with_control_plane_budgets(ControlPlaneBudgets {
                watch_authz_recheck_millis: 100,
                ..Default::default()
            });
        let op = operation(&store, "expiring");
        let mut stream = svc
            .watch_operation(authed(pb::WatchOperationRequest {
                operation_id: Some(op.into()),
                from_sequence: 0,
            }))
            .await
            .unwrap()
            .into_inner();
        // Expire the session under the open watch: re-register it with an
        // expiry long past.
        store.register_simple_session(TOKEN, SESSION, vec!["operation.read".to_string()], 1);
        // Event awaited: the stream's refusal item. Replayed/live event
        // batches may precede it; the first error item is the recheck
        // firing. Ending the stream on the recheck rather than at the next
        // event (none ever comes here) is the property, so a bound stays:
        // 30 s is generous for 100 ms ticks on a loaded 16-cpu host, and a
        // watch that never rechecked would never end at all.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let err = loop {
            let item = tokio::time::timeout_at(deadline, stream.next())
                .await
                .expect("timed out after 30s waiting for the watch to end with the expired session's refusal")
                .expect("stream must end with the refusal, not silently");
            if let Err(status) = item {
                break status;
            }
        };
        assert_eq!(
            err.code(),
            tonic::Code::PermissionDenied,
            "{}",
            err.message()
        );
    }

    /// `control_plane.control_rpc_deadline_secs`, server side: a control
    /// handler that overruns is cut off by key.
    #[tokio::test]
    async fn control_deadline_is_enforced_by_name_on_the_server() {
        let store = SessionStore::new("deadline");
        store.register_simple_session(TOKEN, SESSION, vec!["operation.read".to_string()], u64::MAX);
        let svc = FlowdService::new_with_session_store("deadline", store)
            .with_execution_backend(Arc::new(StubBackend {
                delay: std::time::Duration::from_secs(3),
            }))
            .with_control_plane_budgets(ControlPlaneBudgets {
                control_rpc_deadline_secs: 1,
                ..Default::default()
            });
        let started = std::time::Instant::now();
        let err = svc
            .get_execution(authed(pb::GetExecutionRequest {
                execution_id: Some(OperationId::new().into()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::DeadlineExceeded);
        assert!(
            err.message()
                .starts_with("control_plane.control_rpc_deadline_secs"),
            "{}",
            err.message()
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    /// Control concurrency and execution slots are independent counters:
    /// a saturated build pool never refuses a control RPC, an exhausted
    /// control pool never refuses by the control key on an execution RPC,
    /// and a control RPC never moves the build count.
    #[tokio::test]
    async fn control_concurrency_and_execution_slots_are_independent() {
        let (svc, _) = service(ControlPlaneBudgets {
            max_concurrent_control: 1,
            ..Default::default()
        });
        let builds = Arc::clone(svc.build_semaphore());
        let held_builds = builds
            .acquire_many(MAX_CONCURRENT_BUILDS as u32)
            .await
            .unwrap();
        assert_eq!(builds.available_permits(), 0);
        svc.get_server_info(authed(GetServerInfoRequest {}))
            .await
            .expect("control admitted while every build slot is held");
        assert_eq!(builds.available_permits(), 0);
        svc.cancel_execution(authed(pb::CancelExecutionRequest {
            execution_id: Some(OperationId::new().into()),
        }))
        .await
        .expect("cancellation admitted while every build slot is held");
        drop(held_builds);
        assert_eq!(svc.control_semaphore().available_permits(), 1);

        let held_control = svc.control_semaphore().acquire().await.unwrap();
        let err = svc
            .get_server_info(authed(GetServerInfoRequest {}))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
        assert!(
            err.message()
                .starts_with("control_plane.max_concurrent_control exceeded"),
            "{}",
            err.message()
        );
        let err = svc
            .begin_execution(authed(pb::BeginExecutionRequest::default()))
            .await
            .unwrap_err();
        assert!(
            !err.message().contains("max_concurrent_control"),
            "an execution RPC must not be admitted through the control counter: {}",
            err.message()
        );
        assert_eq!(builds.available_permits(), MAX_CONCURRENT_BUILDS);
        drop(held_control);
    }
}
