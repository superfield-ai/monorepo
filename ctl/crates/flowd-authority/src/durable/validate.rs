//! Authority request validation: the single `validate_request` step every
//! run and step request passes before admission.
//!
//! The gRPC adapter (`lib.rs`) decodes messages and calls the domain. It
//! owns no authorization rule: the only way to obtain a [`ValidatedRequest`]
//! is through [`validate_request`], and the only way to construct one is in
//! this module (the sealing field is private). The adapter therefore cannot
//! hand the execution backend an intent the authority has not checked.
//!
//! The rules mirror the legacy unix-socket path in `crates/flowd/src/server.rs`
//! (`apply_granted_capabilities`): privileged mounts, docker arguments,
//! network and nested-container grants are decided by operator policy, never
//! by the request. Here that becomes five refusals, each naming the field and
//! the reason:
//!
//! 1. a host path or bind mount the authority did not issue,
//! 2. docker arguments carried in the capability list,
//! 3. environment forwarding outside the execution profile's allowlist,
//! 4. caller-supplied success, conclusion or exit status,
//! 5. a workflow digest that is not what the authority resolved from policy.

use crate::status::Status;
use forge_flowd_protocol::{CacheMount, ExecutionSpec};
use std::collections::{HashMap, HashSet};
use std::fmt;

/// Capability names the authority recognizes as *requests by name*. Any
/// payload (an argument, an image, a flag) is operator-granted policy and is
/// refused when it arrives on the wire.
pub const KNOWN_CAPABILITIES: &[&str] = &["network", "image", "docker_arg", "nested_containers"];

/// Environment names that would let a caller assert its own result. They are
/// refused regardless of any allowlist.
pub const RESERVED_SUCCESS_ENV: &[&str] = &[
    "EXIT_CODE",
    "EXIT_STATUS",
    "SUCCESS",
    "CONCLUSION",
    "STEP_EXIT_CODE",
    "ATTEMPT_STATUS",
    "STEP_STATUS",
];

/// Prefix of the environment namespace the authority itself owns.
pub const AUTHORITY_ENV_PREFIX: &str = "FLOWD_";

/// What the authority resolved from policy, against which every request is
/// checked. The default is deny-everything-extra: no environment may be
/// forwarded, no cache mount or workspace path is issued, and no workflow
/// digest is resolved, so a request carrying any of them is refused until
/// the authority registers a resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestPolicy {
    /// Environment names an execution profile may forward, by profile name.
    pub env_allowlist: HashMap<String, HashSet<String>>,
    /// Cache mounts registered for a project (name and container path), by
    /// project id. A request may only repeat these exactly.
    pub registered_mounts: HashMap<String, Vec<CacheMount>>,
    /// Workspace paths or handles the authority issued to callers.
    pub issued_workspaces: HashSet<String>,
    /// The workflow (manifest) digest the authority resolved from policy,
    /// by project id.
    pub resolved_workflow_digests: HashMap<String, String>,
    /// Projects whose expected workflow digest the execution backend
    /// compares against the manifest it resolves at admission, because the
    /// digest depends on the source object and cannot be fixed per project
    /// (`ctl/docs/flowd-transports.md` 7.1.1). The backend refuses a
    /// difference before anything runs. Every other project keeps the
    /// deny-by-default rule above.
    pub engine_resolved_digests: HashSet<String>,
}

impl RequestPolicy {
    pub fn allow_env(mut self, profile: &str, names: &[&str]) -> Self {
        self.env_allowlist
            .entry(profile.to_string())
            .or_default()
            .extend(names.iter().map(|n| n.to_string()));
        self
    }

    pub fn register_mount(mut self, project_id: &str, mount: CacheMount) -> Self {
        self.registered_mounts
            .entry(project_id.to_string())
            .or_default()
            .push(mount);
        self
    }

    pub fn issue_workspace(mut self, workspace: &str) -> Self {
        self.issued_workspaces.insert(workspace.to_string());
        self
    }

    pub fn defer_workflow_digest_to_engine(mut self, project_id: &str) -> Self {
        self.engine_resolved_digests.insert(project_id.to_string());
        self
    }

