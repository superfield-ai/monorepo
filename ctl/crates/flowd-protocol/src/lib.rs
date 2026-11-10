//! flowd v2 protocol types — the minimal shared surface between client and server.
//!
//! This crate carries no plan, vendor, or server-side credential dependencies.
//! It compiles standalone and is the single surface the later client-migration
//! feature builds on.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use thiserror::Error;
use uuid::Uuid;

/// RFC 8785 JCS canonicalization — the versioned restricted representation
/// both caller intent and resolved execution manifests are serialized
/// through (§7.1). See the module doc for the selection record.
pub mod attempt_state;
pub mod executor_capabilities;
pub mod jcs;

pub use attempt_state::{AttemptState, StopCause};
pub use executor_capabilities::{ExecutorCapabilities, SUPPORTED_WORKFLOW_FORMAT_VERSIONS};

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
    ///
    /// Deprecated as caller input (`authority-request-validation`): the
    /// wire field stays for compatibility, but the authority forwards only
    /// names on the execution profile's explicit allowlist and refuses any
    /// other entry by name. Send an empty map.
    pub env: HashMap<String, String>,
    /// Capability requests by bare name (e.g., ["network"]).
    ///
    /// Deprecated for anything but a bare name: docker arguments, images
    /// and flags are operator grants; a value-carrying entry is refused.
    pub capabilities: Vec<String>,
    /// Secret names requested.
    pub secrets: Vec<String>,
    /// Cache mounts requested.
    ///
    /// Deprecated as caller input: mounts are registered policy. The
    /// authority refuses any mount it did not register for the project.
    /// Send an empty list.
    pub cache: Vec<CacheMount>,
    /// Maximum runtime in seconds.
    pub max_runtime_seconds: u64,
    /// Resource limits.
    pub resources: ResourceLimits,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CacheMount {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ResourceLimits {
    pub cpu_millicores: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
}

impl ResourceLimits {
    pub fn cpus_flag(&self) -> Option<String> {
        self.cpu_millicores
            .map(|m| format!("{:.3}", m as f64 / 1000.0))
    }

    pub fn memory_flag(&self) -> Option<String> {
        self.memory_bytes.map(|b| format!("{}b", b))
    }

    pub fn disk_flag(&self) -> Option<String> {
        self.disk_bytes.map(|d| format!("{}", d))
    }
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

/// Which install profile a flowd node actually qualified for at startup
/// (`docs/technical/daemon.md` §9, `protected-install-profile`).
///
/// This is a *qualification result*, never a label copied from
/// `config.yaml`: flowd reports `Protected` only after its startup
/// self-check verified every protected invariant (separate `flowd` uid,
/// socket/config/policy/push-key custody, no worker path to the runtime
/// socket or push key). Anything else — including this repo's own
/// same-user dogfood install — is `Developer`. Carried on every run result
/// flowd produces so a later merge policy can refuse developer-profile
/// evidence for a protected gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallProfile {
    /// Same-user install: no privilege boundary between the worker and flowd.
    #[default]
    Developer,
    /// Qualified protected install: a separate service account owns the
    /// socket, config, policy and push key, and the worker has no path to them.
    Protected,
}

impl InstallProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            InstallProfile::Developer => "developer",
            InstallProfile::Protected => "protected",
        }
    }
}

impl std::fmt::Display for InstallProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for InstallProfile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "developer" => Ok(InstallProfile::Developer),
            "protected" => Ok(InstallProfile::Protected),
            other => Err(format!(
                "unknown install profile '{other}' (expected 'developer' or 'protected')"
            )),
        }
    }
}

/// Server information returned by GetServerInfo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub protocol_version: u32,
    pub build_version: String,
    pub installation: String,
    pub profiles: Vec<String>,
    /// The install profile this node qualified for at startup
    /// ([`InstallProfile`]); absent on the wire means `developer`.
    #[serde(default)]
    pub profile: InstallProfile,
    /// Workflow `format_version:` values this executor runs
    /// (`workflow-version-envelope-wiring`).  Absent on the wire (an older
    /// peer) reads as empty: the legacy, unversioned grammar only.
    #[serde(default)]
    pub workflow_format_versions: Vec<u32>,
    /// The executor's build commit, as its `--version` banner prints it
    /// (`flowd-stale-executor-refused`). A client compares it with its own
    /// and refuses an executor older than itself. Absent on the wire (a peer
    /// that predates this field) reads as empty, which is "older".
    #[serde(default)]
    pub build_commit: String,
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
    #[serde(default)]
    pub receipt_json: String,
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

/// Version of the resolved execution-manifest object shape (not the JCS
/// algorithm version — see [`jcs::JCS_VERSION`]). Bump when a field is
/// added, removed or reinterpreted, so an old authority's manifest bytes and
/// a new authority's manifest bytes never share one format number.
pub const EXECUTION_MANIFEST_FORMAT: u32 = 1;

/// Schema name of the restricted JCS manifest representation (§7.1).
pub const EXECUTION_MANIFEST_SCHEMA: &str = "flowd.execution-manifest.v1";

/// One resolved, authority-owned step of an execution attempt.
///
/// Commands here are *resolved by flowd* from registered project policy (or
/// from the verified source under an explicit policy-adoption rule). A
/// caller-supplied rendered command is never trusted by being echoed into
/// this list — it is an expectation to compare against it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestStep {
    pub id: String,
    pub command: String,
    /// Per-step runtime cap; `None` falls back to
    /// [`ManifestDefaults::max_runtime_seconds`].
    pub timeout_seconds: Option<u64>,
}

