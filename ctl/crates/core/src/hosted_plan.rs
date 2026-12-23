//! The hosted plan contract: what a hosted forge asks of the plan store and the merge queue
//! (`ctl-hosted-plan-adapter`, `docs/prototypes/forge-prototype-plan.md` section 6).
//!
//! This module is the wire shapes, their checks and the reads. It opens no store, takes no lock and writes
//! nothing. The HTTP side is `forge_ci::hosted_plan_adapter`. The program that opens a store and writes it is
//! `forgectl-hosted-plan` (`crates/hosted-plan`). A hosted service may not link a ctl crate
//! (`scripts/product-deps.toml`), so it keeps its own copy of the wire shapes, as Platform does for flowd
//! receipts.
//!
//! Each block names its feature of `docs/prototypes/forge-prototype-plan.md` section 6. Those ids are not filed
//! in the plan store.

use std::collections::BTreeMap;
use std::fmt;

use forge_flowd_protocol::forge_host::{
    check_registration, RegisteredWorkflow, ResolvedWorkflow, ReusePredictions,
    WorkflowRegistration,
};
use forge_flowd_protocol::{GateFlowPin, OperationId};
use serde::{Deserialize, Serialize};

use crate::evidence_reuse::digest_lines;
use crate::plan::schema::validate_entity_id;
use crate::{Database, FailedRun, Feature, FeatureStatus, QueueEntry};

/// The name of the contract. A consumer that keeps its own copy of the shapes pins this string.
pub const HOSTED_PLAN_SCHEMA: &str = "forgectl.hosted-plan.v0";

/// Why ctl cannot serve a hosted forge today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedPlanUnsupported {
    /// Batch and queue records live in a node-local sidecar a second writer never sees (`db_batch.rs`).
    RecordsAreNodeLocal,
    /// The queue policy asks for batching, and the serial queue comes first.
    BatchingAfterSerial,
    /// The program was started without a flowd to ask about workflows.
    FlowdNotConfigured,
    /// The flowd it asks was built before the call.
    FlowdLacksCall,
}

impl HostedPlanUnsupported {
    pub fn code(&self) -> &'static str {
        match self {
            HostedPlanUnsupported::RecordsAreNodeLocal => "hosted-plan-records-node-local",
            HostedPlanUnsupported::BatchingAfterSerial => "hosted-plan-batching-after-serial",
            HostedPlanUnsupported::FlowdNotConfigured => "hosted-plan-flowd-not-configured",
            HostedPlanUnsupported::FlowdLacksCall => "hosted-plan-flowd-lacks-call",
        }
    }
}

impl fmt::Display for HostedPlanUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self {
            HostedPlanUnsupported::RecordsAreNodeLocal => {
                "batch and queue records are node-local, so a second writer never sees them"
            }
            HostedPlanUnsupported::BatchingAfterSerial => {
                "the queue is serial first, and batching arrives after it"
            }
            HostedPlanUnsupported::FlowdNotConfigured => {
                "forgectl-hosted-plan was started without --flowd, so it has no flowd to ask"
            }
            HostedPlanUnsupported::FlowdLacksCall => "the flowd behind it is too old for this call",
        };
        write!(f, "{}: {why}", self.code())
    }
}

impl std::error::Error for HostedPlanUnsupported {}

/// Why one call got no reply. Every variant but [`Failed`](Self::Failed) and [`FlowdFailed`](Self::FlowdFailed)
/// changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedPlanError {
    Unsupported(HostedPlanUnsupported),
    /// The call is malformed. The text names the field.
    Invalid(String),
    /// The program serves another project's plan.
    UnknownProject(String),
    UnknownTicket(String),
    /// The ticket was closed as wontfix, which is none of the six states.
    ClosedTicket(String),
    /// The write named a revision that is no longer the ticket's.
    StaleRevision {
        ticket: String,
        current: String,
    },
    /// Another writer saved first. The same call sent again is the whole fix.
    LostWrite(String),
    /// An earlier call used this `call_id` with another body.
    CallIdReused(String),
    /// A rule of the plan refused the call. `code` is stable.
    Refused {
        code: &'static str,
        detail: String,
        retryable: bool,
    },
    /// The caller may not do this at all.
    Forbidden {
        code: &'static str,
        detail: String,
    },
    /// The store, the disk or git failed. Whether the call took effect is unknown.
    Failed(String),
    /// flowd was asked and gave no usable answer. Whether the call took effect is unknown.
    FlowdFailed(String),
}

impl HostedPlanError {
    /// A plain refusal that a repeat does not fix.
    pub fn refused(code: &'static str, detail: impl Into<String>) -> Self {
        HostedPlanError::Refused {
            code,
            detail: detail.into(),
            retryable: false,
        }
    }

