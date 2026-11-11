// SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) REMOVE: delete the whole ctl/crates/flowd-proto-http
// crate (469 lines, excluded from the workspace, no caller); then drop its entry from the root Cargo.toml `exclude`.
//! HTTP/JSON server implementation for flowd v2 prototype.

use axum::{
    extract::{Path, State, WebSocketUpgrade},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use forge_flowd_protocol::{
    CancelResult, CancellationResult, ExecutionSpec, GateAction, LeaseRenewal, OperationEvent,
    OperationId, OperationResult, OperationState, OperationStatus, ProtocolError, ServerInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use axum::extract::ws::{Message, WebSocket};

/// In-memory operation store for the prototype.
#[derive(Debug, Clone, Default)]
struct OperationStore {
    operations: Arc<RwLock<HashMap<String, StoredOperation>>>,
    event_senders: Arc<RwLock<HashMap<String, tokio::sync::broadcast::Sender<OperationEvent>>>>,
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

    async fn create(&self, spec: ExecutionSpec) -> (OperationId, tokio::sync::broadcast::Receiver<OperationEvent>) {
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

            let senders = self.event_senders.read().await;
            if let Some(tx) = senders.get(&op_id.to_string()) {
                let _ = tx.send(event);
            }
        }
    }

    async fn set_result(&self, op_id: &OperationId, result: OperationResult) {
        let mut ops = self.operations.write().await;
        if let Some(op) = ops.get_mut(&op_id.to_string()) {
            op.result = Some(result);
        }
    }

    async fn get_sender(&self, op_id: &OperationId) -> Option<tokio::sync::broadcast::Sender<OperationEvent>> {
        self.event_senders.read().await.get(&op_id.to_string()).cloned()
    }
}

/// HTTP/JSON request/response types.
#[derive(Debug, Deserialize)]
struct JsonRequest {
    method: String,
    params: serde_json::Value,
    id: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct JsonResponse {
    result: Option<serde_json::Value>,
    error: Option<ProtocolError>,
    id: Option<serde_json::Value>,
}

/// Server state.
#[derive(Debug, Clone)]
pub struct AppState {
    store: OperationStore,
    server_info: ServerInfo,
    session_ctx: Option<forge_flowd_protocol::SessionContext>,
}

impl AppState {
    pub fn new(installation: &str) -> Self {
        AppState {
            store: OperationStore::new(),
            server_info: ServerInfo {
                protocol_version: 2,
                build_version: env!("CARGO_PKG_VERSION").to_string(),
                installation: installation.to_string(),
                profiles: vec!["ci-unprivileged".to_string()],
                profile: forge_flowd_protocol::InstallProfile::default(),
                workflow_format_versions: forge_flowd_protocol::ExecutorCapabilities::current()
                    .workflow_format_versions,
            },
            session_ctx: None,
        }
    }

    fn check_session(&self, _required_action: &str) -> Result<(), ProtocolError> {
        let _ctx = self.session_ctx.as_ref().ok_or_else(|| {
            ProtocolError::Unauthenticated("no session context".to_string())
        })?;

        Ok(())
    }

    async fn handle_request(&self, req: JsonRequest) -> JsonResponse {
        let result = match req.method.as_str() {
            "GetServerInfo" => self.handle_get_server_info().await,
            "PreviewRun" => self.handle_preview_run(req.params).await,
            "SubmitRun" => self.handle_submit_run(req.params).await,
            "PerformGate" => self.handle_perform_gate(req.params).await,
            "GetOperation" => self.handle_get_operation(req.params).await,
            "CancelOperation" => self.handle_cancel_operation(req.params).await,
            "RenewOperationLease" => self.handle_renew_lease(req.params).await,
            _ => Err(ProtocolError::InvalidRequest(format!("unknown method: {}", req.method))),
        };

        match result {
            Ok(val) => JsonResponse {
                result: Some(val),
                error: None,
                id: req.id,
            },
            Err(err) => JsonResponse {
                result: None,
                error: Some(err),
                id: req.id,
            },
        }
    }

    async fn handle_get_server_info(&self) -> Result<serde_json::Value, ProtocolError> {
        Ok(serde_json::to_value(&self.server_info).unwrap())
    }

    async fn handle_preview_run(&self, params: serde_json::Value) -> Result<serde_json::Value, ProtocolError> {
        self.check_session("run.submit")?;
        let _spec: ExecutionSpec = serde_json::from_value(params).map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;
        let op_id = OperationId::new();
        let warnings = vec!["preview: grants not fully validated".to_string()];
        Ok(serde_json::json!({ "operation_id": op_id.to_string(), "warnings": warnings }))
    }

    async fn handle_submit_run(&self, params: serde_json::Value) -> Result<serde_json::Value, ProtocolError> {
        self.check_session("run.submit")?;
        #[allow(dead_code)]
        #[derive(Deserialize)]
        struct SubmitParams {
            spec: ExecutionSpec,
            idempotency_key: String,
        }
        let params: SubmitParams = serde_json::from_value(params).map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;

        let (op_id, _rx) = self.store.create(params.spec).await;

        let store = self.store.clone();
        tokio::spawn(async move {
            store.update_status(&op_id, OperationStatus::Running).await;
            store.append_event(&op_id, forge_flowd_protocol::EventKind::StateChange, serde_json::json!({"state": "running"})).await;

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

        Ok(serde_json::json!({ "operation_id": op_id.to_string() }))
    }

    async fn handle_perform_gate(&self, params: serde_json::Value) -> Result<serde_json::Value, ProtocolError> {
        self.check_session("gate.perform")?;
        #[allow(dead_code)]
        #[derive(Deserialize)]
        struct GateParams {
            action: GateAction,
            idempotency_key: String,
        }
        let _params: GateParams = serde_json::from_value(params).map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;
        Ok(serde_json::json!({ "status": "ok" }))
    }

    async fn handle_get_operation(&self, params: serde_json::Value) -> Result<serde_json::Value, ProtocolError> {
        self.check_session("operation.read")?;
        #[derive(Deserialize)]
        struct GetOpParams {
            operation_id: OperationId,
        }
        let params: GetOpParams = serde_json::from_value(params).map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;

        let stored = self.store.get(&params.operation_id).await.ok_or_else(|| {
            ProtocolError::InvalidRequest(format!("operation not found: {}", params.operation_id))
        })?;

        Ok(serde_json::to_value(stored.into_operation_state()).unwrap())
    }

    async fn handle_cancel_operation(&self, params: serde_json::Value) -> Result<serde_json::Value, ProtocolError> {
        self.check_session("operation.cancel")?;
        #[derive(Deserialize)]
        struct CancelParams {
            operation_id: OperationId,
        }
        let params: CancelParams = serde_json::from_value(params).map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;

        let stored = self.store.get(&params.operation_id).await.ok_or_else(|| {
            ProtocolError::InvalidRequest(format!("operation not found: {}", params.operation_id))
        })?;

        let result = if matches!(
            stored.status,
            OperationStatus::Succeeded | OperationStatus::Failed | OperationStatus::Cancelled
        ) {
            CancellationResult::TooLate
        } else if matches!(stored.status, OperationStatus::Accepted) {
            self.store.update_status(&params.operation_id, OperationStatus::Cancelled).await;
            CancellationResult::Stopping
        } else {
            self.store.update_status(&params.operation_id, OperationStatus::Cancelling).await;
            CancellationResult::Stopping
        };

        Ok(serde_json::to_value(CancelResult {
            operation_id: params.operation_id,
            result,
        }).unwrap())
    }

    async fn handle_renew_lease(&self, params: serde_json::Value) -> Result<serde_json::Value, ProtocolError> {
        self.check_session("operation.renew")?;
        #[derive(Deserialize)]
        struct RenewParams {
            operation_id: OperationId,
        }
        let params: RenewParams = serde_json::from_value(params).map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;

        let _stored = self.store.get(&params.operation_id).await.ok_or_else(|| {
            ProtocolError::InvalidRequest(format!("operation not found: {}", params.operation_id))
        })?;

        let new_expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() + 3600;

        Ok(serde_json::to_value(LeaseRenewal {
            operation_id: params.operation_id,
            new_expiry,
        }).unwrap())
    }
}

impl StoredOperation {
    fn into_operation_state(self) -> OperationState {
        OperationState {
            operation_id: self.spec.project_id.clone().parse().unwrap_or_default(), // FIXME: use actual op_id
            status: self.status,
            result: self.result,
            events: self.events,
            created_at: self.created_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
        }
    }
}

/// HTTP handler for JSON-RPC
async fn json_rpc_handler(State(state): State<Arc<AppState>>, Json(req): Json<JsonRequest>) -> Json<JsonResponse> {
    let resp = state.handle_request(req).await;
    Json(resp)
}

/// WebSocket handler for WatchOperation
async fn watch_handler(
    State(state): State<Arc<AppState>>,
    Path(op_id_str): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let op_id = match op_id_str.parse::<OperationId>() {
        Ok(id) => id,
        Err(_) => return (axum::http::StatusCode::BAD_REQUEST, "invalid operation id").into_response(),
    };

    // Check session
    if let Err(err) = state.check_session("operation.read") {
        return Json(JsonResponse {
            result: None,
            error: Some(err),
            id: None,
        }).into_response();
    }

    ws.on_upgrade(move |socket| handle_watch_socket(socket, state, op_id))
}

async fn handle_watch_socket(mut socket: WebSocket, state: Arc<AppState>, op_id: OperationId) {
    let stored = match state.store.get(&op_id).await {
        Some(s) => s,
        None => {
            let _ = socket.send(Message::Text(serde_json::json!({"error": "not found"}).to_string())).await;
            return;
        }
    };

    // Send historical events
    for event in stored.events {
        let msg = serde_json::json!({
            "type": "event",
            "event": {
                "sequence": event.sequence,
                "timestamp": event.timestamp,
                "kind": format!("{:?}", event.kind).to_lowercase(),
                "payload": event.payload,
            }
        });
        if socket.send(Message::Text(msg.to_string())).await.is_err() {
            return;
        }
    }

    // Subscribe to future events
    if let Some(tx) = state.store.get_sender(&op_id).await {
        let mut rx = tx.subscribe();
        while let Ok(event) = rx.recv().await {
            let msg = serde_json::json!({
                "type": "event",
                "event": {
                    "sequence": event.sequence,
                    "timestamp": event.timestamp,
                    "kind": format!("{:?}", event.kind).to_lowercase(),
                    "payload": event.payload,
                }
            });
            if socket.send(Message::Text(msg.to_string())).await.is_err() {
                break;
            }
        }
    }

    let _ = socket.send(Message::Text(serde_json::json!({"type": "end"}).to_string())).await;
}

/// Health check endpoint
async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

pub fn create_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/rpc", post(json_rpc_handler))
        .route("/watch/:operation_id", get(watch_handler))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_state_constructs() {
        let state = AppState::new("installation-42");
        assert_eq!(state.server_info.installation, "installation-42");
    }

    #[tokio::test]
    async fn server_info_json_carries_workflow_format_versions() {
        let state = AppState::new("installation-42");
        let v = state.handle_get_server_info().await.unwrap();
        let expected = forge_flowd_protocol::ExecutorCapabilities::current();
        assert_eq!(
            v["workflow_format_versions"],
            serde_json::json!(expected.workflow_format_versions)
        );
        assert_eq!(v["workflow_format_versions"], serde_json::json!([1]));
        // An older server omits the field: it still parses, as legacy only.
        let mut old = v.clone();
        old.as_object_mut().unwrap().remove("workflow_format_versions");
        let parsed: ServerInfo = serde_json::from_value(old).unwrap();
        assert!(parsed.workflow_format_versions.is_empty());
    }
}