//! flowd v2 protocol types — the minimal shared surface between client and server.
//!
//! This crate carries no plan, vendor, or server-side credential dependencies.
//! It compiles standalone and is the single surface the later client-migration
//! feature builds on.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;
use uuid::Uuid;

/// Unique identifier for an operation admitted by flowd.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperationId(pub Uuid);

impl OperationId {
    pub fn new() -> Self {
        OperationId(Uuid::new_v4())
    }

    pub fn from_uuid(uuid: Uuid) -> Self {
        OperationId(uuid)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for OperationId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for OperationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::str::FromStr for OperationId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(OperationId(Uuid::parse_str(s)?))
    }
}

/// Transport-aware endpoint address with expected installation identity.
///
/// Per docs/flowd-transports.md §9: "Represent an endpoint as a
/// transport-aware address and expected installation identity, not a
/// `PathBuf`."
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    /// The transport scheme and address (e.g., "https://127.0.0.1:7443").
    pub address: String,
    /// The expected installation identity (e.g., "installation-42").
    pub installation: String,
    /// Trust anchor source (platform config, file, etc.).
    pub trust: String,
    /// Session credential source (runtime credential, file, etc.).
    pub session: String,
}

impl Endpoint {
    /// Create a new endpoint for loopback development.
    pub fn loopback(installation: &str, port: u16) -> Self {
        Endpoint {
            address: format!("https://127.0.0.1:{}", port),
            installation: installation.to_string(),
            trust: format!("platform-config://flowd/{}/trust", installation),
            session: "runtime-credential://flowd/current-session".to_string(),
        }
    }
}

/// Execution specification for a run request.
///
/// This is the normalized, versioned representation that flowd validates
/// against registered project policy. Per docs/flowd-transports.md §7:
/// "Define one versioned normalization of the execution specification,
/// including defaults. Do not hash arbitrary protobuf serialization and
/// assume canonical bytes."
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ExecutionSpec {
    /// Project identifier registered with flowd.
    pub project_id: String,
    /// Workflow digest (sha256 of approved workflow).
    pub workflow_digest: String,
    /// Source object ID (full git object ID).
    pub source_oid: String,
    /// Execution profile name (e.g., "ci-unprivileged").
    pub execution_profile: String,
    /// Commands to execute.
    pub commands: Vec<String>,
    /// Environment variables.
    pub env: HashMap<String, String>,
    /// Capability requests (e.g., ["network"]).
    pub capabilities: Vec<String>,
    /// Secret names requested.
    pub secrets: Vec<String>,
    /// Cache mounts requested.
    pub cache: Vec<CacheMount>,
    /// Maximum runtime in seconds.
    pub max_runtime_seconds: u64,
    /// Resource limits.
    pub resources: ResourceLimits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CacheMount {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ResourceLimits {
    pub cpu_millicores: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
}

/// Opaque bearer credential for transport authorization metadata.
///
/// Per docs/flowd-transports.md §6.2: "Send the credential in gRPC
/// authorization metadata using the Bearer convention, never in URLs or
/// process command arguments."
///
/// Debug and Display implementations redact the secret material to
/// ensure diagnostic output and logs do not leak credentials.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BearerToken(String);

impl BearerToken {
    pub fn new(token: impl Into<String>) -> Self {
        BearerToken(token.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn authorization_header_value(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl std::fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BearerToken([REDACTED])")
    }
}

impl std::fmt::Display for BearerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[REDACTED]")
    }
}

/// Session context carried on requests for correlation only.
///
/// Per docs/flowd-transports.md §1 & §6.2:
/// "Session identifiers are correlation values only... flowd resolves the
/// credential to the record and checks the live session and all ancestors,
/// current policy, action, project, exact resource bindings, and quotas on
/// every call. Caller-asserted grants are never accepted as authority."
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContext {
    /// Session identifier for correlation and audit only.
    pub session_id: String,
}

impl SessionContext {
    pub fn new(session_id: impl Into<String>) -> Self {
        SessionContext {
            session_id: session_id.into(),
        }
    }
}

/// Constraints bounding execution rights for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionConstraints {
    pub max_concurrent_runs: Option<u32>,
    pub max_runtime_seconds: Option<u64>,
    pub source_oid: Option<String>,
    pub workflow_digest: Option<String>,
    pub execution_profile: Option<String>,
}

/// One-action delegation binding.
///
/// Binds a single exact canonical request and is atomically consumed
/// upon admission of that operation. Identical retries recover the operation,
/// but a second effect cannot be authorized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneActionBinding {
    pub canonical_request_digest: String,
    pub consumed_operation_id: Option<OperationId>,
}