/// The defaults that were actually applied when the manifest was resolved.
/// Recorded explicitly so the manifest bytes say what the run meant without
/// any reader re-deriving defaults (§7.1: "including defaults").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDefaults {
    pub max_runtime_seconds: u64,
    pub lease_seconds: u64,
    pub max_attempt_duration_seconds: u64,
}

/// A named secret the manifest may reference. Only the *name* is ever part
/// of the public manifest — never the value (§7.1: "Sensitive environment
/// values must not leak into public digest manifests; use protected secret
/// references").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretReference {
    pub name: String,
    /// The version id of the secret the attempt was resolved against
    /// (`policy-pinned-manifest`). Never the value. Absent on references
    /// written before the field existed; a policy-pinned gate refuses a
    /// reference without one ([`policy_pin::PolicyPinError::SecretVersionMissing`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
}

/// Provenance of a Dockerfile/dependency build, recorded when preparation
/// ran a confined builder (§7.1: "Resolve and record those inputs and build
/// in a separately confined builder").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildProvenance {
    /// `sha256:` hex digest of the Dockerfile bytes that were built — the
    /// recipe.
    pub recipe_digest: String,
    /// Resolved build context path relative to the source object root.
    pub context: String,
    /// The base image named by the recipe's `FROM` line.
    pub base_image: String,
    /// The image tag the builder produced.
    pub result_image: String,
    /// The builder's reported content digest of the result image
    /// (`sha256:...`), when the confined builder could establish it.
    pub result_digest: Option<String>,
    /// The recipe's `ENTRYPOINT`, if any.
    pub entrypoint: Vec<String>,
    /// The platform the recipe was built for (`--platform=`), or the
    /// execution profile's default.
    pub platform: String,
}

/// Exact merge-candidate binding (§7.3): the candidate object that a
/// protected gate policy tested is this exact object, published to an
/// allowed staging ref in the registered repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateBinding {
    pub destination_ref: String,
    pub staging_ref: String,
    pub candidate_oid: String,
    pub object_format: String,
    pub verified_at: u64,
    /// The destination ref's tip at verification time — the expected trunk
    /// a receipt binds (`signed-receipts`). `None` on bindings written
    /// before the field existed or when the destination had no tip yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_oid: Option<String>,
}

/// The resolved execution manifest — the authority-owned record of *what*
/// an attempt is allowed to run. Everything here was resolved by flowd from
/// registered project policy and the verified source object; the caller's
/// submitted fields are expectations to compare, never trusted facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionManifest {
    pub format: u32,
    pub schema: String,
    pub project_id: String,
    /// Repository the source object was resolved from — always the
    /// registered one, never a caller-nominated URL or host path.
    pub repository: String,
    pub source_oid: String,
    /// Explicit git object format: `"sha1"` or `"sha256"`.
    pub object_format: String,
    pub workflow: String,
    /// `false` for developer mutable-workspace runs: such attempts are
    /// labeled non-gating and can never satisfy a protected gate.
    pub gate_eligible: bool,
    pub required_step_ids: Vec<String>,
    pub steps: Vec<ManifestStep>,
    pub defaults: ManifestDefaults,
    pub allowed_parameters: Vec<String>,
    pub environment: Vec<SecretReference>,
    pub mounts: Vec<CacheMount>,
    pub network_rules: Vec<String>,
    pub execution_profile: String,
    pub runtime_limits: ResourceLimits,
    pub policy_version: String,
    pub build: Option<BuildProvenance>,
    pub candidate: Option<CandidateBinding>,
    /// Digest of the approved policy this manifest was resolved from
    /// ([`policy_pin::PinnedPolicy::revision`]): binds the trunk object the
    /// gate steps were read from (`policy-pinned-manifest`). Empty means the
    /// manifest was not resolved from a pinned policy; the empty value is
    /// not serialized, so manifests written before the field keep their
    /// bytes and digests.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub policy_revision: String,
    /// The image the steps run in (the image input the build provenance
    /// does not cover when no confined build ran). Empty is not serialized.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
    /// The application that owns the workflow when the project is an
    /// application graph registration ([`ApplicationWorkflowRegistration`]).
    /// Authority-resolved, never caller input. Empty (not serialized) for
    /// gate projects, so their manifests keep their bytes and digests.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub application: String,
    /// Path of the gate flow file the steps were read from
    /// ([`GateFlowPin::path`]). Empty (not serialized) for a manifest
    /// written before the gate flow was pinned.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub flow_path: String,
    /// `sha256:` digest of that file's bytes, equal to the pinned
    /// [`GateFlowPin::digest`]. Empty (not serialized) like `flow_path`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub flow_digest: String,
}

impl ExecutionManifest {
    /// Whether flowd created (and so must clean up) this attempt's
    /// workspace. A developer mutable workspace belongs to the caller. An
    /// application graph attempt is never gate eligible, yet its workspace
    /// is flowd's own.
    pub fn authority_owned_workspace(&self) -> bool {
        self.gate_eligible || !self.application.is_empty()
    }
}

impl Default for ExecutionManifest {
    fn default() -> Self {
        ExecutionManifest {
            format: EXECUTION_MANIFEST_FORMAT,
            schema: EXECUTION_MANIFEST_SCHEMA.to_string(),
            project_id: String::new(),
            repository: String::new(),
            source_oid: String::new(),
            object_format: "sha1".to_string(),
            workflow: String::new(),
            gate_eligible: true,
            required_step_ids: Vec::new(),
            steps: Vec::new(),
            defaults: ManifestDefaults {
                max_runtime_seconds: 3600,
                lease_seconds: 600,
                max_attempt_duration_seconds: 4 * 3600,
            },
            allowed_parameters: Vec::new(),
            environment: Vec::new(),
            mounts: Vec::new(),
            network_rules: Vec::new(),
            execution_profile: "ci-unprivileged".to_string(),
            runtime_limits: ResourceLimits::default(),
            policy_version: String::new(),
            build: None,
            candidate: None,
            policy_revision: String::new(),
            image: String::new(),
            application: String::new(),
            flow_path: String::new(),
            flow_digest: String::new(),
        }
    }
}

