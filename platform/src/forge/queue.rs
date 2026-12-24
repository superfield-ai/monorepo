//! The merge queue, with Sharp as the engine that composes a candidate (forge plan §4.5).

use serde::Deserialize;
use sharp::cargo_check::SandboxedCheck;
use sharp::forge as sharp_forge;
use uuid::Uuid;

use super::ci::ProtectedGreen;
use super::code::{self, Trunk};
use super::members::{Command, QueueFiling};
use super::tickets::WriteSet;
use super::{Component, ForgeError, ProjectRef, RepoRef, ReposRoot, Unsupported};

// Plan: platform-forge-serial-queue (forge plan §4.5, §4.10 Queue; working default 2)
// Intent: an agent asks the queue to take its ticket. The queue is serial first: trunk plus the tickets ahead
//         plus this one.
// Approach: forgectl owns the queue (owner decision, 13 October 2026), so `MergeQueue` is a seam over the hosted
//           plan's queue calls (`plan_client`). Platform keeps the order it is told and computes with it.
//           ctl also composes the candidate and lands it, on a pass that it reads from flowd itself: from the run ledger,
//           or from the protected attempt whose id Platform names (`one_run`). Platform lands nothing without a
//           protected receipt either (decision 2), so `admit` takes a `ProtectedGreen` too.
// Status: implemented, compile only, untested. `src/forge_worker.rs` serves `enter`, `leave`, `line`, `answer`,
//         `question`, `candidate` and the policy when the forge is on. No route parks or composes: those are the
//         queue's own steps. `src/forge_queue.rs` composes the head for a project with `runs_queue`, and ctl parks. `queue.land` calls `admit` with a `ProtectedGreen`. No
//         protected flowd exists on any host, so it is refused in practice.
//         `QueuePolicy` has one value because batching arrives after the serial queue.
/// A project's queue policy. Serial only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuePolicy {
    Serial {
        /// The most flowd runs a split of a failed candidate spends. `None` until the project sets it.
        split_budget: Option<u32>,
    },
}

/// The candidate ctl's queue holds for one ticket.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QueuedCandidate {
    /// The name ctl runs it under.
    pub name: String,
    pub trunk_oid: String,
    pub candidate_oid: String,
    /// The tickets in it, in order.
    pub tickets: Vec<String>,
    /// `green`, `red` or `untested`, as ctl last recorded it. A display copy: it proves nothing here.
    pub verdict: String,
    pub landed: bool,
    /// What merged the tickets, as ctl recorded it: `plain-git` or `sharp`. Empty when the plan service did not say.
    #[serde(default)]
    pub composer: String,
    /// False when the candidate has not landed and can no longer land: a ticket of it left the line or entered again
    /// at another commit. True when the plan service did not say.
    #[serde(default = "yes")]
    pub current: bool,
}

/// What a composition did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composed {
    pub candidate: Option<QueuedCandidate>,
    /// Tickets that left the line with a question.
    pub parked: Vec<String>,
    /// Tickets whose branch moved. Their agents enter them again.
    pub moved: Vec<String>,
}

/// One ticket waiting in the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub ticket: String,
    pub branch: String,
    /// The full object id the ticket entered with. A later push is a new entry.
    pub head_oid: String,
    /// The agent that entered the ticket. `None` when the queue did not record one.
    pub entered_by: Option<Uuid>,
    /// The ticket this one depends on, when that one is neither merged nor ahead of it, such as a parked one. This entry
    /// has no candidate until then, and the entries behind it do not wait for it.
    pub waits_for: Option<String>,
}

/// The entries a candidate for `ticket` holds: every ticket ahead of it, then it. `None` when it is not in line.
pub fn line_through<'a>(line: &'a [QueueEntry], ticket: &str) -> Option<&'a [QueueEntry]> {
    let at = line.iter().position(|e| e.ticket == ticket)?;
    Some(&line[..=at])
}

