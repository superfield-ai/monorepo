//! Four read-only pages, each drawn from a page model (forge plan §4.8).

use melt_ui::read_only_page::{EntityModel, FieldModel, ReadOnlyPageModel, ViewContent, ViewModel};
use serde_json::Value;

use super::api::{self, Effect};
use super::build_cache::StoreStats;
use super::ci::RunRow;
use super::code::{BranchRow, CommitRow, SHORT_ID_LEN};
use super::queue::{Question, QueueEntry};
use super::tickets::Ticket;
use super::workflows::RegisteredWorkflow;
use super::{Component, ForgeError, Unsupported};

// Plan: platform-forge-pages (forge plan §4.8; decisions 1, 6 and 7); it waits on platform-forge-project-reader-role
//       and melt-ui-read-only-page-surface
// Intent: CODE, CI, TICKETS and QUEUE, monospace and read-only, fixed for the prototype and generated later.
// Approach: each page is a `melt_ui::read_only_page::ReadOnlyPageModel`: catalog entities, their fields and table
//           views. The model has no action type, so a page cannot hold a control that changes state. `text` draws a
//           fixed page from rows a caller supplies. `domain_spec` hands the same model to Melt as a Chord spec.
// Status: `text` and `domain_spec` are implemented in the isolated library, untested, not wired. No route serves a
//         page. `generated` refuses: `surfaces.rs` publishes no surface whose entities are outside the catalog, and
//         the browser catalog still holds no project data.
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
            fields: &[
                field("name", "branch"),
                field("head_short_id", "head"),
                field("head_subject", "subject"),
            ],
        },
        EntityModel {
            name: "Commit",
            read_operation: "code.commits",
            fields: &[field("short_id", "commit"), field("subject", "subject")],
        },
    ],
    views: &[
        ViewModel {
            id: "branches",
            title: "branches",
            entity: "Branch",
            columns: &["name", "head_short_id", "head_subject"],
            opens: Some("commits"),
        },
        ViewModel {
            id: "commits",
            title: "commits",
            entity: "Commit",
            columns: &["short_id", "subject"],
            opens: None,
        },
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
            fields: &[
                field("name", "workflow"),
                field("digest", "digest"),
                field("path", "path"),
            ],
        },
        EntityModel {
            name: "Run",
            read_operation: "ci.runs",
            fields: &[
                field("request_id", "run"),
                field("commit_short_id", "commit"),
                field("commit_subject", "subject"),
                field("view", "result"),
            ],
        },
    ],
    views: &[
        ViewModel {
            id: "workflows",
            title: "workflows",
            entity: "Workflow",
            columns: &["name", "digest", "path"],
            opens: Some("runs"),
        },
        ViewModel {
            id: "runs",
            title: "runs",
            entity: "Run",
            columns: &["request_id", "commit_short_id", "commit_subject", "view"],
            opens: None,
        },
    ],
};

/// TICKETS: one table, grouped by the six states.
pub const TICKETS: ReadOnlyPageModel = ReadOnlyPageModel {
    id: "tickets",
    title: "TICKETS",
    entities: &[EntityModel {
        name: "Ticket",
        read_operation: "tickets.list",
        fields: &[
            field("id", "ticket"),
            field("title", "title"),
            field("state", "state"),
            field("branch", "branch"),
        ],
    }],
    views: &[ViewModel {
        id: "tickets",
        title: "tickets",
        entity: "Ticket",
        columns: &["state", "id", "title", "branch"],
        opens: None,
    }],
};

/// QUEUE: the line, the open questions, and the compile store. The plan's mock also counts reused checks. No
/// reuse exists, so no field holds that count.
pub const QUEUE: ReadOnlyPageModel = ReadOnlyPageModel {
    id: "queue",
    title: "QUEUE",
    entities: &[
        EntityModel {
            name: "QueueEntry",
            read_operation: "queue.read",
            fields: &[
                field("ticket", "ticket"),
                field("branch", "branch"),
                field("head_short_id", "head"),
            ],
        },
        EntityModel {
            name: "Question",
            read_operation: "queue.question",
            fields: &[
                field("ticket", "ticket"),
                field("path", "path"),
                field("term", "question"),
            ],
        },
        EntityModel {
            name: "CacheStats",
            read_operation: "cache.stats",
            fields: &[
                field("bytes", "store bytes"),
                field("hits", "hits"),
                field("misses", "misses"),
            ],
        },
    ],
    views: &[
        ViewModel {
            id: "waiting",
            title: "waiting",
            entity: "QueueEntry",
            columns: &["ticket", "branch", "head_short_id"],
            opens: Some("questions"),
        },
        ViewModel {
            id: "questions",
            title: "needs an answer",
            entity: "Question",
            columns: &["ticket", "path", "term"],
            opens: None,
        },
        ViewModel {
            id: "cache",
            title: "cache",
            entity: "CacheStats",
            columns: &["bytes", "hits", "misses"],
            opens: None,
        },
    ],
};

