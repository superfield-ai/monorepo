//! gRPC server implementation for flowd v2 prototype.

use forge_flowd_protocol::{
    CancelResult, CancellationResult, ExecutionSpec, GateAction, LeaseRenewal, OperationEvent,
    OperationId, OperationResult, OperationState, OperationStatus, ProtocolError, Request,
    ResourceLimits, Response, ServerInfo, SessionConstraints, SessionContext,
};
use flowd_v2::{
    cancel_operation_request, cancel_operation_response, get_operation_request, get_operation_response,
    get_server_info_request, get_server_info_response, lease_renewal, operation_event,
    operation_result, operation_state, operation_status, perform_gate_request, perform_gate_response,
    preview_run_request, preview_run_response, protocol_error, protocol_error_code, renew_operation_lease_request,
    renew_operation_lease_response, server_info, submit_run_request, submit_run_response,
    watch_operation_request, watch_operation_response, CancelOperationRequest, CancelOperationResponse,
    GetOperationRequest, GetOperationResponse, GetServerInfoRequest, GetServerInfoResponse,
    LeaseRenewal as PbLeaseRenewal, OperationEvent as PbOperationEvent, OperationId as PbOperationId,
    OperationResult as PbOperationResult, OperationState as PbOperationState,
    OperationStatus as PbOperationStatus, PerformGateRequest, PerformGateResponse,
    PreviewRunRequest, PreviewRunResponse, ProtocolError as PbProtocolError,
    ProtocolErrorCode as PbProtocolErrorCode, RenewOperationLeaseRequest, RenewOperationLeaseResponse,
    ServerInfo as PbServerInfo, SubmitRunRequest, SubmitRunResponse, WatchOperationRequest,
    WatchOperationResponse,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request as TonicRequest, Response as TonicResponse, Status, Streaming};

pub mod pb {
    tonic::include_proto!("flowd.v2");
}

use pb::flowd_server::{Flowd, FlowdServer};

/// In-memory operation store for the prototype.
#[derive(Debug, Clone, Default)]
struct OperationStore {
    operations: Arc<RwLock<HashMap<String, StoredOperation>>>,
    event_senders: Arc<RwLock<HashMap<String, mpsc::Sender<PbOperationEvent>>>>,
}

#[derive(Debug, Clone)]
struct StoredOperation {
    spec: ExecutionSpec,
    status: OperationStatus,
    result: Option<OperationResult>,
    events: Vec<OperationEvent>,
    created_at: u64,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    event_seq: u64,
}

impl OperationStore {
    fn new() -> Self {
        Self::default()
    }

