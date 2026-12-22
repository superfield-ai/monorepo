//! Plan section 4.5: the merge queue, with Sharp as the engine that composes a candidate.

use std::path::PathBuf;

use sharp::forge as sharp_forge;

use super::ci::ProtectedGreen;
use super::members::Member;
use super::tickets::WriteSet;
use super::{Component, ProjectRef, RepoRef, Unsupported};

// Plan: docs/prototypes/forge-prototype-plan.md §4.5 "Adds" and "Division"; §4.10 Queue; §5 ctl row 3;
//       working default 2
// Intent: an agent asks the queue to take its ticket. The queue is serial first: trunk plus the tickets
//         ahead plus this one.
// Approach: forgectl owns the queue (owner decision, 13 October 2026), so `MergeQueue` is a seam over the
//           hosted plan store's queue calls (`forge_core::hosted_plan::HostedPlanCall::QueueEnter` and its
//           siblings). Platform keeps the order it is told and composes nothing itself.
// Status: proposed scaffold; not yet implemented. Nothing implements `MergeQueue` but `flow::Unbuilt`.
//         `QueuePolicy` has one value because batching arrives after the serial queue.
/// A project's queue policy. Serial only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuePolicy {
    Serial,
}

/// One ticket waiting in the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub ticket: String,
    pub branch: String,
    /// The full object id the ticket entered with. A later push is a new entry.
    pub head_oid: String,
}

/// A conflict Sharp could not settle: a named question for one ticket's agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub ticket: String,
    /// Sharp's term id.
    pub term: String,
    pub path: String,
}

/// The queue of one project.
pub trait MergeQueue {
    /// Enter the queue. The caller must be an agent.
    fn enter(
        &self,
        by: &Member,
        project: &ProjectRef,
        entry: &QueueEntry,
    ) -> Result<usize, Unsupported>;
    fn leave(&self, by: &Member, project: &ProjectRef, ticket: &str) -> Result<(), Unsupported>;
    /// The queue in order, head first.
    fn order(&self, project: &ProjectRef) -> Result<Vec<QueueEntry>, Unsupported>;
    /// Take a ticket out of the line until its agent answers. The tickets behind it continue.
    fn park(&self, project: &ProjectRef, question: &Question) -> Result<(), Unsupported>;
    /// Answer a question. The caller must be an agent.
    fn answer(
        &self,
        by: &Member,
        project: &ProjectRef,
        question: &Question,
        resolution_blob_oid: &str,
    ) -> Result<(), Unsupported>;
}

// Plan: docs/prototypes/forge-prototype-plan.md §4.5 "Gap: composing"; §4.0; decisions 8 and 9; §5 Sharp rows
//       1 to 4
// Intent: Sharp computes write sets, composes the pre-merge branch, turns each conflict it cannot settle
//         into a question, and lands a green candidate by compare-and-swap.
// Approach: Platform owns this trait, so the forge does not depend on which Sharp verbs are in a build.
//           `SharpEngine` is the Sharp-backed implementation. It calls `sharp::forge`, which is in Sharp's
//           default build. The verbs themselves sit behind Sharp's `non-selection-verbs` feature, which this
//           pass does not enable.
// Status: proposed scaffold; not yet implemented. Every `SharpEngine` method refuses, and names the blocker
//         Sharp names: `sharp-land-gate-policy-from-trunk-and-no-build-scripts` must land before a consumer
//         turns the verbs on. `land` also needs a `ProtectedGreen`, which has no value.
/// One member of a candidate, in queue order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateMember {
    pub ticket: String,
    pub branch: String,
    pub head_oid: String,
}

/// A composed candidate: trunk plus the members that merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub trunk_oid: String,
    /// The commit to test. `None` when no member merged.
    pub candidate_oid: Option<String>,
    pub merged: Vec<String>,
    pub questions: Vec<Question>,
    /// Tickets whose branch moved since they entered. They re-enter with the new head.
    pub moved: Vec<String>,
    /// Whether Sharp's compile gate ran on the candidate. It proves compilation and nothing about behavior.
    pub gated: bool,
}

/// Trunk after a landing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    pub trunk_oid: String,
    pub tickets: Vec<String>,
}

