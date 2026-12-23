//! The one flow (forge plan §4.9), wired through every seam of this module.
//!
//! Throwaway synthesis. [`walk`] asks each seam in the order the plan gives and records what it answered. It is
//! not a request handler, and nothing in the Platform executable calls it. Each record is one of four things: real
//! work a seam did, a named refusal, a value a reviewer assumed in place of a refused answer, or a step that could
//! not be reached. Work done on an assumed value is marked, because it proves nothing about the real one.
//!
//! A walk with [`Unbuilt`] seams can never end in a landing: step 8 needs a [`super::ci::ProtectedGreen`], and only a
//! verified protected receipt makes one.

use std::collections::BTreeMap;

use uuid::Uuid;

use super::build_cache::{self, BuildStore, StoreStats};
use super::ci::{self, CiRuns, ProtectedGreen, RunCaller, RunRef, RunRequest, RunRow};
use super::ci_memory::{self, ChangeRange, Check, CheckPlan};
use super::code::{self, CodeReader, GitCodeReader, RefMover, Trunk};
use super::members::{self, BrowserRole, Command, Member};
use super::pages::{self, PageRows};
use super::queue::{
    self, Candidate, Composed, FailedRun, Landed, MergeEngine, MergeQueue, Question, QueueEntry,
    QueuePolicy, QueuedCandidate,
};
use super::tickets::{
    self, Criterion, CriterionAt, OpenTicket, PlanStore, Template, Ticket, TicketAt, TicketDetail,
    TicketState, WriteSet,
};
use super::workflows::{
    self, HeldWorkflow, RegisteredWorkflow, ResolvedWorkflow, WorkflowDigest, WorkflowList,
    WorkflowRegistry,
};
use super::{ForgeError, ProjectRef, RepoRef, ReposRoot};
use melt_runtime::forge_jobs::ForgeJobRole;

// Plan: every Platform feature of forge plan §6 whose seam is a trait
// Intent: one explicit unsupported implementation of every forge seam that has no real one, so an unfinished seam
//         fails closed by name and never by a missing value.
// Approach: `Unbuilt` implements each trait by returning that seam's refusal. A feature replaces one trait's
//           implementation at a time and leaves the rest refusing.
// Status: explicit unsupported path. `CodeReader` and `MergeEngine` have real implementations instead.
/// The implementation of every seam that is not built: it refuses every call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unbuilt;

/// One shared [`Unbuilt`].
pub static UNBUILT: Unbuilt = Unbuilt;

impl WorkflowRegistry for Unbuilt {
    fn register(
        &self,
        _: &Command,
        _: &RegisteredWorkflow,
        _: &str,
    ) -> Result<HeldWorkflow, ForgeError> {
        Err(workflows::unbuilt())
    }
    fn list(&self, _: &ProjectRef) -> Result<WorkflowList, ForgeError> {
        Err(workflows::unbuilt())
    }
    fn read(&self, _: &ProjectRef, _: &WorkflowDigest) -> Result<HeldWorkflow, ForgeError> {
        Err(workflows::unbuilt())
    }
    fn resolve(
        &self,
        _: &ProjectRef,
        _: &WorkflowDigest,
        _: &str,
    ) -> Result<ResolvedWorkflow, ForgeError> {
        Err(workflows::unbuilt())
    }
}

impl CiRuns for Unbuilt {
    fn file(&self, request: &RunRequest) -> Result<RunRef, ForgeError> {
        if let RunCaller::Queue(filing) = &request.caller {
            members::require_queue_run_billing(filing)?;
        }
        Err(ci::unbuilt())
    }
    fn list(&self, _: &ProjectRef) -> Result<Vec<RunRow>, ForgeError> {
        Err(ci::unbuilt())
    }
    fn protected_green(&self, _: &RunRef, _: &str) -> Result<ProtectedGreen, ForgeError> {
        Err(ci::no_green())
    }
}

