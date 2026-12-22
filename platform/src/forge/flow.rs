//! Plan section 4.9: the one flow, wired through every seam of this module.
//!
//! Throwaway synthesis. [`walk`] asks each seam in the order the plan gives and records what it answered. It
//! is not a request handler, and nothing in the Platform executable calls it. With the only implementations
//! this library holds ([`Unbuilt`] and [`super::queue::SharpEngine`]), every step is refused and the trace
//! says by whom. A walk can never end in a landing: step 8 needs a [`super::ci::ProtectedGreen`], which has
//! no value.

use uuid::Uuid;

use super::build_cache::{self, BuildStore, StoreStats};
use super::ci::{self, CiRuns, ProtectedGreen, RunCaller, RunRef, RunRequest, RunRow};
use super::ci_memory::{self, ChangeRange, Check, ReuseDecision};
use super::code::{self, BranchRow, CodeReader, CommitRow, RefMover};
use super::members::{self, BrowserRole, Member, SystemActor};
use super::pages;
use super::queue::{
    self, Candidate, CandidateMember, Landed, MergeEngine, MergeQueue, Question, QueueEntry,
};
use super::tickets::{self, OpenTicket, PlanStore, Ticket, TicketState, WriteSet};
use super::workflows::{self, RegisteredWorkflow, WorkflowDigest, WorkflowRegistry};
use super::{ProjectRef, RepoRef, Unsupported};
use melt_runtime::forge_jobs::ForgeJobRole;

// Plan: docs/prototypes/forge-prototype-plan.md §4.1 to §4.7 (every Platform-owned seam)
// Intent: one explicit unsupported implementation of every forge seam, so an unfinished seam fails closed
//         by name and never by a missing value.
// Approach: `Unbuilt` implements each trait by returning that seam's `unbuilt()` refusal. A feature replaces
//           one trait's implementation at a time and leaves the rest refusing.
// Status: explicit unsupported path. It is the only implementation of every trait but `MergeEngine`.
/// The implementation of every seam that is not built: it refuses every call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unbuilt;

/// One shared [`Unbuilt`].
pub static UNBUILT: Unbuilt = Unbuilt;

impl CodeReader for Unbuilt {
    fn branches(&self, _: &RepoRef) -> Result<Vec<BranchRow>, Unsupported> {
        Err(code::unbuilt())
    }
    fn commits(&self, _: &RepoRef, _: &str, _: usize) -> Result<Vec<CommitRow>, Unsupported> {
        Err(code::unbuilt())
    }
    fn head_oid(&self, _: &RepoRef, _: &str) -> Result<String, Unsupported> {
        Err(code::unbuilt())
    }
    fn trunk_oid(&self, _: &RepoRef) -> Result<String, Unsupported> {
        Err(code::unbuilt())
    }
}

impl WorkflowRegistry for Unbuilt {
    fn register(&self, by: &Member, _: &RegisteredWorkflow) -> Result<RegisteredWorkflow, Unsupported> {
        members::require_agent(by)?;
        Err(workflows::unbuilt())
    }
    fn list(&self, _: &ProjectRef) -> Result<Vec<RegisteredWorkflow>, Unsupported> {
        Err(workflows::unbuilt())
    }
    fn read(&self, _: &ProjectRef, _: &WorkflowDigest) -> Result<RegisteredWorkflow, Unsupported> {
        Err(workflows::unbuilt())
    }
}

impl CiRuns for Unbuilt {
    fn file(&self, request: &RunRequest) -> Result<RunRef, Unsupported> {
        if let RunCaller::Queue { actor } = request.caller {
            members::require_queue_run_billing(actor)?;
        }
        Err(ci::unbuilt())
    }
    fn list(&self, _: &ProjectRef) -> Result<Vec<RunRow>, Unsupported> {
        Err(ci::unbuilt())
    }
    fn protected_green(&self, _: &RunRef, _: &str) -> Result<ProtectedGreen, Unsupported> {
        Err(ci::unbuilt().because("no protected flowd install exists, so no receipt can make a run green"))
    }
}