impl ExecutionManifest {
    /// Parse manifest text from outside this process (a peer's or a
    /// receipt's manifest) strictly: duplicate object keys are rejected
    /// (I-JSON, through [`jcs::canonicalize_text`]), unknown members are
    /// rejected (`deny_unknown_fields`), and the parsed manifest must
    /// re-canonicalize to the same bytes, so two readers cannot disagree
    /// about what was digested.
    pub fn parse_strict(text: &str) -> Result<Self, ManifestParseError> {
        let canonical = jcs::canonicalize_text(text)?;
        let manifest: ExecutionManifest = serde_json::from_str(&canonical)
            .map_err(|e| ManifestParseError::Rejected(e.to_string()))?;
        if manifest.canonical_json()? != canonical {
            return Err(ManifestParseError::Rejected(
                "manifest does not round-trip through canonicalization".to_string(),
            ));
        }
        Ok(manifest)
    }

    /// The versioned restricted RFC 8785 JCS representation of this
    /// manifest (bounded integers, no secrets — environment carries only
    /// references). This is the bytes the manifest digest commits to.
    pub fn canonical_json(&self) -> Result<String, jcs::JcsError> {
        let value =
            serde_json::to_value(self).map_err(|e| jcs::JcsError::Unsupported(e.to_string()))?;
        jcs::canonicalize_restricted(&value)
    }

    /// `sha256:` digest of the canonical manifest bytes.
    pub fn digest(&self) -> Result<String, jcs::JcsError> {
        Ok(jcs::digest(&self.canonical_json()?))
    }
}

/// Errors from [`ExecutionManifest::parse_strict`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestParseError {
    #[error("manifest canonicalization: {0}")]
    Jcs(#[from] jcs::JcsError),
    #[error("manifest rejected: {0}")]
    Rejected(String),
}

pub mod descriptor_transport;
pub mod job_evidence;
pub mod policy_pin;
pub mod receipt_canon;
pub mod receipts;
pub use descriptor_transport::{
    RegistryDescribeGrant, RegistryDescribeRequest, RegistryDescribeResponse,
    REGISTRY_DESCRIBE_KIND,
};
pub use receipts::*;

/// Lifecycle of one execution attempt (§7.1: preparation, ready,
/// running steps, finalization, and the terminal or abandoned outcomes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    /// Preparation (source verification, workspace, builder) in progress.
    Preparing,
    /// Preparation succeeded; the attempt accepts the first required step.
    Ready,
    /// A required step is running.
    RunningStep,
    /// Final required step succeeded; finalization/cleanup in progress.
    Finalizing,
    /// Complete sequential attempt passed.
    Succeeded,
    /// A required step failed (or preparation failed) — terminal, cannot
    /// pass by retrying a step.
    Failed,
    /// Explicitly cancelled — invalidated for passing evidence.
    Cancelled,
    /// Cancellation requested and in progress; awaiting verified process termination.
    Cancelling,
    /// The attempt's lease expired or its session lapsed between steps —
    /// invalidated for passing evidence.
    Abandoned,
    /// Daemon crashed mid-attempt; outcome not yet re-established.
    Reconciling,
    /// The execution effect or termination could not be established.
    Unknown,
}

impl AttemptStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Abandoned | Self::Unknown
        )
    }

    pub fn is_passing(&self) -> bool {
        *self == Self::Succeeded
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Ready => "ready",
            Self::RunningStep => "running_step",
            Self::Finalizing => "finalizing",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Cancelling => "cancelling",
            Self::Abandoned => "abandoned",
            Self::Reconciling => "reconciling",
            Self::Unknown => "unknown",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "preparing" => Some(Self::Preparing),
            "ready" => Some(Self::Ready),
            "running_step" => Some(Self::RunningStep),
            "finalizing" => Some(Self::Finalizing),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "cancelling" => Some(Self::Cancelling),
            "abandoned" => Some(Self::Abandoned),
            "reconciling" => Some(Self::Reconciling),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// Whether a transition is legal in the attempt state machine. Terminal
    /// states accept no further transitions.
    #[allow(clippy::match_like_matches_macro)]
    pub fn can_advance_to(&self, next: AttemptStatus) -> bool {
        use AttemptStatus::*;
        if self.is_terminal() {
            return false;
        }
        match (self, next) {
            (Preparing, Ready) => true,
            (Preparing, Failed) => true,
            (Preparing, Cancelling) => true,
            (Preparing, Cancelled) => true,
            (Preparing, Abandoned) => true,
            (Preparing, Reconciling) => true,
            (Preparing, Unknown) => true,
            (Ready, RunningStep) => true,
            (Ready, Cancelling) => true,
            (Ready, Cancelled) => true,
            (Ready, Abandoned) => true,
            (Ready, Reconciling) => true,
            (RunningStep, Ready) => true,
            (RunningStep, Finalizing) => true,
            (RunningStep, Failed) => true,
            (RunningStep, Cancelling) => true,
            (RunningStep, Cancelled) => true,
            (RunningStep, Abandoned) => true,
            (RunningStep, Reconciling) => true,
            (RunningStep, Unknown) => true,
            (Cancelling, Cancelled) => true,
            (Cancelling, Reconciling) => true,
            (Cancelling, Unknown) => true,
            (Finalizing, Succeeded) => true,
            (Finalizing, Failed) => true,
            (Finalizing, Cancelling) => true,
            (Finalizing, Cancelled) => true,
            (Finalizing, Abandoned) => true,
            (Finalizing, Reconciling) => true,
            (Finalizing, Unknown) => true,
            (Reconciling, Ready) => true,
            (Reconciling, RunningStep) => true,
            (Reconciling, Finalizing) => true,
            (Reconciling, Succeeded) => true,
            (Reconciling, Failed) => true,
            (Reconciling, Cancelling) => true,
            (Reconciling, Cancelled) => true,
            (Reconciling, Abandoned) => true,
            (Reconciling, Unknown) => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for AttemptStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for AttemptStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_str(s).ok_or(())
    }
}

/// One required step's state within an attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptStep {
    pub step_id: String,
    pub command: String,
    pub status: AttemptStepStatus,
    pub exit_code: Option<i32>,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub failed_command: Option<String>,
    /// The durable operation that ran this step, when it was submitted
    /// through the RPC surface.
    pub operation_id: Option<OperationId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStepStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    /// Not run because an earlier step failed or the attempt was cancelled.
    Skipped,
}