impl PlanStore for Unbuilt {
    fn open(&self, _: &Command, _: &OpenTicket) -> Result<Ticket, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn edit(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: TicketAt<'_>,
        _: &BTreeMap<String, String>,
    ) -> Result<Ticket, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn close(&self, _: &Command, _: &ProjectRef, _: TicketAt<'_>) -> Result<(), ForgeError> {
        Err(tickets::unbuilt())
    }
    fn read(&self, _: &ProjectRef, _: &str) -> Result<Ticket, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn criteria(&self, _: &ProjectRef, _: &str) -> Result<Vec<Criterion>, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn detail(&self, _: &ProjectRef, _: &str) -> Result<TicketDetail, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn complete_criterion(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: TicketAt<'_>,
        _: CriterionAt<'_>,
        _: &str,
    ) -> Result<Ticket, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn reopen_criterion(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: TicketAt<'_>,
        _: CriterionAt<'_>,
    ) -> Result<Ticket, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn set_criterion_evidence(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: TicketAt<'_>,
        _: CriterionAt<'_>,
        _: &str,
    ) -> Result<Ticket, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn request_withdrawal(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: TicketAt<'_>,
        _: &str,
    ) -> Result<Ticket, ForgeError> {
        Err(tickets::unbuilt())
    }
    fn open_tickets(&self, _: &ProjectRef) -> Result<Vec<Ticket>, ForgeError> {
        Err(tickets::unbuilt())
    }
}

impl MergeQueue for Unbuilt {
    fn enter(&self, _: &Command, _: &ProjectRef, _: &str, _: &str) -> Result<usize, ForgeError> {
        Err(queue::unbuilt())
    }
    fn leave(&self, _: &Command, _: &ProjectRef, _: &str) -> Result<(), ForgeError> {
        Err(queue::unbuilt())
    }
    fn line(&self, _: &ProjectRef) -> Result<Vec<QueueEntry>, ForgeError> {
        Err(queue::unbuilt())
    }
    fn park(&self, _: &ProjectRef, _: &Question) -> Result<(), ForgeError> {
        Err(queue::unbuilt())
    }
    fn answer(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), ForgeError> {
        Err(queue::unbuilt())
    }
    fn question(&self, _: &ProjectRef, _: &str) -> Result<Option<Question>, ForgeError> {
        Err(queue::unbuilt())
    }
    fn compose(&self, _: &ProjectRef, _: &str) -> Result<Composed, ForgeError> {
        Err(queue::unbuilt())
    }
    fn candidate(&self, _: &ProjectRef, _: &str) -> Result<Option<QueuedCandidate>, ForgeError> {
        Err(queue::unbuilt())
    }
    fn admit(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: &str,
        _: &str,
        _: &ProtectedGreen,
    ) -> Result<Landed, ForgeError> {
        Err(queue::unbuilt())
    }
    fn confirm_landing(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: &str,
        _: &str,
        _: &ProtectedGreen,
    ) -> Result<Landed, ForgeError> {
        Err(queue::unbuilt())
    }
    fn park_failed_run(
        &self,
        _: &ProjectRef,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> Result<(), ForgeError> {
        Err(queue::unbuilt())
    }
    fn failed_run(&self, _: &ProjectRef, _: &str) -> Result<Option<FailedRun>, ForgeError> {
        Err(queue::unbuilt())
    }
    fn policy(&self, _: &ProjectRef) -> Result<QueuePolicy, ForgeError> {
        Err(queue::unbuilt())
    }
    fn set_policy(
        &self,
        _: &Command,
        _: &ProjectRef,
        _: QueuePolicy,
        _: bool,
    ) -> Result<QueuePolicy, ForgeError> {
        Err(queue::unbuilt())
    }
}

impl BuildStore for Unbuilt {
    fn stats(&self, _: Uuid) -> Result<StoreStats, ForgeError> {
        Err(build_cache::unbuilt())
    }
    fn set_budget(&self, _: &Command, _: u64) -> Result<(), ForgeError> {
        Err(build_cache::unbuilt())
    }
}

/// The seams one walk uses.
pub struct Seams<'a> {
    pub repos: &'a ReposRoot,
    pub code: &'a dyn CodeReader,
    pub workflows: &'a dyn WorkflowRegistry,
    pub plan: &'a dyn PlanStore,
    pub engine: &'a dyn MergeEngine,
    pub runs: &'a dyn CiRuns,
    pub queue: &'a dyn MergeQueue,
    pub store: &'a dyn BuildStore,
}

