//! Tickets, templates, write sets and overlaps (forge plan §4.4).

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use super::members::Command;
use super::{Component, ForgeError, ProjectRef, Unsupported};

// Plan: platform-forge-tickets (forge plan §4.4, §4.10 Tickets; working default 1)
// Intent: a hosted plan per project, written by several team members. A ticket is the issue and the pull request
//         in one, and moves through forgectl's six states.
// Approach: `PlanStore` is the one seam. The plan of record is forgectl's store, reached through an adapter
//           program ctl owns (`ctl-hosted-plan-adapter`). `plan_client::HostedPlanClient` is this side of that
//           HTTP contract. Platform keeps no plan of its own.
//           A criterion is ticked with evidence, by forgectl's checklist commands and nothing else. An agent
//           asks for a withdrawal. Only the owner drops a ticket.
// Status: implemented, compile only, untested. `src/forge_worker.rs` calls it for the ticket routes when the forge is
//         on. An operator starts ctl's program `forgectl-hosted-plan`, one per project, and names its address in the
//         forge configuration (`config.rs`). A project with no address refuses by name. `flow::Unbuilt` still
//         refuses every ticket call of the review walk.
/// The six states. Most are derived, not set by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

    pub fn parse(text: &str) -> Option<TicketState> {
        TicketState::ALL.into_iter().find(|s| s.as_str() == text)
    }
}

/// One field of a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateField {
    pub name: String,
    pub required: bool,
}

/// What a project asks a ticket to say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub name: String,
    pub fields: Vec<TemplateField>,
}

/// The largest value one field holds.
pub const MAX_FIELD_BYTES: usize = 64 * 1024;
const MAX_TEMPLATE_FIELDS: usize = 32;

/// The fields of the default template: the ones forgectl already holds for a feature. Only `problem` is needed to
/// open a ticket. The rest decide whether forgectl calls it specced.
pub const DEFAULT_TEMPLATE_FIELDS: [&str; 6] = [
    "problem",
    "criteria",
    "test_plan",
    "handoff",
    "risk",
    "touchpoints",
];

impl Template {
    pub fn default_fields() -> Template {
        Template {
            name: "default".to_string(),
            fields: DEFAULT_TEMPLATE_FIELDS
                .iter()
                .map(|name| TemplateField {
                    name: name.to_string(),
                    required: *name == "problem",
                })
                .collect(),
        }
    }

    /// Everything wrong with the template itself.
    pub fn errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.name.trim().is_empty() {
            errors.push("the template has no name".to_string());
        }
        if self.fields.is_empty() || self.fields.len() > MAX_TEMPLATE_FIELDS {
            errors.push(format!("a template has 1 to {MAX_TEMPLATE_FIELDS} fields"));
        }
        let mut seen = BTreeSet::new();
        for field in &self.fields {
            let plain = field.name.starts_with(|c: char| c.is_ascii_lowercase())
                && field.name.len() <= 64
                && field
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if !plain {
                errors.push(format!("{:?} is not a field name", field.name));
            }
            if !seen.insert(&field.name) {
                errors.push(format!("the field {:?} appears twice", field.name));
            }
        }
        errors
    }

    /// Everything wrong with a ticket's fields under this template. An unknown field is an error, as on every
    /// Platform request.
    pub fn check(&self, fields: &BTreeMap<String, String>) -> Vec<String> {
        let mut errors = self.errors();
        for field in self.fields.iter().filter(|f| f.required) {
            if fields.get(&field.name).is_none_or(|v| v.trim().is_empty()) {
                errors.push(format!("the field {:?} is missing", field.name));
            }
        }
        errors.extend(self.check_named(fields));
        errors
    }

    /// Everything wrong with the fields an edit names. An edit may leave any field out.
    pub fn check_named(&self, fields: &BTreeMap<String, String>) -> Vec<String> {
        let mut errors = Vec::new();
        for (name, value) in fields {
            if !self.fields.iter().any(|f| f.name == *name) {
                errors.push(format!("the template has no field {name:?}"));
            }
            if value.len() > MAX_FIELD_BYTES {
                errors.push(format!(
                    "the field {name:?} is over {MAX_FIELD_BYTES} bytes"
                ));
            }
        }
        errors
    }
}