impl AttemptStepStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Skipped)
    }
}

/// The durable authority-owned record of one execution attempt.
///
/// Stored per attempt (file-per-object under the flowd durable store) and
/// reloaded at daemon startup so a crashed daemon re-reserves the slot and
/// marks the attempt `Reconciling` rather than forgetting it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptRecord {
    pub execution_id: OperationId,
    pub preparation_operation_id: OperationId,
    pub session_id: String,
    pub project_id: String,
    pub status: AttemptStatus,
    /// JCS digest of the caller's submitted intent — the idempotency
    /// commitment, distinct from `manifest_digest` (§8.2).
    pub intent_digest: String,
    pub manifest: ExecutionManifest,
    /// JCS digest of the resolved manifest.
    pub manifest_digest: String,
    /// The isolated shared workspace owned by this attempt.
    pub workspace: String,
    /// The one execution slot this attempt holds for its whole lifetime.
    pub slot: u64,
    pub steps: Vec<AttemptStep>,
    pub created_at: u64,
    pub updated_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub failure_reason: Option<String>,
    pub lease_until: Option<u64>,
    /// Absolute immutable attempt horizon covering preparation, gaps, commands, and cleanup.
    #[serde(default)]
    pub absolute_deadline: Option<u64>,
    /// Persisted watchdog record ID currently supervising the active workload.
    #[serde(default)]
    pub active_watchdog_id: Option<String>,
    /// Cumulative subprocess output bytes drained for this attempt.
    #[serde(default)]
    pub output_bytes: u64,
    /// Whether the executor was marked degraded due to uncertain capacity or termination.
    #[serde(default)]
    pub degraded: bool,
    /// Signed execution receipt for completed attempt (§7.2).
    #[serde(default)]
    pub receipt: Option<ExecutionReceipt>,
    /// The install profile the producing node qualified for
    /// (`protected-install-profile`): a merge policy for a protected gate
    /// can refuse `developer` evidence by this field alone.
    #[serde(default)]
    pub profile: InstallProfile,
    /// The named execution profile whose limits confined this attempt
    /// (`execution-profiles-limits`, e.g. `ci-small`). Empty only on records
    /// written before profiles existed; a protected gate treats such a
    /// record as unbounded and refuses it.
    #[serde(default)]
    pub execution_profile: String,
    /// The cause that moved this attempt into `Stopping`, kept after it
    /// settled so the recorded failure kind (`output_limit_exceeded`,
    /// `deadline_exceeded`, ...) is readable without walking the history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_cause: Option<StopCause>,
    /// The explicit lifecycle state (`AttemptState`). `None` only on records
    /// written before the state machine existed; [`AttemptRecord::state`]
    /// infers those from the legacy `status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<AttemptState>,
    /// Every lifecycle state this attempt has been in, oldest first: the
    /// durable trail of the transitions that were persisted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lifecycle_history: Vec<AttemptState>,
    /// The deterministic container name every runtime of this attempt is
    /// created with (`runtime-name-reconcile`), derived from (instance id,
    /// attempt id) and persisted before any `docker create`/`run`, so a
    /// restart can find, adopt or kill exactly this attempt's container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_name: Option<String>,
}

impl AttemptRecord {
    /// The lifecycle state, inferred from the legacy `status` and the step
    /// list for records that predate the persisted field.
    pub fn state(&self) -> AttemptState {
        if let Some(state) = self.lifecycle {
            return state;
        }
        let next = self.next_step_index().unwrap_or(self.steps.len());
        match self.status {
            AttemptStatus::Preparing => AttemptState::Preparing,
            AttemptStatus::Ready => AttemptState::Ready { next_step: next },
            AttemptStatus::RunningStep => AttemptState::Running { step: next },
            AttemptStatus::Finalizing => AttemptState::Finalizing,
            AttemptStatus::Succeeded => AttemptState::Succeeded,
            AttemptStatus::Failed => AttemptState::Failed,
            AttemptStatus::Cancelled => AttemptState::Cancelled,
            AttemptStatus::Cancelling => AttemptState::Stopping {
                cause: StopCause::Cancelled,
            },
            AttemptStatus::Abandoned => AttemptState::TimedOut,
            AttemptStatus::Reconciling => AttemptState::Reconciling {
                since: self.updated_at,
                budget_seconds: 0,
                resumable: false,
                cause: None,
            },
            AttemptStatus::Unknown => AttemptState::Unknown,
        }
    }