impl<'a> Seams<'a> {
    /// The two readers this library has, and every other seam unbuilt.
    pub fn readers_only(code: &'a GitCodeReader, engine: &'a dyn MergeEngine) -> Seams<'a> {
        Seams {
            repos: &code.repos,
            code,
            workflows: &UNBUILT,
            plan: &UNBUILT,
            engine,
            runs: &UNBUILT,
            queue: &UNBUILT,
            store: &UNBUILT,
        }
    }
}

/// What a reviewer supplies so that a walk can ask the seams behind a refused one. Nothing here can stand in for a
/// receipt, a run or a green.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assumptions {
    pub head_oid: String,
    pub trunk: Trunk,
}

/// One walk's input: an agent that has pushed `branch` to `repo` with plain Git.
#[derive(Debug, Clone)]
pub struct FlowInput {
    pub member: Member,
    /// The `Idempotency-Key` stem of the walk's commands.
    pub key: String,
    pub project: ProjectRef,
    pub repo: RepoRef,
    pub branch: String,
    pub ticket_id: String,
    /// The default template's fields.
    pub fields: BTreeMap<String, String>,
    pub workflow: RegisteredWorkflow,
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

/// What one record of a walk is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The seam did real work. `on_assumption` is true when an input of that work was assumed.
    Work {
        what: String,
        on_assumption: bool,
    },
    Refused(ForgeError),
    /// A reviewer's value stands where a refused answer would. It is not an outcome of the step.
    Assumed(String),
    /// The call needs something no assumption can stand in for.
    NotReached(&'static str),
}

/// One record of a walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepTrace {
    pub step: Step,
    pub seam: &'static str,
    pub outcome: Outcome,
}

/// A value and whether it came from an assumption.
struct Held<T> {
    value: T,
    assumed: bool,
}

/// The record of one walk, and the pages a reader would see at its end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlowTrace {
    pub steps: Vec<StepTrace>,
    /// Page id and text. Empty rows never stand for a refused read: the page says unavailable.
    pub pages: Vec<(&'static str, String)>,
}

impl FlowTrace {
    fn put(&mut self, step: Step, seam: &'static str, outcome: Outcome) {
        self.steps.push(StepTrace {
            step,
            seam,
            outcome,
        });
    }

    fn work(&mut self, step: Step, seam: &'static str, on_assumption: bool, what: String) {
        self.put(
            step,
            seam,
            Outcome::Work {
                what,
                on_assumption,
            },
        );
    }

    /// Record a seam's answer. A refusal answers `None`.
    fn ask<T>(
        &mut self,
        step: Step,
        seam: &'static str,
        on_assumption: bool,
        result: Result<T, ForgeError>,
        show: impl FnOnce(&T) -> String,
    ) -> Option<T> {
        match result {
            Ok(value) => {
                self.work(step, seam, on_assumption, show(&value));
                Some(value)
            }
            Err(e) => {
                self.put(step, seam, Outcome::Refused(e));
                None
            }
        }
    }

    /// The answer, or the reviewer's stand-in with a record that says so.
    fn or_assume<T>(
        &mut self,
        step: Step,
        seam: &'static str,
        answer: Option<T>,
        inputs_assumed: bool,
        stand_in: impl FnOnce() -> (T, String),
    ) -> Held<T> {
        match answer {
            Some(value) => Held {
                value,
                assumed: inputs_assumed,
            },
            None => {
                let (value, what) = stand_in();
                self.put(step, seam, Outcome::Assumed(what));
                Held {
                    value,
                    assumed: true,
                }
            }
        }
    }

    /// Every refusal of the walk, in order.
    pub fn refusals(&self) -> Vec<(&StepTrace, &ForgeError)> {
        self.steps
            .iter()
            .filter_map(|s| match &s.outcome {
                Outcome::Refused(e) => Some((s, e)),
                _ => None,
            })
            .collect()
    }

