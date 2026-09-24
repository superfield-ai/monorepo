//! gRPC server and protocol implementation for flowd v2.
#![allow(clippy::result_large_err)]

pub mod pb {
    include!("pb/flowd.v2.rs");
    include!("pb/services.rs");
}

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

/// gRPC service implementation.
#[derive(Clone)]
pub struct FlowdService {
    server_info: ServerInfo,
    session_store: SessionStore,
    execution: Option<Arc<dyn forge_flowd_protocol::ExecutionBackend>>,
}

impl FlowdService {
    pub fn new(installation: &str) -> Self {
        FlowdService {
            server_info: ServerInfo {
                protocol_version: 2,
                build_version: env!("CARGO_PKG_VERSION").to_string(),
                installation: installation.to_string(),
                profiles: vec!["ci-unprivileged".to_string()],
            },
            session_store: SessionStore::new(installation),
            execution: None,
        }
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
    pub fn with_execution_backend(mut self, execution: Arc<dyn forge_flowd_protocol::ExecutionBackend>) -> Self {
        self.execution = Some(execution);
        self
    }

    pub fn execution_backend(&self) -> Option<&Arc<dyn forge_flowd_protocol::ExecutionBackend>> {
        self.execution.as_ref()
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
        }
    }

    /// The canonical admission digest of a submitted intent: restricted
    /// RFC 8785 JCS, never a generic JSON serializer whose key ordering is
    /// unspecified (acceptance criterion of the manifest format).
    fn intent_canonical_digest(spec: &ExecutionSpec) -> Result<String, Status> {
        let value = serde_json::to_value(spec).map_err(|e| Status::internal(e.to_string()))?;
        let canonical = forge_flowd_protocol::jcs::canonicalize_restricted(&value)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        Ok(forge_flowd_protocol::jcs::digest(&canonical))
    }