    /// The manifest step index the attempt is at: the running step, or the
    /// next one to accept.
    pub fn current_step_index(&self) -> Option<usize> {
        self.state().step_index().or_else(|| self.next_step_index())
    }

    /// Index of the next step the attempt accepts: the first step that is
    /// not terminal. Only exactly this step may be submitted next.
    pub fn next_step_index(&self) -> Option<usize> {
        self.steps.iter().position(|s| !s.status.is_terminal())
    }

    pub fn next_step_id(&self) -> Option<&str> {
        self.next_step_index()
            .map(|i| self.steps[i].step_id.as_str())
    }
}

/// Persisted watchdog record representing an external authority-controlled watchdog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchdogRecord {
    pub watchdog_id: String,
    pub execution_id: OperationId,
    pub runtime_kind: WatchdogRuntimeKind,
    pub target_identity: String,
    pub absolute_deadline: u64,
    pub armed_at: u64,
    pub disarmed: bool,
    pub status: WatchdogStatus,
}

/// Status of an external watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchdogStatus {
    Armed,
    Disarmed,
    Triggered,
    Reconciled,
}

/// Runtime target kind for watchdog termination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchdogRuntimeKind {
    DockerContainer,
    ProcessTree,
    Simulated,
}

/// A project registered with the flowd authority — the only source of
/// repository, workflow, and execution-policy facts for gate-quality runs
/// (§7.1: "flowd must resolve registered project IDs to authoritative
/// repository locations, approved execution policies, and fixed push
/// destinations").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredProject {
    pub project_id: String,
    /// Path or URL of the registered repository. A caller may never
    /// nominate another repository, host path, or artifact URL.
    pub repository: String,
    /// The protected destination ref gate-quality runs test against
    /// (e.g. `refs/heads/main`).
    pub protected_destination: String,
    /// Staging refs the candidate may be published to before testing.
    pub allowed_staging_refs: Vec<String>,
    /// The gate flow file, pinned by path and sha256 digest. It is the only
    /// source of steps and commands, and the registered project holds no
    /// step list of its own. A change to the file takes effect only when an
    /// operator pins the new digest.
    pub gate_flow: GateFlowPin,
    pub execution_profile: String,
    /// Image steps run in. A `dockerfile:` spec is built by the confined
    /// builder during preparation.
    pub image: String,
    /// Image the confined builder runs in. Never a host path; the builder
    /// gets no Docker control credentials and no push credentials.
    pub builder_image: String,
    pub builder_platform: String,
    /// Secret *references* the attempt may use; values are resolved by the
    /// authority at run time from protected sources.
    pub secrets: Vec<SecretSourceEntry>,
    pub mounts: Vec<CacheMount>,
    pub network_rules: Vec<String>,
    pub allowed_parameters: Vec<String>,
    pub defaults: ManifestDefaults,
    pub runtime_limits: ResourceLimits,
    pub policy_version: String,
    /// Submodule fetch/checkout during preparation; disabled unless an
    /// execution policy explicitly allows it.
    pub allow_submodules: bool,
    /// Allowlisted executor signing keys (§7.2).
    #[serde(default)]
    pub trusted_executors: Vec<TrustedExecutor>,
    /// Revoked executor signing keys (§7.2, §7.3).
    #[serde(default)]
    pub revoked_keys: Vec<RevokedKey>,
    /// Receipt freshness window in seconds. None means no maximum age check.
    #[serde(default)]
    pub receipt_freshness_seconds: Option<u64>,
    /// Configured ancestry rule for protected destination push (§7.3).
    #[serde(default)]
    pub ancestry_rule: Option<AncestryRule>,
    /// The approved, trunk-pinned merge policy (`policy-pinned-manifest`).
    /// When present, receipt verification refuses any manifest that does
    /// not match it ([`policy_pin::PinnedPolicy::check_manifest`]).
    #[serde(default)]
    pub pinned_policy: Option<policy_pin::PinnedPolicy>,
    /// Present when this project registers an application-owned graph
    /// workflow instead of a gate (`ctl/docs/flowd-transports.md` 7.1.1).
    #[serde(default)]
    pub application: Option<ApplicationWorkflowRegistration>,
}

/// Registration of a workflow an application (for example Melt's graph
/// runner) owns. The operator writes it into policy.yaml. The caller names
/// only a registered project, an expected digest and a registered source
/// object. Steps, profile, limits, network and secrets all come from the
/// project record, so the manifest flowd resolves is authority-owned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationWorkflowRegistration {
    /// The owning application's name, stamped into the manifest.
    pub application: String,
    /// The only source objects (full git object ids) a caller may name for
    /// this project. A source object not listed is refused.
    pub source_oids: Vec<String>,
}

/// A gate flow file pinned by path and digest
/// (`flowd-gate-steps-from-pinned-flow-file`). flowd reads the file at `path`
/// from the expected trunk object, refuses it when its sha256 is not
/// `digest`, and takes the steps from it with the shared flow parser. A
/// candidate never supplies its own gate file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateFlowPin {
    /// The workflow name stamped into the manifest.
    pub name: String,
    /// Repository path of the flow file, relative to the repository root.
    pub path: String,
    /// `sha256:<64 lowercase hex>` of the file's bytes.
    pub digest: String,
}