    /// Whether every record is real work on real inputs. False for every walk this library can make.
    pub fn complete(&self) -> bool {
        !self.steps.is_empty()
            && self.steps.iter().all(|s| {
                matches!(
                    s.outcome,
                    Outcome::Work {
                        on_assumption: false,
                        ..
                    }
                )
            })
    }
}

// Plan: the one flow of forge plan §4.9, over every Platform feature of §6
// Intent: show how the seams join end to end: push, ticket, write set and overlaps, run, queue, candidate,
//         question, landing, pages.
// Approach: call each seam in order with what the seam before answered. A refusal is recorded. When a later seam
//           needs the missing value, a separate record says which value was assumed. Landing is the exception: it
//           takes a `ProtectedGreen`, and nothing stands in for one.
// Status: throwaway synthesis wiring; not a product path. Compiled and never run by the Hero Pass.
/// Walk the one flow.
pub fn walk(seams: &Seams<'_>, input: &FlowInput) -> FlowTrace {
    let mut t = FlowTrace::default();
    let mut rows = PageRows::default();
    let tenant = input.member.tenant();

    // Every command of the walk comes from one agent. A browser stops here.
    let command = |suffix: &str| Command::new(&input.member, &format!("{}-{suffix}", input.key));
    if let Err(e) = command("start") {
        t.put(Step::Push, "members::Command::new", Outcome::Refused(e));
        t.put(
            Step::OpenTicket,
            "tickets::PlanStore::open",
            Outcome::NotReached("a browser commands nothing"),
        );
        return t;
    }

    // 1. An agent pushes a branch with plain Git. The push itself is Git ingress, which exists. Here the forge
    //    only reads what was pushed.
    let branches = seams
        .code
        .branches(&input.repo, None, code::MAX_ROWS)
        .map(|listing| listing.rows);
    let commits = seams
        .code
        .commits(&input.repo, &input.branch, None, 20)
        .map(|listing| listing.rows);
    t.ask(
        Step::Push,
        "code::CodeReader::branches",
        false,
        branches.clone(),
        |b| format!("{} branches listed", b.len()),
    );
    t.ask(
        Step::Push,
        "code::CodeReader::commits",
        false,
        commits.clone(),
        |c| format!("{} commits of {} listed", c.len(), input.branch),
    );
    rows.branches = Some(branches);
    rows.commits = Some(commits);
    let head = t.ask(
        Step::Push,
        "code::CodeReader::head_oid",
        false,
        seams.code.head_oid(&input.repo, &input.branch),
        |oid| format!("{} is at {oid}", input.branch),
    );
    let head = t.or_assume(
        Step::Push,
        "code::CodeReader::head_oid",
        head,
        false,
        || {
            let oid = input.assumptions.head_oid.clone();
            let what = format!("{} is at {oid}", input.branch);
            (oid, what)
        },
    );
    let trunk = t.ask(
        Step::Push,
        "code::CodeReader::trunk",
        false,
        seams.code.trunk(&input.repo),
        |trunk| format!("{} is at {}", trunk.ref_name, trunk.oid),
    );
    let trunk = t.or_assume(Step::Push, "code::CodeReader::trunk", trunk, false, || {
        let trunk = input.assumptions.trunk.clone();
        let what = format!("{} is at {}", trunk.ref_name, trunk.oid);
        (trunk, what)
    });
    let pushed_ref = format!("refs/heads/{}", input.branch);
    let push = RefMover::Push { creates: false };
    let rule = match code::trunk_rule(&trunk.value.ref_name, &pushed_ref, push) {
        Ok(()) => format!("a push to {pushed_ref} is outside the rule"),
        Err(why) => format!("the hook refuses a push to {pushed_ref}: {why}"),
    };
    t.work(Step::Push, "code::trunk_rule", trunk.assumed, rule);

    // 2. The agent opens a ticket for that branch.
    let template_errors = Template::default_fields().check(&input.fields);
    t.work(
        Step::OpenTicket,
        "tickets::Template::check",
        false,
        format!("{} template errors", template_errors.len()),
    );
    let opened = command("open").and_then(|by| {
        seams.plan.open(
            &by,
            &OpenTicket {
                project: input.project,
                id: input.ticket_id.clone(),
                branch: input.branch.clone(),
                fields: input.fields.clone(),
            },
        )
    });
    let ticket = t.ask(
        Step::OpenTicket,
        "tickets::PlanStore::open",
        false,
        opened,
        |ticket| format!("ticket {} is {}", ticket.id, ticket.state.as_str()),
    );
    let ticket = t.or_assume(
        Step::OpenTicket,
        "tickets::PlanStore::open",
        ticket,
        false,
        || {
            let problem = input.fields.get("problem").map_or("", String::as_str);
            let ticket = Ticket {
                id: input.ticket_id.clone(),
                branch: input.branch.clone(),
                title: problem.lines().next().unwrap_or("").to_string(),
                state: TicketState::Proposed,
                revision: String::new(),
                withdrawal: None,
            };
            let what = format!("ticket {} is open", ticket.id);
            (ticket, what)
        },
    );

    // 3. Platform computes the write set, and warns when another open ticket writes the same paths.
    let ends_assumed = head.assumed || trunk.assumed;
    let mine = t.ask(
        Step::WriteSet,
        "queue::MergeEngine::write_set",
        ends_assumed,
        seams
            .engine
            .write_set(&input.repo, &trunk.value.oid, &head.value),
        |ws| format!("{} paths written", ws.paths.len()),
    );
    let open_tickets = seams.plan.open_tickets(&input.project);
    rows.tickets = Some(open_tickets.clone());
    let others = t.ask(
        Step::WriteSet,
        "tickets::PlanStore::open_tickets",
        false,
        open_tickets,
        |open| format!("{} open tickets", open.len()),
    );
    let mut live_heads = vec![head.value.clone()];
    match (&mine, &others) {
        (Some(mine), Some(others)) => {
            let mut their_sets: Vec<(String, WriteSet)> = Vec::new();
            for other in others.iter().filter(|o| o.id != ticket.value.id) {
                let set = seams
                    .code
                    .head_oid(&input.repo, &other.branch)
                    .and_then(|oid| {
                        live_heads.push(oid.clone());
                        seams.engine.write_set(&input.repo, &trunk.value.oid, &oid)
                    });
                match set {
                    Ok(set) => their_sets.push((other.id.clone(), set)),
                    // A set that could not be computed is not an empty one.
                    Err(e) => t.put(
                        Step::WriteSet,
                        "queue::MergeEngine::write_set",
                        Outcome::Refused(e),
                    ),
                }
            }
            let warnings = tickets::overlaps(mine, &their_sets);
            t.work(
                Step::WriteSet,
                "tickets::overlaps",
                ends_assumed,
                format!(
                    "{} warnings over {} other tickets; no warning is not proof of independence",
                    warnings.len(),
                    their_sets.len()
                ),
            );
        }
        _ => t.put(
            Step::WriteSet,
            "tickets::overlaps",
            Outcome::NotReached("overlaps need this ticket's write set and the open tickets"),
        ),
    }

    // 4. The agent files a CI run for its commit, on a registered workflow.
    let registered = seams.workflows.read(&input.project, &input.workflow.digest);
    rows.workflows = Some(
        seams
            .workflows
            .list(&input.project)
            .map(|list| list.workflows.into_iter().map(|w| w.workflow).collect()),
    );
    t.ask(
        Step::FileRun,
        "workflows::WorkflowRegistry::read",
        false,
        registered,
        |w| format!("{} is {}", w.workflow.name, w.workflow.digest.as_str()),
    );
    t.ask(
        Step::FileRun,
        "workflows::WorkflowRegistry::resolve",
        head.assumed,
        seams
            .workflows
            .resolve(&input.project, &input.workflow.digest, &head.value),
        |r| format!("the run would pin {}", r.manifest.as_str()),
    );
    let run_of = |commit_oid: &str, caller: RunCaller| {
        seams.runs.file(&RunRequest {
            project: input.project,
            repo: input.repo.clone(),
            commit_oid: commit_oid.to_string(),
            workflow: input.workflow.digest.clone(),
            caller,
        })
    };
    let agent_run = command("run").and_then(|by| {
        run_of(
            &head.value,
            RunCaller::Agent {
                agent_id: by.agent_id(),
            },
        )
    });
    t.ask(
        Step::FileRun,
        "ci::CiRuns::file",
        head.assumed,
        agent_run,
        |run| format!("run {} filed", run.request_id),
    );
    rows.runs = Some(seams.runs.list(&input.project));

    // 5. The agent asks the queue to take the ticket.
    let entered = command("enter").and_then(|by| {
        let at = seams
            .queue
            .enter(&by, &input.project, &ticket.value.id, &head.value)?;
        Ok((at, by.agent_id()))
    });
    t.ask(
        Step::EnterQueue,
        "queue::MergeQueue::enter",
        head.assumed || ticket.assumed,
        entered,
        |(at, _)| format!("position {at}"),
    );

    // 6. The queue tests trunk, plus the tickets ahead, plus this ticket. Sharp merges.
    let line = seams.queue.line(&input.project);
    rows.line = Some(line.clone());
    let line = t.ask(
        Step::Candidate,
        "queue::MergeQueue::line",
        false,
        line,
        |line| format!("{} tickets in line", line.len()),
    );
    let line = t.or_assume(
        Step::Candidate,
        "queue::MergeQueue::line",
        line,
        ends_assumed,
        || {
            let Member::Agent { agent_id, .. } = input.member else {
                return (Vec::new(), "the line is empty".to_string());
            };
            let entry = QueueEntry {
                ticket: ticket.value.id.clone(),
                branch: input.branch.clone(),
                head_oid: head.value.clone(),
                entered_by: Some(agent_id),
                waits_for: None,
            };
            (vec![entry], "this ticket is alone in the line".to_string())
        },
    );
    match queue::line_through(&line.value, &ticket.value.id) {
        None => {
            t.put(
                Step::Candidate,
                "queue::MergeEngine::compose",
                Outcome::NotReached("the ticket is not in the line"),
            );
        }
        Some(members) => {
            t.ask(
                Step::Candidate,
                "queue::MergeEngine::forecast",
                line.assumed,
                seams.engine.forecast(&input.repo, &trunk.value, members),
                |f| {
                    format!(
                        "{} would merge by text, {} text conflicts, {} moved; nothing was compiled",
                        f.merges_by_text.len(),
                        f.possible_questions.len(),
                        f.moved.len()
                    )
                },
            );
            // ctl's queue composes, because it owns the order. Platform's own engine is asked when that queue refuses.
            let queued = t.ask(
                Step::Candidate,
                "queue::MergeQueue::compose",
                ticket.assumed || line.assumed,
                seams.queue.compose(&input.project, &ticket.value.id),
                |c| {
                    format!(
                        "candidate {}, {} parked, {} moved",
                        c.candidate.as_ref().map_or("none", |c| &c.name),
                        c.parked.len(),
                        c.moved.len()
                    )
                },
            );
            let by_ctl = queued.is_some();
            let candidate = match queued {
                Some(composed) => {
                    // ctl parked these itself, so the walk only reads what they are asked.
                    let mut questions = Vec::new();
                    for parked in &composed.parked {
                        let question = t.ask(
                            Step::Question,
                            "queue::MergeQueue::question",
                            line.assumed,
                            seams.queue.question(&input.project, parked),
                            |q| match q {
                                Some(q) => format!("ticket {parked} is asked about {}", q.path),
                                None => format!("ticket {parked} has no open question"),
                            },
                        );
                        questions.extend(question.flatten());
                    }
                    Some(Candidate {
                        trunk_oid: composed
                            .candidate
                            .as_ref()
                            .map_or_else(|| trunk.value.oid.clone(), |c| c.trunk_oid.clone()),
                        candidate_oid: composed.candidate.as_ref().map(|c| c.candidate_oid.clone()),
                        merged: composed.candidate.map(|c| c.tickets).unwrap_or_default(),
                        questions,
                        moved: composed.moved,
                        // ctl does not tell a branch with no shared history apart.
                        unrelated: Vec::new(),
                        gated: false,
                    })
                }
                None => t.ask(
                    Step::Candidate,
                    "queue::MergeEngine::compose",
                    line.assumed,
                    seams.engine.compose(&input.repo, &trunk.value, members),
                    |c| format!("{} merged, {} questions", c.merged.len(), c.questions.len()),
                ),
            };
            // 7. A conflict Sharp cannot settle becomes a named question. The tickets behind it continue.
            match &candidate {
                None => t.put(
                    Step::Question,
                    "queue::MergeQueue::park",
                    Outcome::NotReached(
                        "only a composed candidate knows what Sharp could not settle",
                    ),
                ),
                Some(candidate) => {
                    rows.questions = Some(Ok(candidate.questions.clone()));
                    for question in candidate.questions.iter().filter(|_| !by_ctl) {
                        t.ask(
                            Step::Question,
                            "queue::MergeQueue::park",
                            line.assumed,
                            seams.queue.park(&input.project, question),
                            |()| {
                                format!(
                                    "ticket {} is asked about {}",
                                    question.ticket, question.path
                                )
                            },
                        );
                    }
                }
            }
            // The queue files the candidate's run. Its usage row names the agent that entered the ticket under test.
            let filing = members
                .last()
                .map(|entry| queue::filing_for(tenant, entry))
                .and_then(|filing| {
                    t.ask(
                        Step::Candidate,
                        "queue::filing_for",
                        line.assumed,
                        filing,
                        |f| format!("{} would file for agent {}", f.filed_by(), f.entered_by),
                    )
                });
            if let Some(filing) = &filing {
                if let Err(e) = members::require_queue_run_billing(filing) {
                    t.put(
                        Step::Candidate,
                        "members::require_queue_run_billing",
                        Outcome::Refused(e),
                    );
                }
            }
            let candidate_oid = candidate.as_ref().and_then(|c| c.candidate_oid.clone());
            let run = match (&candidate_oid, filing) {
                (Some(oid), Some(filing)) => t.ask(
                    Step::Candidate,
                    "ci::CiRuns::file",
                    line.assumed,
                    run_of(oid, RunCaller::Queue(filing)),
                    |run| format!("run {} filed", run.request_id),
                ),
                _ => {
                    t.put(
                        Step::Candidate,
                        "ci::CiRuns::file",
                        Outcome::NotReached("there is no candidate commit to test"),
                    );
                    None
                }
            };
            // 8. A green candidate lands by compare-and-swap. Only a protected receipt makes it green, and ctl's
            //    admission asks flowd again, for itself. The verdict ctl shows is for a reader and lands nothing.
            if by_ctl {
                t.ask(
                    Step::Land,
                    "queue::MergeQueue::candidate",
                    line.assumed,
                    seams.queue.candidate(&input.project, &ticket.value.id),
                    |c| match c {
                        Some(c) => format!("ctl shows {} as {}", c.name, c.verdict),
                        None => "ctl holds no candidate".to_string(),
                    },
                );
            }
            match (candidate, candidate_oid, run) {
                (Some(candidate), Some(oid), Some(run)) => {
                    let green = t.ask(
                        Step::Land,
                        "ci::CiRuns::protected_green",
                        line.assumed,
                        seams.runs.protected_green(&run, &oid),
                        |_| "a protected receipt is stored".to_string(),
                    );
                    if let Some(green) = green.as_ref().filter(|_| by_ctl) {
                        let admitted = command("land").and_then(|by| {
                            let id = &ticket.value.id;
                            seams.queue.admit(&by, &input.project, id, &oid, green)
                        });
                        t.ask(
                            Step::Land,
                            "queue::MergeQueue::admit",
                            line.assumed,
                            admitted,
                            |landed| format!("trunk moved to {}", landed.trunk_oid),
                        );
                    } else if let Some(green) = green {
                        t.ask(
                            Step::Land,
                            "queue::MergeEngine::land",
                            line.assumed,
                            seams.engine.land(&input.repo, &candidate, &green),
                            |landed| format!("trunk moved to {}", landed.trunk_oid),
                        );
                    }
                }
                _ => t.put(
                    Step::Land,
                    "queue::MergeEngine::land",
                    Outcome::NotReached("no candidate run exists, so nothing can prove a green"),
                ),
            }
        }
    }

    // CI memory and the build store belong to the runs of steps 4 and 6. The range is this ticket against trunk.
    match seams.repos.dir(&input.repo) {
        Err(e) => t.put(
            Step::Candidate,
            "ci_memory::plan_check",
            Outcome::Refused(e),
        ),
        Ok(repo) => {
            let range = ChangeRange {
                repo,
                base_oid: trunk.value.oid.clone(),
                head_oid: head.value.clone(),
            };
            for check in &input.checks {
                // The walk files no request, so flowd answered none with a reuse.
                match ci_memory::plan_check(check, &range, None) {
                    CheckPlan::Reuse(reuse) => t.work(
                        Step::Candidate,
                        "ci_memory::plan_check",
                        false,
                        format!("attempt {} stands for it", reuse.reused_execution()),
                    ),
                    CheckPlan::Rerun { why, forecast } => {
                        t.ask(
                            Step::Candidate,
                            "ci_memory::forecast",
                            ends_assumed,
                            forecast,
                            |f| {
                                format!(
                                    "{}: {} files changed, {} equal by meaning, looks unaffected: {}; it reruns",
                                    check.step_id,
                                    f.changed.len(),
                                    f.equal_by_meaning.len(),
                                    f.looks_unaffected()
                                )
                            },
                        );
                        t.put(
                            Step::Candidate,
                            "ci_memory::plan_check",
                            Outcome::Refused(why.into()),
                        );
                    }
                }
            }
        }
    }
    match build_cache::job_mounts(tenant, ForgeJobRole::QueueCandidate, &ticket.value.id) {
        Ok(_) => t.work(
            Step::Candidate,
            "build_cache::job_mounts",
            false,
            "the job's mounts are planned".to_string(),
        ),
        Err(refusals) => {
            for e in refusals {
                t.put(
                    Step::Candidate,
                    "build_cache::job_mounts",
                    Outcome::Refused(e),
                );
            }
        }
    }
    let stats = seams.store.stats(tenant);
    rows.store = Some(stats.clone());
    t.ask(
        Step::Candidate,
        "build_cache::BuildStore::stats",
        false,
        stats,
        |s| format!("{} bytes stored", s.bytes),
    );
    // A live commit that is missing here would free entries in use, so a partial set is no set.
    if others.as_ref().is_some_and(|open| {
        live_heads.len() > open.iter().filter(|o| o.id != ticket.value.id).count()
    }) {
        let live = build_cache::live_commits(&trunk.value, &live_heads, &line.value, &[]);
        t.work(
            Step::Candidate,
            "build_cache::live_commits",
            ends_assumed || line.assumed,
            format!("{} live commits would keep their store entries", live.len()),
        );
    } else {
        t.put(
            Step::Candidate,
            "build_cache::live_commits",
            Outcome::NotReached("the live set needs the head of every open ticket"),
        );
    }

    // 9. The human sees each step on the pages, and changes none of it.
    //    The pages show answers only. An assumed value or a forecast never reaches a page.
    let human = Member::Browser {
        tenant,
        // Only the forge configuration grants the reader role (`config.rs`), and this walk has none.
        role: BrowserRole::Billing,
    };
    t.ask(
        Step::Pages,
        "members::require_project_reader",
        false,
        members::require_project_reader(&human, &input.project),
        |()| "the browser may read this project".to_string(),
    );
    t.work(
        Step::Pages,
        "pages::model_errors",
        false,
        format!("{} page model errors", pages::model_errors().len()),
    );
    for page in pages::PAGES {
        let text = t.ask(
            Step::Pages,
            "pages::text",
            false,
            pages::text(page, &rows),
            |text| {
                format!(
                    "{} drawn as {} lines of text for no one",
                    page.id,
                    text.lines().count()
                )
            },
        );
        if let Some(text) = text {
            t.pages.push((page.id, text));
        }
        t.ask(
            Step::Pages,
            "pages::generated",
            false,
            pages::generated(page),
            |_| format!("{} is published", page.id),
        );
    }
    t
}
