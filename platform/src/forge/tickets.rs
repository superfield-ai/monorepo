//! Plan section 4.4: tickets, the hosted plan, write sets and overlaps.

use std::collections::BTreeSet;

use super::members::Member;
use super::{Component, ProjectRef, Unsupported};

/// The contract a hosted plan store speaks. A copy of `forge_core::hosted_plan::HOSTED_PLAN_SCHEMA`: Platform
/// links no ctl crate (`scripts/product-deps.toml`), so it pins the name and keeps its own shapes.
pub const HOSTED_PLAN_SCHEMA: &str = "forgectl.hosted-plan.v0";

// Plan: docs/prototypes/forge-prototype-plan.md §4.4 "Adds", "Gap: no way in" and "Gap: many writers"; §4.10
//       Tickets; §5 ctl rows 1 and 2; working default 1
// Intent: a hosted plan per project, written by several team members. A ticket is the issue and the pull
//         request in one, and moves through forgectl's six states.
// Approach: `PlanStore` is the one seam. Behind it sits either Platform's own store that follows forgectl's
//           schema, or forgectl run as a program per call over `HOSTED_PLAN_SCHEMA`. The plan draft does not
//           choose, and neither does this trait.
// Status: proposed scaffold; not yet implemented. Nothing implements `PlanStore` but `flow::Unbuilt`.
/// The six states. Most are derived, not set by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketState {
    Proposed,
    Specced,
    InProgress,
    Coded,
    Qa,
    Merged,
}

impl TicketState {
    pub const ALL: [TicketState; 6] = [
        TicketState::Proposed,
        TicketState::Specced,
        TicketState::InProgress,
        TicketState::Coded,
        TicketState::Qa,
        TicketState::Merged,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TicketState::Proposed => "proposed",
            TicketState::Specced => "specced",
            TicketState::InProgress => "in-progress",
            TicketState::Coded => "coded",
            TicketState::Qa => "qa",
            TicketState::Merged => "merged",
        }
    }
}

/// The fields of the default template: the ones forgectl already holds for a feature.
pub const DEFAULT_TEMPLATE_FIELDS: [&str; 6] = [
    "problem",
    "criteria",
    "test_plan",
    "handoff",
    "risk",
    "touchpoints",
];

/// A ticket to open for a pushed branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTicket {
    pub project: ProjectRef,
    pub repository: String,
    pub branch: String,
    pub title: String,
    /// A project's own template, or `None` for the default fields.
    pub template: Option<String>,
}

/// One ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub id: String,
    pub project: ProjectRef,
    pub repository: String,
    pub branch: String,
    pub title: String,
    pub state: TicketState,
    /// The full object id of the branch head the ticket was last read at.
    pub head_oid: String,
}

/// The hosted plan of a project.
pub trait PlanStore {
    /// Open a ticket. The caller must be an agent (`members::require_agent`).
    fn open(&self, by: &Member, ticket: &OpenTicket) -> Result<Ticket, Unsupported>;
    fn read(&self, project: &ProjectRef, id: &str) -> Result<Ticket, Unsupported>;
    /// Every ticket that is not merged.
    fn open_tickets(&self, project: &ProjectRef) -> Result<Vec<Ticket>, Unsupported>;
    fn close(&self, by: &Member, project: &ProjectRef, id: &str) -> Result<(), Unsupported>;
}

// Plan: docs/prototypes/forge-prototype-plan.md §4.9 step 3; §4.0 (the write set of a plain push is its tree
//       diff); working default 5
// Intent: Platform computes a ticket's write set and warns when another open ticket writes the same paths.
// Approach: a write set from pushed commits is exact, at path level. Reads are unknown for a plain push, so
//           a warning uses writes only, and the absence of a warning never proves two tickets independent.
// Status: `overlaps` is a plain set intersection and is complete as far as it goes. Computing a write set is
//         `queue::MergeEngine::write_set`, a proposed scaffold; not yet implemented.
/// The paths a ticket's commits change against trunk. Path level only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteSet {
    pub paths: BTreeSet<String>,
}

/// Paths another open ticket also writes. A warning, never a refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlap {
    pub other_ticket: String,
    pub paths: Vec<String>,
}

/// The overlaps of `mine` with each other ticket's write set. An empty answer is not proof of independence.
pub fn overlaps(mine: &WriteSet, others: &[(String, WriteSet)]) -> Vec<Overlap> {
    others
        .iter()
        .filter_map(|(id, theirs)| {
            let paths: Vec<String> = mine.paths.intersection(&theirs.paths).cloned().collect();
            (!paths.is_empty()).then(|| Overlap {
                other_ticket: id.clone(),
                paths,
            })
        })
        .collect()
}

/// The refusal every unbuilt plan call gives.
pub(super) fn unbuilt() -> Unsupported {
    Unsupported::new(
        "forge_plan_store_unbuilt",
        Component::Ctl,
        "§5 ctl: a plan store a hosted service can read and write without linking a ctl crate",
    )
    .because(format!("no store speaks {HOSTED_PLAN_SCHEMA}"))
}