/// A ticket to open for a pushed branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTicket {
    pub project: ProjectRef,
    /// The ticket's id, which forgectl takes from the caller.
    pub id: String,
    pub branch: String,
    pub fields: BTreeMap<String, String>,
}

/// One ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub id: String,
    pub branch: String,
    /// The first line of the ticket's problem. forgectl holds no separate title.
    pub title: String,
    pub state: TicketState,
    /// The revision this was read at. A write names it, and a stale one is refused.
    pub revision: String,
    /// The open request that the owner drop this ticket. The ticket is still open, and so is what depends on it.
    pub withdrawal: Option<Withdrawal>,
}

/// One ticket at the revision its writer read. A write needs no more of a ticket than this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TicketAt<'a> {
    pub id: &'a str,
    pub revision: &'a str,
}

impl Ticket {
    pub fn at(&self) -> TicketAt<'_> {
        TicketAt {
            id: &self.id,
            revision: &self.revision,
        }
    }
}

/// The name of one acceptance criterion of a ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CriterionAt<'a> {
    pub group: &'a str,
    pub item: &'a str,
}

/// One ticket with everything the plan service tells about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketDetail {
    pub ticket: Ticket,
    /// The template's fields by name.
    pub fields: BTreeMap<String, String>,
    pub criteria: Vec<Criterion>,
}

/// An agent's request that the owner drop a ticket.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Withdrawal {
    pub member: String,
    pub reason: String,
    /// Unix seconds.
    pub requested_at: u64,
}

/// One acceptance criterion of a ticket. `group` and `item` name it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Criterion {
    pub group: String,
    pub item: String,
    pub text: String,
    pub done: bool,
    pub completed_by: Option<String>,
    pub completed_at: Option<u64>,
    /// What proves it. ctl records it and checks none of it.
    pub evidence: Option<String>,
}

/// The hosted plan of a project. Every write takes a `Command`, so a browser can make none.
pub trait PlanStore {
    fn open(&self, by: &Command, ticket: &OpenTicket) -> Result<Ticket, ForgeError>;
    fn edit(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        fields: &BTreeMap<String, String>,
    ) -> Result<Ticket, ForgeError>;
    fn close(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
    ) -> Result<(), ForgeError>;
    fn read(&self, project: &ProjectRef, id: &str) -> Result<Ticket, ForgeError>;
    fn criteria(&self, project: &ProjectRef, id: &str) -> Result<Vec<Criterion>, ForgeError>;
    /// A ticket with its fields and criteria, from one read.
    fn detail(&self, project: &ProjectRef, id: &str) -> Result<TicketDetail, ForgeError>;
    /// Tick `criterion`. `evidence` says what proves it, and a blank one is refused.
    fn complete_criterion(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        criterion: CriterionAt<'_>,
        evidence: &str,
    ) -> Result<Ticket, ForgeError>;
    fn reopen_criterion(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        criterion: CriterionAt<'_>,
    ) -> Result<Ticket, ForgeError>;
    /// Attach or replace what proves `criterion`. It ticks nothing.
    fn set_criterion_evidence(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        criterion: CriterionAt<'_>,
        evidence: &str,
    ) -> Result<Ticket, ForgeError>;
    /// Take the ticket out of the queue, give up its claim, and ask the owner to drop it.
    fn request_withdrawal(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        reason: &str,
    ) -> Result<Ticket, ForgeError>;
    /// Every ticket that is not merged and not closed.
    fn open_tickets(&self, project: &ProjectRef) -> Result<Vec<Ticket>, ForgeError>;
}

// Plan: platform-forge-tickets (forge plan §4.9 step 3, §4.0; working default 5)
// Intent: Platform computes a ticket's write set and warns when another open ticket writes the same paths.
// Approach: a write set from pushed commits is exact, at path level (`queue::SharpEngine::write_set`). Reads are
//           unknown for a plain push, so a warning uses writes only.
// Status: implemented, compile only, untested. `src/forge_worker.rs` serves both when the forge is on.
/// The paths a ticket's commits change since they left trunk. Path level only.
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
pub(super) fn unbuilt() -> ForgeError {
    Unsupported::new(
        "forge_plan_store_unbuilt",
        Component::Ctl,
        "ctl-hosted-plan-adapter",
    )
    .into()
}