impl PlanStore for Unbuilt {
    fn open(&self, by: &Member, _: &OpenTicket) -> Result<Ticket, Unsupported> {
        members::require_agent(by)?;
        Err(tickets::unbuilt())
    }
    fn read(&self, _: &ProjectRef, _: &str) -> Result<Ticket, Unsupported> {
        Err(tickets::unbuilt())
    }
    fn open_tickets(&self, _: &ProjectRef) -> Result<Vec<Ticket>, Unsupported> {
        Err(tickets::unbuilt())
    }
    fn close(&self, by: &Member, _: &ProjectRef, _: &str) -> Result<(), Unsupported> {
        members::require_agent(by)?;
        Err(tickets::unbuilt())
    }
}

impl MergeQueue for Unbuilt {
    fn enter(&self, by: &Member, _: &ProjectRef, _: &QueueEntry) -> Result<usize, Unsupported> {
        members::require_agent(by)?;
        Err(queue::unbuilt())
    }
    fn leave(&self, by: &Member, _: &ProjectRef, _: &str) -> Result<(), Unsupported> {
        members::require_agent(by)?;
        Err(queue::unbuilt())
    }
    fn order(&self, _: &ProjectRef) -> Result<Vec<QueueEntry>, Unsupported> {
        Err(queue::unbuilt())
    }
    fn park(&self, _: &ProjectRef, _: &Question) -> Result<(), Unsupported> {
        Err(queue::unbuilt())
    }
    fn answer(&self, by: &Member, _: &ProjectRef, _: &Question, _: &str) -> Result<(), Unsupported> {
        members::require_agent(by)?;
        Err(queue::unbuilt())
    }
}

impl BuildStore for Unbuilt {
    fn stats(&self, _: Uuid) -> Result<StoreStats, Unsupported> {
        Err(build_cache::unbuilt())
    }
    fn set_budget(&self, by: &Member, _: u64) -> Result<(), Unsupported> {
        members::require_agent(by)?;
        Err(build_cache::unbuilt())
    }
}

/// The seams one walk uses.
pub struct Seams<'a> {
    pub code: &'a dyn CodeReader,
    pub workflows: &'a dyn WorkflowRegistry,
    pub plan: &'a dyn PlanStore,
    pub engine: &'a dyn MergeEngine,
    pub runs: &'a dyn CiRuns,
    pub queue: &'a dyn MergeQueue,
    pub store: &'a dyn BuildStore,
}

impl<'a> Seams<'a> {
    /// Every seam unbuilt, with `engine` as the merge engine.
    pub fn unbuilt(engine: &'a dyn MergeEngine) -> Seams<'a> {
        Seams {
            code: &UNBUILT,
            workflows: &UNBUILT,
            plan: &UNBUILT,
            engine,
            runs: &UNBUILT,
            queue: &UNBUILT,
            store: &UNBUILT,
        }
    }
}

/// What a reviewer supplies so that a walk can ask the seams behind a refusal. Each value stands in for
/// the answer of a seam that refused. A step that used one is marked [`StepTrace::on_assumption`]. None of
/// them can stand in for a green.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assumptions {
    pub head_oid: String,
    pub trunk_oid: String,
    pub ticket_id: String,
    pub candidate_oid: String,
}

/// One walk's input: an agent that has pushed `branch` to `repo` with plain Git.
#[derive(Debug, Clone)]
pub struct FlowInput {
    pub member: Member,
    pub project: ProjectRef,
    pub repo: RepoRef,
    pub branch: String,
    pub title: String,
    pub workflow: WorkflowDigest,
    /// The checks of that workflow, for CI memory.
    pub checks: Vec<Check>,
    pub assumptions: Assumptions,
}

/// The nine steps of plan section 4.9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    Push = 1,
    OpenTicket,
    WriteSet,
    FileRun,
    EnterQueue,
    Candidate,
    Question,
    Land,
    Pages,
}

/// What one seam call answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The seam answered. The text says what it answered.
    Answered(String),
    Refused(Unsupported),
    /// The call needs something no assumption can stand in for.
    NotReached(&'static str),
}

/// One seam call of the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepTrace {
    pub step: Step,
    pub seam: &'static str,
    /// The page a human would see this on.
    pub page: &'static str,
    pub outcome: Outcome,
    /// True when an earlier refusal was replaced by a reviewer's assumption, so this answer proves nothing.
    pub on_assumption: bool,
}

/// The record of one walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlowTrace {
    pub steps: Vec<StepTrace>,
    assumed: bool,
}