    /// The stable name of the refusal.
    pub fn code(&self) -> &'static str {
        match self {
            HostedPlanError::Unsupported(u) => u.code(),
            HostedPlanError::Invalid(_) => "invalid_call",
            HostedPlanError::UnknownProject(_) => "unknown_project",
            HostedPlanError::UnknownTicket(_) => "unknown_ticket",
            HostedPlanError::ClosedTicket(_) => "closed_ticket",
            HostedPlanError::StaleRevision { .. } => "stale_revision",
            HostedPlanError::LostWrite(_) => "lost_write",
            HostedPlanError::CallIdReused(_) => "call_id_reused",
            HostedPlanError::Refused { code, .. } | HostedPlanError::Forbidden { code, .. } => code,
            HostedPlanError::Failed(_) => "plan_store_failed",
            HostedPlanError::FlowdFailed(_) => "flowd_call_failed",
        }
    }

    /// Whether the same call, sent again unchanged, may succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            HostedPlanError::LostWrite(_)
                | HostedPlanError::Failed(_)
                | HostedPlanError::FlowdFailed(_)
                | HostedPlanError::Refused {
                    retryable: true,
                    ..
                }
        )
    }
}

impl fmt::Display for HostedPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostedPlanError::Unsupported(u) => u.fmt(f),
            HostedPlanError::Invalid(why) => write!(f, "invalid call: {why}"),
            HostedPlanError::UnknownProject(id) => write!(f, "this program serves no project {id}"),
            HostedPlanError::UnknownTicket(id) => write!(f, "no ticket {id}"),
            HostedPlanError::ClosedTicket(id) => write!(f, "ticket {id} is closed"),
            HostedPlanError::StaleRevision { ticket, current } => write!(
                f,
                "ticket {ticket} is at revision {current}; read it again before writing"
            ),
            HostedPlanError::LostWrite(why) => {
                write!(
                    f,
                    "another writer saved first, send the same call again: {why}"
                )
            }
            HostedPlanError::CallIdReused(id) => {
                write!(f, "call_id {id} already named another call")
            }
            HostedPlanError::Refused { detail, .. } | HostedPlanError::Forbidden { detail, .. } => {
                f.write_str(detail)
            }
            HostedPlanError::Failed(why) => write!(f, "the plan store failed: {why}"),
            HostedPlanError::FlowdFailed(why) => write!(f, "flowd gave no answer: {why}"),
        }
    }
}

impl std::error::Error for HostedPlanError {}

impl From<HostedPlanUnsupported> for HostedPlanError {
    fn from(u: HostedPlanUnsupported) -> Self {
        HostedPlanError::Unsupported(u)
    }
}

// Plan: ctl-hosted-plan-adapter (forge plan §4.4, §5 ctl)
// Intent: a hosted service opens, edits, reads and closes tickets in a project's plan, with several writers.
// Approach: the plan of record stays forgectl's store. A program ctl owns speaks HTTP to the hosted service, as
//           `flowd_platform_executor` does for flowd, and this module is its contract. Every request carries a
//           `call_id`, so a repeat after a lost reply is the same call. A write names the revision it read.
//           Who asked is a name the service authenticated: this store records it and never checks it.
// Status: implemented, compile only, untested. `forgectl-hosted-plan` serves it (`crates/hosted-plan`), and nothing
//         starts that program. A ticket's `close` is `force-close --merged` only. A criterion is ticked by
//         `complete-checklist-item`, with evidence. An agent cannot drop a ticket: it records a withdrawal request
//         in the handoff, and the owner runs `--wontfix`.
/// The six states a feature moves through. Most are derived, not set by hand (`ctl/docs/prd.md`, P1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostedState {
    Proposed,
    Specced,
    InProgress,
    Coded,
    Qa,
    Merged,
}

impl HostedState {
    /// The hosted state of a feature. `None` for wontfix. A feature merged with open criteria is merged: its
    /// code is on trunk.
    pub fn of(status: FeatureStatus) -> Option<HostedState> {
        Some(match status {
            FeatureStatus::Proposed => HostedState::Proposed,
            FeatureStatus::Specced => HostedState::Specced,
            FeatureStatus::InProgress => HostedState::InProgress,
            FeatureStatus::Coded => HostedState::Coded,
            FeatureStatus::Qa => HostedState::Qa,
            FeatureStatus::MergedPendingCriteria | FeatureStatus::Merged => HostedState::Merged,
            FeatureStatus::Wontfix => return None,
        })
    }
}

/// One HTTP request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedPlanRequest {
    /// [`HOSTED_PLAN_SCHEMA`].
    pub schema: String,
    /// The hosted service's own id for this call. A repeat with the same id is the same call.
    pub call_id: String,
    /// The project whose plan is meant.
    pub project: String,
    pub call: HostedPlanCall,
}

