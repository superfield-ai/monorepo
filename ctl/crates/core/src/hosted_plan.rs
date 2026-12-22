//! The hosted plan contract: what a hosted forge asks of the plan store and the merge queue. Hero Pass candidate
//! (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! No forgectl verb, no workctl path and no flowd handler reads this module. It opens no store, takes no lock
//! and writes nothing. The HTTP side is `forge_ci::hosted_plan_adapter`, which holds these shapes behind a
//! routing function and has no listener. A hosted service may not link a ctl crate
//! (`scripts/product-deps.toml`), so it keeps its own copy of the wire shapes, as Platform does for flowd
//! receipts.
//!
//! Each block names its feature of `docs/prototypes/forge-prototype-plan.md` section 6. Those ids are not filed
//! in the plan store.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::evidence_reuse::digest_lines;
use crate::plan::schema::validate_entity_id;
use crate::{Database, Feature, FeatureStatus};

/// The name of the contract. A consumer that keeps its own copy of the shapes pins this string.
pub const HOSTED_PLAN_SCHEMA: &str = "forgectl.hosted-plan.v0";

/// Why ctl cannot serve a hosted forge today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedPlanUnsupported {
    /// The adapter program is not built, so no hosted call reaches a plan store.
    NoWayIn,
    /// Batch and queue records live in a node-local sidecar a second writer never sees (`db_batch.rs`).
    RecordsAreNodeLocal,
    /// `lanes::split_failed_batch` is written and has no caller.
    SplitNotWired,
    /// The queue policy asks for batching, and the serial queue comes first.
    BatchingAfterSerial,
}

impl HostedPlanUnsupported {
    pub fn code(&self) -> &'static str {
        match self {
            HostedPlanUnsupported::NoWayIn => "hosted-plan-no-way-in",
            HostedPlanUnsupported::RecordsAreNodeLocal => "hosted-plan-records-node-local",
            HostedPlanUnsupported::SplitNotWired => "hosted-plan-split-not-wired",
            HostedPlanUnsupported::BatchingAfterSerial => "hosted-plan-batching-after-serial",
        }
    }
}

impl fmt::Display for HostedPlanUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self {
            HostedPlanUnsupported::NoWayIn => {
                "no adapter program opens a plan store for a hosted service"
            }
            HostedPlanUnsupported::RecordsAreNodeLocal => {
                "batch and queue records are node-local, so a second writer never sees them"
            }
            HostedPlanUnsupported::SplitNotWired => {
                "the split of a failed batch is written and not wired, so a person composes the smaller batch"
            }
            HostedPlanUnsupported::BatchingAfterSerial => {
                "the queue is serial first, and batching arrives after it"
            }
        };
        write!(f, "{}: {why}", self.code())
    }
}

impl std::error::Error for HostedPlanUnsupported {}

/// Why one call got no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedPlanError {
    Unsupported(HostedPlanUnsupported),
    /// The call is malformed. The text names the field.
    Invalid(String),
    UnknownTicket(String),
    /// The ticket was closed as wontfix, which is none of the six states.
    ClosedTicket(String),
}

impl fmt::Display for HostedPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostedPlanError::Unsupported(u) => u.fmt(f),
            HostedPlanError::Invalid(why) => write!(f, "invalid call: {why}"),
            HostedPlanError::UnknownTicket(id) => write!(f, "no ticket {id}"),
            HostedPlanError::ClosedTicket(id) => write!(f, "ticket {id} is closed"),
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
// Status: the shapes, `check` and `read` are implemented and untested. `read` projects a plan already in memory
//         and is called by nothing. Every write refuses with `NoWayIn`, and so does the adapter.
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
    ReadQueue {},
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
}

impl HostedPlanCall {
    /// Whether the call changes nothing.
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            HostedPlanCall::ListTickets {}
                | HostedPlanCall::ReadTicket { .. }
                | HostedPlanCall::ReadQueue {}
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
    /// A digest of the whole record. A write names the one it read, and a stale one is refused.
    pub revision: String,
}

/// One ticket in the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedQueueEntry {
    pub ticket: String,
    pub branch: String,
    pub branch_sha: String,
    /// `None` for an entry today's queue verbs made: they record no agent. A queue run needs one, so a hosted
    /// service must refuse to file for such an entry.
    pub entered_by: Option<String>,
}