/// The four pages.
pub const PAGES: [&ReadOnlyPageModel; 4] = [&CODE, &CI, &TICKETS, &QUEUE];

/// What one read answered.
pub type Answer<T> = Result<T, ForgeError>;

/// What the pages show. Each field is one read's answer. `None` means the read was not made.
#[derive(Debug, Clone, Default)]
pub struct PageRows {
    pub branches: Option<Answer<Vec<BranchRow>>>,
    pub commits: Option<Answer<Vec<CommitRow>>>,
    pub workflows: Option<Answer<Vec<RegisteredWorkflow>>>,
    pub runs: Option<Answer<Vec<RunRow>>>,
    pub tickets: Option<Answer<Vec<Ticket>>>,
    pub line: Option<Answer<Vec<QueueEntry>>>,
    pub questions: Option<Answer<Vec<Question>>>,
    pub store: Option<Answer<StoreStats>>,
}

fn rows<T>(
    answer: &Option<Answer<Vec<T>>>,
    row: impl Fn(&T) -> Vec<String>,
) -> Option<ViewContent> {
    Some(match answer.as_ref()? {
        Ok(items) => ViewContent::Rows(items.iter().map(row).collect()),
        Err(e) => ViewContent::Unavailable(e.to_string()),
    })
}

fn short(oid: &str) -> String {
    oid.chars().take(SHORT_ID_LEN).collect()
}

impl PageRows {
    /// The content of one view, with its cells in the order of the model's columns.
    fn content(&self, view: &str) -> Option<ViewContent> {
        match view {
            "branches" => rows(&self.branches, |b| {
                vec![
                    b.name.clone(),
                    b.head.short_id.clone(),
                    b.head.subject.clone(),
                ]
            }),
            "commits" => rows(&self.commits, |c| {
                vec![c.short_id.clone(), c.subject.clone()]
            }),
            "workflows" => rows(&self.workflows, |w| {
                vec![
                    w.name.clone(),
                    w.digest.as_str().to_string(),
                    w.path.clone(),
                ]
            }),
            "runs" => rows(&self.runs, |r| {
                vec![
                    r.run.request_id.to_string(),
                    r.commit.short_id.clone(),
                    r.commit.subject.clone(),
                    r.view.as_str().to_string(),
                ]
            }),
            "tickets" => {
                let sorted = self.tickets.clone().map(|answer| {
                    answer.map(|mut tickets| {
                        tickets.sort_by(|a, b| (a.state, &a.id).cmp(&(b.state, &b.id)));
                        tickets
                    })
                });
                rows(&sorted, |t| {
                    vec![
                        t.state.as_str().to_string(),
                        t.id.clone(),
                        t.title.clone(),
                        t.branch.clone(),
                    ]
                })
            }
            "waiting" => rows(&self.line, |e| {
                vec![e.ticket.clone(), e.branch.clone(), short(&e.head_oid)]
            }),
            "questions" => rows(&self.questions, |q| {
                vec![q.ticket.clone(), q.path.clone(), short(&q.term)]
            }),
            "cache" => rows(&self.store.clone().map(|a| a.map(|s| vec![s])), |s| {
                vec![
                    s.bytes.to_string(),
                    s.hits.to_string(),
                    s.misses.to_string(),
                ]
            }),
            _ => None,
        }
    }
}

/// One page as monospace text. A failed read prints as unavailable and a read nobody made prints as not read.
pub fn text(page: &ReadOnlyPageModel, data: &PageRows) -> Result<String, ForgeError> {
    let content: Vec<(&str, ViewContent)> = page
        .views
        .iter()
        .filter_map(|view| Some((view.id, data.content(view.id)?)))
        .collect();
    page.render_text(&content)
        .map_err(|e| ForgeError::failed("forge_page_model_invalid", e))
}

/// Everything wrong with the page models as data: a broken reference inside a model, an entity whose read is not
/// in `api::OPERATIONS`, or one whose read is a command. An empty answer says the table and the models agree. It
/// says nothing about a route, which does not exist.
pub fn model_errors() -> Vec<String> {
    let mut errors = Vec::new();
    for page in PAGES {
        errors.extend(
            page.shape_errors()
                .into_iter()
                .map(|e| format!("{}: {e}", page.id)),
        );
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

/// The Chord spec of one page, accepted by Melt's pinned validator. It is not published and nothing draws it.
pub fn domain_spec(page: &ReadOnlyPageModel) -> Result<Value, ForgeError> {
    page.to_domain_spec()
        .map_err(|e| ForgeError::failed("forge_page_spec_rejected", e))
}

/// A published, generated surface of one page. Always refused.
pub fn generated(page: &ReadOnlyPageModel) -> Result<Value, ForgeError> {
    domain_spec(page)?;
    Err(Unsupported::new(
        "forge_generated_pages_unbuilt",
        Component::Platform,
        "platform-forge-project-reader-role and platform-forge-pages",
    )
    .because("the spec is well formed, and the browser catalog holds none of its entities")
    .into())
}