/// One call from a hosted service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HostedPlanCall {
    /// Every ticket that is not merged and not closed.
    ListTickets {},
    ReadTicket {
        ticket: String,
    },
    OpenTicket {
        ticket: String,
        branch: String,
        /// The template's fields, by name.
        fields: BTreeMap<String, String>,
        member: String,
    },
    EditTicket {
        ticket: String,
        revision: String,
        fields: BTreeMap<String, String>,
        member: String,
    },
    CloseTicket {
        ticket: String,
        revision: String,
        member: String,
    },
    /// Tick one acceptance criterion, with what proves it. No other call ticks one.
    CompleteCriterion {
        ticket: String,
        revision: String,
        group: String,
        item: String,
        evidence: String,
        member: String,
    },
    /// Put a ticked criterion back to open. In an ordered group the later ones open with it.
    ReopenCriterion {
        ticket: String,
        revision: String,
        group: String,
        item: String,
        member: String,
    },
    /// Attach or replace what proves a criterion. It ticks nothing.
    SetCriterionEvidence {
        ticket: String,
        revision: String,
        group: String,
        item: String,
        evidence: String,
        member: String,
    },
    /// Ask the owner to drop the ticket. The ticket leaves the line and gives up its claim, and nothing closes.
    RequestWithdrawal {
        ticket: String,
        revision: String,
        reason: String,
        member: String,
    },
    ReadQueue {},
    ReadQueuePolicy {},
    /// Set the project's queue policy. A serial policy with no split budget is the default and takes the setting out.
    SetQueuePolicy {
        policy: QueuePolicy,
        /// Has to be true to store a split budget: every `forgectl` too old to know it then refuses to save this plan.
        #[serde(default)]
        lock_out_older_forgectl: bool,
        member: String,
    },
    QueueEnter {
        ticket: String,
        branch_sha: String,
        /// The agent that entered the ticket. A queue run is filed by the hosted service's own system actor,
        /// and its usage row names this agent.
        entered_by: String,
    },
    QueueLeave {
        ticket: String,
        member: String,
    },
    /// Take a ticket out of the line with an open question. The tickets behind it continue.
    QueuePark {
        ticket: String,
        term: String,
        path: String,
    },
    AnswerQuestion {
        ticket: String,
        term: String,
        resolution_blob: String,
        member: String,
    },
    /// Compose trunk, the tickets ahead of this one in the line, then it. The candidate is a batch record that
    /// `forgectl run-ci queue-<ticket> --batch` runs through flowd.
    ComposeCandidate {
        ticket: String,
    },
    ReadCandidate {
        ticket: String,
    },
    /// Land the candidate by compare-and-swap. flowd has to have passed `candidate_oid`.
    AdmitCandidate {
        ticket: String,
        candidate_oid: String,
        /// The flowd attempt that passed it, by its id. It says where to look and proves nothing: ctl reads that attempt
        /// from flowd and checks its receipt. A program with no landing workflow ignores it and asks flowd's run ledger.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
        member: String,
    },
    /// Whether this plan's trunk already took the candidate on a pass of flowd's. It moves no trunk. A hosted service asks
    /// it before it finishes a landing that was cut off between the two trunks. The age of the pass does not matter here.
    ConfirmLanding {
        ticket: String,
        candidate_oid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
        member: String,
    },
    /// The run of the ticket's candidate failed, so take the ticket out of the line. flowd has to say so itself. The
    /// tickets behind it continue, and nothing lands. One that depends on it stays and waits
    /// (`HostedQueueEntry::waits_for`), and the ones behind that one continue too.
    ParkFailedRun {
        ticket: String,
        candidate_oid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
    },
    ReadQuestion {
        ticket: String,
    },
    /// Register one workflow version with flowd. `flow.digest` is the sha256 of `file`, and it is the version's
    /// name. flowd's policy decides, and a version gets no secret by it. The same bytes give the same version.
    RegisterWorkflow {
        flow: GateFlowPin,
        /// The flow file, byte for byte. A flow file is UTF-8 text.
        file: String,
        member: String,
    },
    /// The manifest digest a run of `version` at `source_oid` has to pin. Nothing runs.
    ResolveWorkflow {
        version: String,
        source_oid: String,
    },
    /// The versions this project registered, newest first.
    ListWorkflows {},
    /// What flowd predicted in shadow about reusing earlier results. Every check still ran.
    ReadReusePredictions {},
}

impl HostedPlanCall {
    /// Whether flowd answers the call. It then reads and writes no plan.
    pub fn is_for_flowd(&self) -> bool {
        matches!(
            self,
            HostedPlanCall::RegisterWorkflow { .. }
                | HostedPlanCall::ResolveWorkflow { .. }
                | HostedPlanCall::ListWorkflows {}
                | HostedPlanCall::ReadReusePredictions {}
        )
    }

    /// Whether the call changes nothing.
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            HostedPlanCall::ListTickets {}
                | HostedPlanCall::ReadCandidate { .. }
                | HostedPlanCall::ReadQuestion { .. }
                | HostedPlanCall::ReadTicket { .. }
                | HostedPlanCall::ReadQueue {}
                | HostedPlanCall::ReadQueuePolicy {}
                | HostedPlanCall::ResolveWorkflow { .. }
                | HostedPlanCall::ListWorkflows {}
                | HostedPlanCall::ReadReusePredictions {}
        )
    }
}