impl GateFlowPin {
    /// The pin digest of `bytes`: `sha256:` and 64 lowercase hex digits.
    pub fn digest_of(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let out = Sha256::digest(bytes);
        let mut hex = String::with_capacity(71);
        hex.push_str("sha256:");
        for byte in out {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    /// A flow file with one `run:` step per `(id, command)` pair, and the pin
    /// that names it: `(file text, pin)`. The commands are written as JSON
    /// strings, which YAML reads as written. For the fixtures that need a gate
    /// file whose steps they choose, and for tooling that must not hand-write
    /// YAML.
    pub fn render(name: &str, path: &str, steps: &[(&str, &str)]) -> (String, GateFlowPin) {
        let mut text = format!("name: {name}\nsteps:\n");
        for (id, command) in steps {
            let command = serde_json::to_string(command).unwrap_or_default();
            text.push_str(&format!("  - id: {id}\n    run: {command}\n"));
        }
        let pin = GateFlowPin {
            name: name.to_string(),
            path: path.to_string(),
            digest: GateFlowPin::digest_of(text.as_bytes()),
        };
        (text, pin)
    }

    /// Whether `digest` is `sha256:` followed by 64 lowercase hex digits.
    pub fn digest_is_sha256(digest: &str) -> bool {
        digest
            .strip_prefix("sha256:")
            .is_some_and(|hex| {
                hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
    }
}

/// Authority-resolved location of one secret's value. Only the name travels
/// in public manifests; the file is read by the authority at run time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSourceEntry {
    pub name: String,
    pub file: PathBuf,
}

/// Caller intent admitted by `BeginExecution` — source and preparation
/// intent, durably admitted before any resolution happens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BeginExecutionIntent {
    pub spec: ExecutionSpec,
    pub idempotency_key: String,
    /// Developer mutable-workspace run: the attempt is labeled non-gating.
    pub workspace: Option<String>,
    pub destination_ref: Option<String>,
    pub staging_ref: Option<String>,
    pub candidate_oid: Option<String>,
    pub session_id: String,
    pub now: u64,
}

impl BeginExecutionIntent {
    /// JCS digest of the submitted intent (canonicalized with explicit
    /// defaults and bounded integers, like every manifest).
    pub fn intent_digest(&self) -> Result<String, jcs::JcsError> {
        let value = serde_json::to_value(&self.spec)
            .map_err(|e| jcs::JcsError::Unsupported(e.to_string()))?;
        let canonical = jcs::canonicalize_restricted(&value)?;
        Ok(jcs::digest(&canonical))
    }
}

/// What `BeginExecution` returned after durable admission and resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginExecutionOutcome {
    pub execution_id: OperationId,
    pub preparation_operation_id: OperationId,
    pub manifest_digest: String,
    pub required_step_ids: Vec<String>,
    pub workspace: String,
    pub gate_eligible: bool,
}

/// A step submission against an admitted attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitStepIntent {
    pub execution_id: OperationId,
    pub step_id: String,
    pub session_id: String,
    pub now: u64,
    /// The durably admitted operation this submission is journaled under.
    pub operation_id: Option<OperationId>,
}

/// What accepting the next manifest step produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSubmissionOutcome {
    pub step_id: String,
    pub exit_code: Option<i32>,
    pub step_status: AttemptStepStatus,
    pub attempt_status: AttemptStatus,
    pub remaining_step_ids: Vec<String>,
}

/// A candidate-object verification request (§7.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateRequest {
    pub project_id: String,
    pub destination_ref: String,
    pub staging_ref: String,
    pub candidate_oid: String,
    pub now: u64,
}

/// The authority-owned execution surface the gRPC service calls into.
///
/// The trait lives here (the standalone protocol crate) so the server crate
/// can call it without depending on the daemon crate, and the daemon crate
/// implements it with the daemon's real machinery (spawn, sandbox, git,
/// durable store). A service without a configured backend refuses
/// execution methods outright rather than inventing one.
pub trait ExecutionBackend: Send + Sync {
    /// Durably admit preparation intent, reserve the one execution slot,
    /// resolve the manifest, and prepare the workspace/builder. Returns
    /// [`ProtocolError::ResourceExhausted`] when the project's single slot
    /// is already held — no pending work is created.
    fn begin(
        &self,
        intent: &BeginExecutionIntent,
        execution_id: OperationId,
        preparation_operation_id: OperationId,
    ) -> Result<BeginExecutionOutcome, ProtocolError>;

    /// Accept only the next manifest step and run it in the attempt's
    /// isolated workspace. Any other step is refused
    /// ([`ProtocolError::StalePrecondition`]); terminal failure, a missing
    /// required step, cancellation or abandonment prevents a passing
    /// result.
    fn submit_step(
        &self,
        intent: &SubmitStepIntent,
    ) -> Result<StepSubmissionOutcome, ProtocolError>;

    /// Read the authorized attempt state.
    fn get_attempt(&self, execution_id: OperationId) -> Result<AttemptRecord, ProtocolError>;

    /// Cancel the whole attempt; idempotent. A cancelled attempt is
    /// invalidated for passing evidence.
    fn cancel_attempt(&self, execution_id: OperationId) -> Result<AttemptStatus, ProtocolError>;

    /// Verify the exact candidate object intended for the destination ref,
    /// fetched from the registered repository only (an allowed staging ref).
    fn verify_candidate(
        &self,
        request: &CandidateRequest,
    ) -> Result<CandidateBinding, ProtocolError>;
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
    #[error("unsupported protocol or capability: {0}")]
    UnsupportedProtocol(String),
    #[error("cancelling: {0}")]
    Cancelling(String),
}

