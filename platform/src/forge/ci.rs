//! Who files a run, how runs are listed, and what counts as green (forge plan §4.3).

use uuid::Uuid;

use super::code::CommitRow;
use super::members::QueueFiling;
use super::workflows::{is_sha256, WorkflowDigest};
use super::{Component, ForgeError, ProjectRef, RepoRef, Unsupported};

// Plan: platform-forge-serial-queue and platform-forge-queue-actor-and-billing (forge plan §4.3 "What starts a
//       run"; decision 2; §4.10 CI)
// Intent: two callers file a run: an agent, for a commit, and the queue, for a candidate. A push alone starts
//         nothing.
// Approach: a run is the `ci` service request `requests.rs` already admits (`POST /v1/ci/runs`), with one more kind
//           of requester. That route pins a `workflow_digest`, which is the digest of the flowd manifest. A
//           manifest holds its commit, so the pin is new for every commit and is not the registered version's
//           name. Something must resolve one from the other before the forge can file a run by workflow. The
//           `ManifestDigest` below keeps the two apart.
// Status: refuses. Nothing implements `CiRuns` but `flow::Unbuilt`. This library does not link `requests.rs`, so
//         even the agent path, which the executable serves, is refused here.
/// Who filed a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunCaller {
    Agent {
        agent_id: Uuid,
    },
    /// `system:forge-queue`, for a ticket one agent entered.
    Queue(QueueFiling),
}

/// The digest of the manifest flowd resolves for one commit under one workflow: what a run pins today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestDigest(String);

impl ManifestDigest {
    pub fn parse(text: &str) -> Option<ManifestDigest> {
        is_sha256(text).then(|| ManifestDigest(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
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

// Plan: platform-forge-ci-lists (forge plan §4.3 "Adds"; `platform/docs/ui-scheme.md` proposes `GET /v1/ci/runs`)
// Intent: list a project's workflows and runs with what a reader needs and no logs.
// Approach: a row copies what `GET /v1/requests/<id>` already shows for a CI request (`ci_runs.rs`, rule 7). The
//           rows live in the executable's `service_requests` table, which only the executable can query.
// Status: the list is implemented, compile only, untested. `src/forge_worker.rs` (`runs`) reads the rows from
//         `service_requests`, because only the executable can. `CiRuns::list` here still refuses. A row is a copy for
//         display. It is never proof of green: only `ProtectedGreen` is, and nothing can build one here.
/// What a run's row says about its result. A display copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunView {
    Queued,
    Running,
    Failed {
        summary: String,
    },
    Canceled,
    /// A cancel is asked for and not yet confirmed.
    Canceling,
    /// The result is not known. A success with no stored receipt is one of these, never a green.
    Unknown,
    /// The request succeeded and a protected receipt is stored for it. The digest is the receipt's.
    GreenByReceipt {
        receipt_digest: String,
    },
}

impl RunView {
    /// The word a page prints.
    pub fn as_str(&self) -> &'static str {
        match self {
            RunView::Queued => "queued",
            RunView::Running => "running",
            RunView::Failed { .. } => "failed",
            RunView::Canceled => "canceled",
            RunView::Canceling => "canceling",
            RunView::Unknown => "unknown",
            RunView::GreenByReceipt { .. } => "green",
        }
    }
}

/// One row of the runs list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub run: RunRef,
    pub commit: CommitRow,
    /// The digest admission pinned. `None` when the stored request holds none.
    pub manifest: Option<ManifestDigest>,
    pub view: RunView,
}

// Plan: platform-forge-serial-queue (forge plan §4.9 step 8; decision 2; PRD P5); it waits on
//       flowd-protected-install-on-hosted-platform
// Intent: the queue lands a candidate only on a green that a protected flowd receipt backs, bound to that exact
//         commit and workflow.
// Approach: the only producer would be the executable's verifier (`ci_runs.rs`, "Green needs a receipt"), handing
//           out this token for a request whose receipt it stored. The token is then the one input
//           `queue::MergeEngine::land` and `code::trunk_rule` accept.
// Status: unreachable. The type has no value on purpose, so no code in this library can claim a green, and every
//         path that needs one cannot run until the verifier is the producer. No protected flowd is installed on
//         any host yet. The executable is another crate and links this one, so a struct with a private field made
//         only by a verifier in this crate is a proof the executable cannot forge. The verifier (`ci_runs.rs`,
//         `verify`) is still in the executable and has to move here for that.
/// Proof that a run is green by a protected receipt. It has no value in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedGreen {}

/// Files, lists and proves runs.
pub trait CiRuns {
    /// The manifest digest a run of `workflow` on `commit_oid` must pin.
    fn manifest_digest(
        &self,
        repo: &RepoRef,
        commit_oid: &str,
        workflow: &WorkflowDigest,
    ) -> Result<ManifestDigest, ForgeError>;
    fn file(&self, request: &RunRequest) -> Result<RunRef, ForgeError>;
    fn list(&self, project: &ProjectRef) -> Result<Vec<RunRow>, ForgeError>;
    /// The proof that `run` is green for exactly `commit_oid`. Any doubt is a refusal.
    fn protected_green(&self, run: &RunRef, commit_oid: &str)
        -> Result<ProtectedGreen, ForgeError>;
}

/// The refusal of a run filed or listed through this library.
pub(super) fn unbuilt() -> ForgeError {
    Unsupported::new(
        "forge_ci_seam_unbuilt",
        Component::Platform,
        "platform-forge-ci-lists and platform-forge-serial-queue",
    )
    .into()
}

/// The refusal to name a manifest digest.
pub(super) fn no_manifest() -> ForgeError {
    Unsupported::new(
        "forge_manifest_digest_unresolved",
        Component::Ctl,
        "flowd-workflow-registration-by-call",
    )
    .because("a run pins a manifest digest, which holds the commit, and no call resolves one from a registered workflow")
    .into()
}

/// The refusal to prove a green.
pub(super) fn no_green() -> ForgeError {
    Unsupported::new(
        "forge_no_protected_green",
        Component::Ctl,
        "flowd-protected-install-on-hosted-platform",
    )
    .because("no protected flowd install exists, so no receipt can make a run green")
    .into()
}