/// One ticket as the store holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTicket {
    pub id: String,
    pub branch: String,
    /// The first line of the feature's problem. forgectl holds no separate title.
    pub title: String,
    pub state: HostedState,
    /// A digest of the ticket's text, so a sync, a claim, a tick or a CI verdict does not move it. A write names the one it read, and a stale one is refused.
    pub revision: String,
    /// The template's fields by name, in the reply to `read-ticket` alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<BTreeMap<String, String>>,
    /// The ticket's criteria, in the reply to `read-ticket` alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Vec<HostedCriterion>>,
    /// The open request to drop the ticket. A new handoff without its line takes the request back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawal: Option<HostedWithdrawal>,
}

/// An agent's request that the owner drop a ticket. It drops nothing, and no dependent is satisfied by it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedWithdrawal {
    pub member: String,
    pub reason: String,
    /// Unix seconds.
    pub requested_at: u64,
}

/// What the handoff line of a request begins with. The rest of the line is the request as JSON.
const WITHDRAWAL_LINE: &str = "Withdrawal request: ";

/// The open request in a handoff.
///
/// A feature's handoff is where forgectl already keeps notes for whoever takes the feature up next, and every
/// `forgectl` keeps it as it is. A key of its own would be lost the first time an older one saved the feature.
pub fn withdrawal_of(handoff: &str) -> Option<HostedWithdrawal> {
    handoff
        .lines()
        .rev()
        .filter_map(|line| line.strip_prefix(WITHDRAWAL_LINE))
        .find_map(|json| serde_json::from_str(json).ok())
}

/// `handoff` with `request` as its one open request.
pub fn with_withdrawal(
    handoff: &str,
    request: &HostedWithdrawal,
) -> Result<String, HostedPlanError> {
    let json =
        serde_json::to_string(request).map_err(|e| HostedPlanError::Failed(e.to_string()))?;
    let mut kept: Vec<&str> = handoff
        .lines()
        .filter(|line| !line.starts_with(WITHDRAWAL_LINE))
        .collect();
    while kept.last().is_some_and(|line| line.trim().is_empty()) {
        kept.pop();
    }
    let mut text = kept.join("\n");
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    Ok(text + WITHDRAWAL_LINE + &json)
}

/// One acceptance criterion. `group` and `item` name it in a write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedCriterion {
    pub group: String,
    pub item: String,
    pub text: String,
    pub done: bool,
    pub completed_by: Option<String>,
    pub completed_at: Option<u64>,
    pub evidence: Option<String>,
}

fn criteria_of(feature: &Feature) -> Vec<HostedCriterion> {
    let mut criteria = Vec::new();
    for group in feature.effective_checklist() {
        for item in group.items {
            criteria.push(HostedCriterion {
                group: group.id.clone(),
                done: item.is_complete(),
                item: item.id,
                text: item.text,
                completed_by: item.completed_by,
                completed_at: item.completed_at,
                evidence: item.evidence,
            });
        }
    }
    criteria
}

/// The fields a hosted ticket may carry: the ones a feature holds. A list is one item per line.
pub const TICKET_FIELDS: [&str; 6] = [
    "problem",
    "criteria",
    "test_plan",
    "handoff",
    "risk",
    "touchpoints",
];

/// The longest `call_id` or `member`.
const MAX_NAME: usize = 256;

/// The fields of one write, read out of the wire's strings. `None` means the call did not name the field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TicketFields {
    pub problem: Option<String>,
    pub criteria: Option<Vec<String>>,
    pub test_plan: Option<Vec<String>>,
    pub handoff: Option<String>,
    pub risk: Option<u8>,
    pub touchpoints: Option<Vec<String>>,
}

impl TicketFields {
    /// An unknown name is refused: a dropped field is a lost write nobody hears about.
    pub fn parse(fields: &BTreeMap<String, String>) -> Result<TicketFields, HostedPlanError> {
        let lines = |text: &str| -> Vec<String> {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        };
        let mut out = TicketFields::default();
        for (name, value) in fields {
            match name.as_str() {
                "problem" if value.trim().is_empty() => {
                    return Err(HostedPlanError::Invalid(
                        "the field problem is blank".into(),
                    ))
                }
                "problem" => out.problem = Some(value.trim().to_string()),
                "criteria" => out.criteria = Some(lines(value)),
                "test_plan" => out.test_plan = Some(lines(value)),
                "handoff" => out.handoff = Some(value.trim_end().to_string()),
                "touchpoints" => out.touchpoints = Some(lines(value)),
                "risk" => {
                    let risk = value.trim().parse::<u8>().ok();
                    match risk.filter(|r| (1..=10).contains(r)) {
                        Some(risk) => out.risk = Some(risk),
                        None => {
                            return Err(HostedPlanError::Invalid(format!(
                                "the field risk is {value:?}, not a number from 1 to 10"
                            )))
                        }
                    }
                }
                other => {
                    return Err(HostedPlanError::Invalid(format!(
                        "the plan holds no field {other:?}; it holds {}",
                        TICKET_FIELDS.join(", ")
                    )))
                }
            }
        }
        Ok(out)
    }