impl FlowTrace {
    fn ask<T>(
        &mut self,
        step: Step,
        seam: &'static str,
        page: &'static str,
        result: Result<T, Unsupported>,
        assumed: impl FnOnce() -> T,
        show: impl FnOnce(&T) -> String,
    ) -> T {
        let on_assumption = self.assumed;
        match result {
            Ok(value) => {
                self.steps.push(StepTrace {
                    step,
                    seam,
                    page,
                    outcome: Outcome::Answered(show(&value)),
                    on_assumption,
                });
                value
            }
            Err(refusal) => {
                self.steps.push(StepTrace {
                    step,
                    seam,
                    page,
                    outcome: Outcome::Refused(refusal),
                    on_assumption,
                });
                self.assumed = true;
                assumed()
            }
        }
    }

    fn note(&mut self, step: Step, seam: &'static str, page: &'static str, outcome: Outcome) {
        let on_assumption = self.assumed;
        if matches!(outcome, Outcome::Refused(_)) {
            self.assumed = true;
        }
        self.steps.push(StepTrace {
            step,
            seam,
            page,
            outcome,
            on_assumption,
        });
    }

    /// Every refusal of the walk, in order.
    pub fn refusals(&self) -> Vec<(&StepTrace, &Unsupported)> {
        self.steps
            .iter()
            .filter_map(|s| match &s.outcome {
                Outcome::Refused(u) => Some((s, u)),
                _ => None,
            })
            .collect()
    }

    /// Whether every seam answered with no assumption. False for every walk this library can make.
    pub fn complete(&self) -> bool {
        !self.assumed
            && self
                .steps
                .iter()
                .all(|s| matches!(s.outcome, Outcome::Answered(_)))
    }
}