    pub fn resolve_workflow_digest(mut self, project_id: &str, digest: &str) -> Self {
        self.resolved_workflow_digests
            .insert(project_id.to_string(), digest.to_string());
        self
    }
}

/// A decoded run or step request, before validation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunRequest {
    pub spec: ExecutionSpec,
    /// Developer mutable-workspace path or authority-issued handle (empty
    /// for a gate run and for every step request).
    pub workspace: String,
    pub destination_ref: String,
    pub staging_ref: String,
    pub candidate_oid: String,
    /// Set for a per-step submission against an admitted attempt.
    pub step_id: Option<String>,
}

/// A request the authority has validated. Constructible only here.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedRequest {
    request: RunRequest,
    _sealed: (),
}

impl ValidatedRequest {
    pub fn spec(&self) -> &ExecutionSpec {
        &self.request.spec
    }

    pub fn workspace(&self) -> &str {
        &self.request.workspace
    }

    pub fn destination_ref(&self) -> &str {
        &self.request.destination_ref
    }

    pub fn staging_ref(&self) -> &str {
        &self.request.staging_ref
    }

    pub fn candidate_oid(&self) -> &str {
        &self.request.candidate_oid
    }

    pub fn step_id(&self) -> Option<&str> {
        self.request.step_id.as_deref()
    }

    pub fn into_request(self) -> RunRequest {
        self.request
    }
}

/// Why a request was refused. Every variant names the offending field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    HostPath { field: String, reason: String },
    DockerArgument { field: String, reason: String },
    EnvironmentForwarding { field: String, reason: String },
    CallerSuppliedSuccess { field: String, reason: String },
    ManifestMismatch { field: String, reason: String },
}

impl Refusal {
    /// Stable rule name, used in audit outcomes and status messages.
    pub fn rule(&self) -> &'static str {
        match self {
            Refusal::HostPath { .. } => "host_path",
            Refusal::DockerArgument { .. } => "docker_argument",
            Refusal::EnvironmentForwarding { .. } => "environment_forwarding",
            Refusal::CallerSuppliedSuccess { .. } => "caller_supplied_success",
            Refusal::ManifestMismatch { .. } => "manifest_mismatch",
        }
    }

    pub fn field(&self) -> &str {
        match self {
            Refusal::HostPath { field, .. }
            | Refusal::DockerArgument { field, .. }
            | Refusal::EnvironmentForwarding { field, .. }
            | Refusal::CallerSuppliedSuccess { field, .. }
            | Refusal::ManifestMismatch { field, .. } => field,
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Refusal::HostPath { reason, .. }
            | Refusal::DockerArgument { reason, .. }
            | Refusal::EnvironmentForwarding { reason, .. }
            | Refusal::CallerSuppliedSuccess { reason, .. }
            | Refusal::ManifestMismatch { reason, .. } => reason,
        }
    }

    /// The audit outcome recorded for this refusal.
    pub fn audit_outcome(&self) -> String {
        format!("refused:{}:{}", self.rule(), self.field())
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "request refused ({}): field `{}`: {}",
            self.rule(),
            self.field(),
            self.reason()
        )
    }
}

impl std::error::Error for Refusal {}

impl From<Refusal> for Status {
    fn from(refusal: Refusal) -> Self {
        Status::permission_denied(refusal.to_string())
    }
}

/// The one authority validation step. Runs before admission for every run
/// and step request.
pub fn validate_request(
    policy: &RequestPolicy,
    request: RunRequest,
) -> Result<ValidatedRequest, Refusal> {
    check_workspace(policy, &request.workspace)?;
    check_mounts(policy, &request.spec)?;
    check_capabilities(&request.spec)?;
    check_success(&request.spec)?;
    check_env(policy, &request.spec)?;
    check_digest(policy, &request.spec)?;
    Ok(ValidatedRequest {
        request,
        _sealed: (),
    })
}

fn looks_like_path(value: &str) -> bool {
    value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains(':')
        || value.starts_with('~')
}

fn check_workspace(policy: &RequestPolicy, workspace: &str) -> Result<(), Refusal> {
    if workspace.is_empty() || policy.issued_workspaces.contains(workspace) {
        return Ok(());
    }
    if looks_like_path(workspace) {
        return Err(Refusal::HostPath {
            field: "workspace".to_string(),
            reason: format!(
                "`{workspace}` is a host path the authority did not issue; only an \
                 authority-issued workspace handle is accepted"
            ),
        });
    }
    Ok(())
}

