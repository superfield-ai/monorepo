//! Plan section 4.2: a project registers a workflow, and Platform runs it as a job.

use super::members::Member;
use super::{Component, ProjectRef, Unsupported};

// Plan: docs/prototypes/forge-prototype-plan.md §4.2 "Adds" and "Gap: registration"; decision 5; §4.10
//       Workflows; §5 ctl row 4
// Intent: an agent registers a workflow through the API. Platform stores it as an immutable version named by
//         its digest, and lists and reads those versions.
// Approach: the digest is the same `sha256:` digest `POST /v1/ci/runs` already pins (`ci_runs.rs`). A
//           registration is refused for a browser, stored once, and handed to flowd as
//           `forge_flowd_protocol::forge_host::WorkflowRegistration`, a wire shape Platform would keep its own
//           copy of because it links no ctl crate.
// Status: proposed scaffold; not yet implemented. Nothing implements `WorkflowRegistry` but `flow::Unbuilt`.
//         flowd's policy file, edited by an operator, is still the only pin.
/// A workflow version's name: `sha256:` and 64 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkflowDigest(String);

impl WorkflowDigest {
    pub fn parse(text: &str) -> Option<WorkflowDigest> {
        let hex = text.strip_prefix("sha256:")?;
        (hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| WorkflowDigest(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One registered version. Never changed in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorkflow {
    pub project: ProjectRef,
    pub digest: WorkflowDigest,
    pub name: String,
    /// The flow file's path in the repository.
    pub path: String,
}

/// A project's registered workflows.
pub trait WorkflowRegistry {
    /// Register one version. The caller must be an agent (`members::require_agent`).
    fn register(
        &self,
        by: &Member,
        workflow: &RegisteredWorkflow,
    ) -> Result<RegisteredWorkflow, Unsupported>;
    fn list(&self, project: &ProjectRef) -> Result<Vec<RegisteredWorkflow>, Unsupported>;
    fn read(
        &self,
        project: &ProjectRef,
        digest: &WorkflowDigest,
    ) -> Result<RegisteredWorkflow, Unsupported>;
}

/// The refusal every unbuilt workflow call gives.
pub(super) fn unbuilt() -> Unsupported {
    Unsupported::new(
        "forge_workflow_registration_unbuilt",
        Component::Ctl,
        "§5 ctl: workflow registration by an authorized call, as an immutable version named by digest",
    )
}