    fn of(feature: &Feature) -> BTreeMap<String, String> {
        [
            ("problem", feature.problem.clone()),
            ("criteria", feature.acceptance_criteria.join("\n")),
            ("test_plan", feature.test_plan.join("\n")),
            ("handoff", feature.agent_handoff.clone()),
            ("risk", feature.risk.to_string()),
            ("touchpoints", feature.expected_touchpoints.join("\n")),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
    }
}

/// One ticket in the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedQueueEntry {
    pub ticket: String,
    pub branch: String,
    pub branch_sha: String,
    /// `None` for an entry `forgectl queue-add` made: it records no agent. A queue run needs one, so a hosted
    /// service must refuse to file for such an entry.
    pub entered_by: Option<String>,
    /// The ticket this one depends on, when that one is neither merged nor able to be in this one's candidate, such as
    /// a parked one. This entry then has no candidate. It keeps its place, and the entries behind it do not wait for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<String>,
}

/// The first dependency of `ticket` that is not merged and not among `ahead`, the tickets its candidate holds before it.
pub fn missing_dependency<'a>(
    db: &'a Database,
    ticket: &str,
    ahead: &[&QueueEntry],
) -> Option<&'a String> {
    db.features.get(ticket)?.dependencies.iter().find(|dep| {
        db.features.get(*dep).is_none_or(|d| !d.status.is_done())
            && !ahead.iter().any(|e| e.feature_id == **dep)
    })
}

/// The line as a hosted service reads it.
fn line_of(db: &Database) -> Vec<HostedQueueEntry> {
    let mut ahead: Vec<&QueueEntry> = Vec::new();
    let mut line = Vec::new();
    for e in &db.merge_queue {
        let waits_for = missing_dependency(db, &e.feature_id, &ahead).cloned();
        if waits_for.is_none() {
            ahead.push(e);
        }
        line.push(HostedQueueEntry {
            ticket: e.feature_id.clone(),
            branch: e.branch.clone(),
            branch_sha: e.branch_sha.clone(),
            entered_by: e.entered_by.clone(),
            waits_for,
        });
    }
    line
}

/// The candidate of one ticket: trunk plus `tickets`, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedCandidate {
    /// The batch record's name, for `forgectl run-ci <name> --batch`.
    pub name: String,
    pub trunk_oid: String,
    pub candidate_oid: String,
    pub tickets: Vec<String>,
    /// `green`, `red` or `untested`, as recorded. An admission asks flowd again.
    pub verdict: String,
    pub landed: bool,
    /// What merged the tickets: `plain-git` or `sharp`. A reader that does not know the field ignores it, and an older
    /// service that does not send it means plain git.
    #[serde(default = "plain_git")]
    pub composer: String,
    /// False for a candidate that can no longer land as it is: it has not landed, and a ticket of it left the line
    /// or entered again at another commit. The queue composes a new one when the ticket is at the head. An older
    /// service that does not send the field means true.
    #[serde(default = "yes")]
    pub current: bool,
}

fn yes() -> bool {
    true
}

fn plain_git() -> String {
    crate::batches::PLAIN_GIT.to_string()
}

/// One conflict that waits for the ticket's agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedQuestion {
    pub ticket: String,
    pub term: String,
    pub path: String,
}