/// Authoritative session summary information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub depth: u32,
    pub actions: Vec<String>,
    pub project_id: Option<String>,
    pub constraints: SessionConstraints,
    pub may_delegate: bool,
    pub created_at: u64,
    pub expires_at: u64,
    pub absolute_not_after: u64,
    pub revoked: bool,
    pub one_action_binding: Option<OneActionBinding>,
}

/// Administrative request to enroll a controller with a bounded maximum scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollControllerRequest {
    pub requested_session_id: String,
    pub actions: Vec<String>,
    pub project_id: Option<String>,
    pub constraints: SessionConstraints,
    pub may_delegate: bool,
    pub duration_seconds: u64,
    pub absolute_duration_seconds: u64,
}

/// Administrative enrollment response with initial secret returned once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollControllerResponse {
    pub session: SessionInfo,
    pub credential_id: String,
    pub token: BearerToken,
}

/// Request to create a bounded child session under an existing authorized session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChildSessionRequest {
    pub actions: Vec<String>,
    pub project_id: Option<String>,
    pub constraints: SessionConstraints,
    pub may_delegate: bool,
    pub duration_seconds: u64,
    pub one_action_request_digest: Option<String>,
}

/// Child session creation response with initial child secret returned once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChildSessionResponse {
    pub session: SessionInfo,
    pub credential_id: String,
    pub token: BearerToken,
}

/// Request to rotate the credential of the calling session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotateCredentialRequest {
    /// Overlap period in seconds where both credentials remain valid (max 60s).
    pub overlap_seconds: u64,
}

/// Credential rotation response returning new token once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotateCredentialResponse {
    pub session_id: String,
    pub new_credential_id: String,
    pub new_token: BearerToken,
    pub old_credential_expires_at: u64,
}

/// Request to revoke a session (and all its descendants).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeSessionRequest {
    pub session_id: String,
    pub emergency: bool,
}

/// Revocation response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeSessionResponse {
    pub session_id: String,
    pub revoked_at: u64,
    pub descendant_count: u32,
}

/// Server information returned by GetServerInfo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub protocol_version: u32,
    pub build_version: String,
    pub installation: String,
    pub profiles: Vec<String>,
}

/// Operation state returned by GetOperation/WatchOperation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationState {
    pub operation_id: OperationId,
    pub status: OperationStatus,
    pub result: Option<OperationResult>,
    pub events: Vec<OperationEvent>,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
}

/// Step state within an execution attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepState {
    pub step_id: String,
    pub status: OperationStatus,
    pub operation_id: OperationId,
    pub exit_code: Option<i32>,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
}

/// Execution attempt state returned by GetExecution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionState {
    pub execution_id: OperationId,
    pub status: String,
    pub resolved_manifest_digest: String,
    pub required_step_ids: Vec<String>,
    pub steps: Vec<StepState>,
    pub current_step_operation_id: OperationId,
    pub current_step_id: String,
    pub created_at: u64,
    pub started_at: u64,
    pub finished_at: u64,
    pub failure_reason: String,
    pub workspace_path: String,
    pub source_oid: String,
    pub workflow_digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Accepted,
    Running,
    Succeeded,
    Failed,
    Cancelling,
    Cancelled,
    Reconciling,
    Unknown,
    Refused,
}

