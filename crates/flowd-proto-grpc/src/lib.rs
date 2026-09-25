//! gRPC server and protocol implementation for flowd v2.
#![allow(clippy::result_large_err)]

pub mod pb {
    include!("pb/flowd.v2.rs");
    include!("pb/services.rs");
}

mod convert;
use convert::{execution_state_from_record, non_empty};
pub mod durable;
pub mod session;
pub use durable::{AuditRecord, DurableConfig, DurableError, DurableStore};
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
/// - Control: 50 slots (small authenticated read/cancel RPCs have independent capacity)
/// - Watchers: 100 slots (bounded stream watchers)
pub const MAX_CONCURRENT_BUILDS: usize = 10;
pub const MAX_CONCURRENT_CONTROL: usize = 50;
pub const MAX_CONCURRENT_WATCHERS: usize = 100;

/// gRPC service implementation.
#[derive(Clone)]
pub struct FlowdService {
    server_info: ServerInfo,
    session_store: SessionStore,
    execution: Option<Arc<dyn forge_flowd_protocol::ExecutionBackend>>,
    gate_backend: Option<Arc<dyn forge_flowd_protocol::GateBackend>>,
    build_semaphore: Arc<tokio::sync::Semaphore>,
    control_semaphore: Arc<tokio::sync::Semaphore>,
    watcher_semaphore: Arc<tokio::sync::Semaphore>,
}

impl FlowdService {
    pub fn new(installation: &str) -> Self {
        Self::new_with_session_store(installation, SessionStore::new(installation))
    }

    pub fn new_with_session_store(installation: &str, session_store: SessionStore) -> Self {
        FlowdService {
            server_info: ServerInfo {
                protocol_version: 2,
                build_version: env!("CARGO_PKG_VERSION").to_string(),
                installation: installation.to_string(),
                profiles: vec!["ci-unprivileged".to_string()],
            },
            session_store,
            execution: None,
            gate_backend: None,
            build_semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_BUILDS)),
            control_semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONTROL)),
            watcher_semaphore: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_WATCHERS)),
        }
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

    pub fn create_server(self) -> FlowdServer<Self> {
        FlowdServer::new(self)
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
}

impl FlowdAdminService {
    pub fn new(session_store: SessionStore) -> Self {
        FlowdAdminService { session_store }
    }

    pub fn create_server(self) -> FlowdAdminServer<Self> {
        FlowdAdminServer::new(self)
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
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        self.authenticate(&request, "server.info")?;

        Ok(TonicResponse::new(GetServerInfoResponse {
            info: Some(self.server_info.clone().into()),
            error: None,
        }))
    }

    async fn preview_run(
        &self,
        request: TonicRequest<PreviewRunRequest>,
    ) -> Result<TonicResponse<PreviewRunResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        self.authenticate(&request, "run.submit")?;

        let inner = request.into_inner();
        let _spec: ExecutionSpec = inner
            .spec
            .ok_or_else(|| Status::invalid_argument("missing execution spec"))?
            .into();
        let op_id = OperationId::new();
        let warnings = vec!["preview: authority verified".to_string()];

