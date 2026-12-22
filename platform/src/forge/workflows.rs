//! A project registers a workflow, and Platform runs it as a job (forge plan §4.2).

use sha2::{Digest, Sha256};

use super::ci::ManifestDigest;
use super::members::Command;
use super::{Component, ForgeError, ProjectRef, Unsupported};

// Plan: platform-forge-workflow-registry (forge plan §4.2; decision 5; §4.10 Workflows)
// Intent: an agent registers a workflow through the API. It is an immutable version named by its digest, and Platform
//         lists and reads those versions.
// Approach: the version's name is the SHA-256 of the flow file's bytes, the same digest flowd's policy pins for a
//           gate flow file. flowd holds the versions, because it runs them, and Platform keeps no second copy that
//           could disagree. `plan_client` reaches flowd through the project's `forgectl-hosted-plan`, with its own
//           copy of the field names of `forge_flowd_protocol::forge_host`. This digest is not the `workflow_digest`
//           of `POST /v1/ci/runs`: that one names a flowd manifest, which holds the commit, so it changes with every
//           commit (`ci::ManifestDigest`). `resolve` answers one from the other.
// Status: implemented, compile only, untested. `HostedPlanClient` implements `WorkflowRegistry` and
//         `src/forge_worker.rs` serves it when the forge is on. flowd refuses each call unless its operator's policy
//         allows registration, and that refusal is passed on by name. Registering grants no secret.
/// A workflow version's name: `sha256:` and 64 lowercase hex characters, over the flow file's bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkflowDigest(String);

/// Whether `text` is `sha256:` and 64 lowercase hex characters.
pub(super) fn is_sha256(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

impl WorkflowDigest {
    pub fn parse(text: &str) -> Option<WorkflowDigest> {
        is_sha256(text).then(|| WorkflowDigest(text.to_string()))
    }

    /// The name of these bytes.
    pub fn of(flow_file: &[u8]) -> WorkflowDigest {
        WorkflowDigest(format!("sha256:{}", hex::encode(Sha256::digest(flow_file))))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One version. Never changed in place: other bytes have another name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorkflow {
    pub project: ProjectRef,
    pub digest: WorkflowDigest,
    pub name: String,
    /// The flow file's path in the repository.
    pub path: String,
}

/// The largest flow file a registration takes, which is flowd's own limit.
pub const MAX_FLOW_FILE: usize = 256 * 1024;

impl RegisteredWorkflow {
    /// The version these bytes would be registered as. It registers nothing, and it does not parse the flow:
    /// the flow language belongs to ctl.
    pub fn propose(
        project: ProjectRef,
        name: &str,
        path: &str,
        flow_file: &[u8],
    ) -> Result<RegisteredWorkflow, ForgeError> {
        let invalid = |why: &str| Err(ForgeError::failed("forge_invalid_workflow", why));
        if name.trim().is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
            return invalid("the name is empty, too long or not one line");
        }
        if path.len() > 1024 || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return invalid("the path is not a plain path inside the repository");
        }
        if flow_file.is_empty() || flow_file.len() > MAX_FLOW_FILE {
            return invalid("the flow file is empty or over 256 KiB");
        }
        Ok(RegisteredWorkflow {
            project,
            digest: WorkflowDigest::of(flow_file),
            name: name.to_string(),
            path: path.to_string(),
        })
    }
}

/// One version as flowd holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldWorkflow {
    pub workflow: RegisteredWorkflow,
    pub step_ids: Vec<String>,
    pub registered_at: u64,
    /// Whether the call that answered this made the version. False when it was there before.
    pub created: bool,
}

/// A project's versions, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowList {
    pub workflows: Vec<HeldWorkflow>,
    /// True when flowd left older versions out.
    pub more: bool,
}

/// What a run of one version at one commit must pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkflow {
    pub version: WorkflowDigest,
    pub commit_oid: String,
    pub manifest: ManifestDigest,
    pub required_step_ids: Vec<String>,
    pub policy_version: String,
}

/// A project's registered workflows.
pub trait WorkflowRegistry {
    /// Register one version. The caller must be an agent. `flow_file` is the text that `workflow.digest` names.
    fn register(
        &self,
        by: &Command,
        workflow: &RegisteredWorkflow,
        flow_file: &str,
    ) -> Result<HeldWorkflow, ForgeError>;
    fn list(&self, project: &ProjectRef) -> Result<WorkflowList, ForgeError>;
    fn read(
        &self,
        project: &ProjectRef,
        digest: &WorkflowDigest,
    ) -> Result<HeldWorkflow, ForgeError>;
    /// What a run of `version` at `commit_oid` must pin. Nothing runs.
    fn resolve(
        &self,
        project: &ProjectRef,
        version: &WorkflowDigest,
        commit_oid: &str,
    ) -> Result<ResolvedWorkflow, ForgeError>;
}

/// The refusal every unbuilt workflow call gives.
pub(super) fn unbuilt() -> ForgeError {
    Unsupported::new(
        "forge_workflow_registration_unbuilt",
        Component::Ctl,
        "flowd-workflow-registration-by-call",
    )
    .into()
}