impl OperationStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Refused | Self::Unknown
        )
    }

    pub fn can_transition_to(&self, next: OperationStatus) -> bool {
        match (self, next) {
            // Accepted transitions
            (OperationStatus::Accepted, OperationStatus::Running) => true,
            (OperationStatus::Accepted, OperationStatus::Refused) => true,
            (OperationStatus::Accepted, OperationStatus::Cancelled) => true,
            (OperationStatus::Accepted, OperationStatus::Reconciling) => true,

            // Running transitions
            (OperationStatus::Running, OperationStatus::Succeeded) => true,
            (OperationStatus::Running, OperationStatus::Failed) => true,
            (OperationStatus::Running, OperationStatus::Cancelling) => true,
            (OperationStatus::Running, OperationStatus::Reconciling) => true,

            // Cancelling transitions
            (OperationStatus::Cancelling, OperationStatus::Cancelled) => true,
            (OperationStatus::Cancelling, OperationStatus::Reconciling) => true,

            // Reconciling transitions
            (OperationStatus::Reconciling, OperationStatus::Running) => true,
            (OperationStatus::Reconciling, OperationStatus::Cancelled) => true,
            (OperationStatus::Reconciling, OperationStatus::Refused) => true,
            (OperationStatus::Reconciling, OperationStatus::Succeeded) => true,
            (OperationStatus::Reconciling, OperationStatus::Failed) => true,
            (OperationStatus::Reconciling, OperationStatus::Unknown) => true,

            // All other transitions are rejected
            _ => false,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelling => "cancelling",
            Self::Cancelled => "cancelled",
            Self::Reconciling => "reconciling",
            Self::Unknown => "unknown",
            Self::Refused => "refused",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "accepted" => Some(Self::Accepted),
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelling" => Some(Self::Cancelling),
            "cancelled" => Some(Self::Cancelled),
            "reconciling" => Some(Self::Reconciling),
            "unknown" => Some(Self::Unknown),
            "refused" => Some(Self::Refused),
            _ => None,
        }
    }
}

impl std::str::FromStr for OperationStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_str(s).ok_or(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationEvent {
    pub sequence: u64,
    pub timestamp: u64,
    pub kind: EventKind,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Stdout,
    Stderr,
    StateChange,
    Progress,
    SecretRedacted,
}

/// Cancellation result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelResult {
    pub operation_id: OperationId,
    pub result: CancellationResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationResult {
    Stopping,
    Completed,
    TooLate,
    NotFound,
}

/// Lease renewal result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseRenewal {
    pub operation_id: OperationId,
    pub new_expiry: u64,
}

/// Protocol errors.
#[derive(Debug, Clone, Error, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProtocolError {
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),
    #[error("wrong identity: expected {expected}, got {got}")]
    WrongIdentity { expected: String, got: String },
    #[error("policy denied: {0}")]
    PolicyDenied(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("resource exhausted: {0}")]
    ResourceExhausted(String),
    #[error("stale precondition: {0}")]
    StalePrecondition(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("execution failed: {0}")]
    ExecutionFailed(String),
    #[error("cancelled: {0}")]
    Cancelled(String),
    #[error("unknown outcome: {0}")]
    UnknownOutcome(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("message too large: {0}")]
    MessageTooLarge(String),
    #[error("result expired: {0}")]
    ResultExpired(String),
}