/// The reply to one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HostedPlanReply {
    Tickets { tickets: Vec<HostedTicket> },
    Ticket { ticket: HostedTicket },
    Queue { entries: Vec<HostedQueueEntry> },
    QueuePosition { position: usize },
    Done {},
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
    id("project", &request.project)?;
    let named = |field: &str, value: &str| {
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return Err(HostedPlanError::Invalid(format!(
                "{field} is empty or not one line"
            )));
        }
        Ok(())
    };
    match &request.call {
        HostedPlanCall::ListTickets {} | HostedPlanCall::ReadQueue {} => Ok(()),
        HostedPlanCall::ReadTicket { ticket } => id("ticket", ticket),
        HostedPlanCall::OpenTicket {
            ticket,
            branch,
            member,
            ..
        } => {
            id("ticket", ticket)?;
            named("branch", branch)?;
            named("member", member)
        }
        HostedPlanCall::EditTicket {
            ticket,
            revision,
            member,
            ..
        }
        | HostedPlanCall::CloseTicket {
            ticket,
            revision,
            member,
        } => {
            id("ticket", ticket)?;
            named("revision", revision)?;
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

fn ticket_of(feature: &Feature, state: HostedState) -> Result<HostedTicket, HostedPlanError> {
    // Through a `Value`, so the keys are sorted and the digest does not depend on field order.
    let record = serde_json::to_value(feature)
        .map_err(|e| HostedPlanError::Invalid(format!("feature {}: {e}", feature.id)))?;
    Ok(HostedTicket {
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
    })
}

/// Answer a read from a plan already in memory. A write is refused: it needs the store's lock and its
/// compare-and-swap. The queue it reports is this node's own, so a second node may hold another one
/// ([`require_shared_records`]).
pub fn read(db: &Database, call: &HostedPlanCall) -> Result<HostedPlanReply, HostedPlanError> {
    match call {
        HostedPlanCall::ListTickets {} => {
            let mut tickets = Vec::new();
            for feature in db.features.values() {
                match HostedState::of(feature.status) {
                    None | Some(HostedState::Merged) => {}
                    Some(state) => tickets.push(ticket_of(feature, state)?),
                }
            }
            tickets.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(HostedPlanReply::Tickets { tickets })
        }
        HostedPlanCall::ReadTicket { ticket } => {
            let feature = db
                .features
                .get(ticket)
                .ok_or_else(|| HostedPlanError::UnknownTicket(ticket.clone()))?;
            let state = HostedState::of(feature.status)
                .ok_or_else(|| HostedPlanError::ClosedTicket(ticket.clone()))?;
            Ok(HostedPlanReply::Ticket {
                ticket: ticket_of(feature, state)?,
            })
        }
        HostedPlanCall::ReadQueue {} => Ok(HostedPlanReply::Queue {
            entries: db
                .merge_queue
                .iter()
                .map(|e| HostedQueueEntry {
                    ticket: e.feature_id.clone(),
                    branch: e.branch.clone(),
                    branch_sha: e.branch_sha.clone(),
                    entered_by: None,
                })
                .collect(),
        }),
        _ => Err(HostedPlanUnsupported::NoWayIn.into()),
    }
}

// Plan: ctl-shared-batch-and-queue-records (forge plan §4.4 "Gap: many writers", §5 ctl)
// Intent: two writers of one project's plan see the same queue order and the same batch records.
// Approach: the records move out of the node-local sidecar into the plan store's own compare-and-swap. An entry
//           gains the agent that entered it, which `types::QueueEntry` does not hold today.
// Status: refuses. `require_shared_records` always refuses.
/// Whether batch and queue records are visible to every writer. Always refused.
pub fn require_shared_records() -> Result<(), HostedPlanUnsupported> {
    Err(HostedPlanUnsupported::RecordsAreNodeLocal)
}

// Plan: ctl-serial-queue-for-hosted-plan (forge plan §4.5, §5 ctl; working default 2)
// Intent: the forge ships a plain serial queue first, because the measured evidence says it removes the
//         largest cost. Batch size, longest wait and split budget arrive later, per project.
// Approach: under the serial policy the ticket under test is the head of the line, so its candidate is trunk
//           plus that ticket. The tickets ahead of it have landed or left. The batched policy would hand a failed
//           batch to `lanes::split_failed_batch` with the project's budget and run each subset afresh.
// Status: `next_candidate` is implemented for `Serial` and untested. It reads the order it is given and refuses
//         `Batched`. Nothing calls it.
/// A project's queue policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueuePolicy {
    /// One ticket at a time: trunk plus the head of the queue.
    Serial,
    Batched {
        max_batch: u32,
        longest_wait_secs: u64,
        split_budget: u32,
    },
}

/// The members of the next candidate, in order, under `policy`. Empty when the line is empty.
pub fn next_candidate(
    policy: QueuePolicy,
    line: &[HostedQueueEntry],
) -> Result<&[HostedQueueEntry], HostedPlanUnsupported> {
    match policy {
        QueuePolicy::Serial => Ok(&line[..line.len().min(1)]),
        QueuePolicy::Batched { .. } => Err(HostedPlanUnsupported::BatchingAfterSerial),
    }
}

// Plan: ctl-failed-batch-split-wired (forge plan §4.5 "Gap: splitting")
// Intent: a failed batch splits by itself, and each split is checked again.
// Approach: the queue calls `lanes::split_failed_batch` with the project's split budget.
// Status: refuses. The split is written in `lanes.rs` and has no caller.
/// Whether a failed batch is split by the queue itself. Always refused.
pub fn require_wired_split() -> Result<(), HostedPlanUnsupported> {
    Err(HostedPlanUnsupported::SplitNotWired)
}