pub trait GateBackend: Send + Sync {
    fn perform_gate(&self, action: &GateAction) -> Result<serde_json::Value, ProtocolError>;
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
    MergeFeature {
        feature_id: String,
        args: serde_json::Value,
    },
    SetDefaultBranch {
        branch: String,
    },
    Import {
        data: serde_json::Value,
    },
    /// `product-release-tags-sender`: push the release tag for `feature_id`
    /// (the group). `args` carries `project`, `repo`, `group`, `version`,
    /// `head_sha`, `workflow_hash` and `trunk`.
    ReleaseTag {
        feature_id: String,
        args: serde_json::Value,
    },
    /// `adopt-merged-external-evidence`: record `feature_id` as merged at a
    /// commit already on trunk. Policy plus audit only; `args` carries
    /// `project`, `commit` and `ci_exit`.
    AdoptMerged {
        feature_id: String,
        args: serde_json::Value,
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

/// The stderr line prefix flowd adds to a run it stopped on purpose
/// (`forge_ci::run_was_stopped`); re-exported by `forge_flowd::run_cancel`.
pub const RUN_STOPPED_PREFIX: &str = "flowd: run stopped: ";
/// The marker for a run over its output limit; re-exported by `forge_flowd::output`.
pub const OUTPUT_LIMIT_EXCEEDED: &str = "OUTPUT_LIMIT_EXCEEDED";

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
            build_commit: String::new(),
            installation: "installation-42".to_string(),
            profiles: vec!["ci-unprivileged".to_string()],
            profile: InstallProfile::Protected,
            workflow_format_versions: vec![1],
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

    /// The resolved manifest serializes through the restricted JCS
    /// representation: canonical bytes, order-independent digest, bounded
    /// integers, and *no secrets* — environment carries only references.
    #[test]
    fn execution_manifest_canonical_json_commits_to_restricted_jcs() {
        let manifest = ExecutionManifest {
            project_id: "ctl".to_string(),
            repository: "/srv/git/ctl.git".to_string(),
            source_oid: "a".repeat(40),
            object_format: "sha1".to_string(),
            workflow: "gate".to_string(),
            required_step_ids: vec!["build".to_string(), "test".to_string()],
            steps: vec![
                ManifestStep {
                    id: "build".to_string(),
                    command: "cargo build --release".to_string(),
                    timeout_seconds: None,
                },
                ManifestStep {
                    id: "test".to_string(),
                    command: "cargo test --workspace".to_string(),
                    timeout_seconds: None,
                },
            ],
            environment: vec![SecretReference {
                name: "registry-token".to_string(),
                version_id: None,
            }],
            ..ExecutionManifest::default()
        };
        // Environment holds a reference, never a value: the canonical bytes
        // must not contain the literal.
        let canonical = manifest.canonical_json().unwrap();
        assert!(!canonical.contains("s3cr3t"), "{}", canonical);
        assert!(canonical.contains("registry-token"), "{}", canonical);
        assert!(canonical.contains("\"format\":1"), "{}", canonical);
        assert!(
            canonical.contains("\"schema\":\"flowd.execution-manifest.v1\""),
            "{}",
            canonical
        );
        assert!(
            canonical.contains("\"object_format\":\"sha1\""),
            "{}",
            canonical
        );
        assert!(
            canonical.contains("\"defaults\":{\"lease_seconds\":600,\"max_attempt_duration_seconds\":14400,\"max_runtime_seconds\":3600}"),
            "{}",
            canonical
        );

        let digest_a = manifest.digest().unwrap();
        // Re-serializing from the canonical bytes yields the same digest.
        let reparse: ExecutionManifest = serde_json::from_str(&canonical).unwrap();
        assert_eq!(manifest, reparse);
        assert_eq!(digest_a, reparse.digest().unwrap());
        assert!(digest_a.starts_with("sha256:"));

        // A different source object is a different manifest and digest.
        let other = ExecutionManifest {
            source_oid: "b".repeat(40),
            ..manifest.clone()
        };
        assert_ne!(manifest.digest().unwrap(), other.digest().unwrap());
    }

    /// Unknown security-relevant fields are rejected when a manifest is
    /// parsed from text (a peer's manifest), not silently dropped.
    #[test]
    fn execution_manifest_rejects_unknown_security_relevant_fields() {
        let text = r#"{
            "format": 1,
            "schema": "flowd.execution-manifest.v1",
            "project_id": "ctl",
            "repository": "/srv/git/ctl.git",
            "source_oid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "object_format": "sha1",
            "workflow": "gate",
            "gate_eligible": true,
            "required_step_ids": ["build"],
            "steps": [{"id": "build", "command": "true"}],
            "defaults": {"max_runtime_seconds": 3600, "lease_seconds": 600, "max_attempt_duration_seconds": 14400},
            "allowed_parameters": [],
            "environment": [],
            "mounts": [],
            "network_rules": [],
            "execution_profile": "ci-unprivileged",
            "runtime_limits": {},
            "policy_version": "1",
            "override_result": "pass"
        }"#;
        let err = serde_json::from_str::<ExecutionManifest>(text).unwrap_err();
        assert!(err.to_string().contains("override_result"), "{}", err);
    }

    /// The manifest's JCS bytes are deterministic across key orderings the
    /// caller might choose: the digest is a property of the manifest, not of
    /// the serialization order.
    #[test]
    fn execution_manifest_digest_is_order_independent() {
        let a = r#"{"b":1,"a":2}"#;
        let b = r#"{"a":2,"b":1}"#;
        assert_eq!(
            jcs::digest(&jcs::canonicalize_text(a).unwrap()),
            jcs::digest(&jcs::canonicalize_text(b).unwrap())
        );
    }

