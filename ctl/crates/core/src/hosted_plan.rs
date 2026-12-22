//! What a hosted forge asks of the plan store and the merge queue. Hero Pass scaffold
//! (`docs/prototypes/forge-hero-pass/README.md`): a call contract and named refusals.
//!
//! No forgectl verb, no workctl path and no flowd handler reads this module. It opens no store, takes no lock
//! and writes nothing. The rows are the first three of the ctl table of
//! `docs/prototypes/forge-prototype-plan.md` section 5.
//!
//! The contract is a set of plain serde shapes on purpose. A hosted service may not link a ctl crate
//! (`scripts/product-deps.toml`), so it would speak these shapes over a process boundary and keep its own copy
//! of them, as Platform does for flowd receipts.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The name of the contract. A consumer that keeps its own copy of the shapes pins this string.
pub const HOSTED_PLAN_SCHEMA: &str = "forgectl.hosted-plan.v0";

/// Why ctl cannot serve a hosted forge today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedPlanUnsupported {
    /// forgectl has no daemon and no API, and `multimaster-forge.md` rules a `forgectl serve` out.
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
                "forgectl has no daemon and no API, so a hosted service has no way in to the plan store"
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

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 1 (a plan store a hosted service can read and
//       write without linking a ctl crate); §4.4
// Intent: a hosted service opens, edits, reads and closes tickets in a project's plan, with several writers.
// Approach: one call in, one reply out, both as JSON, so the service runs forgectl as a program per call or
//           speaks to a later daemon without a link. The plan draft does not choose between that and a store
//           of Platform's own that follows this schema. The states are forgectl's six.
// Status: proposed scaffold; not yet implemented. `serve` always refuses with `NoWayIn`. The shapes are a
//         proposal and no forgectl output matches them yet.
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

/// One call from a hosted service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HostedPlanCall {
    ListTickets {
        project: String,
    },
    ReadTicket {
        project: String,
        ticket: String,
    },
    OpenTicket {
        project: String,
        branch: String,
        title: String,
        template: Option<String>,
        /// Who asked. The service authenticated them, and this store only records the name.
        member: String,
    },
    CloseTicket {
        project: String,
        ticket: String,
        member: String,
    },
    /// Declared path overlaps between open tickets, as forgectl already reports them between features.
    ReadOverlaps {
        project: String,
        ticket: String,
    },
    QueueEnter {
        project: String,
        ticket: String,
        branch_sha: String,
        member: String,
    },
    QueueLeave {
        project: String,
        ticket: String,
        member: String,
    },
    ReadQueue {
        project: String,
    },
}

/// One ticket as the store holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTicket {
    pub id: String,
    pub branch: String,
    pub title: String,
    pub state: HostedState,
    /// The plan revision this was read at. A write names it, and a stale one is refused.
    pub revision: String,
}

/// The reply to one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HostedPlanReply {
    Tickets { tickets: Vec<HostedTicket> },
    Ticket { ticket: HostedTicket },
    Overlaps { with: Vec<(String, Vec<String>)> },
    Queue { order: Vec<String> },
    QueuePosition { position: usize },
    Done,
}

/// Serve one call from a hosted service. Always refused.
pub fn serve(_call: &HostedPlanCall) -> Result<HostedPlanReply, HostedPlanUnsupported> {
    Err(HostedPlanUnsupported::NoWayIn)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 2 (batch and queue records that every writer
//       sees); §4.4
// Intent: two writers of one project's plan see the same queue order and the same batch records.
// Approach: the records move out of the node-local sidecar into the plan store's own compare-and-swap, or
//           into a store the hosted service owns.
// Status: proposed scaffold; not yet implemented. `require_shared_records` always refuses.
/// Whether batch and queue records are visible to every writer. Always refused.
pub fn require_shared_records() -> Result<(), HostedPlanUnsupported> {
    Err(HostedPlanUnsupported::RecordsAreNodeLocal)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 3 (a serial queue first, then the failed-batch
//       split wired); §4.5; working default 2
// Intent: the forge ships a plain serial queue first, because the measured evidence says it removes the
//         largest cost. Batch size, longest wait and split budget arrive later, per project.
// Approach: the serial policy picks the head of the queue and nothing else. The batched policy would hand a
//           failed batch to `lanes::split_failed_batch` with the project's budget and run each subset afresh.
// Status: proposed scaffold; not yet implemented. `next_candidate` returns the head for `Serial`, which is
//         a plain read of the order it is given, and refuses `Batched`. Nothing calls it.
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

/// The members of the next candidate, in order, under `policy`.
pub fn next_candidate(
    policy: QueuePolicy,
    order: &[String],
) -> Result<Vec<String>, HostedPlanUnsupported> {
    match policy {
        QueuePolicy::Serial => Ok(order.iter().take(1).cloned().collect()),
        QueuePolicy::Batched { .. } => Err(HostedPlanUnsupported::BatchingAfterSerial),
    }
}

/// Whether a failed batch is split by the queue itself. Always refused: the split has no caller.
pub fn require_wired_split() -> Result<(), HostedPlanUnsupported> {
    Err(HostedPlanUnsupported::SplitNotWired)
}