/// Who a run of this entry's candidate names. An entry with no recorded agent is refused, because every usage row
/// names an agent.
pub fn filing_for(tenant: Uuid, entry: &QueueEntry) -> Result<QueueFiling, ForgeError> {
    let entered_by = entry.entered_by.ok_or_else(|| {
        ForgeError::failed(
            "forge_queue_entry_names_no_agent",
            format!("ticket {} records no entering agent", entry.ticket),
        )
    })?;
    Ok(QueueFiling { tenant, entered_by })
}

// Plan: platform-forge-questions (forge plan §4.5 "Adds", §4.9 step 7)
// Intent: a conflict Sharp cannot settle is a named question. The ticket's agent answers it by API, and the
//         tickets behind it continue.
// Approach: a question is Sharp's open term under the ticket's name. The queue parks the ticket with it. The
//           answer is a blob the agent pushed, kept by term so the next ticket that meets the same term does not
//           ask again (`sharp-forge-server-resolutions`).
//           `SharpEngine::answer` keeps an answer in Sharp's own memo for the engine in this process.
// Status: `CandidateForecast::possible_questions` is implemented, untested, not wired. It lists text conflicts, which
//         Sharp's ladder may still settle. `answer` and `question` have routes (`src/forge_worker.rs`), compile only,
//         untested. Nothing calls `park`, so a question exists only when ctl's own compose step parked a ticket.
/// A conflict that needs an answer from one ticket's agent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Question {
    pub ticket: String,
    /// Sharp's term id.
    pub term: String,
    pub path: String,
    /// The whole term, when Platform's own engine found it. Sharp takes an answer only for one. ctl's reply names the
    /// term and its path alone, so a question read from the plan service has none.
    #[serde(skip)]
    pub open: Option<sharp_forge::OpenTerm>,
}

/// A run that took its ticket out of the line, as ctl keeps it. A display copy.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FailedRun {
    pub candidate_oid: String,
    pub trunk_oid: String,
    /// flowd's id of the run or the attempt.
    pub run_id: String,
    pub detail: String,
}

/// The queue of one project. Every command takes a `Command`, so a browser can make none.
pub trait MergeQueue {
    /// Enter the queue at one commit. Returns the position, head first, from 1.
    fn enter(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        head_oid: &str,
    ) -> Result<usize, ForgeError>;
    fn leave(&self, by: &Command, project: &ProjectRef, ticket: &str) -> Result<(), ForgeError>;
    /// The queue in order, head first.
    fn line(&self, project: &ProjectRef) -> Result<Vec<QueueEntry>, ForgeError>;
    /// Take a ticket out of the line until its agent answers. The tickets behind it continue.
    fn park(&self, project: &ProjectRef, question: &Question) -> Result<(), ForgeError>;
    fn answer(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        term: &str,
        resolution_blob_oid: &str,
    ) -> Result<(), ForgeError>;
    /// The open question of a parked ticket.
    fn question(&self, project: &ProjectRef, ticket: &str) -> Result<Option<Question>, ForgeError>;
    /// Compose trunk, the tickets ahead of `ticket`, then it. The queue asks, and no agent does.
    fn compose(&self, project: &ProjectRef, ticket: &str) -> Result<Composed, ForgeError>;
    fn candidate(
        &self,
        project: &ProjectRef,
        ticket: &str,
    ) -> Result<Option<QueuedCandidate>, ForgeError>;
    /// Land exactly `candidate_oid`, by compare-and-swap. It takes two proofs: a protected receipt here, and a pass
    /// for this commit that ctl reads from flowd for itself. Both may stand on one run (`one_run` in the configuration).
    fn admit(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        candidate_oid: &str,
        green: &ProtectedGreen,
    ) -> Result<Landed, ForgeError>;
    /// Ask whether ctl landed exactly `candidate_oid` before, on a pass of flowd's. It moves nothing.
    fn confirm_landing(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        candidate_oid: &str,
        green: &ProtectedGreen,
    ) -> Result<Landed, ForgeError>;
    /// Take a ticket out of the line because the run of its candidate failed. ctl asks flowd whether it did.
    /// `execution_id` is flowd's attempt, when Platform holds its id. The queue asks, and no agent does.
    fn park_failed_run(
        &self,
        project: &ProjectRef,
        ticket: &str,
        candidate_oid: &str,
        execution_id: Option<&str>,
    ) -> Result<(), ForgeError>;
    /// The failed run that took a ticket out of the line.
    fn failed_run(
        &self,
        project: &ProjectRef,
        ticket: &str,
    ) -> Result<Option<FailedRun>, ForgeError>;
    fn policy(&self, project: &ProjectRef) -> Result<QueuePolicy, ForgeError>;
    /// Set the project's policy. The first split budget needs `lock_out_older_forgectl`: a `forgectl` too old to
    /// know the setting then refuses to save the plan.
    fn set_policy(
        &self,
        by: &Command,
        project: &ProjectRef,
        policy: QueuePolicy,
        lock_out_older_forgectl: bool,
    ) -> Result<QueuePolicy, ForgeError>;
}