/// The reply to one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HostedPlanReply {
    Tickets {
        tickets: Vec<HostedTicket>,
    },
    Ticket {
        ticket: HostedTicket,
    },
    Queue {
        entries: Vec<HostedQueueEntry>,
    },
    QueuePolicy {
        policy: QueuePolicy,
    },
    QueuePosition {
        position: usize,
    },
    Done {},
    /// `candidate` is `null` when the ticket is in none. `parked` and `moved` name the tickets a composition took
    /// out of the line: the first wait for an answer, the second for their agents to enter them again.
    Candidate {
        candidate: Option<HostedCandidate>,
        parked: Vec<String>,
        moved: Vec<String>,
    },
    /// `failed_run` is there when a failed run took the ticket out of the line. It is no question.
    Question {
        question: Option<HostedQuestion>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_run: Option<FailedRun>,
    },
    Landed {
        trunk_oid: String,
        tickets: Vec<String>,
    },
    /// `registered_by` is the session flowd admitted, not the member who asked.
    Workflow {
        workflow: RegisteredWorkflow,
    },
    ResolvedWorkflow {
        resolved: ResolvedWorkflow,
    },
    /// `more` is true when older versions were left out.
    Workflows {
        workflows: Vec<RegisteredWorkflow>,
        more: bool,
    },
    ReusePredictions {
        predictions: ReusePredictions,
    },
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Check a request's shape, before any store is opened.
pub fn check(request: &HostedPlanRequest) -> Result<(), HostedPlanError> {
    let invalid = |why: String| Err(HostedPlanError::Invalid(why));
    if request.schema != HOSTED_PLAN_SCHEMA {
        return invalid(format!(
            "schema {:?} is not {HOSTED_PLAN_SCHEMA}",
            request.schema
        ));
    }
    let id = |field: &str, value: &str| {
        validate_entity_id(field, value).map_err(HostedPlanError::Invalid)
    };
    id("call", &request.call_id)?;
    if request.call_id.len() > MAX_NAME {
        return invalid(format!("call_id is over {MAX_NAME} bytes"));
    }
    id("project", &request.project)?;
    let named = |field: &str, value: &str| {
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return Err(HostedPlanError::Invalid(format!(
                "{field} is empty or not one line"
            )));
        }
        if value.len() > 4096 || (field == "member" && value.len() > MAX_NAME) {
            return Err(HostedPlanError::Invalid(format!("{field} is too long")));
        }
        Ok(())
    };
    let candidate_at = |ticket: &str, oid: &str, execution: Option<&str>| {
        id("ticket", ticket)?;
        if !is_hex(oid, 40) {
            return Err(HostedPlanError::Invalid(
                "candidate_oid is not a 40-hex commit id".into(),
            ));
        }
        if execution.is_some_and(|e| e.parse::<OperationId>().is_err()) {
            return Err(HostedPlanError::Invalid(
                "execution_id is not an attempt's id".into(),
            ));
        }
        Ok(())
    };
    match &request.call {
        HostedPlanCall::ListTickets {}
        | HostedPlanCall::ReadQueue {}
        | HostedPlanCall::ReadQueuePolicy {}
        | HostedPlanCall::ListWorkflows {}
        | HostedPlanCall::ReadReusePredictions {} => Ok(()),
        HostedPlanCall::RegisterWorkflow { flow, file, member } => {
            named("member", member)?;
            let registration = WorkflowRegistration {
                project_id: request.project.clone(),
                flow: flow.clone(),
                registered_by: member.clone(),
            };
            check_registration(&registration, file.as_bytes())
                .map_err(|e| HostedPlanError::Invalid(e.to_string()))
        }
        HostedPlanCall::ResolveWorkflow {
            version,
            source_oid,
        } => {
            if !GateFlowPin::digest_is_sha256(version) {
                return invalid("version is not `sha256:` and 64 lowercase hex".into());
            }
            if !is_hex(source_oid, 40) && !is_hex(source_oid, 64) {
                return invalid("source_oid is not a full commit id".into());
            }
            Ok(())
        }
        HostedPlanCall::SetQueuePolicy { policy, member, .. } => {
            if let QueuePolicy::Serial {
                split_budget: Some(0),
            } = policy
            {
                return invalid("split_budget is 0, and a split needs at least one run".into());
            }
            named("member", member)
        }
        HostedPlanCall::ReadTicket { ticket }
        | HostedPlanCall::ReadCandidate { ticket }
        | HostedPlanCall::ReadQuestion { ticket }
        | HostedPlanCall::ComposeCandidate { ticket } => id("ticket", ticket),
        HostedPlanCall::AdmitCandidate {
            ticket,
            candidate_oid,
            execution_id,
            member,
        }
        | HostedPlanCall::ConfirmLanding {
            ticket,
            candidate_oid,
            execution_id,
            member,
        } => {
            candidate_at(ticket, candidate_oid, execution_id.as_deref())?;
            named("member", member)
        }
        HostedPlanCall::ParkFailedRun {
            ticket,
            candidate_oid,
            execution_id,
        } => candidate_at(ticket, candidate_oid, execution_id.as_deref()),
        HostedPlanCall::OpenTicket {
            ticket,
            branch,
            member,
            fields,
        } => {
            id("ticket", ticket)?;
            named("branch", branch)?;
            if TicketFields::parse(fields)?.problem.is_none() {
                return invalid("the field problem is missing".into());
            }
            named("member", member)
        }
        HostedPlanCall::EditTicket {
            ticket,
            revision,
            member,
            fields,
        } => {
            id("ticket", ticket)?;
            named("revision", revision)?;
            if fields.is_empty() {
                return invalid("the edit names no field".into());
            }
            TicketFields::parse(fields)?;
            named("member", member)
        }
        HostedPlanCall::CloseTicket {
            ticket,
            revision,
            member,
        } => {
            id("ticket", ticket)?;
            named("revision", revision)?;
            named("member", member)
        }
        HostedPlanCall::CompleteCriterion {
            ticket,
            revision,
            group,
            item,
            evidence,
            member,
        }
        | HostedPlanCall::SetCriterionEvidence {
            ticket,
            revision,
            group,
            item,
            evidence,
            member,
        } => {
            id("ticket", ticket)?;
            named("revision", revision)?;
            named("group", group)?;
            named("item", item)?;
            named("evidence", evidence)?;
            named("member", member)
        }
        HostedPlanCall::ReopenCriterion {
            ticket,
            revision,
            group,
            item,
            member,
        } => {
            id("ticket", ticket)?;
            named("revision", revision)?;
            named("group", group)?;
            named("item", item)?;
            named("member", member)
        }
        HostedPlanCall::RequestWithdrawal {
            ticket,
            revision,
            reason,
            member,
        } => {
            id("ticket", ticket)?;
            named("revision", revision)?;
            named("reason", reason)?;
            named("member", member)
        }
        HostedPlanCall::QueueEnter {
            ticket,
            branch_sha,
            entered_by,
        } => {
            id("ticket", ticket)?;
            if !is_hex(branch_sha, 40) {
                return invalid("branch_sha is not a 40-hex commit id".into());
            }
            named("entered_by", entered_by)
        }
        HostedPlanCall::QueueLeave { ticket, member } => {
            id("ticket", ticket)?;
            named("member", member)
        }
        HostedPlanCall::QueuePark { ticket, term, path } => {
            id("ticket", ticket)?;
            named("path", path)?;
            if !is_hex(term, 64) {
                return invalid("term is not a 64-hex term id".into());
            }
            Ok(())
        }
        HostedPlanCall::AnswerQuestion {
            ticket,
            term,
            resolution_blob,
            member,
        } => {
            id("ticket", ticket)?;
            named("member", member)?;
            if !is_hex(term, 64) || !is_hex(resolution_blob, 40) {
                return invalid("term or resolution_blob is not a hex id".into());
            }
            Ok(())
        }
    }
}