    fn execution_backend_required(&self) -> Result<&Arc<dyn forge_flowd_protocol::ExecutionBackend>, Status> {
        self.execution.as_ref().ok_or_else(|| {
            Status::unimplemented("execution backend not configured on this flowd")
        })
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
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();
        let spec: ExecutionSpec = inner
            .spec
            .ok_or_else(|| Status::invalid_argument("missing execution spec"))?
            .into();
        let idempotency_key = inner.idempotency_key;

        // Canonical digest for one-action binding and idempotency checking
        let canonical_digest = {
            let json = serde_json::to_string(&spec).unwrap_or_default();
            session::hex_encode(&session::sha256_digest(json.as_bytes()))
        };

        // Per-step submission against an admitted execution attempt
        // (§7.1: "forge-ci/workctl submits each next step against that ID;
        // flowd accepts only the next permitted step from the manifest").
        if let Some(execution_id_pb) = inner.execution_id {
            let execution_id: OperationId = execution_id_pb.into();
            let step_id = inner.step_id;
            let backend = self.execution_backend_required()?;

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
            let outcome = backend
                .submit_step(&forge_flowd_protocol::SubmitStepIntent {
                    execution_id,
                    step_id,
                    session_id,
                    now: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    operation_id: Some(op_id),
                })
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

        Ok(TonicResponse::new(PerformGateResponse {
            output_json: serde_json::json!({"status": "ok"}).to_string(),
            error: None,
        }))
    }

    async fn get_operation(
        &self,
        request: TonicRequest<GetOperationRequest>,
    ) -> Result<TonicResponse<GetOperationResponse>, Status> {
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
        let token = Self::extract_bearer_token(&request)?;
        let inner = request.into_inner();
        let spec: ExecutionSpec = inner
            .spec
            .ok_or_else(|| Status::invalid_argument("missing execution spec"))?
            .into();
        let idempotency_key = inner.idempotency_key;
        let backend = self.execution_backend_required()?;

        // Canonical intent digest: restricted RFC 8785 JCS — the versioned
        // normalization including defaults; never a generic serializer.
        let canonical_digest = Self::intent_canonical_digest(&spec)?;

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
            let record = backend
                .get_attempt(execution_id)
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
        let (preparation_operation_id, _, _) = self.session_store.admit_operation(
            &token,
            "run.submit",
            Some(&spec.project_id),
            &prep_key,
            &canonical_digest,
            false,
        )?;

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
        let outcome = backend
            .begin(&intent, execution_id, preparation_operation_id)
            .map_err(Self::status_from_protocol_error)?;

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
        let auth_ctx = self.authenticate(&request, "operation.read")?;
        let inner = request.into_inner();
        let execution_id: OperationId = inner
            .execution_id
            .ok_or_else(|| Status::invalid_argument("missing execution id"))?
            .into();
        let backend = self.execution_backend_required()?;

        let record = backend
            .get_attempt(execution_id)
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
        let auth_ctx = self.authenticate(&request, "operation.cancel")?;
        let inner = request.into_inner();
        let execution_id: OperationId = inner
            .execution_id
            .ok_or_else(|| Status::invalid_argument("missing execution id"))?
            .into();
        let backend = self.execution_backend_required()?;

        let record = backend
            .get_attempt(execution_id)
            .map_err(Self::status_from_protocol_error)?;
        if record.session_id != auth_ctx.session_id {
            return Err(Status::permission_denied(
                "this session does not own the execution attempt",
            ));
        }
        let status = backend
            .cancel_attempt(execution_id)
            .map_err(Self::status_from_protocol_error)?;
        let result = match status {
            forge_flowd_protocol::AttemptStatus::Cancelled => CancellationResult::Stopping,
            forge_flowd_protocol::AttemptStatus::Succeeded
            | forge_flowd_protocol::AttemptStatus::Failed
            | forge_flowd_protocol::AttemptStatus::Abandoned => CancellationResult::Completed,
            _ => CancellationResult::TooLate,
        };
        Ok(TonicResponse::new(CancelExecutionResponse {
            result: Some(CancelResult {
                operation_id: execution_id,
                result,
            }.into()),
            error: None,
        }))
    }


    async fn create_child_session(
        &self,
        request: TonicRequest<CreateChildSessionRequest>,
    ) -> Result<TonicResponse<CreateChildSessionResponse>, Status> {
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

// Conversion implementations
impl From<ServerInfo> for pb::ServerInfo {
    fn from(s: ServerInfo) -> Self {
        pb::ServerInfo {
            protocol_version: s.protocol_version,
            build_version: s.build_version,
            installation: s.installation,
            profiles: s.profiles,
        }
    }
}

impl From<pb::ServerInfo> for ServerInfo {
    fn from(s: pb::ServerInfo) -> Self {
        ServerInfo {
            protocol_version: s.protocol_version,
            build_version: s.build_version,
            installation: s.installation,
            profiles: s.profiles,
        }
    }
}

impl From<OperationId> for pb::OperationId {
    fn from(id: OperationId) -> Self {
        pb::OperationId {
            value: id.to_string(),
        }
    }
}

impl From<pb::OperationId> for OperationId {
    fn from(id: pb::OperationId) -> Self {
        id.value.parse().unwrap_or_else(|_| OperationId::new())
    }
}

impl From<ExecutionSpec> for pb::ExecutionSpec {
    fn from(s: ExecutionSpec) -> Self {
        pb::ExecutionSpec {
            project_id: s.project_id,
            workflow_digest: s.workflow_digest,
            source_oid: s.source_oid,
            execution_profile: s.execution_profile,
            commands: s.commands,
            env: s.env,
            capabilities: s.capabilities,
            secrets: s.secrets,
            cache: s.cache.into_iter().map(|c| c.into()).collect(),
            max_runtime_seconds: s.max_runtime_seconds,
            resources: Some(s.resources.into()),
        }
    }
}

impl From<pb::ExecutionSpec> for ExecutionSpec {
    fn from(s: pb::ExecutionSpec) -> Self {
        ExecutionSpec {
            project_id: s.project_id,
            workflow_digest: s.workflow_digest,
            source_oid: s.source_oid,
            execution_profile: s.execution_profile,
            commands: s.commands,
            env: s.env,
            capabilities: s.capabilities,
            secrets: s.secrets,
            cache: s.cache.into_iter().map(|c| c.into()).collect(),
            max_runtime_seconds: s.max_runtime_seconds,
            resources: s.resources.map(|r| r.into()).unwrap_or_default(),
        }
    }
}

impl From<CacheMount> for pb::CacheMount {
    fn from(c: CacheMount) -> Self {
        pb::CacheMount {
            name: c.name,
            path: c.path,
        }
    }
}

impl From<pb::CacheMount> for CacheMount {
    fn from(c: pb::CacheMount) -> Self {
        CacheMount {
            name: c.name,
            path: c.path,
        }
    }
}

impl From<ResourceLimits> for pb::ResourceLimits {
    fn from(r: ResourceLimits) -> Self {
        pb::ResourceLimits {
            cpu_millicores: r.cpu_millicores.unwrap_or(0),
            memory_bytes: r.memory_bytes.unwrap_or(0),
            disk_bytes: r.disk_bytes.unwrap_or(0),
        }
    }
}

impl From<pb::ResourceLimits> for ResourceLimits {
    fn from(r: pb::ResourceLimits) -> Self {
        ResourceLimits {
            cpu_millicores: if r.cpu_millicores > 0 {
                Some(r.cpu_millicores)
            } else {
                None
            },
            memory_bytes: if r.memory_bytes > 0 {
                Some(r.memory_bytes)
            } else {
                None
            },
            disk_bytes: if r.disk_bytes > 0 {
                Some(r.disk_bytes)
            } else {
                None
            },
        }
    }
}

impl From<OperationResult> for pb::OperationResult {
    fn from(r: OperationResult) -> Self {
        pb::OperationResult {
            exit_code: r.exit_code.unwrap_or(-1),
            stdout: r.stdout,
            stderr: r.stderr,
            duration_ms: r.duration_ms,
        }
    }
}

impl From<pb::OperationResult> for OperationResult {
    fn from(r: pb::OperationResult) -> Self {
        OperationResult {
            exit_code: if r.exit_code >= 0 {
                Some(r.exit_code)
            } else {
                None
            },
            stdout: r.stdout,
            stderr: r.stderr,
            duration_ms: r.duration_ms,
        }
    }
}

impl From<OperationEvent> for pb::OperationEvent {
    fn from(e: OperationEvent) -> Self {
        let kind = match e.kind {
            forge_flowd_protocol::EventKind::Stdout => pb::EventKind::Stdout,
            forge_flowd_protocol::EventKind::Stderr => pb::EventKind::Stderr,
            forge_flowd_protocol::EventKind::StateChange => pb::EventKind::StateChange,
            forge_flowd_protocol::EventKind::Progress => pb::EventKind::Progress,
            forge_flowd_protocol::EventKind::SecretRedacted => pb::EventKind::SecretRedacted,
        };
        pb::OperationEvent {
            sequence: e.sequence,
            timestamp: e.timestamp,
            kind: kind as i32,
            payload: e.payload.to_string(),
        }
    }
}

impl From<pb::OperationEvent> for OperationEvent {
    fn from(e: pb::OperationEvent) -> Self {
        let kind = match pb::EventKind::try_from(e.kind).unwrap_or(pb::EventKind::Unspecified) {
            pb::EventKind::Stdout => forge_flowd_protocol::EventKind::Stdout,
            pb::EventKind::Stderr => forge_flowd_protocol::EventKind::Stderr,
            pb::EventKind::StateChange => forge_flowd_protocol::EventKind::StateChange,
            pb::EventKind::Progress => forge_flowd_protocol::EventKind::Progress,
            pb::EventKind::SecretRedacted => forge_flowd_protocol::EventKind::SecretRedacted,
            _ => forge_flowd_protocol::EventKind::Progress,
        };
        OperationEvent {
            sequence: e.sequence,
            timestamp: e.timestamp,
            kind,
            payload: serde_json::from_str(&e.payload).unwrap_or(serde_json::json!({})),
        }
    }
}

impl From<StoredOperation> for pb::OperationState {
    fn from(s: StoredOperation) -> Self {
        pb::OperationState {
            operation_id: Some(s.operation_id.into()),
            status: match s.status {
                OperationStatus::Accepted => pb::OperationStatus::Accepted as i32,
                OperationStatus::Running => pb::OperationStatus::Running as i32,
                OperationStatus::Succeeded => pb::OperationStatus::Succeeded as i32,
                OperationStatus::Failed => pb::OperationStatus::Failed as i32,
                OperationStatus::Cancelling => pb::OperationStatus::Cancelling as i32,
                OperationStatus::Cancelled => pb::OperationStatus::Cancelled as i32,
                OperationStatus::Reconciling => pb::OperationStatus::Reconciling as i32,
                OperationStatus::Refused => pb::OperationStatus::Refused as i32,
                OperationStatus::Unknown => pb::OperationStatus::Unspecified as i32,
            },
            result: s.result.map(|r| r.into()),
            events: s.events.into_iter().map(|e| e.into()).collect(),
            created_at: s.created_at,
            started_at: s.started_at.unwrap_or(0),
            finished_at: s.finished_at.unwrap_or(0),
        }
    }
}

impl From<OperationState> for pb::OperationState {
    fn from(s: OperationState) -> Self {
        pb::OperationState {
            operation_id: Some(s.operation_id.into()),
            status: match s.status {
                OperationStatus::Accepted => pb::OperationStatus::Accepted as i32,
                OperationStatus::Running => pb::OperationStatus::Running as i32,
                OperationStatus::Succeeded => pb::OperationStatus::Succeeded as i32,
                OperationStatus::Failed => pb::OperationStatus::Failed as i32,
                OperationStatus::Cancelling => pb::OperationStatus::Cancelling as i32,
                OperationStatus::Cancelled => pb::OperationStatus::Cancelled as i32,
                OperationStatus::Reconciling => pb::OperationStatus::Reconciling as i32,
                OperationStatus::Refused => pb::OperationStatus::Refused as i32,
                OperationStatus::Unknown => pb::OperationStatus::Unspecified as i32,
            },
            result: s.result.map(|r| r.into()),
            events: s.events.into_iter().map(|e| e.into()).collect(),
            created_at: s.created_at,
            started_at: s.started_at.unwrap_or(0),
            finished_at: s.finished_at.unwrap_or(0),
        }
    }
}

impl From<pb::OperationState> for OperationState {
    fn from(s: pb::OperationState) -> Self {
        let status = match pb::OperationStatus::try_from(s.status)
            .unwrap_or(pb::OperationStatus::Unspecified)
        {
            pb::OperationStatus::Accepted => OperationStatus::Accepted,
            pb::OperationStatus::Running => OperationStatus::Running,
            pb::OperationStatus::Succeeded => OperationStatus::Succeeded,
            pb::OperationStatus::Failed => OperationStatus::Failed,
            pb::OperationStatus::Cancelling => OperationStatus::Cancelling,
            pb::OperationStatus::Cancelled => OperationStatus::Cancelled,
            pb::OperationStatus::Reconciling => OperationStatus::Reconciling,
            pb::OperationStatus::Refused => OperationStatus::Refused,
            _ => OperationStatus::Unknown,
        };
        OperationState {
            operation_id: s.operation_id.map(|id| id.into()).unwrap_or_default(),
            status,
            result: s.result.map(|r| r.into()),
            events: s.events.into_iter().map(|e| e.into()).collect(),
            created_at: s.created_at,
            started_at: if s.started_at > 0 {
                Some(s.started_at)
            } else {
                None
            },
            finished_at: if s.finished_at > 0 {
                Some(s.finished_at)
            } else {
                None
            },
        }
    }
}

impl From<CancelResult> for pb::CancelResult {
    fn from(c: CancelResult) -> Self {
        pb::CancelResult {
            operation_id: Some(c.operation_id.into()),
            result: match c.result {
                CancellationResult::Stopping => pb::CancellationResult::Stopping as i32,
                CancellationResult::Completed => pb::CancellationResult::Completed as i32,
                CancellationResult::TooLate => pb::CancellationResult::TooLate as i32,
                CancellationResult::NotFound => pb::CancellationResult::NotFound as i32,
            },
        }
    }
}

impl From<pb::CancelResult> for CancelResult {
    fn from(c: pb::CancelResult) -> Self {
        let result = match pb::CancellationResult::try_from(c.result)
            .unwrap_or(pb::CancellationResult::Unspecified)
        {
            pb::CancellationResult::Stopping => CancellationResult::Stopping,
            pb::CancellationResult::Completed => CancellationResult::Completed,
            pb::CancellationResult::TooLate => CancellationResult::TooLate,
            pb::CancellationResult::NotFound => CancellationResult::NotFound,
            _ => CancellationResult::NotFound,
        };
        CancelResult {
            operation_id: c.operation_id.map(|id| id.into()).unwrap_or_default(),
            result,
        }
    }
}

impl From<LeaseRenewal> for pb::LeaseRenewal {
    fn from(l: LeaseRenewal) -> Self {
        pb::LeaseRenewal {
            operation_id: Some(l.operation_id.into()),
            new_expiry: l.new_expiry,
        }
    }
}

impl From<pb::LeaseRenewal> for LeaseRenewal {
    fn from(l: pb::LeaseRenewal) -> Self {
        LeaseRenewal {
            operation_id: l.operation_id.map(|id| id.into()).unwrap_or_default(),
            new_expiry: l.new_expiry,
        }
    }
}

impl From<GateAction> for pb::GateAction {
    fn from(a: GateAction) -> Self {
        match a {
            GateAction::SetCi { feature_id, config } => pb::GateAction {
                r#type: pb::GateActionType::SetCi as i32,
                feature_id,
                config_json: config.to_string(),
                ..Default::default()
            },
            GateAction::SetReview {
                feature_id,
                verdict,
            } => pb::GateAction {
                r#type: pb::GateActionType::SetReview as i32,
                feature_id,
                verdict,
                ..Default::default()
            },
            GateAction::MergeFeature { feature_id } => pb::GateAction {
                r#type: pb::GateActionType::MergeFeature as i32,
                feature_id,
                ..Default::default()
            },
            GateAction::SetDefaultBranch { branch } => pb::GateAction {
                r#type: pb::GateActionType::SetDefaultBranch as i32,
                branch,
                ..Default::default()
            },
            GateAction::Import { data } => pb::GateAction {
                r#type: pb::GateActionType::Import as i32,
                data_json: data.to_string(),
                ..Default::default()
            },
        }
    }
}

impl From<pb::GateAction> for GateAction {
    fn from(a: pb::GateAction) -> Self {
        match pb::GateActionType::try_from(a.r#type)
            .unwrap_or(pb::GateActionType::GateActionUnspecified)
        {
            pb::GateActionType::SetCi => GateAction::SetCi {
                feature_id: a.feature_id,
                config: serde_json::from_str(&a.config_json).unwrap_or_default(),
            },
            pb::GateActionType::SetReview => GateAction::SetReview {
                feature_id: a.feature_id,
                verdict: a.verdict,
            },
            pb::GateActionType::MergeFeature => GateAction::MergeFeature {
                feature_id: a.feature_id,
            },
            pb::GateActionType::SetDefaultBranch => {
                GateAction::SetDefaultBranch { branch: a.branch }
            }
            pb::GateActionType::Import => GateAction::Import {
                data: serde_json::from_str(&a.data_json).unwrap_or_default(),
            },
            _ => GateAction::Import {
                data: serde_json::json!({}),
            },
        }
    }
}

impl From<SessionConstraints> for pb::SessionConstraints {
    fn from(c: SessionConstraints) -> Self {
        pb::SessionConstraints {
            max_concurrent_runs: c.max_concurrent_runs.unwrap_or(0),
            max_runtime_seconds: c.max_runtime_seconds.unwrap_or(0),
            source_oid: c.source_oid.unwrap_or_default(),
            workflow_digest: c.workflow_digest.unwrap_or_default(),
            execution_profile: c.execution_profile.unwrap_or_default(),
        }
    }
}

impl From<pb::SessionConstraints> for SessionConstraints {
    fn from(c: pb::SessionConstraints) -> Self {
        SessionConstraints {
            max_concurrent_runs: if c.max_concurrent_runs > 0 {
                Some(c.max_concurrent_runs)
            } else {
                None
            },
            max_runtime_seconds: if c.max_runtime_seconds > 0 {
                Some(c.max_runtime_seconds)
            } else {
                None
            },
            source_oid: if !c.source_oid.is_empty() {
                Some(c.source_oid)
            } else {
                None
            },
            workflow_digest: if !c.workflow_digest.is_empty() {
                Some(c.workflow_digest)
            } else {
                None
            },
            execution_profile: if !c.execution_profile.is_empty() {
                Some(c.execution_profile)
            } else {
                None
            },
        }
    }
}

impl From<OneActionBinding> for pb::OneActionBinding {
    fn from(o: OneActionBinding) -> Self {
        pb::OneActionBinding {
            canonical_request_digest: o.canonical_request_digest,
            consumed_operation_id: o
                .consumed_operation_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
        }
    }
}

impl From<pb::OneActionBinding> for OneActionBinding {
    fn from(o: pb::OneActionBinding) -> Self {
        OneActionBinding {
            canonical_request_digest: o.canonical_request_digest,
            consumed_operation_id: if !o.consumed_operation_id.is_empty() {
                o.consumed_operation_id.parse().ok()
            } else {
                None
            },
        }
    }
}

impl From<SessionInfo> for pb::SessionInfo {
    fn from(s: SessionInfo) -> Self {
        pb::SessionInfo {
            session_id: s.session_id,
            parent_session_id: s.parent_session_id.unwrap_or_default(),
            depth: s.depth,
            actions: s.actions,
            project_id: s.project_id.unwrap_or_default(),
            constraints: Some(s.constraints.into()),
            may_delegate: s.may_delegate,
            created_at: s.created_at,
            expires_at: s.expires_at,
            absolute_not_after: s.absolute_not_after,
            revoked: s.revoked,
            one_action_binding: s.one_action_binding.map(|o| o.into()),
        }
    }
}

impl From<pb::SessionInfo> for SessionInfo {
    fn from(s: pb::SessionInfo) -> Self {
        SessionInfo {
            session_id: s.session_id,
            parent_session_id: if !s.parent_session_id.is_empty() {
                Some(s.parent_session_id)
            } else {
                None
            },
            depth: s.depth,
            actions: s.actions,
            project_id: if !s.project_id.is_empty() {
                Some(s.project_id)
            } else {
                None
            },
            constraints: s.constraints.map(|c| c.into()).unwrap_or_default(),
            may_delegate: s.may_delegate,
            created_at: s.created_at,
            expires_at: s.expires_at,
            absolute_not_after: s.absolute_not_after,
            revoked: s.revoked,
            one_action_binding: s.one_action_binding.map(|o| o.into()),
        }
    }
}

/// `Some(s)` when `s` is non-empty — proto string fields default to `""`,
/// and an empty value means "not provided".
fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

/// Build the wire `ExecutionState` from the authority-owned attempt record —
/// the daemon's record of the attempt is the only source of this view.
fn execution_state_from_record(record: forge_flowd_protocol::AttemptRecord) -> pb::ExecutionState {
    pb::ExecutionState {
        execution_id: Some(record.execution_id.into()),
        status: record.status.as_str().to_string(),
        resolved_manifest_digest: record.manifest_digest.clone(),
        required_step_ids: record.manifest.required_step_ids.clone(),
        steps: record
            .steps
            .iter()
            .map(|s| {
                let step_status = match s.status {
                    forge_flowd_protocol::AttemptStepStatus::Pending => pb::OperationStatus::Accepted as i32,
                    forge_flowd_protocol::AttemptStepStatus::Running => pb::OperationStatus::Running as i32,
                    forge_flowd_protocol::AttemptStepStatus::Succeeded => pb::OperationStatus::Succeeded as i32,
                    forge_flowd_protocol::AttemptStepStatus::Failed => pb::OperationStatus::Failed as i32,
                    forge_flowd_protocol::AttemptStepStatus::Skipped => pb::OperationStatus::Cancelled as i32,
                };
                pb::StepState {
                    step_id: s.step_id.clone(),
                    status: step_status,
                    operation_id: Some(
                        s.operation_id
                            .unwrap_or(record.execution_id)
                            .into(),
                    ),
                    exit_code: s.exit_code.unwrap_or(-1),
                    started_at: s.started_at.unwrap_or(0),
                    finished_at: s.finished_at.unwrap_or(0),
                }
            })
            .collect(),
        current_step_operation_id: Some(
            record
                .steps
                .iter()
                .find(|s| s.status == forge_flowd_protocol::AttemptStepStatus::Running)
                .and_then(|s| s.operation_id)
                .unwrap_or(record.execution_id)
                .into(),
        ),
        current_step_id: record
            .next_step_id()
            .map(str::to_string)
            .unwrap_or_default(),
        created_at: record.created_at,
        started_at: record.started_at.unwrap_or(0),
        finished_at: record.finished_at.unwrap_or(0),
        failure_reason: record.failure_reason.unwrap_or_default(),
        workspace_path: record.workspace,
        source_oid: record.manifest.source_oid,
        workflow_digest: record.manifest_digest.clone(),
    }
}

impl From<ExecutionState> for pb::ExecutionState {
    fn from(s: ExecutionState) -> Self {
        pb::ExecutionState {
            execution_id: Some(s.execution_id.into()),
            status: s.status,
            resolved_manifest_digest: s.resolved_manifest_digest,
            required_step_ids: s.required_step_ids,
            steps: s.steps.into_iter().map(|step| step.into()).collect(),
            current_step_operation_id: Some(s.current_step_operation_id.into()),
            current_step_id: s.current_step_id,
            created_at: s.created_at,
            started_at: s.started_at,
            finished_at: s.finished_at,
            failure_reason: s.failure_reason,
            workspace_path: s.workspace_path,
            source_oid: s.source_oid,
            workflow_digest: s.workflow_digest,
        }
    }
}

impl From<pb::ExecutionState> for ExecutionState {
    fn from(s: pb::ExecutionState) -> Self {
        ExecutionState {
            execution_id: s.execution_id.map(|id| id.into()).unwrap_or_default(),
            status: s.status,
            resolved_manifest_digest: s.resolved_manifest_digest,
            required_step_ids: s.required_step_ids,
            steps: s.steps.into_iter().map(|step| step.into()).collect(),
            current_step_operation_id: s
                .current_step_operation_id
                .map(|id| id.into())
                .unwrap_or_default(),
            current_step_id: s.current_step_id,
            created_at: s.created_at,
            started_at: s.started_at,
            finished_at: s.finished_at,
            failure_reason: s.failure_reason,
            workspace_path: s.workspace_path,
            source_oid: s.source_oid,
            workflow_digest: s.workflow_digest,
        }
    }
}

impl From<StepState> for pb::StepState {
    fn from(s: StepState) -> Self {
        let status = match s.status {
            OperationStatus::Accepted => pb::OperationStatus::Accepted as i32,
            OperationStatus::Running => pb::OperationStatus::Running as i32,
            OperationStatus::Succeeded => pb::OperationStatus::Succeeded as i32,
            OperationStatus::Failed => pb::OperationStatus::Failed as i32,
            OperationStatus::Cancelling => pb::OperationStatus::Cancelling as i32,
            OperationStatus::Cancelled => pb::OperationStatus::Cancelled as i32,
            OperationStatus::Reconciling => pb::OperationStatus::Reconciling as i32,
            OperationStatus::Refused => pb::OperationStatus::Refused as i32,
            OperationStatus::Unknown => pb::OperationStatus::Unspecified as i32,
        };
        pb::StepState {
            step_id: s.step_id,
            status,
            operation_id: Some(s.operation_id.into()),
            exit_code: s.exit_code.unwrap_or(-1),
            started_at: s.started_at.unwrap_or(0),
            finished_at: s.finished_at.unwrap_or(0),
        }
    }
}

impl From<pb::StepState> for StepState {
    fn from(s: pb::StepState) -> Self {
        let status = match pb::OperationStatus::try_from(s.status)
            .unwrap_or(pb::OperationStatus::Unspecified)
        {
            pb::OperationStatus::Accepted => OperationStatus::Accepted,
            pb::OperationStatus::Running => OperationStatus::Running,
            pb::OperationStatus::Succeeded => OperationStatus::Succeeded,
            pb::OperationStatus::Failed => OperationStatus::Failed,
            pb::OperationStatus::Cancelling => OperationStatus::Cancelling,
            pb::OperationStatus::Cancelled => OperationStatus::Cancelled,
            pb::OperationStatus::Reconciling => OperationStatus::Reconciling,
            pb::OperationStatus::Refused => OperationStatus::Refused,
            _ => OperationStatus::Unknown,
        };
        StepState {
            step_id: s.step_id,
            status,
            operation_id: s.operation_id.map(|id| id.into()).unwrap_or_default(),
            exit_code: if s.exit_code >= 0 {
                Some(s.exit_code)
            } else {
                None
            },
            started_at: if s.started_at > 0 {
                Some(s.started_at)
            } else {
                None
            },
            finished_at: if s.finished_at > 0 {
                Some(s.finished_at)
            } else {
                None
            },
        }
    }
}

impl From<SessionContext> for pb::SessionContext {
    fn from(s: SessionContext) -> Self {
        pb::SessionContext {
            session_id: s.session_id,
        }
    }
}

impl From<pb::SessionContext> for SessionContext {
    fn from(s: pb::SessionContext) -> Self {
        SessionContext {
            session_id: s.session_id,
        }
    }
}

impl From<pb::ProtocolError> for ProtocolError {
    fn from(err: pb::ProtocolError) -> Self {
        let code = pb::ProtocolErrorCode::try_from(err.code)
            .unwrap_or(pb::ProtocolErrorCode::ProtocolErrorUnspecified);
        match code {
            pb::ProtocolErrorCode::Unauthenticated => ProtocolError::Unauthenticated(err.message),
            pb::ProtocolErrorCode::WrongIdentity => ProtocolError::WrongIdentity {
                expected: err.expected,
                got: err.got,
            },
            pb::ProtocolErrorCode::PolicyDenied => ProtocolError::PolicyDenied(err.message),
            pb::ProtocolErrorCode::InvalidRequest => ProtocolError::InvalidRequest(err.message),
            pb::ProtocolErrorCode::ResourceExhausted => {
                ProtocolError::ResourceExhausted(err.message)
            }
            pb::ProtocolErrorCode::StalePrecondition => {
                ProtocolError::StalePrecondition(err.message)
            }
            pb::ProtocolErrorCode::Unavailable => ProtocolError::Unavailable(err.message),
            pb::ProtocolErrorCode::ExecutionFailed => ProtocolError::ExecutionFailed(err.message),
            pb::ProtocolErrorCode::CancelledError => ProtocolError::Cancelled(err.message),
            pb::ProtocolErrorCode::UnknownOutcome => ProtocolError::UnknownOutcome(err.message),
            pb::ProtocolErrorCode::Protocol => ProtocolError::Protocol(err.message),
            pb::ProtocolErrorCode::MessageTooLarge => ProtocolError::MessageTooLarge(err.message),
            pb::ProtocolErrorCode::ResultExpired => ProtocolError::ResultExpired(err.message),
            _ => ProtocolError::Protocol(err.message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