// Plan: platform-forge-serial-queue (forge plan §4.5 "Gap: composing", §4.0; decisions 8 and 9); it waits on
//       sharp-forge-verbs-for-library-consumers, sharp-forge-plain-push-merge and sharp-forge-compose-candidate
// Intent: Sharp computes write sets, composes the pre-merge branch, turns each conflict it cannot settle into a
//         question, and lands a green candidate by compare-and-swap.
// Approach: Platform owns this trait, so the forge does not depend on which Sharp verbs are in a build.
//           `SharpEngine` is the Sharp-backed implementation, over `sharp::forge` in Sharp's default build.
// Status: `write_set` is implemented and served (`src/forge_worker.rs`), compile only, untested. `forecast` is
//         implemented and not wired. Both read a bare repository and write nothing. `compose` calls Sharp's gate in the sandbox and refuses
//         a repository without the push guard. Call it from a blocking thread. `land` is implemented and served
//         behind `queue.land`: it moves trunk by compare-and-swap to the one commit its `ProtectedGreen` names.
//         `answer` is implemented and has no caller yet: the served route answers through ctl, whose queue composes.
/// A text-only forecast of a candidate. It is not a candidate: nothing was compiled, and no commit exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateForecast {
    pub trunk_oid: String,
    pub merges_by_text: Vec<String>,
    pub possible_questions: Vec<Question>,
    /// Tickets whose branch moved since they entered. They re-enter with the new head.
    pub moved: Vec<String>,
    /// Tickets that share no commit with trunk.
    pub unrelated: Vec<String>,
}

/// A composed candidate: trunk plus the members that merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub trunk_oid: String,
    /// The commit to test. `None` when no member merged.
    pub candidate_oid: Option<String>,
    pub merged: Vec<String>,
    pub questions: Vec<Question>,
    pub moved: Vec<String>,
    /// Tickets that share no commit with trunk.
    pub unrelated: Vec<String>,
    /// Whether Sharp's compile gate ran on the candidate. It proves compilation and nothing about behavior.
    pub gated: bool,
}

/// Trunk after a landing.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Landed {
    pub trunk_oid: String,
    pub tickets: Vec<String>,
}

/// The merge engine, as Platform needs it.
pub trait MergeEngine {
    /// The paths `head_oid` changes since it left `base_oid`.
    fn write_set(
        &self,
        repo: &RepoRef,
        base_oid: &str,
        head_oid: &str,
    ) -> Result<WriteSet, ForgeError>;
    /// Forecast a candidate by text alone, for a reader. Nothing is written.
    fn forecast(
        &self,
        repo: &RepoRef,
        trunk: &Trunk,
        members: &[QueueEntry],
    ) -> Result<CandidateForecast, ForgeError>;
    fn compose(
        &self,
        repo: &RepoRef,
        trunk: &Trunk,
        members: &[QueueEntry],
    ) -> Result<Candidate, ForgeError>;
    /// Keep the whole resolved file as the answer to `question`, for every later candidate of this repository that
    /// meets the same conflict. Returns the id of the blob it stands for. It moves no branch.
    fn answer(
        &self,
        by: &Command,
        repo: &RepoRef,
        question: &Question,
        content: &[u8],
    ) -> Result<String, ForgeError>;
    /// Move trunk from `candidate.trunk_oid` to the candidate, or change nothing.
    fn land(
        &self,
        repo: &RepoRef,
        candidate: &Candidate,
        green: &ProtectedGreen,
    ) -> Result<Landed, ForgeError>;
}

