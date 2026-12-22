//! A project registers a workflow, and Platform runs it as a job (forge plan §4.2).

use sha2::{Digest, Sha256};

use super::members::Command;
use super::{Component, ForgeError, ProjectRef, Unsupported};

// Plan: platform-forge-workflow-registry (forge plan §4.2; decision 5; §4.10 Workflows)
// Intent: an agent registers a workflow through the API. Platform stores it as an immutable version named by its
//         digest, and lists and reads those versions.
// Approach: the version's name is the SHA-256 of the flow file's bytes, the same digest flowd's policy pins for a
//           gate flow file. A registration would be stored once and handed to flowd as
//           `forge_flowd_protocol::forge_host::WorkflowRegistration`, a wire shape Platform keeps its own copy of
//           because it links no ctl crate. This digest is not the `workflow_digest` of `POST /v1/ci/runs`: that
//           one names a flowd manifest, which holds the commit, so it changes with every commit
//           (`ci::ManifestDigest`).
// Status: `RegisteredWorkflow::propose` is implemented in the isolated library, untested, not wired. Every
//         `WorkflowRegistry` call refuses. flowd's policy file, edited by an operator, is still the only pin.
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

/// The largest flow file a registration takes.
pub const MAX_FLOW_FILE: usize = 1024 * 1024;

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
            return invalid("the flow file is empty or over 1 MiB");
        }
        Ok(RegisteredWorkflow {
            project,
            digest: WorkflowDigest::of(flow_file),
            name: name.to_string(),
            path: path.to_string(),
        })
    }
}

/// A project's registered workflows.
pub trait WorkflowRegistry {
    /// Register one version. The caller must be an agent.
    fn register(
        &self,
        by: &Command,
        workflow: &RegisteredWorkflow,
    ) -> Result<RegisteredWorkflow, ForgeError>;
    fn list(&self, project: &ProjectRef) -> Result<Vec<RegisteredWorkflow>, ForgeError>;
    fn read(
        &self,
        project: &ProjectRef,
        digest: &WorkflowDigest,
    ) -> Result<RegisteredWorkflow, ForgeError>;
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