fn check_mounts(policy: &RequestPolicy, spec: &ExecutionSpec) -> Result<(), Refusal> {
    let registered = policy.registered_mounts.get(&spec.project_id);
    for (i, mount) in spec.cache.iter().enumerate() {
        let field = format!("spec.cache[{i}].path");
        if mount.path.contains(':') {
            return Err(Refusal::HostPath {
                field,
                reason: format!(
                    "`{}` is a bind-mount specification; mounts are registered policy, \
                     never caller input",
                    mount.path
                ),
            });
        }
        let known = registered.is_some_and(|mounts| mounts.iter().any(|m| m == mount));
        if !known {
            return Err(Refusal::HostPath {
                field,
                reason: format!(
                    "cache mount `{}` at `{}` is not among the mounts registered for project `{}`",
                    mount.name, mount.path, spec.project_id
                ),
            });
        }
    }
    Ok(())
}

fn check_capabilities(spec: &ExecutionSpec) -> Result<(), Refusal> {
    for (i, cap) in spec.capabilities.iter().enumerate() {
        if KNOWN_CAPABILITIES.contains(&cap.as_str()) {
            continue;
        }
        return Err(Refusal::DockerArgument {
            field: format!("spec.capabilities[{i}]"),
            reason: format!(
                "`{cap}` is not a bare capability name; docker arguments, images and flags \
                 are operator grants, never caller input (known: {})",
                KNOWN_CAPABILITIES.join(", ")
            ),
        });
    }
    Ok(())
}

fn is_success_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with(AUTHORITY_ENV_PREFIX) || RESERVED_SUCCESS_ENV.contains(&upper.as_str())
}

fn check_success(spec: &ExecutionSpec) -> Result<(), Refusal> {
    let mut names: Vec<&String> = spec.env.keys().collect();
    names.sort();
    for name in names {
        if is_success_name(name) {
            return Err(Refusal::CallerSuppliedSuccess {
                field: format!("spec.env.{name}"),
                reason: "success, conclusion and exit status are decided by the authority; \
                         a request may not supply its own"
                    .to_string(),
            });
        }
    }
    Ok(())
}

fn check_env(policy: &RequestPolicy, spec: &ExecutionSpec) -> Result<(), Refusal> {
    let allowed = policy.env_allowlist.get(&spec.execution_profile);
    let mut names: Vec<&String> = spec.env.keys().collect();
    names.sort();
    for name in names {
        if allowed.is_some_and(|set| set.contains(name)) {
            continue;
        }
        return Err(Refusal::EnvironmentForwarding {
            field: format!("spec.env.{name}"),
            reason: format!(
                "environment `{name}` is not in the explicit allowlist of execution profile `{}`",
                spec.execution_profile
            ),
        });
    }
    Ok(())
}

fn check_digest(policy: &RequestPolicy, spec: &ExecutionSpec) -> Result<(), Refusal> {
    if spec.workflow_digest.is_empty() {
        return Ok(());
    }
    if policy.engine_resolved_digests.contains(&spec.project_id)
        && !policy
            .resolved_workflow_digests
            .contains_key(&spec.project_id)
    {
        return Ok(());
    }
    match policy.resolved_workflow_digests.get(&spec.project_id) {
        Some(resolved) if resolved == &spec.workflow_digest => Ok(()),
        Some(resolved) => Err(Refusal::ManifestMismatch {
            field: "spec.workflow_digest".to_string(),
            reason: format!(
                "`{}` does not match the digest the authority resolved from policy (`{resolved}`)",
                spec.workflow_digest
            ),
        }),
        None => Err(Refusal::ManifestMismatch {
            field: "spec.workflow_digest".to_string(),
            reason: format!(
                "`{}` cannot match: the authority has no resolved workflow digest for project `{}`",
                spec.workflow_digest, spec.project_id
            ),
        }),
    }
}

