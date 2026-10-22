//! Protocol <-> protobuf conversion implementations.

use super::pb;
use super::StoredOperation;
use forge_flowd_protocol::AttemptRecord;
use forge_flowd_protocol::AttemptStepStatus;
use forge_flowd_protocol::{
    CacheMount, CancelResult, CancellationResult, ExecutionSpec, ExecutionState, GateAction,
    LeaseRenewal, OneActionBinding, OperationEvent, OperationId, OperationResult, OperationState,
    OperationStatus, ProtocolError, ResourceLimits, ServerInfo, SessionConstraints, SessionContext,
    SessionInfo, StepState,
};

impl From<ServerInfo> for pb::ServerInfo {
    fn from(s: ServerInfo) -> Self {
        pb::ServerInfo {
            protocol_version: s.protocol_version,
            build_version: s.build_version,
            installation: s.installation,
            profiles: s.profiles,
            install_profile: s.profile.as_str().to_string(),
            workflow_format_versions: s.workflow_format_versions,
            build_commit: s.build_commit,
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
            // Unknown or empty on the wire reads as developer: a peer can
            // never be promoted to protected by an unrecognised label.
            profile: s.install_profile.parse().unwrap_or_default(),
            workflow_format_versions: s.workflow_format_versions,
            build_commit: s.build_commit,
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
            GateAction::MergeFeature { feature_id, args } => pb::GateAction {
                r#type: pb::GateActionType::MergeFeature as i32,
                feature_id,
                data_json: args.to_string(),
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
            GateAction::ReleaseTag { feature_id, args } => pb::GateAction {
                r#type: pb::GateActionType::ReleaseTag as i32,
                feature_id,
                data_json: args.to_string(),
                ..Default::default()
            },
            GateAction::AdoptMerged { feature_id, args } => pb::GateAction {
                r#type: pb::GateActionType::AdoptMerged as i32,
                feature_id,
                data_json: args.to_string(),
                ..Default::default()
            },
        }
    }
}

/// A gate action value this build does not know. It is refused by name and
/// never maps to another action: a newer client's action checked against an
/// older daemon's policy for a different action is an authority substitution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownGateAction {
    /// The raw wire value of `GateAction.type`.
    pub value: i32,
}

impl std::fmt::Display for UnknownGateAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown gate action {} refused: this daemon (flowd {}) does not know it; \
             the daemon is probably older than the client, so promote and restart flowd",
            self.value,
            env!("CARGO_PKG_VERSION")
        )
    }
}

impl std::error::Error for UnknownGateAction {}

impl TryFrom<pb::GateAction> for GateAction {
    type Error = UnknownGateAction;

    fn try_from(a: pb::GateAction) -> Result<Self, Self::Error> {
        let unknown = UnknownGateAction { value: a.r#type };
        let kind = match pb::GateActionType::try_from(a.r#type) {
            Ok(pb::GateActionType::GateActionUnspecified) | Err(_) => return Err(unknown),
            Ok(kind) => kind,
        };
        Ok(match kind {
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
                args: serde_json::from_str(&a.data_json).unwrap_or_else(|_| serde_json::json!({})),
            },
            pb::GateActionType::SetDefaultBranch => {
                GateAction::SetDefaultBranch { branch: a.branch }
            }
            pb::GateActionType::Import => GateAction::Import {
                data: serde_json::from_str(&a.data_json).unwrap_or_default(),
            },
            pb::GateActionType::ReleaseTag => GateAction::ReleaseTag {
                feature_id: a.feature_id,
                args: serde_json::from_str(&a.data_json).unwrap_or_else(|_| serde_json::json!({})),
            },
            pb::GateActionType::AdoptMerged => GateAction::AdoptMerged {
                feature_id: a.feature_id,
                args: serde_json::from_str(&a.data_json).unwrap_or_else(|_| serde_json::json!({})),
            },
            pb::GateActionType::GateActionUnspecified => return Err(unknown),
        })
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
            receipt_json: s.receipt_json,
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
            receipt_json: s.receipt_json,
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

/// `Some(s)` when `s` is non-empty — proto string fields default to `""`,
/// and an empty value means "not provided".
pub(crate) fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

/// Build the wire `ExecutionState` from the authority-owned attempt record —
/// the daemon's record of the attempt is the only source of this view.
pub(crate) fn execution_state_from_record(record: AttemptRecord) -> pb::ExecutionState {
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
                    AttemptStepStatus::Pending => pb::OperationStatus::Accepted as i32,
                    AttemptStepStatus::Running => pb::OperationStatus::Running as i32,
                    AttemptStepStatus::Succeeded => pb::OperationStatus::Succeeded as i32,
                    AttemptStepStatus::Failed => pb::OperationStatus::Failed as i32,
                    AttemptStepStatus::Skipped => pb::OperationStatus::Cancelled as i32,
                };
                pb::StepState {
                    step_id: s.step_id.clone(),
                    status: step_status,
                    operation_id: Some(s.operation_id.unwrap_or(record.execution_id).into()),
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
                .find(|s| s.status == AttemptStepStatus::Running)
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
        receipt_json: record
            .receipt
            .as_ref()
            .and_then(|r| serde_json::to_string(r).ok())
            .unwrap_or_default(),
    }
}