/// The Sharp-backed engine.
#[derive(Debug, Clone)]
pub struct SharpEngine {
    pub repos: ReposRoot,
}

fn refused(waits_on: &'static str, e: sharp_forge::ForgeUnsupported) -> ForgeError {
    Unsupported::new("forge_sharp_engine_unsupported", Component::Sharp, waits_on)
        .because(e)
        .into()
}

/// A refusal Sharp names stays a refusal. Anything else is a failure.
fn sharp_error(waits_on: &'static str, e: sharp_forge::ForgeError) -> ForgeError {
    match e {
        sharp_forge::ForgeError::Unsupported(u) => refused(waits_on, u),
        e => failed(e),
    }
}

fn failed(e: sharp_forge::ForgeError) -> ForgeError {
    ForgeError::failed("forge_sharp_read_failed", e)
}

impl SharpEngine {
    /// Close a repository to pushes of Sharp's own refs, so the engine may trust them. A repository that held such a ref
    /// before is refused by name: nobody can say who wrote it.
    pub fn prepare(&self, repo: &RepoRef) -> Result<(), ForgeError> {
        sharp_forge::prepare_plain_push(&self.repos.dir(repo)?).map_err(|e| match e {
            sharp_forge::ForgeError::Unsupported(u) => Unsupported::new(
                "forge_repository_not_closed_to_sharp_refs",
                Component::Sharp,
                "an operator who checks and removes the refs named here",
            )
            .because(u)
            .into(),
            e => failed(e),
        })
    }

    /// Refuse a landing that could not move trunk, before anything else is told of it: the repository must hold the
    /// candidate, and trunk must be where the candidate began or at the candidate already.
    pub fn require_landable(
        &self,
        repo: &RepoRef,
        trunk: &Trunk,
        from_oid: &str,
        candidate_oid: &str,
    ) -> Result<(), ForgeError> {
        if trunk.oid != from_oid && trunk.oid != candidate_oid {
            return Err(ForgeError::failed(
                "forge_trunk_moved",
                "trunk is not where the candidate began, so compose the candidate again",
            ));
        }
        code::require_descends(&self.repos.dir(repo)?, from_oid, candidate_oid)
    }

    fn request(
        &self,
        repo: &RepoRef,
        trunk: &Trunk,
        members: &[QueueEntry],
    ) -> Result<sharp_forge::CandidateRequest, ForgeError> {
        Ok(sharp_forge::CandidateRequest {
            repo: self.repos.dir(repo)?,
            trunk_ref: trunk.ref_name.clone(),
            trunk_oid: trunk.oid.clone(),
            members: members
                .iter()
                .map(|m| sharp_forge::CandidateMember {
                    ticket: m.ticket.clone(),
                    branch_ref: format!("refs/heads/{}", m.branch),
                    head_oid: m.head_oid.clone(),
                })
                .collect(),
        })
    }
}

fn questions(
    ticket: &str,
    terms: Vec<sharp_forge::OpenTerm>,
) -> impl Iterator<Item = Question> + '_ {
    terms.into_iter().map(move |t| Question {
        ticket: ticket.to_string(),
        term: t.term.clone(),
        path: t.path.clone(),
        open: Some(t),
    })
}

impl MergeEngine for SharpEngine {
    fn write_set(
        &self,
        repo: &RepoRef,
        base_oid: &str,
        head_oid: &str,
    ) -> Result<WriteSet, ForgeError> {
        let paths =
            sharp_forge::write_set(&self.repos.dir(repo)?, base_oid, head_oid).map_err(failed)?;
        Ok(WriteSet {
            paths: paths.into_iter().collect(),
        })
    }