/// Attempt ownership: only the session that began an attempt may read or
/// cancel it. A domain rule, kept out of the adapter.
pub fn check_attempt_owner(session_id: &str, record_session_id: &str) -> Result<(), Status> {
    if session_id != record_session_id {
        return Err(Status::permission_denied(
            "this session does not own the execution attempt",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ExecutionSpec {
        ExecutionSpec {
            project_id: "ctl".to_string(),
            execution_profile: "ci-unprivileged".to_string(),
            ..ExecutionSpec::default()
        }
    }

    fn request(spec: ExecutionSpec) -> RunRequest {
        RunRequest {
            spec,
            ..RunRequest::default()
        }
    }

    #[test]
    fn clean_request_validates_under_default_policy() {
        let validated = validate_request(&RequestPolicy::default(), request(spec())).unwrap();
        assert_eq!(validated.spec().project_id, "ctl");
    }

    #[test]
    fn host_path_workspace_is_refused_but_issued_one_is_not() {
        let mut req = request(spec());
        req.workspace = "/etc".to_string();
        let err = validate_request(&RequestPolicy::default(), req.clone()).unwrap_err();
        assert_eq!(err.rule(), "host_path");
        assert_eq!(err.field(), "workspace");
        let policy = RequestPolicy::default().issue_workspace("/etc");
        validate_request(&policy, req).unwrap();
        let mut handle = request(spec());
        handle.workspace = "ws-123".to_string();
        validate_request(&RequestPolicy::default(), handle).unwrap();
    }

    #[test]
    fn unregistered_cache_mount_is_refused() {
        let mut s = spec();
        s.cache.push(CacheMount {
            name: "cargo".to_string(),
            path: "/root/.cargo".to_string(),
        });
        let err = validate_request(&RequestPolicy::default(), request(s.clone())).unwrap_err();
        assert_eq!(err.field(), "spec.cache[0].path");
        let policy = RequestPolicy::default().register_mount("ctl", s.cache[0].clone());
        validate_request(&policy, request(s)).unwrap();
    }

    #[test]
    fn docker_argument_in_capabilities_is_refused() {
        let mut s = spec();
        s.capabilities = vec!["network".to_string(), "--privileged".to_string()];
        let err = validate_request(&RequestPolicy::default(), request(s)).unwrap_err();
        assert_eq!(err.rule(), "docker_argument");
        assert_eq!(err.field(), "spec.capabilities[1]");
    }

    #[test]
    fn env_outside_allowlist_is_refused_and_allowlisted_env_passes() {
        let mut s = spec();
        s.env
            .insert("RUSTFLAGS".to_string(), "-Dwarnings".to_string());
        let err = validate_request(&RequestPolicy::default(), request(s.clone())).unwrap_err();
        assert_eq!(err.rule(), "environment_forwarding");
        assert_eq!(err.field(), "spec.env.RUSTFLAGS");
        let policy = RequestPolicy::default().allow_env("ci-unprivileged", &["RUSTFLAGS"]);
        validate_request(&policy, request(s)).unwrap();
    }

    #[test]
    fn caller_supplied_success_is_refused_even_when_allowlisted() {
        let mut s = spec();
        s.env.insert("exit_code".to_string(), "0".to_string());
        let policy = RequestPolicy::default().allow_env("ci-unprivileged", &["exit_code"]);
        let err = validate_request(&policy, request(s)).unwrap_err();
        assert_eq!(err.rule(), "caller_supplied_success");
        assert_eq!(err.field(), "spec.env.exit_code");
    }

    #[test]
    fn altered_workflow_digest_is_refused() {
        let mut s = spec();
        s.workflow_digest = "sha256:bad".to_string();
        let policy = RequestPolicy::default().resolve_workflow_digest("ctl", "sha256:good");
        let err = validate_request(&policy, request(s.clone())).unwrap_err();
        assert_eq!(err.rule(), "manifest_mismatch");
        assert_eq!(err.field(), "spec.workflow_digest");
        s.workflow_digest = "sha256:good".to_string();
        validate_request(&policy, request(s)).unwrap();
    }

    #[test]
    fn refusal_maps_to_permission_denied_naming_the_field() {
        let status: Status = Refusal::HostPath {
            field: "workspace".to_string(),
            reason: "nope".to_string(),
        }
        .into();
        assert_eq!(status.code(), crate::status::Code::PermissionDenied);
        assert!(status.message().contains("field `workspace`"));
    }
}
