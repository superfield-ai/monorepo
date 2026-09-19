//! gRPC server and protocol implementation for flowd v2.
#![allow(clippy::result_large_err)]

pub mod pb {
    include!("pb/flowd.v2.rs");
    include!("pb/services.rs");
}

mod convert;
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
#[derive(Debug, Clone)]
pub struct FlowdService {
    server_info: ServerInfo,
    session_store: SessionStore,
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
        }
    }

    pub fn with_durable(installation: &str, durable: Arc<DurableStore>) -> Self {
        Self::new_with_session_store(installation, SessionStore::with_durable(durable))
    }

    pub fn with_session_store(mut self, session_store: SessionStore) -> Self {
        self.session_store = session_store;
        self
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

        // Canonical digest for one-action binding and idempotency checking
        let canonical_digest = {
            let json = serde_json::to_string(&spec).unwrap_or_default();
            session::hex_encode(&session::sha256_digest(json.as_bytes()))
        };

        // Transactional admission: checks quota, policy, one-action, and recovers idempotency
        let (execution_id, recovered, session_id) = self.session_store.admit_operation(
            &token,
            "run.submit",
            Some(&spec.project_id),
            &idempotency_key,
            &canonical_digest,
            true,
        )?;

        // For a recovered execution, return the existing execution state
        if recovered {
            // Try to get existing execution state
            let exec_state = self
                .session_store
                .durable()
                .get_operation(&execution_id)
                .map_err(|e| Status::internal(e.to_string()))?;

            let required_step_ids = exec_state
                .as_ref()
                .map(|s| {
                    s.events
                        .iter()
                        .filter(|e| e.kind == forge_flowd_protocol::EventKind::StateChange)
                        .filter_map(|e| {
                            let payload = &e.payload;
                            payload
                                .get("step_id")
                                .and_then(|v| v.as_str())
                                .map(String::from)
                        })
                        .collect()
                })
                .unwrap_or_default();

            return Ok(TonicResponse::new(BeginExecutionResponse {
                execution_id: Some(execution_id.into()),
                preparation_operation_id: Some(execution_id.into()),
                resolved_manifest_digest: canonical_digest,
                required_step_ids,
                error: None,
            }));
        }

        // For a new execution, we need to:
        // 1. Resolve the authority-owned manifest (project, source, workflow, commands, etc.)
        // 2. Create preparation operation
        // 3. Record the resolved manifest digest and required steps
        let durable = self.session_store.durable_arc();
        let session_store = self.session_store.clone();
        let execution_id_clone = execution_id;
        let session_id_clone = session_id;
        let spec_clone = spec.clone();

        // Spawn preparation as a separate operation
        let _prep_op_id = OperationId::new();
        let _ = durable.transition_operation_status(&execution_id_clone, OperationStatus::Running);
        let _ = durable.append_event(
            &execution_id_clone,
            forge_flowd_protocol::EventKind::StateChange,
            serde_json::json!({"state": "preparing"}),
        );

        // In a full implementation, this would:
        // - Fetch the registered project identity and repository
        // - Fetch the immutable source object (git object ID)
        // - Resolve workflow, commands, defaults, allowed parameters from registered policy
        // - Verify source object matches expected hash
        // - Record resolved manifest digest
        // - Create isolated workspace
        // - Reserve execution slot
        // For now, we simulate this with a simple transition

        tokio::spawn(async move {
            // Simulate preparation work
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

            let _ = durable.append_event(
                &execution_id_clone,
                forge_flowd_protocol::EventKind::StateChange,
                serde_json::json!({"state": "prepared", "step_ids": spec_clone.commands.iter().enumerate().map(|(i, _)| format!("step-{}", i)).collect::<Vec<_>>()}),
            );

            let _ =
                durable.transition_operation_status(&execution_id_clone, OperationStatus::Accepted);

            // Release reserved concurrency capacity for preparation
            session_store.release_capacity(&session_id_clone);
        });

        let required_step_ids: Vec<String> = spec
            .commands
            .iter()
            .enumerate()
            .map(|(i, _)| format!("step-{}", i))
            .collect();

        Ok(TonicResponse::new(BeginExecutionResponse {
            execution_id: Some(execution_id.into()),
            preparation_operation_id: Some(execution_id.into()),
            resolved_manifest_digest: canonical_digest,
            required_step_ids,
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

        let op_session_id = self
            .session_store
            .durable()
            .get_operation_session_id(&execution_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("execution not found: {}", execution_id)))?;

        self.session_store
            .durable()
            .check_read_scope(&auth_ctx.session_id, &op_session_id)?;

        let op_state = self
            .session_store
            .durable()
            .get_operation(&execution_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("execution not found: {}", execution_id)))?;

        // Extract step states from events
        let step_states = Vec::new();
        let mut current_step_id = String::new();
        let mut current_step_operation_id = OperationId::default();
        let mut required_step_ids = Vec::new();
        let mut resolved_manifest_digest = String::new();
        let mut failure_reason = String::new();
        let workspace_path = String::new();
        let source_oid = String::new();
        let workflow_digest = String::new();

        for event in &op_state.events {
            if event.kind == forge_flowd_protocol::EventKind::StateChange {
                let payload = &event.payload;

                if let Some(step_id) = payload.get("step_id").and_then(|v| v.as_str()) {
                    required_step_ids.push(step_id.to_string());
                }

                if let Some(digest) = payload
                    .get("resolved_manifest_digest")
                    .and_then(|v| v.as_str())
                {
                    resolved_manifest_digest = digest.to_string();
                }

                if let Some(step_id) = payload.get("step_id").and_then(|v| v.as_str()) {
                    current_step_id = step_id.to_string();
                }

                if let Some(op_id_str) = payload.get("operation_id").and_then(|v| v.as_str()) {
                    if let Ok(op_id) = op_id_str.parse::<OperationId>() {
                        current_step_operation_id = op_id;
                    }
                }

                if let Some(reason) = payload.get("failure_reason").and_then(|v| v.as_str()) {
                    failure_reason = reason.to_string();
                }
            }
        }

        let status_str = match op_state.status {
            OperationStatus::Accepted => "accepted",
            OperationStatus::Running => "running",
            OperationStatus::Succeeded => "succeeded",
            OperationStatus::Failed => "failed",
            OperationStatus::Cancelling => "cancelling",
            OperationStatus::Cancelled => "cancelled",
            OperationStatus::Reconciling => "reconciling",
            OperationStatus::Refused => "refused",
            OperationStatus::Unknown => "unknown",
        };

        let exec_state = pb::ExecutionState {
            execution_id: Some(execution_id.into()),
            status: status_str.to_string(),
            resolved_manifest_digest,
            required_step_ids,
            steps: step_states,
            current_step_operation_id: Some(current_step_operation_id.into()),
            current_step_id,
            created_at: op_state.created_at,
            started_at: op_state.started_at.unwrap_or(0),
            finished_at: op_state.finished_at.unwrap_or(0),
            failure_reason,
            workspace_path,
            source_oid,
            workflow_digest,
        };

        Ok(TonicResponse::new(GetExecutionResponse {
            state: Some(exec_state),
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

        let op_session_id = self
            .session_store
            .durable()
            .get_operation_session_id(&execution_id)
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found(format!("execution not found: {}", execution_id)))?;

        self.session_store
            .durable()
            .check_read_scope(&auth_ctx.session_id, &op_session_id)?;

        // Cancel execution transitions to Cancelled and invalidates for passing evidence
        let cancel_result = self
            .session_store
            .durable()
            .cancel_operation(&execution_id)
            .map_err(|e| Status::internal(e.to_string()))?;

        // Also mark execution as invalidated for passing evidence
        let _ = self.session_store.durable().append_event(
            &execution_id,
            forge_flowd_protocol::EventKind::StateChange,
            serde_json::json!({"state": "cancelled", "invalidated_for_passing": true}),
        );

        Ok(TonicResponse::new(CancelExecutionResponse {
            result: Some(cancel_result.into()),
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