    async fn create(&self, spec: ExecutionSpec) -> (OperationId, mpsc::Receiver<PbOperationEvent>) {
        let op_id = OperationId::new();
        let (tx, rx) = mpsc::channel(100);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut ops = self.operations.write().await;
        ops.insert(
            op_id.to_string(),
            StoredOperation {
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

    async fn get(&self, op_id: &OperationId) -> Option<StoredOperation> {
        self.operations.read().await.get(&op_id.to_string()).cloned()
    }

    async fn update_status(&self, op_id: &OperationId, status: OperationStatus) {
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

    async fn append_event(&self, op_id: &OperationId, kind: forge_flowd_protocol::EventKind, payload: serde_json::Value) {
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

            // Also send to watchers
            let senders = self.event_senders.read().await;
            if let Some(tx) = senders.get(&op_id.to_string()) {
                let _ = tx.send(event.into()).await;
            }
        }
    }

    async fn set_result(&self, op_id: &OperationId, result: OperationResult) {
        let mut ops = self.operations.write().await;
        if let Some(op) = ops.get_mut(&op_id.to_string()) {
            op.result = Some(result);
        }
    }

    async fn get_sender(&self, op_id: &OperationId) -> Option<mpsc::Sender<PbOperationEvent>> {
        self.event_senders.read().await.get(&op_id.to_string()).cloned()
    }
}

/// gRPC service implementation.
#[derive(Debug, Clone)]
pub struct FlowdService {
    store: OperationStore,
    server_info: ServerInfo,
    session_ctx: Option<SessionContext>,
}

impl FlowdService {
    pub fn new(installation: &str) -> Self {
        FlowdService {
            store: OperationStore::new(),
            server_info: ServerInfo {
                protocol_version: 2,
                build_version: env!("CARGO_PKG_VERSION").to_string(),
                installation: installation.to_string(),
                profiles: vec!["ci-unprivileged".to_string()],
            },
            session_ctx: None,
        }
    }

    pub fn with_session(mut self, ctx: SessionContext) -> Self {
        self.session_ctx = Some(ctx);
        self
    }

    fn check_session(&self, required_action: &str) -> Result<(), Status> {
        let ctx = self.session_ctx.as_ref().ok_or_else(|| {
            Status::unauthenticated("no session context")
        })?;

        if !ctx.actions.contains(&required_action.to_string()) {
            return Err(Status::permission_denied(format!(
                "session lacks action: {}",
                required_action
            )));
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        if now < ctx.nbf || now > ctx.exp {
            return Err(Status::permission_denied("session grant expired or not yet valid"));
        }

        Ok(())
    }

    fn convert_error(err: ProtocolError) -> PbProtocolError {
        let (code, message, expected, got) = match err {
            ProtocolError::Unauthenticated(msg) => (PbProtocolErrorCode::Unauthenticated, msg, String::new(), String::new()),
            ProtocolError::WrongIdentity { expected, got } => (PbProtocolErrorCode::WrongIdentity, "wrong identity".to_string(), expected, got),
            ProtocolError::PolicyDenied(msg) => (PbProtocolErrorCode::PolicyDenied, msg, String::new(), String::new()),
            ProtocolError::InvalidRequest(msg) => (PbProtocolErrorCode::InvalidRequest, msg, String::new(), String::new()),
            ProtocolError::ResourceExhausted(msg) => (PbProtocolErrorCode::ResourceExhausted, msg, String::new(), String::new()),
            ProtocolError::StalePrecondition(msg) => (PbProtocolErrorCode::StalePrecondition, msg, String::new(), String::new()),
            ProtocolError::Unavailable(msg) => (PbProtocolErrorCode::Unavailable, msg, String::new(), String::new()),
            ProtocolError::ExecutionFailed(msg) => (PbProtocolErrorCode::ExecutionFailed, msg, String::new(), String::new()),
            ProtocolError::Cancelled(msg) => (PbProtocolErrorCode::CancelledError, msg, String::new(), String::new()),
            ProtocolError::UnknownOutcome(msg) => (PbProtocolErrorCode::UnknownOutcome, msg, String::new(), String::new()),
            ProtocolError::Protocol(msg) => (PbProtocolErrorCode::Protocol, msg, String::new(), String::new()),
            ProtocolError::MessageTooLarge(msg) => (PbProtocolErrorCode::MessageTooLarge, msg, String::new(), String::new()),
        };
        PbProtocolError { code: code as i32, message, expected, got }
    }
}

#[tonic::async_trait]
impl Flowd for FlowdService {
    async fn get_server_info(
        &self,
        _request: TonicRequest<GetServerInfoRequest>,
    ) -> Result<TonicResponse<GetServerInfoResponse>, Status> {
        Ok(TonicResponse::new(GetServerInfoResponse {
            info: Some(self.server_info.clone().into()),
            error: None,
        }))
    }

    async fn preview_run(
        &self,
        request: TonicRequest<PreviewRunRequest>,
    ) -> Result<TonicResponse<PreviewRunResponse>, Status> {
        self.check_session("run.submit")?;

        let spec: ExecutionSpec = request.into_inner().spec.unwrap().into();
        let op_id = OperationId::new();
        let warnings = vec!["preview: grants not fully validated".to_string()];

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
        self.check_session("run.submit")?;

        let inner = request.into_inner();
        let spec: ExecutionSpec = inner.spec.unwrap().into();
        let _idempotency_key = inner.idempotency_key;

        let (op_id, _rx) = self.store.create(spec).await;

        // Simulate async execution
        let store = self.store.clone();
        tokio::spawn(async move {
            store.update_status(&op_id, OperationStatus::Running).await;
            store.append_event(&op_id, forge_flowd_protocol::EventKind::StateChange, serde_json::json!({"state": "running"})).await;

            // Simulate work with streaming output
            for i in 0..5 {
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                store.append_event(&op_id, forge_flowd_protocol::EventKind::Stdout, serde_json::json!({"line": format!("output line {}", i)})).await;
            }

            let result = OperationResult {
                exit_code: Some(0),
                stdout: "completed\n".to_string(),
                stderr: "".to_string(),
                duration_ms: 500,
            };
            store.set_result(&op_id, result).await;
            store.update_status(&op_id, OperationStatus::Succeeded).await;
            store.append_event(&op_id, forge_flowd_protocol::EventKind::StateChange, serde_json::json!({"state": "succeeded"})).await;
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
        self.check_session("gate.perform")?;

        let inner = request.into_inner();
        let _action: GateAction = inner.action.unwrap().into();
        let _idempotency_key = inner.idempotency_key;

        Ok(TonicResponse::new(PerformGateResponse {
            output_json: serde_json::json!({"status": "ok"}).to_string(),
            error: None,
        }))
    }

    async fn get_operation(
        &self,
        request: TonicRequest<GetOperationRequest>,
    ) -> Result<TonicResponse<GetOperationResponse>, Status> {
        self.check_session("operation.read")?;

        let op_id: OperationId = request.into_inner().operation_id.unwrap().into();
        let stored = self.store.get(&op_id).await.ok_or_else(|| {
            Status::not_found(format!("operation not found: {}", op_id))
        })?;

        Ok(TonicResponse::new(GetOperationResponse {
            state: Some(stored.into()),
            error: None,
        }))
    }

    type WatchOperationStream = ReceiverStream<Result<WatchOperationResponse, Status>>;

    async fn watch_operation(
        &self,
        request: TonicRequest<WatchOperationRequest>,
    ) -> Result<TonicResponse<Self::WatchOperationStream>, Status> {
        self.check_session("operation.read")?;

        let inner = request.into_inner();
        let op_id: OperationId = inner.operation_id.unwrap().into();
        let from_sequence = inner.from_sequence;

        let stored = self.store.get(&op_id).await.ok_or_else(|| {
            Status::not_found(format!("operation not found: {}", op_id))
        })?;

        let (tx, rx) = mpsc::channel(100);

        // Send historical events from sequence
        let events: Vec<PbOperationEvent> = stored
            .events
            .into_iter()
            .filter(|e| e.sequence > from_sequence)
            .map(|e| e.into())
            .collect();

        for event in events {
            if tx.send(Ok(WatchOperationResponse {
                events: vec![event],
                more: true,
                error: None,
            })).await.is_err() {
                break;
            }
        }

        // Subscribe to future events
        let store = self.store.clone();
        let op_id_clone = op_id;
        tokio::spawn(async move {
            if let Some(sender) = store.get_sender(&op_id_clone).await {
                let mut rx = sender.subscribe();
                while let Ok(event) = rx.recv().await {
                    if tx.send(Ok(WatchOperationResponse {
                        events: vec![event],
                        more: true,
                        error: None,
                    })).await.is_err() {
                        break;
                    }
                }
            }
            let _ = tx.send(Ok(WatchOperationResponse {
                events: vec![],
                more: false,
                error: None,
            })).await;
        });

        Ok(TonicResponse::new(ReceiverStream::new(rx)))
    }

    async fn cancel_operation(
        &self,
        request: TonicRequest<CancelOperationRequest>,
    ) -> Result<TonicResponse<CancelOperationResponse>, Status> {
        self.check_session("operation.cancel")?;

        let op_id: OperationId = request.into_inner().operation_id.unwrap().into();
        let stored = self.store.get(&op_id).await.ok_or_else(|| {
            Status::not_found(format!("operation not found: {}", op_id))
        })?;

        let result = if matches!(
            stored.status,
            OperationStatus::Succeeded | OperationStatus::Failed | OperationStatus::Cancelled
        ) {
            CancellationResult::TooLate
        } else if matches!(stored.status, OperationStatus::Accepted) {
            self.store.update_status(&op_id, OperationStatus::Cancelled).await;
            CancellationResult::Stopping
        } else {
            self.store.update_status(&op_id, OperationStatus::Cancelling).await;
            CancellationResult::Stopping
        };

        Ok(TonicResponse::new(CancelOperationResponse {
            result: Some(CancelResult { operation_id: op_id, result }.into()),
            error: None,
        }))
    }

    async fn renew_operation_lease(
        &self,
        request: TonicRequest<RenewOperationLeaseRequest>,
    ) -> Result<TonicResponse<RenewOperationLeaseResponse>, Status> {
        self.check_session("operation.renew")?;

        let op_id: OperationId = request.into_inner().operation_id.unwrap().into();
        let _stored = self.store.get(&op_id).await.ok_or_else(|| {
            Status::not_found(format!("operation not found: {}", op_id))
        })?;

        let new_expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() + 3600;

        Ok(TonicResponse::new(RenewOperationLeaseResponse {
            renewal: Some(LeaseRenewal { operation_id: op_id, new_expiry }.into()),
            error: None,
        }))
    }
}

// Conversion implementations
impl From<ServerInfo> for PbServerInfo {
    fn from(s: ServerInfo) -> Self {
        PbServerInfo {
            protocol_version: s.protocol_version,
            build_version: s.build_version,
            installation: s.installation,
            profiles: s.profiles,
        }
    }
}

impl From<PbServerInfo> for ServerInfo {
    fn from(s: PbServerInfo) -> Self {
        ServerInfo {
            protocol_version: s.protocol_version,
            build_version: s.build_version,
            installation: s.installation,
            profiles: s.profiles,
        }
    }
}

impl From<OperationId> for PbOperationId {
    fn from(id: OperationId) -> Self {
        PbOperationId { value: id.to_string() }
    }
}

impl From<PbOperationId> for OperationId {
    fn from(id: PbOperationId) -> Self {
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
        pb::CacheMount { name: c.name, path: c.path }
    }
}

impl From<pb::CacheMount> for CacheMount {
    fn from(c: pb::CacheMount) -> Self {
        CacheMount { name: c.name, path: c.path }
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
            cpu_millicores: if r.cpu_millicores > 0 { Some(r.cpu_millicores) } else { None },
            memory_bytes: if r.memory_bytes > 0 { Some(r.memory_bytes) } else { None },
            disk_bytes: if r.disk_bytes > 0 { Some(r.disk_bytes) } else { None },
        }
    }
}

impl From<OperationResult> for PbOperationResult {
    fn from(r: OperationResult) -> Self {
        PbOperationResult {
            exit_code: r.exit_code.unwrap_or(-1),
            stdout: r.stdout,
            stderr: r.stderr,
            duration_ms: r.duration_ms,
        }
    }
}

impl From<PbOperationResult> for OperationResult {
    fn from(r: PbOperationResult) -> Self {
        OperationResult {
            exit_code: if r.exit_code >= 0 { Some(r.exit_code) } else { None },
            stdout: r.stdout,
            stderr: r.stderr,
            duration_ms: r.duration_ms,
        }
    }
}

impl From<OperationEvent> for PbOperationEvent {
    fn from(e: OperationEvent) -> Self {
        let kind = match e.kind {
            forge_flowd_protocol::EventKind::Stdout => pb::EventKind::Stdout,
            forge_flowd_protocol::EventKind::Stderr => pb::EventKind::Stderr,
            forge_flowd_protocol::EventKind::StateChange => pb::EventKind::StateChange,
            forge_flowd_protocol::EventKind::Progress => pb::EventKind::Progress,
            forge_flowd_protocol::EventKind::SecretRedacted => pb::EventKind::SecretRedacted,
        };
        PbOperationEvent {
            sequence: e.sequence,
            timestamp: e.timestamp,
            kind: kind as i32,
            payload: e.payload.to_string(),
        }
    }
}

impl From<PbOperationEvent> for OperationEvent {
    fn from(e: PbOperationEvent) -> Self {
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

impl From<StoredOperation> for PbOperationState {
    fn from(s: StoredOperation) -> Self {
        PbOperationState {
            operation_id: Some(s.spec.project_id.clone().into()), // FIXME: use actual op_id
            status: match s.status {
                OperationStatus::Accepted => pb::OperationStatus::Accepted as i32,
                OperationStatus::Running => pb::OperationStatus::Running as i32,
                OperationStatus::Succeeded => pb::OperationStatus::Succeeded as i32,
                OperationStatus::Failed => pb::OperationStatus::Failed as i32,
                OperationStatus::Cancelling => pb::OperationStatus::Cancelling as i32,
                OperationStatus::Cancelled => pb::OperationStatus::Cancelled as i32,
                OperationStatus::Reconciling => pb::OperationStatus::Reconciling as i32,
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

impl From<PbOperationState> for OperationState {
    fn from(s: PbOperationState) -> Self {
        let status = match pb::OperationStatus::try_from(s.status).unwrap_or(pb::OperationStatus::Unspecified) {
            pb::OperationStatus::Accepted => OperationStatus::Accepted,
            pb::OperationStatus::Running => OperationStatus::Running,
            pb::OperationStatus::Succeeded => OperationStatus::Succeeded,
            pb::OperationStatus::Failed => OperationStatus::Failed,
            pb::OperationStatus::Cancelling => OperationStatus::Cancelling,
            pb::OperationStatus::Cancelled => OperationStatus::Cancelled,
            pb::OperationStatus::Reconciling => OperationStatus::Reconciling,
            _ => OperationStatus::Unknown,
        };
        OperationState {
            operation_id: s.operation_id.map(|id| id.into()).unwrap_or_default(),
            status,
            result: s.result.map(|r| r.into()),
            events: s.events.into_iter().map(|e| e.into()).collect(),
            created_at: s.created_at,
            started_at: if s.started_at > 0 { Some(s.started_at) } else { None },
            finished_at: if s.finished_at > 0 { Some(s.finished_at) } else { None },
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
        let result = match pb::CancellationResult::try_from(c.result).unwrap_or(pb::CancellationResult::Unspecified) {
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

impl From<LeaseRenewal> for PbLeaseRenewal {
    fn from(l: LeaseRenewal) -> Self {
        PbLeaseRenewal {
            operation_id: Some(l.operation_id.into()),
            new_expiry: l.new_expiry,
        }
    }
}

impl From<PbLeaseRenewal> for LeaseRenewal {
    fn from(l: PbLeaseRenewal) -> Self {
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
            GateAction::SetReview { feature_id, verdict } => pb::GateAction {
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
        match pb::GateActionType::try_from(a.r#type).unwrap_or(pb::GateActionType::Unspecified) {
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
            pb::GateActionType::SetDefaultBranch => GateAction::SetDefaultBranch {
                branch: a.branch,
            },
            pb::GateActionType::Import => GateAction::Import {
                data: serde_json::from_str(&a.data_json).unwrap_or_default(),
            },
            _ => GateAction::Import { data: serde_json::json!({}) },
        }
    }
}