/// The merge engine, as Platform needs it.
pub trait MergeEngine {
    /// The paths `head_oid` changes against `base_oid`.
    fn write_set(
        &self,
        repo: &RepoRef,
        base_oid: &str,
        head_oid: &str,
    ) -> Result<WriteSet, Unsupported>;
    fn compose(
        &self,
        repo: &RepoRef,
        trunk_oid: &str,
        members: &[CandidateMember],
    ) -> Result<Candidate, Unsupported>;
    /// Move trunk from `candidate.trunk_oid` to the candidate, or change nothing.
    fn land(
        &self,
        repo: &RepoRef,
        candidate: &Candidate,
        green: ProtectedGreen,
    ) -> Result<Landed, Unsupported>;
}

/// The Sharp-backed engine. It refuses every call today.
#[derive(Debug, Clone)]
pub struct SharpEngine {
    /// The worker's `repos` directory: `<data_dir>/repos/<tenant>/<name>.git`.
    pub repos_root: PathBuf,
}

fn from_sharp(requirement: &'static str, e: sharp_forge::ForgeUnsupported) -> Unsupported {
    Unsupported::new("forge_sharp_engine_unsupported", Component::Sharp, requirement).because(e)
}

impl SharpEngine {
    fn repo_path(&self, repo: &RepoRef) -> PathBuf {
        self.repos_root
            .join(repo.tenant.to_string())
            .join(format!("{}.git", repo.name))
    }
}

impl MergeEngine for SharpEngine {
    fn write_set(
        &self,
        _repo: &RepoRef,
        _base_oid: &str,
        _head_oid: &str,
    ) -> Result<WriteSet, Unsupported> {
        const ROW: &str = "§5 Sharp: every verb in a build a library consumer can call";
        sharp_forge::verb_in_this_build("diff").map_err(|e| from_sharp(ROW, e))?;
        // With the verb in the build, this is `sharp::changeset::changed_paths`. This pass does not call it.
        Err(Unsupported::new(
            "forge_write_set_unwired",
            Component::Platform,
            "§4.9 step 3: Platform computes the write set",
        ))
    }

    fn compose(
        &self,
        repo: &RepoRef,
        trunk_oid: &str,
        members: &[CandidateMember],
    ) -> Result<Candidate, Unsupported> {
        const ROW: &str = "§5 Sharp: compose a queue candidate from several branches";
        sharp_forge::require_plain_push_merge().map_err(|e| {
            from_sharp(
                "§5 Sharp: every merge verb on a bare repository fed by plain Git pushes",
                e,
            )
        })?;
        let request = sharp_forge::CandidateRequest {
            repo: self.repo_path(repo),
            trunk_ref: "refs/heads/main".to_string(),
            trunk_oid: trunk_oid.to_string(),
            members: members
                .iter()
                .map(|m| sharp_forge::CandidateMember {
                    ticket: m.ticket.clone(),
                    branch_ref: format!("refs/heads/{}", m.branch),
                    head_oid: m.head_oid.clone(),
                })
                .collect(),
        };
        let report = sharp_forge::compose_candidate(&request).map_err(|e| from_sharp(ROW, e))?;
        let mut candidate = Candidate {
            trunk_oid: report.trunk_oid,
            candidate_oid: report.candidate_oid,
            merged: Vec::new(),
            questions: Vec::new(),
            moved: Vec::new(),
            gated: report.gated,
        };
        for (ticket, outcome) in report.members {
            match outcome {
                sharp_forge::MemberOutcome::Merged => candidate.merged.push(ticket),
                sharp_forge::MemberOutcome::Question { terms } => {
                    candidate
                        .questions
                        .extend(terms.into_iter().map(|t| Question {
                            ticket: ticket.clone(),
                            term: t.term,
                            path: t.path,
                        }))
                }
                sharp_forge::MemberOutcome::Moved { .. } => candidate.moved.push(ticket),
            }
        }
        Ok(candidate)
    }

    fn land(
        &self,
        _repo: &RepoRef,
        _candidate: &Candidate,
        green: ProtectedGreen,
    ) -> Result<Landed, Unsupported> {
        // No value of `ProtectedGreen` exists, so this body can never run. With one, it is Sharp's `land`:
        // a compare-and-swap of trunk from `candidate.trunk_oid`.
        match green {}
    }
}

/// Set a project's queue policy. Always refused: the serial queue is the only policy.
pub fn set_policy(_by: &Member, _project: &ProjectRef, _policy: QueuePolicy) -> Result<(), Unsupported> {
    Err(unbuilt())
}

/// The refusal every unbuilt queue call gives.
pub(super) fn unbuilt() -> Unsupported {
    Unsupported::new(
        "forge_queue_unbuilt",
        Component::Ctl,
        "§5 ctl: a serial queue first, then the failed-batch split wired",
    )
}