    fn forecast(
        &self,
        repo: &RepoRef,
        trunk: &Trunk,
        members: &[QueueEntry],
    ) -> Result<CandidateForecast, ForgeError> {
        let preview =
            sharp_forge::preview_candidate(&self.request(repo, trunk, members)?).map_err(failed)?;
        let mut out = CandidateForecast {
            trunk_oid: preview.trunk_oid,
            merges_by_text: Vec::new(),
            possible_questions: Vec::new(),
            moved: Vec::new(),
            unrelated: Vec::new(),
        };
        for (ticket, outcome) in preview.members {
            match outcome {
                sharp_forge::PreviewOutcome::MergesByText => out.merges_by_text.push(ticket),
                sharp_forge::PreviewOutcome::TextConflicts { terms } => {
                    out.possible_questions.extend(questions(&ticket, terms))
                }
                sharp_forge::PreviewOutcome::Moved { .. } => out.moved.push(ticket),
                sharp_forge::PreviewOutcome::NoCommonAncestor => out.unrelated.push(ticket),
            }
        }
        Ok(out)
    }

    fn compose(
        &self,
        repo: &RepoRef,
        trunk: &Trunk,
        members: &[QueueEntry],
    ) -> Result<Candidate, ForgeError> {
        let request = self.request(repo, trunk, members)?;
        sharp_forge::require_plain_push_merge(&request.repo)
            .map_err(|e| sharp_error("sharp-forge-plain-push-merge", e))?;
        let report = sharp_forge::compose_candidate(&request, &SandboxedCheck::from_env())
            .map_err(|e| sharp_error("sharp-forge-compose-candidate", e))?;
        let mut candidate = Candidate {
            trunk_oid: report.trunk_oid,
            candidate_oid: report.candidate_oid,
            merged: Vec::new(),
            questions: Vec::new(),
            moved: Vec::new(),
            unrelated: Vec::new(),
            gated: report.gated,
        };
        for (ticket, outcome) in report.members {
            match outcome {
                sharp_forge::MemberOutcome::Merged => candidate.merged.push(ticket),
                sharp_forge::MemberOutcome::Question { terms } => {
                    candidate.questions.extend(questions(&ticket, terms))
                }
                sharp_forge::MemberOutcome::Moved { .. } => candidate.moved.push(ticket),
                sharp_forge::MemberOutcome::NoCommonAncestor => candidate.unrelated.push(ticket),
            }
        }
        Ok(candidate)
    }

    fn answer(
        &self,
        by: &Command,
        repo: &RepoRef,
        question: &Question,
        content: &[u8],
    ) -> Result<String, ForgeError> {
        let Some(term) = question.open.clone().filter(|t| t.term == question.term) else {
            return Err(ForgeError::failed(
                "forge_question_lacks_its_term",
                "the question names a conflict and not its three sides, so Sharp cannot keep an answer to it",
            ));
        };
        let answer = sharp_forge::Answer {
            term,
            content: content.to_vec(),
            answered_by: format!("agent:{}", by.agent_id()),
        };
        sharp_forge::answer(&self.repos.dir(repo)?, &answer)
            .map_err(|e| sharp_error("sharp-forge-server-resolutions", e))
    }

    fn land(
        &self,
        repo: &RepoRef,
        candidate: &Candidate,
        green: &ProtectedGreen,
    ) -> Result<Landed, ForgeError> {
        let Some(oid) = &candidate.candidate_oid else {
            return Err(ForgeError::failed(
                "forge_landing_refused",
                "the candidate has no commit",
            ));
        };
        code::land_on_trunk(&self.repos.dir(repo)?, &candidate.trunk_oid, oid, green)?;
        Ok(Landed {
            trunk_oid: oid.clone(),
            tickets: candidate.merged.clone(),
        })
    }
}

/// The refusal every unbuilt queue call gives.
pub(super) fn unbuilt() -> ForgeError {
    Unsupported::new(
        "forge_queue_unbuilt",
        Component::Ctl,
        "ctl-serial-queue-for-hosted-plan and ctl-shared-batch-and-queue-records",
    )
    .into()
}

fn yes() -> bool {
    true
}