/// The ticket as the contract shows it. `None` for a feature that is wontfix.
pub fn ticket_of(feature: &Feature) -> Option<HostedTicket> {
    let state = HostedState::of(feature.status)?;
    // The ids and texts of the criteria, never their ticks: a tick names a criterion by id, so a caller that read
    // other criteria has to be refused, and two ticks do not refuse each other.
    let checklist: Vec<_> = criteria_of(feature)
        .into_iter()
        .map(|c| (c.group, c.item, c.text))
        .collect();
    // The lists stay lists here, so two items never read as one item with a line break in it.
    let record = serde_json::json!({
        "id": feature.id,
        "branch": feature.branch_name,
        "problem": feature.problem,
        "criteria": feature.acceptance_criteria,
        "checklist": checklist,
        "test_plan": feature.test_plan,
        "handoff": feature.agent_handoff,
        "risk": feature.risk,
        "touchpoints": feature.expected_touchpoints,
        "merged": state == HostedState::Merged,
    });
    Some(HostedTicket {
        id: feature.id.clone(),
        branch: feature.branch_name.clone(),
        title: feature
            .problem
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string(),
        state,
        revision: format!("sha256:{}", digest_lines([record.to_string()])),
        fields: None,
        criteria: None,
        withdrawal: withdrawal_of(&feature.agent_handoff),
    })
}

/// The ticket `id` of `db`, or why there is none. An archived ticket is a stub until the caller thaws it.
pub fn find<'a>(
    db: &'a Database,
    id: &str,
) -> Result<(&'a Feature, HostedTicket), HostedPlanError> {
    let feature = db
        .features
        .get(id)
        .ok_or_else(|| HostedPlanError::UnknownTicket(id.to_string()))?;
    let ticket = ticket_of(feature).ok_or_else(|| HostedPlanError::ClosedTicket(id.to_string()))?;
    Ok((feature, ticket))
}

/// Answer a read from a plan already in memory. A write is not a read, and is refused as one: it needs the
/// store's lock and its compare-and-swap. The queue is this node's own unless the plan is shared
/// ([`require_shared_records`]).
pub fn read(db: &Database, call: &HostedPlanCall) -> Result<HostedPlanReply, HostedPlanError> {
    match call {
        HostedPlanCall::ListTickets {} => {
            let mut tickets = Vec::new();
            for feature in db.features.values() {
                match ticket_of(feature) {
                    Some(ticket) if ticket.state != HostedState::Merged => tickets.push(ticket),
                    _ => {}
                }
            }
            tickets.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(HostedPlanReply::Tickets { tickets })
        }
        HostedPlanCall::ReadTicket { ticket } => {
            let (feature, mut ticket) = find(db, ticket)?;
            ticket.fields = Some(TicketFields::of(feature));
            ticket.criteria = Some(criteria_of(feature));
            Ok(HostedPlanReply::Ticket { ticket })
        }
        HostedPlanCall::ReadQueue {} => Ok(HostedPlanReply::Queue {
            entries: line_of(db),
        }),
        HostedPlanCall::ReadQueuePolicy {} => Ok(HostedPlanReply::QueuePolicy {
            policy: QueuePolicy::of(db),
        }),
        HostedPlanCall::ReadCandidate { ticket } => {
            find(db, ticket)?;
            Ok(HostedPlanReply::Candidate {
                candidate: candidate_of(db, &format!("queue-{ticket}")),
                parked: Vec::new(),
                moved: Vec::new(),
            })
        }
        HostedPlanCall::ReadQuestion { ticket } => {
            find(db, ticket)?;
            let parked = db.parked.get(ticket);
            Ok(HostedPlanReply::Question {
                question: parked
                    .filter(|p| p.failed_run.is_none())
                    .map(|p| HostedQuestion {
                        ticket: p.ticket.clone(),
                        term: p.term.clone(),
                        path: p.path.clone(),
                    }),
                failed_run: parked.and_then(|p| p.failed_run.clone()),
            })
        }
        _ => Err(HostedPlanError::Invalid("the call is not a read".into())),
    }
}