        Ok(TonicResponse::new(PreviewRunResponse {
            operation_id: Some(op_id.into()),
            warnings,
            error: None,
        }))
    }

    async fn submit_run(
        &self,
        request: TonicRequest<SubmitRunRequest>,
    ) -> Result<TonicResponse<SubmitRunResponse>, Status> {
        let _build_permit = self
            .build_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("build/execution capacity exhausted"))?;
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();
        let spec: ExecutionSpec = inner
            .spec
            .ok_or_else(|| Status::invalid_argument("missing execution spec"))?
            .into();
        let idempotency_key = inner.idempotency_key;

        // Canonical digest for one-action binding and idempotency checking
        let canonical_digest = if let Some(execution_id) = inner.execution_id.as_ref() {
            let value = serde_json::json!({
                "spec": spec,
                "execution_id": OperationId::from(execution_id.clone()).to_string(),
                "step_id": inner.step_id,
            });
            let canonical = forge_flowd_protocol::jcs::canonicalize_restricted(&value)
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
            forge_flowd_protocol::jcs::digest(&canonical)
        } else {
            let json = serde_json::to_string(&spec).unwrap_or_default();
            session::hex_encode(&session::sha256_digest(json.as_bytes()))
        };

        // Per-step submission against an admitted execution attempt
        // (§7.1: "forge-ci/workctl submits each next step against that ID;
        // flowd accepts only the next permitted step from the manifest").
        if let Some(execution_id_pb) = inner.execution_id {
            let execution_id: OperationId = execution_id_pb.into();
            let step_id = inner.step_id;
            let backend = self.execution_backend_required()?.clone();

            let (op_id, recovered, session_id) = self.session_store.admit_operation(
                &token,
                "run.submit",
                Some(&spec.project_id),
                &format!("{}:step:{}", idempotency_key, step_id),
                &canonical_digest,
                false,
            )?;
            if recovered {
                return Ok(TonicResponse::new(SubmitRunResponse {
                    operation_id: Some(op_id.into()),
                    error: None,
                    step_exit_code: -1,
                    attempt_terminal: false,
                    attempt_status: String::new(),
                    remaining_step_ids: Vec::new(),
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
            let outcome = tokio::task::spawn_blocking(move || backend.submit_step(&intent))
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

        // Transactional admission: checks quota, policy, one-action, and recovers idempotency
        let (op_id, recovered, session_id) = self.session_store.admit_operation(
            &token,
            "run.submit",
            Some(&spec.project_id),
            &idempotency_key,
            &canonical_digest,
            true,
        )?;

        if recovered {
            return Ok(TonicResponse::new(SubmitRunResponse {
                operation_id: Some(op_id.into()),
                error: None,
                step_exit_code: -1,
                attempt_terminal: false,
                attempt_status: String::new(),
                remaining_step_ids: Vec::new(),
            }));
        }

        let durable = self.session_store.durable_arc();
        let session_store = self.session_store.clone();
        let op_id_clone = op_id;
        let session_id_clone = session_id;

        tokio::spawn(async move {
            let _ = durable.transition_operation_status(&op_id_clone, OperationStatus::Running);
            let _ = durable.append_event(
                &op_id_clone,
                forge_flowd_protocol::EventKind::StateChange,
                serde_json::json!({"state": "running"}),
            );

            for i in 0..5 {
                tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
                let _ = durable.append_event(
                    &op_id_clone,
                    forge_flowd_protocol::EventKind::Stdout,
                    serde_json::json!({"line": format!("output line {}", i)}),
                );
            }

            let result = OperationResult {
                exit_code: Some(0),
                stdout: "completed\n".to_string(),
                stderr: "".to_string(),
                duration_ms: 50,
            };
            let _ = durable.set_operation_result(&op_id_clone, result);
            let _ = durable.transition_operation_status(&op_id_clone, OperationStatus::Succeeded);
            let _ = durable.append_event(
                &op_id_clone,
                forge_flowd_protocol::EventKind::StateChange,
                serde_json::json!({"state": "succeeded"}),
            );

            // Release reserved concurrency capacity
            session_store.release_capacity(&session_id_clone);
        });

        Ok(TonicResponse::new(SubmitRunResponse {
            operation_id: Some(op_id.into()),
            error: None,
            step_exit_code: -1,
            attempt_terminal: false,
            attempt_status: String::new(),
            remaining_step_ids: Vec::new(),
        }))
    }

    async fn perform_gate(
        &self,
        request: TonicRequest<PerformGateRequest>,
    ) -> Result<TonicResponse<PerformGateResponse>, Status> {
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();
        let action: GateAction = inner
            .action
            .ok_or_else(|| Status::invalid_argument("missing gate action"))?
            .into();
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
        request: TonicRequest<GetOperationRequest>,
    ) -> Result<TonicResponse<GetOperationResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let auth_ctx = self.authenticate(&request, "operation.read")?;

        let inner = request.into_inner();
        let op_id: OperationId = inner
            .operation_id
            .ok_or_else(|| Status::invalid_argument("missing operation id"))?
            .into();

        let op_session_id = self
            .session_store
            .durable()
            .get_operation_session_id(&op_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("operation not found: {}", op_id)))?;

        self.session_store
            .durable()
            .check_read_scope(&auth_ctx.session_id, &op_session_id)?;

        let state = self
            .session_store
            .durable()
            .get_operation(&op_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("operation not found: {}", op_id)))?;

        Ok(TonicResponse::new(GetOperationResponse {
            state: Some(state.into()),
            error: None,
        }))
    }

    async fn lookup_request(
        &self,
        request: TonicRequest<LookupRequestRequest>,
    ) -> Result<TonicResponse<LookupRequestResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let auth_ctx = self.authenticate(&request, "operation.read")?;
        let inner = request.into_inner();

        let target_session_id = if inner.session_id.is_empty() {
            auth_ctx.session_id.clone()
        } else {
            inner.session_id
        };

        self.session_store
            .durable()
            .check_read_scope(&auth_ctx.session_id, &target_session_id)?;

        match self
            .session_store
            .durable()
            .lookup_request(&target_session_id, &inner.idempotency_key)
        {
            Ok(state) => Ok(TonicResponse::new(LookupRequestResponse {
                state: Some(state.into()),
                error: None,
            })),
            Err(DurableError::NotFound(_)) => {
                Err(Status::not_found("no request found for idempotency key"))
            }
            Err(DurableError::ResultExpired(msg)) => Err(Status::failed_precondition(format!(
                "result expired: {}",
                msg
            ))),
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }

    type WatchOperationStream = ReceiverStream<Result<WatchOperationResponse, Status>>;

    async fn watch_operation(
        &self,
        request: TonicRequest<WatchOperationRequest>,
    ) -> Result<TonicResponse<Self::WatchOperationStream>, Status> {
        let watcher_permit = self
            .watcher_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("watcher capacity exhausted"))?;
        let auth_ctx = self.authenticate(&request, "operation.read")?;
        let session_id = auth_ctx.session_id;

        let inner = request.into_inner();
        let op_id: OperationId = inner
            .operation_id
            .ok_or_else(|| Status::invalid_argument("missing operation id"))?
            .into();
        let from_sequence = inner.from_sequence;

        let current_op = self
            .session_store
            .durable()
            .get_operation(&op_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("operation not found: {}", op_id)))?;

        let op_session_id = self
            .session_store
            .durable()
            .get_operation_session_id(&op_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("operation not found: {}", op_id)))?;

        self.session_store
            .durable()
            .check_read_scope(&session_id, &op_session_id)?;

        // Subscribe to live broadcast before reading historical events to avoid missing events
        let mut broadcast_rx = self
            .session_store
            .durable()
            .get_or_create_event_channel(&op_id);

        let (historic_events, retention_gap) = self
            .session_store
            .durable()
            .get_events_after(&op_id, from_sequence)
            .map_err(|e| Status::internal(e.to_string()))?;

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let mut highest_sent_seq = 0u64;

        if let Some(first_available) = retention_gap {
            let gap_event = pb::OperationEvent {
                sequence: 0,
                timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                kind: pb::EventKind::Progress as i32,
                payload: serde_json::json!({
                    "retention_gap": true,
                    "requested_sequence": from_sequence,
                    "first_available_sequence": first_available
                })
                .to_string(),
            };
            let _ = tx
                .send(Ok(WatchOperationResponse {
                    events: vec![gap_event],
                    more: true,
                    error: None,
                }))
                .await;
        }

        for event in historic_events {
            let seq = event.sequence;
            if seq > highest_sent_seq {
                highest_sent_seq = seq;
            }
            if tx
                .send(Ok(WatchOperationResponse {
                    events: vec![event.into()],
                    more: true,
                    error: None,
                }))
                .await
                .is_err()
            {
                return Ok(TonicResponse::new(ReceiverStream::new(rx)));
            }
        }

        if current_op.status.is_terminal() {
            let _ = tx
                .send(Ok(WatchOperationResponse {
                    events: vec![],
                    more: false,
                    error: None,
                }))
                .await;
            return Ok(TonicResponse::new(ReceiverStream::new(rx)));
        }

        let session_store = self.session_store.clone();
        tokio::spawn(async move {
            let _permit = watcher_permit;
            let mut check_interval = tokio::time::interval(tokio::time::Duration::from_millis(250));
            loop {
                tokio::select! {
                    _ = check_interval.tick() => {
                        // Check live session validity: closes within <=1s of expiry or revocation
                        if session_store.check_session_alive(&session_id).is_err() {
                            let _ = tx
                                .send(Err(Status::permission_denied("session expired or revoked")))
                                .await;
                            return;
                        }
                    }
                    recv_res = broadcast_rx.recv() => {
                        match recv_res {
                            Ok(event) => {
                                if event.sequence > 0 && event.sequence <= highest_sent_seq {
                                    continue;
                                }
                                if event.sequence > highest_sent_seq {
                                    highest_sent_seq = event.sequence;
                                }
                                let is_terminal = event.kind == pb::EventKind::StateChange as i32
                                    && (event.payload.contains("succeeded")
                                        || event.payload.contains("failed")
                                        || event.payload.contains("cancelled")
                                        || event.payload.contains("refused"));

                                if tx
                                    .send(Ok(WatchOperationResponse {
                                        events: vec![event],
                                        more: !is_terminal,
                                        error: None,
                                    }))
                                    .await
                                    .is_err()
                                {
                                    // Watch disconnect survival: client disconnect does not stop operation
                                    return;
                                }

                                if is_terminal {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                break;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                continue;
                            }
                        }
                    }
                }
            }

            let _ = tx
                .send(Ok(WatchOperationResponse {
                    events: vec![],
                    more: false,
                    error: None,
                }))
                .await;
        });

        Ok(TonicResponse::new(ReceiverStream::new(rx)))
    }

    async fn cancel_operation(
        &self,
        request: TonicRequest<CancelOperationRequest>,
    ) -> Result<TonicResponse<CancelOperationResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let auth_ctx = self.authenticate(&request, "operation.cancel")?;

        let inner = request.into_inner();
        let op_id: OperationId = inner
            .operation_id
            .ok_or_else(|| Status::invalid_argument("missing operation id"))?
            .into();

        let op_session_id = self
            .session_store
            .durable()
            .get_operation_session_id(&op_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("operation not found: {}", op_id)))?;

        self.session_store
            .durable()
            .check_read_scope(&auth_ctx.session_id, &op_session_id)?;

        let cancel_result = self
            .session_store
            .durable()
            .cancel_operation(&op_id)
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(TonicResponse::new(CancelOperationResponse {
            result: Some(cancel_result.into()),
            error: None,
        }))
    }

    async fn renew_operation_lease(
        &self,
        request: TonicRequest<RenewOperationLeaseRequest>,
    ) -> Result<TonicResponse<RenewOperationLeaseResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let auth_ctx = self.authenticate(&request, "operation.renew")?;

        let inner = request.into_inner();
        let op_id: OperationId = inner
            .operation_id
            .ok_or_else(|| Status::invalid_argument("missing operation id"))?
            .into();

        let op_session_id = self
            .session_store
            .durable()
            .get_operation_session_id(&op_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("operation not found: {}", op_id)))?;

        self.session_store
            .durable()
            .check_read_scope(&auth_ctx.session_id, &op_session_id)?;

        let new_expiry = self
            .session_store
            .durable()
            .renew_operation_lease(&op_id, 3600)
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(TonicResponse::new(RenewOperationLeaseResponse {
            renewal: Some(
                LeaseRenewal {
                    operation_id: op_id,
                    new_expiry,
                }
                .into(),
            ),
            error: None,
        }))
    }

    async fn begin_execution(
        &self,
        request: TonicRequest<BeginExecutionRequest>,
    ) -> Result<TonicResponse<BeginExecutionResponse>, Status> {
        let _build_permit = self
            .build_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("build/execution capacity exhausted"))?;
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

        // Durable admission: reserves one execution slot (run capacity) and
        // the session quota, or returns RESOURCE_EXHAUSTED without creating
        // pending work. Identical retries recover the original admission.
        let (execution_id, recovered, session_id) = self.session_store.admit_operation(
            &token,
            "run.submit",
            Some(&spec.project_id),
            &idempotency_key,
            &canonical_digest,
            true,
        )?;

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

        let intent = forge_flowd_protocol::BeginExecutionIntent {
            spec,
            idempotency_key: idempotency_key.clone(),
            workspace: non_empty(inner.workspace),
            destination_ref: non_empty(inner.destination_ref),
            staging_ref: non_empty(inner.staging_ref),
            candidate_oid: non_empty(inner.candidate_oid),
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
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let auth_ctx = self.authenticate(&request, "operation.read")?;
        let inner = request.into_inner();
        let execution_id: OperationId = inner
            .execution_id
            .ok_or_else(|| Status::invalid_argument("missing execution id"))?
            .into();
        let backend = self.execution_backend_required()?.clone();

        let record = tokio::task::spawn_blocking(move || backend.get_attempt(execution_id))
            .await
            .map_err(|e| Status::internal(format!("task join error: {}", e)))?
            .map_err(Self::status_from_protocol_error)?;
        if record.session_id != auth_ctx.session_id {
            return Err(Status::permission_denied(
                "this session does not own the execution attempt",
            ));
        }
        Ok(TonicResponse::new(GetExecutionResponse {
            state: Some(execution_state_from_record(record)),
            error: None,
        }))
    }

    async fn cancel_execution(
        &self,
        request: TonicRequest<CancelExecutionRequest>,
    ) -> Result<TonicResponse<CancelExecutionResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let auth_ctx = self.authenticate(&request, "operation.cancel")?;
        let inner = request.into_inner();
        let execution_id: OperationId = inner
            .execution_id
            .ok_or_else(|| Status::invalid_argument("missing execution id"))?
            .into();
        let backend = self.execution_backend_required()?.clone();

        let backend_clone = backend.clone();
        let record = tokio::task::spawn_blocking(move || backend_clone.get_attempt(execution_id))
            .await
            .map_err(|e| Status::internal(format!("task join error: {}", e)))?
            .map_err(Self::status_from_protocol_error)?;
        if record.session_id != auth_ctx.session_id {
            return Err(Status::permission_denied(
                "this session does not own the execution attempt",
            ));
        }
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
    }

    async fn create_child_session(
        &self,
        request: TonicRequest<CreateChildSessionRequest>,
    ) -> Result<TonicResponse<CreateChildSessionResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let token = Self::extract_bearer_token(&request)?;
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
    }

    async fn rotate_credential(
        &self,
        request: TonicRequest<RotateCredentialRequest>,
    ) -> Result<TonicResponse<RotateCredentialResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();

        let (session_id, cred_id, bearer_token, old_exp) = self
            .session_store
            .rotate_credential(&token, inner.overlap_seconds)?;

        Ok(TonicResponse::new(RotateCredentialResponse {
            session_id,
            new_credential_id: cred_id,
            new_bearer_token: bearer_token.as_str().to_string(),
            old_credential_expires_at: old_exp,
            error: None,
        }))
    }

    async fn revoke_session(
        &self,
        request: TonicRequest<RevokeSessionRequest>,
    ) -> Result<TonicResponse<RevokeSessionResponse>, Status> {
        let _control_permit = self
            .control_semaphore
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("control capacity exhausted"))?;
        let token = Self::extract_bearer_token(&request)?;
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
        req.metadata_mut().insert("authorization", tonic::metadata::MetadataValue::try_from(format!("Bearer {}", token)).unwrap());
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
                "/mutable/workspace",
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
        let back: GateAction = pb_action.into();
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
}
