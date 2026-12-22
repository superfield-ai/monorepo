//! Plan section 4.3: who files a run, how runs are listed, and what counts as green.

use uuid::Uuid;

use super::code::CommitRow;
use super::members::SystemActor;
use super::workflows::WorkflowDigest;
use super::{Component, ProjectRef, RepoRef, Unsupported};

// Plan: docs/prototypes/forge-prototype-plan.md §4.3 "What starts a run" and "Gap: a run with no agent
//       behind it"; decision 2; §4.10 CI
// Intent: two callers file a run: an agent, for a commit, and the queue, for a candidate. A push alone starts
//         nothing.
// Approach: a run is the `ci` service request `requests.rs` already admits (`POST /v1/ci/runs`), with one
//           more kind of requester. The agent path exists in the executable. The queue path needs the
//           system actor and its billing rule (`members::require_queue_run_billing`).
// Status: proposed scaffold; not yet implemented. Nothing implements `CiRuns` but `flow::Unbuilt`. This
//         library does not link `requests.rs`, so even the agent path is refused here.
/// Who filed a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunCaller {
    Agent { agent_id: Uuid },
    Queue { actor: SystemActor },
}

/// A run to file: one commit and one registered workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequest {
    pub project: ProjectRef,
    pub repo: RepoRef,
    /// The full object id of the commit under test.
    pub commit_oid: String,
    pub workflow: WorkflowDigest,
    pub caller: RunCaller,
}

/// A filed run: the service request's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunRef {
    pub request_id: Uuid,
}

// Plan: docs/prototypes/forge-prototype-plan.md §4.3 "Adds" (an API and a page that list runs and their
//       results); `platform/docs/ui-scheme.md` proposes `GET /v1/ci/runs`
// Intent: list a project's runs with what a reader needs and no logs.
// Approach: a row copies what `GET /v1/requests/<id>` already shows for a CI request (`ci_runs.rs`, rule 7).
// Status: proposed scaffold; not yet implemented. A row is a copy for display. It is never proof of green:
//         only `ProtectedGreen` is, and nothing can build one here.
/// What a run's row says about its result. A display copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunView {
    Queued,
    Running,
    Failed { summary: String },
    Canceled,
    Unknown,
    /// The request succeeded and a protected receipt is stored for it. The digest is the receipt's.
    GreenByReceipt { receipt_digest: String },
}

/// One row of the runs list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub run: RunRef,
    pub commit: CommitRow,
    pub workflow: WorkflowDigest,
    pub view: RunView,
}

// Plan: docs/prototypes/forge-prototype-plan.md decision 2 (protected install only); §4.5 step 8 of §4.9;
//       PRD P5; flowd-protected-install-on-hosted-platform
// Intent: the queue lands a candidate only on a green that a protected flowd receipt backs, bound to that
//         exact commit and workflow.
// Approach: the only producer would be the executable's verifier (`ci_runs.rs`, "Green needs a receipt"),
//           handing out this token for a request whose receipt it stored. The token is then the one input
//           `queue::MergeEngine::land` and `code::trunk_rule` accept.
// Status: proposed scaffold; not yet implemented. The type has no value on purpose, so no code in this
//         library can claim a green, and every path that needs one is unreachable until the verifier is the
//         producer. No protected flowd is installed on any host yet.
/// Proof that a run is green by a protected receipt. It has no value in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedGreen {}

/// Files, lists and proves runs.
pub trait CiRuns {
    fn file(&self, request: &RunRequest) -> Result<RunRef, Unsupported>;
    fn list(&self, project: &ProjectRef) -> Result<Vec<RunRow>, Unsupported>;
    /// The proof that `run` is green for exactly `commit_oid`. Any doubt is a refusal.
    fn protected_green(&self, run: &RunRef, commit_oid: &str)
        -> Result<ProtectedGreen, Unsupported>;
}

/// The refusal every unbuilt CI call gives.
pub(super) fn unbuilt() -> Unsupported {
    Unsupported::new(
        "forge_ci_seam_unbuilt",
        Component::Platform,
        "§4.3: runs filed and listed through the forge, green only by a protected receipt",
    )
}