/// Request/Response envelopes for the minimal RPC surface.
///
/// Per docs/flowd-transports.md §8.1: "Define typed run and gate requests,
/// rather than a privileged generic shell RPC."
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    GetServerInfo,
    PreviewRun {
        spec: ExecutionSpec,
    },
    SubmitRun {
        spec: ExecutionSpec,
        idempotency_key: String,
    },
    PerformGate {
        action: GateAction,
        idempotency_key: String,
    },
    GetOperation {
        operation_id: OperationId,
    },
    LookupRequest {
        session_id: String,
        idempotency_key: String,
    },
    WatchOperation {
        operation_id: OperationId,
        from_sequence: u64,
    },
    CancelOperation {
        operation_id: OperationId,
    },
    RenewOperationLease {
        operation_id: OperationId,
    },
    EnrollController(EnrollControllerRequest),
    CreateChildSession(CreateChildSessionRequest),
    RotateCredential(RotateCredentialRequest),
    RevokeSession(RevokeSessionRequest),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GateAction {
    SetCi {
        feature_id: String,
        config: serde_json::Value,
    },
    SetReview {
        feature_id: String,
        verdict: String,
    },
    MergeFeature {
        feature_id: String,
    },
    SetDefaultBranch {
        branch: String,
    },
    Import {
        data: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    ServerInfo(ServerInfo),
    PreviewRun {
        operation_id: OperationId,
        warnings: Vec<String>,
    },
    SubmitRun {
        operation_id: OperationId,
    },
    PerformGate {
        output: serde_json::Value,
    },
    GetOperation(OperationState),
    LookupRequest(OperationState),
    WatchOperation {
        events: Vec<OperationEvent>,
        more: bool,
    },
    CancelOperation(CancelResult),
    RenewOperationLease(LeaseRenewal),
    EnrollController(EnrollControllerResponse),
    CreateChildSession(CreateChildSessionResponse),
    RotateCredential(RotateCredentialResponse),
    RevokeSession(RevokeSessionResponse),
    Error(ProtocolError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_id_roundtrips() {
        let id = OperationId::new();
        let s = id.to_string();
        let parsed: OperationId = s.parse().unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn endpoint_loopback_constructs_correctly() {
        let ep = Endpoint::loopback("installation-42", 7443);
        assert_eq!(ep.address, "https://127.0.0.1:7443");
        assert_eq!(ep.installation, "installation-42");
        assert!(ep.trust.contains("installation-42"));
    }

    #[test]
    fn execution_spec_serializes() {
        let spec = ExecutionSpec {
            project_id: "test-project".to_string(),
            workflow_digest: "sha256:abc".to_string(),
            source_oid: "oid123".to_string(),
            execution_profile: "ci-unprivileged".to_string(),
            commands: vec!["echo hello".to_string()],
            env: HashMap::new(),
            capabilities: vec![],
            secrets: vec![],
            cache: vec![],
            max_runtime_seconds: 900,
            resources: ResourceLimits::default(),
        };
        let json = serde_json::to_string(&spec).unwrap();
        let parsed: ExecutionSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(spec, parsed);
    }

    #[test]
    fn session_context_is_correlation_only() {
        let ctx = SessionContext::new("session-corr-12345");
        let json = serde_json::to_string(&ctx).unwrap();
        assert_eq!(json, r#"{"session_id":"session-corr-12345"}"#);
        let parsed: SessionContext = serde_json::from_str(&json).unwrap();
        assert_eq!(ctx, parsed);
    }

    #[test]
    fn caller_request_cannot_assert_grants_or_credentials() {
        // Attempting to deserialize a JSON payload containing caller-asserted
        // grants, actions, constraints, expiry, or tokens into SessionContext
        // will not provide any authority: SessionContext only retains session_id.
        let forged_json = r#"{
            "session_id": "session-1",
            "actions": ["run.submit", "gate.perform"],
            "constraints": {"max_runtime_seconds": 999999},
            "exp": 9999999999,
            "nbf": 0,
            "grant_id": "root-admin-grant",
            "bearer_token": "secret-token-xyz"
        }"#;
        let parsed: SessionContext = serde_json::from_str(forged_json).unwrap();
        assert_eq!(parsed.session_id, "session-1");

        // The serialized form contains only the correlation session_id
        let re_serialized = serde_json::to_string(&parsed).unwrap();
        assert_eq!(re_serialized, r#"{"session_id":"session-1"}"#);
        assert!(!re_serialized.contains("actions"));
        assert!(!re_serialized.contains("constraints"));
        assert!(!re_serialized.contains("grant_id"));
        assert!(!re_serialized.contains("bearer_token"));
    }

    #[test]
    fn bearer_token_redaction() {
        let secret = "opaque-secret-credential-value-999";
        let token = BearerToken::new(secret);

        // Header value format
        assert_eq!(
            token.authorization_header_value(),
            format!("Bearer {}", secret)
        );
        assert_eq!(token.as_str(), secret);

        // Debug output MUST NOT contain the secret
        let debug_str = format!("{:?}", token);
        assert!(
            !debug_str.contains(secret),
            "Debug output leaked credential: {}",
            debug_str
        );
        assert!(debug_str.contains("[REDACTED]"));

        // Display output MUST NOT contain the secret
        let display_str = format!("{}", token);
        assert!(
            !display_str.contains(secret),
            "Display output leaked credential: {}",
            display_str
        );
        assert_eq!(display_str, "[REDACTED]");
    }

    #[test]
    fn request_response_roundtrip() {
        let req = Request::GetServerInfo;
        let json = serde_json::to_string(&req).unwrap();
        let parsed: Request = serde_json::from_str(&json).unwrap();
        assert_eq!(req, parsed);

        let resp = Response::ServerInfo(ServerInfo {
            protocol_version: 2,
            build_version: "0.1.0".to_string(),
            installation: "installation-42".to_string(),
            profiles: vec!["ci-unprivileged".to_string()],
        });
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: Response = serde_json::from_str(&json).unwrap();
        assert_eq!(resp, parsed);
    }

    #[test]
    fn protocol_error_serializes() {
        let err = ProtocolError::WrongIdentity {
            expected: "installation-42".to_string(),
            got: "installation-99".to_string(),
        };
        let json = serde_json::to_string(&err).unwrap();
        eprintln!("ProtocolError JSON: {}", json);
        // serde serializes enum variants with their field names
        assert!(json.contains("WrongIdentity"));
        assert!(json.contains("installation-42"));
        assert!(json.contains("installation-99"));
    }

    #[test]
    fn session_info_and_requests_roundtrip() {
        let session = SessionInfo {
            session_id: "sess-child-1".to_string(),
            parent_session_id: Some("sess-root-0".to_string()),
            depth: 1,
            actions: vec!["run.submit".to_string(), "operation.read".to_string()],
            project_id: Some("project-1".to_string()),
            constraints: SessionConstraints {
                max_concurrent_runs: Some(2),
                max_runtime_seconds: Some(600),
                source_oid: None,
                workflow_digest: None,
                execution_profile: Some("ci-unprivileged".to_string()),
            },
            may_delegate: false,
            created_at: 1000,
            expires_at: 2000,
            absolute_not_after: 3000,
            revoked: false,
            one_action_binding: Some(OneActionBinding {
                canonical_request_digest: "sha256:abc123canonical".to_string(),
                consumed_operation_id: None,
            }),
        };

        let json = serde_json::to_string(&session).unwrap();
        let parsed: SessionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(session, parsed);

        let enroll_req = EnrollControllerRequest {
            requested_session_id: "ctrl-1".to_string(),
            actions: vec!["run.submit".to_string(), "session.delegate".to_string()],
            project_id: None,
            constraints: SessionConstraints::default(),
            may_delegate: true,
            duration_seconds: 3600,
            absolute_duration_seconds: 14400,
        };
        let enroll_json = serde_json::to_string(&enroll_req).unwrap();
        let enroll_parsed: EnrollControllerRequest = serde_json::from_str(&enroll_json).unwrap();
        assert_eq!(enroll_req, enroll_parsed);

        let rot_req = RotateCredentialRequest {
            overlap_seconds: 45,
        };
        let rot_json = serde_json::to_string(&rot_req).unwrap();
        let rot_parsed: RotateCredentialRequest = serde_json::from_str(&rot_json).unwrap();
        assert_eq!(rot_req, rot_parsed);

        let rev_req = RevokeSessionRequest {
            session_id: "sess-target".to_string(),
            emergency: true,
        };
        let rev_json = serde_json::to_string(&rev_req).unwrap();
        let rev_parsed: RevokeSessionRequest = serde_json::from_str(&rev_json).unwrap();
        assert_eq!(rev_req, rev_parsed);
    }
}