    /// Attempt lifecycle: only legal transitions advance, terminal states
    /// are absorbing, and only a `Succeeded` attempt is passing.
    #[test]
    fn attempt_status_transitions_are_strict() {
        use AttemptStatus::*;
        assert!(Ready.can_advance_to(RunningStep));
        assert!(RunningStep.can_advance_to(Ready));
        assert!(RunningStep.can_advance_to(Finalizing));
        assert!(Finalizing.can_advance_to(Succeeded));
        // No bypass: a ready attempt cannot jump to Finalizing, and a
        // failed/cancelled/abandoned attempt cannot become passing.
        assert!(!Ready.can_advance_to(Finalizing));
        assert!(!Ready.can_advance_to(Succeeded));
        assert!(!Failed.can_advance_to(Succeeded));
        assert!(!Cancelled.can_advance_to(Ready));
        assert!(!Abandoned.can_advance_to(RunningStep));
        assert!(!Succeeded.can_advance_to(Ready));
        assert!(!Succeeded.can_advance_to(Finalizing));
        assert!(Succeeded.is_terminal());
        assert!(Succeeded.is_passing());
        assert!(!Failed.is_passing());
        assert!(!Cancelled.is_passing());
        assert!(!Abandoned.is_passing());
    }

    /// The attempt record's next-step rule: exactly the first non-terminal
    /// step is the one that may be submitted next.
    #[test]
    fn attempt_record_names_only_the_next_step() {
        let record = AttemptRecord {
            execution_id: OperationId::new(),
            preparation_operation_id: OperationId::new(),
            session_id: "s".to_string(),
            project_id: "ctl".to_string(),
            status: AttemptStatus::Ready,
            intent_digest: "sha256:aa".to_string(),
            manifest: ExecutionManifest::default(),
            manifest_digest: "sha256:bb".to_string(),
            workspace: "/var/lib/flowd/attempts/1".to_string(),
            slot: 1,
            steps: vec![
                AttemptStep {
                    step_id: "build".to_string(),
                    command: "cargo build".to_string(),
                    status: AttemptStepStatus::Succeeded,
                    exit_code: Some(0),
                    started_at: Some(1),
                    finished_at: Some(2),
                    failed_command: None,
                    operation_id: None,
                },
                AttemptStep {
                    step_id: "test".to_string(),
                    command: "cargo test".to_string(),
                    status: AttemptStepStatus::Pending,
                    exit_code: None,
                    started_at: None,
                    finished_at: None,
                    failed_command: None,
                    operation_id: None,
                },
            ],
            created_at: 1,
            updated_at: 2,
            started_at: Some(1),
            finished_at: None,
            failure_reason: None,
            lease_until: Some(1000),
            absolute_deadline: Some(5000),
            active_watchdog_id: None,
            output_bytes: 0,
            degraded: false,
            receipt: None,
            profile: InstallProfile::default(),
            execution_profile: String::new(),
            stop_cause: None,
            lifecycle: None,
            lifecycle_history: Vec::new(),
            runtime_name: None,
        };
        assert_eq!(record.next_step_id(), Some("test"));
        assert_eq!(record.next_step_index(), Some(1));
    }

    #[test]
    fn resource_limits_helpers() {
        let limits = ResourceLimits {
            cpu_millicores: Some(1500),
            memory_bytes: Some(2147483648),
            disk_bytes: Some(10737418240),
        };
        assert_eq!(limits.cpus_flag(), Some("1.500".to_string()));
        assert_eq!(limits.memory_flag(), Some("2147483648b".to_string()));
        assert_eq!(limits.disk_flag(), Some("10737418240".to_string()));
    }

    /// Intent digest is the JCS of the submitted spec — deterministic and
    /// distinct from the resolved manifest digest.
    #[test]
    fn begin_intent_digest_is_canonical() {
        let intent = BeginExecutionIntent {
            spec: ExecutionSpec {
                project_id: "ctl".to_string(),
                source_oid: "a".repeat(40),
                commands: vec!["cargo test".to_string()],
                ..ExecutionSpec::default()
            },
            idempotency_key: "k".to_string(),
            workspace: None,
            destination_ref: None,
            staging_ref: None,
            candidate_oid: None,
            session_id: "s".to_string(),
            now: 100,
        };
        let d1 = intent.intent_digest().unwrap();
        assert!(d1.starts_with("sha256:"));
        let same = BeginExecutionIntent { ..intent.clone() };
        assert_eq!(d1, same.intent_digest().unwrap());
        let changed = BeginExecutionIntent {
            spec: ExecutionSpec {
                commands: vec!["cargo build".to_string()],
                ..intent.spec.clone()
            },
            ..intent
        };
        assert_ne!(d1, changed.intent_digest().unwrap());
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

    #[test]
    fn install_profile_defaults_to_developer_and_roundtrips() {
        assert_eq!(InstallProfile::default(), InstallProfile::Developer);
        assert_eq!(
            serde_json::to_string(&InstallProfile::Protected).unwrap(),
            "\"protected\""
        );
        assert_eq!(
            "Protected".parse::<InstallProfile>().unwrap(),
            InstallProfile::Protected
        );
        assert!("isolated".parse::<InstallProfile>().is_err());
        // A pre-profile ServerInfo (no `profile` key) reads as developer:
        // an unlabeled node can never be mistaken for a protected one.
        let info: ServerInfo = serde_json::from_str(
            r#"{"protocol_version":2,"build_version":"0","installation":"i","profiles":[]}"#,
        )
        .unwrap();
        assert_eq!(info.profile, InstallProfile::Developer);
    }
}