// Plan: docs/prototypes/forge-prototype-plan.md §4.9 (the one flow), steps 1 to 9
// Intent: show how the seams join end to end: push, ticket, write set and overlaps, run, queue, candidate,
//         question, landing, pages.
// Approach: call each seam in order with what the seam before answered. A refusal is recorded, and the
//           walk goes on with the reviewer's assumption so that every seam is asked once. Landing is the
//           exception: it takes a `ProtectedGreen`, and nothing stands in for one.
// Status: throwaway synthesis wiring; not a product path. Compiled and never run by the Hero Pass.
/// Walk the one flow.
pub fn walk(seams: &Seams<'_>, input: &FlowInput) -> FlowTrace {
    let mut t = FlowTrace::default();
    let a = &input.assumptions;
    let tenant = input.member.tenant();

    // 1. An agent pushes a branch with plain Git. The push itself is Git ingress, which exists. Here the
    //    forge only reads what was pushed. A push to trunk is the trunk rule's business.
    if let Err(refusal) = members::require_agent(&input.member) {
        t.note(Step::Push, "members::require_agent", "code", Outcome::Refused(refusal));
    }
    let head_oid = t.ask(
        Step::Push,
        "code::CodeReader::head_oid",
        "code",
        seams.code.head_oid(&input.repo, &input.branch),
        || a.head_oid.clone(),
        |oid| format!("{} is at {oid}", input.branch),
    );
    let trunk_oid = t.ask(
        Step::Push,
        "code::CodeReader::trunk_oid",
        "code",
        seams.code.trunk_oid(&input.repo),
        || a.trunk_oid.clone(),
        |oid| format!("trunk is at {oid}"),
    );
    if let Err(why) = code::trunk_rule(&RefMover::Push) {
        t.note(
            Step::Push,
            "code::trunk_rule",
            "code",
            Outcome::Answered(format!("a push to trunk would be refused: {why}")),
        );
    }

    // 2. The agent opens a ticket for that branch.
    let ticket = t.ask(
        Step::OpenTicket,
        "tickets::PlanStore::open",
        "tickets",
        seams.plan.open(
            &input.member,
            &OpenTicket {
                project: input.project,
                repository: input.repo.name.clone(),
                branch: input.branch.clone(),
                title: input.title.clone(),
                template: None,
            },
        ),
        || Ticket {
            id: a.ticket_id.clone(),
            project: input.project,
            repository: input.repo.name.clone(),
            branch: input.branch.clone(),
            title: input.title.clone(),
            state: TicketState::Proposed,
            head_oid: head_oid.clone(),
        },
        |ticket| format!("ticket {} is {}", ticket.id, ticket.state.as_str()),
    );

    // 3. Platform computes the write set, and warns when another open ticket writes the same paths.
    let mine = t.ask(
        Step::WriteSet,
        "queue::MergeEngine::write_set",
        "tickets",
        seams.engine.write_set(&input.repo, &trunk_oid, &head_oid),
        WriteSet::default,
        |ws| format!("{} paths written", ws.paths.len()),
    );
    let others = t.ask(
        Step::WriteSet,
        "tickets::PlanStore::open_tickets",
        "tickets",
        seams.plan.open_tickets(&input.project),
        Vec::new,
        |open| format!("{} open tickets", open.len()),
    );
    let mut their_sets = Vec::new();
    for other in others.iter().filter(|o| o.id != ticket.id) {
        match seams.engine.write_set(&input.repo, &trunk_oid, &other.head_oid) {
            Ok(set) => their_sets.push((other.id.clone(), set)),
            Err(refusal) => t.note(
                Step::WriteSet,
                "queue::MergeEngine::write_set",
                "tickets",
                Outcome::Refused(refusal),
            ),
        }
    }
    let warnings = tickets::overlaps(&mine, &their_sets);
    t.note(
        Step::WriteSet,
        "tickets::overlaps",
        "tickets",
        Outcome::Answered(format!(
            "{} overlap warnings; none is not proof of independence",
            warnings.len()
        )),
    );

    // 4. The agent files a CI run for its commit, on a registered workflow.
    if let Err(refusal) = seams.workflows.read(&input.project, &input.workflow) {
        t.note(Step::FileRun, "workflows::WorkflowRegistry::read", "ci", Outcome::Refused(refusal));
    }
    let agent_run = members::require_agent(&input.member).and_then(|agent_id| {
        seams.runs.file(&RunRequest {
            project: input.project,
            repo: input.repo.clone(),
            commit_oid: head_oid.clone(),
            workflow: input.workflow.clone(),
            caller: RunCaller::Agent { agent_id },
        })
    });
    match agent_run {
        Ok(run) => t.note(
            Step::FileRun,
            "ci::CiRuns::file",
            "ci",
            Outcome::Answered(format!("run {} filed", run.request_id)),
        ),
        Err(refusal) => t.note(Step::FileRun, "ci::CiRuns::file", "ci", Outcome::Refused(refusal)),
    }

    // 5. The agent asks the queue to take the ticket.
    let entry = QueueEntry {
        ticket: ticket.id.clone(),
        branch: input.branch.clone(),
        head_oid: head_oid.clone(),
    };
    t.ask(
        Step::EnterQueue,
        "queue::MergeQueue::enter",
        "queue",
        seams.queue.enter(&input.member, &input.project, &entry),
        || 1,
        |position| format!("position {position}"),
    );

    // 6. The queue tests trunk, plus the tickets ahead, plus this ticket. Sharp merges.
    let order = t.ask(
        Step::Candidate,
        "queue::MergeQueue::order",
        "queue",
        seams.queue.order(&input.project),
        || vec![entry.clone()],
        |order| format!("{} tickets in line", order.len()),
    );
    let through_mine = order
        .iter()
        .position(|e| e.ticket == ticket.id)
        .map_or(order.len(), |i| i + 1);
    let members: Vec<CandidateMember> = order[..through_mine]
        .iter()
        .map(|e| CandidateMember {
            ticket: e.ticket.clone(),
            branch: e.branch.clone(),
            head_oid: e.head_oid.clone(),
        })
        .collect();
    let candidate = t.ask(
        Step::Candidate,
        "queue::MergeEngine::compose",
        "queue",
        seams.engine.compose(&input.repo, &trunk_oid, &members),
        || Candidate {
            trunk_oid: trunk_oid.clone(),
            candidate_oid: Some(a.candidate_oid.clone()),
            merged: members.iter().map(|m| m.ticket.clone()).collect(),
            questions: Vec::new(),
            moved: Vec::new(),
            gated: false,
        },
        |c| format!("{} merged, {} questions", c.merged.len(), c.questions.len()),
    );
    let change = ChangeRange {
        repo: std::path::PathBuf::new(),
        base_oid: trunk_oid.clone(),
        head_oid: candidate.candidate_oid.clone().unwrap_or_default(),
        files: Vec::new(),
    };
    for check in &input.checks {
        match ci_memory::decide(check, &change) {
            ReuseDecision::Rerun(reasons) => {
                for reason in reasons {
                    t.note(Step::Candidate, "ci_memory::decide", "queue", Outcome::Refused(reason));
                }
            }
            ReuseDecision::Reuse(accepted) => match accepted {},
        }
    }
    if let Err(refusals) = build_cache::job_mounts(tenant, ForgeJobRole::QueueCandidate, &ticket.id) {
        for refusal in refusals {
            t.note(Step::Candidate, "build_cache::job_mounts", "queue", Outcome::Refused(refusal));
        }
    }
    if let Err(refusal) = seams.store.stats(tenant) {
        t.note(Step::Candidate, "build_cache::BuildStore::stats", "queue", Outcome::Refused(refusal));
    }
    let candidate_run = match &candidate.candidate_oid {
        Some(oid) => seams
            .runs
            .file(&RunRequest {
                project: input.project,
                repo: input.repo.clone(),
                commit_oid: oid.clone(),
                workflow: input.workflow.clone(),
                caller: RunCaller::Queue {
                    actor: SystemActor::MergeQueue,
                },
            })
            .map(Some),
        None => Ok(None),
    };
    let candidate_run = match candidate_run {
        Ok(run) => run,
        Err(refusal) => {
            t.note(Step::Candidate, "ci::CiRuns::file", "ci", Outcome::Refused(refusal));
            None
        }
    };

    // 7. A conflict Sharp cannot settle becomes a named question. The tickets behind it continue.
    for question in &candidate.questions {
        if let Err(refusal) = seams.queue.park(&input.project, question) {
            t.note(Step::Question, "queue::MergeQueue::park", "queue", Outcome::Refused(refusal));
        }
    }
    t.note(
        Step::Question,
        "queue::Candidate::questions",
        "queue",
        Outcome::Answered(format!("{} questions parked", candidate.questions.len())),
    );

    // 8. A green candidate lands by compare-and-swap. Only a protected receipt makes it green.
    let landed: Option<Landed> = match (&candidate_run, &candidate.candidate_oid) {
        (Some(run), Some(oid)) => match seams.runs.protected_green(run, oid) {
            Ok(green) => match code::trunk_rule(&RefMover::QueueLanding { green }) {
                Err(why) => {
                    t.note(Step::Land, "code::trunk_rule", "queue", Outcome::NotReached(why));
                    None
                }
                Ok(()) => match seams.engine.land(&input.repo, &candidate, green) {
                    Ok(landed) => Some(landed),
                    Err(refusal) => {
                        t.note(Step::Land, "queue::MergeEngine::land", "queue", Outcome::Refused(refusal));
                        None
                    }
                },
            },
            Err(refusal) => {
                t.note(Step::Land, "ci::CiRuns::protected_green", "ci", Outcome::Refused(refusal));
                None
            }
        },
        _ => {
            t.note(
                Step::Land,
                "ci::CiRuns::protected_green",
                "ci",
                Outcome::NotReached("no candidate run was filed, so there is nothing to prove green"),
            );
            None
        }
    };
    if let Some(landed) = landed {
        t.note(
            Step::Land,
            "queue::MergeEngine::land",
            "queue",
            Outcome::Answered(format!("trunk moved to {}", landed.trunk_oid)),
        );
    }

    // 9. The human sees each step on the pages, and changes none of it.
    let model_errors = pages::model_errors();
    t.note(
        Step::Pages,
        "pages::model_errors",
        "code, ci, tickets, queue",
        Outcome::Answered(format!("{} page model errors", model_errors.len())),
    );
    let human = Member::Browser {
        tenant,
        role: BrowserRole::ProjectReader,
    };
    if let Err(refusal) = members::require_project_reader(&human) {
        t.note(Step::Pages, "members::require_project_reader", "code, ci, tickets, queue", Outcome::Refused(refusal));
    }
    for page in pages::PAGES {
        if let Err(refusal) = pages::generated(page) {
            t.note(Step::Pages, "pages::generated", page.id, Outcome::Refused(refusal));
        }
    }
    t
}
