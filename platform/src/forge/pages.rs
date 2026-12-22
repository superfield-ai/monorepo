//! Plan section 4.8: four read-only pages, each drawn from a page model.

use melt_ui::read_only_page::{EntityModel, FieldModel, ReadOnlyPageModel, ViewModel};

use super::api::{self, Effect};
use super::{Component, Unsupported};

// Plan: docs/prototypes/forge-prototype-plan.md §4.8; decisions 1, 6 and 7; §5 Platform's own work (the four
//       pages and their page model) and Melt row 2; §6 (PRD: the onboarding page is the one fixed surface)
// Intent: CODE, CI, TICKETS and QUEUE, monospace and read-only, fixed for the prototype and generated later.
// Approach: each page is a `melt_ui::read_only_page::ReadOnlyPageModel`: catalog entities, their fields and
//           table views. The model has no action type, so a page cannot hold a control that changes state.
//           A fixed renderer would draw the model today. `generated` would hand the same model to Melt for a
//           Chord surface.
// Status: proposed scaffold; not yet implemented. No route serves a page, no renderer exists, and
//         `generated` always refuses. The entities are not in the catalog: the browser catalog still holds
//         no project data.
const fn field(name: &'static str, label: &'static str) -> FieldModel {
    FieldModel { name, label }
}

/// CODE: branches, then the commits of one. A commit shows its short id and subject only (decision 7).
pub const CODE: ReadOnlyPageModel = ReadOnlyPageModel {
    id: "code",
    title: "CODE",
    entities: &[
        EntityModel {
            name: "Branch",
            read_operation: "code.branches",
            fields: &[field("name", "branch"), field("head_short_id", "head"), field("head_subject", "subject")],
        },
        EntityModel {
            name: "Commit",
            read_operation: "code.commits",
            fields: &[field("short_id", "commit"), field("subject", "subject")],
        },
    ],
    views: &[
        ViewModel { id: "branches", title: "branches", entity: "Branch", columns: &["name", "head_short_id", "head_subject"], opens: Some("commits") },
        ViewModel { id: "commits", title: "commits", entity: "Commit", columns: &["short_id", "subject"], opens: None },
    ],
};

/// CI: workflows, then runs, then one result. No logs.
pub const CI: ReadOnlyPageModel = ReadOnlyPageModel {
    id: "ci",
    title: "CI",
    entities: &[
        EntityModel {
            name: "Workflow",
            read_operation: "workflows.list",
            fields: &[field("name", "workflow"), field("digest", "digest"), field("path", "path")],
        },
        EntityModel {
            name: "Run",
            read_operation: "ci.runs",
            fields: &[field("commit_short_id", "commit"), field("workflow_digest", "workflow"), field("view", "result")],
        },
    ],
    views: &[
        ViewModel { id: "workflows", title: "workflows", entity: "Workflow", columns: &["name", "digest", "path"], opens: Some("runs") },
        ViewModel { id: "runs", title: "runs", entity: "Run", columns: &["commit_short_id", "workflow_digest", "view"], opens: None },
    ],
};

/// TICKETS: one table, grouped by the six states.
pub const TICKETS: ReadOnlyPageModel = ReadOnlyPageModel {
    id: "tickets",
    title: "TICKETS",
    entities: &[EntityModel {
        name: "Ticket",
        read_operation: "tickets.list",
        fields: &[field("id", "ticket"), field("title", "title"), field("state", "state"), field("branch", "branch")],
    }],
    views: &[ViewModel { id: "tickets", title: "tickets", entity: "Ticket", columns: &["state", "id", "title", "branch"], opens: None }],
};

/// QUEUE: the line, the open questions, and what the cache saved.
pub const QUEUE: ReadOnlyPageModel = ReadOnlyPageModel {
    id: "queue",
    title: "QUEUE",
    entities: &[
        EntityModel {
            name: "QueueEntry",
            read_operation: "queue.read",
            fields: &[field("ticket", "ticket"), field("branch", "branch"), field("head_short_id", "head")],
        },
        EntityModel {
            name: "Question",
            read_operation: "queue.question",
            fields: &[field("ticket", "ticket"), field("path", "path"), field("term", "question")],
        },
        EntityModel {
            name: "CacheStats",
            read_operation: "cache.stats",
            fields: &[field("bytes", "store bytes"), field("hits", "hits"), field("misses", "misses")],
        },
    ],
    views: &[
        ViewModel { id: "waiting", title: "waiting", entity: "QueueEntry", columns: &["ticket", "branch", "head_short_id"], opens: Some("questions") },
        ViewModel { id: "questions", title: "needs an answer", entity: "Question", columns: &["ticket", "path", "term"], opens: None },
        ViewModel { id: "cache", title: "cache", entity: "CacheStats", columns: &["bytes", "hits", "misses"], opens: None },
    ],
};

/// The four pages.
pub const PAGES: [&ReadOnlyPageModel; 4] = [&CODE, &CI, &TICKETS, &QUEUE];

/// Everything wrong with the page models as data: a broken reference inside a model, an entity whose read is
/// not in `api::OPERATIONS`, or one whose read is a command. An empty answer says the table and the models
/// agree. It says nothing about a route, which does not exist.
pub fn model_errors() -> Vec<String> {
    let mut errors = Vec::new();
    for page in PAGES {
        errors.extend(page.shape_errors().into_iter().map(|e| format!("{}: {e}", page.id)));
        for entity in page.entities {
            match api::operation(entity.read_operation) {
                None => errors.push(format!(
                    "{}: {} reads {}, which is not a forge operation",
                    page.id, entity.name, entity.read_operation
                )),
                Some(op) if op.effect != Effect::Read => errors.push(format!(
                    "{}: {} is bound to {}, which is a command",
                    page.id, entity.name, op.id
                )),
                Some(_) => {}
            }
        }
    }
    errors
}

/// The generated surface of one page. Always refused.
pub fn generated(page: &ReadOnlyPageModel) -> Result<serde_json::Value, Unsupported> {
    page.to_domain_spec().map_err(|e| {
        Unsupported::new(
            "forge_generated_pages_unbuilt",
            Component::Melt,
            "§5 Melt: generated surfaces that can draw the forge's read-only pages",
        )
        .because(e)
    })
}