// Plan: flowd-workflow-registration-by-call and flowd-reuse-receipt (forge plan §4.2, §4.6, §5 ctl; decision 5)
// Intent: a hosted service that links no ctl crate registers, resolves and lists workflow versions, and reads what
//         flowd predicted about reuse.
// Approach: four calls of this contract carry flowd's own types (`forge_flowd_protocol::forge_host`). The program
//           passes them to flowd under one enrolled session, and flowd's policy decides. No plan is read or written.
// Status: implemented, compile only, untested. Refused by name unless the program was started with `--flowd`.

// Plan: ctl-shared-batch-and-queue-records (forge plan §4.4 "Gap: many writers", §5 ctl)
// Intent: two writers of one project's plan see the same queue order and the same batch records.
// Approach: `plan::shared` makes the records plan files, under the plan store's own compare-and-swap. The move is
//           made once per plan, by `Database::share_records`, when an operator starts `forgectl-hosted-plan` with
//           `--share-records`. It never happens by itself.
// Status: implemented, compile only, untested.
/// Refuse a plan whose batch and queue records are still one node's own.
pub fn require_shared_records(db: &Database) -> Result<(), HostedPlanUnsupported> {
    if db.records_shared {
        Ok(())
    } else {
        Err(HostedPlanUnsupported::RecordsAreNodeLocal)
    }
}

// Plan: ctl-serial-queue-for-hosted-plan (forge plan §4.5, §5 ctl; working default 2)
// Intent: the forge ships a plain serial queue first, because the measured evidence says it removes the
//         largest cost. Batch size, longest wait and split budget arrive later, per project.
// Approach: a candidate is trunk plus the tickets ahead plus the ticket. `forge_workflow::hosted_queue` composes it
//           through a trait, stores it as a batch record and lands it through the batch path. Only flowd makes one green:
//           by its run ledger, or by a protected attempt that ctl reads and verifies itself (`crate::attempt_proof`). A
//           failed run parks its ticket when the hosted service asks for it. The head of a serial line is a candidate of
//           one ticket, so its failure needs no split: `lanes::split_failed_batch` names it at once and runs nothing.
// Status: implemented for `Serial`, compile only, untested. `Batched` refuses. The split budget is set per project by
//         `set-queue-policy`, and `forgectl queue-split` reads it.
/// A project's queue policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "kebab-case", deny_unknown_fields)]
pub enum QueuePolicy {
    /// One ticket at a time: trunk plus the tickets ahead plus it.
    Serial {
        /// The most flowd runs `forgectl queue-split` spends when nobody names a number. `None` until it is set.
        split_budget: Option<u32>,
    },
    Batched {
        max_batch: u32,
        longest_wait_secs: u64,
        split_budget: u32,
    },
}

impl QueuePolicy {
    /// The policy of `db`'s project. Its one stored setting is the split budget in `plan.yaml`.
    pub fn of(db: &Database) -> QueuePolicy {
        QueuePolicy::Serial {
            split_budget: db.queue_split_budget,
        }
    }

    /// Refuse a policy the queue does not run yet.
    pub fn require_built(self) -> Result<(), HostedPlanUnsupported> {
        match self {
            QueuePolicy::Serial { .. } => Ok(()),
            QueuePolicy::Batched { .. } => Err(HostedPlanUnsupported::BatchingAfterSerial),
        }
    }
}

/// The recorded candidate of batch `name`, as the contract shows it.
pub fn candidate_of(db: &Database, name: &str) -> Option<HostedCandidate> {
    let batch = db.batch(name)?;
    Some(HostedCandidate {
        name: batch.name.clone(),
        trunk_oid: batch.expected_trunk.clone(),
        candidate_oid: batch.tip_commit.clone(),
        tickets: batch.member_ids(),
        verdict: batch.verdict_label().to_string(),
        landed: batch.state == crate::batches::BatchState::Landed,
        composer: batch
            .composer
            .clone()
            .unwrap_or_else(plain_git),
        // The same rule `queue.land` refuses by (`line_changed`): each ticket is in the line at the commit merged.
        current: batch.state == crate::batches::BatchState::Landed
            || batch.members.iter().all(|m| {
                db.merge_queue
                    .iter()
                    .any(|e| e.feature_id == m.id && e.branch_sha == m.branch_sha)
            }),
    })
}
