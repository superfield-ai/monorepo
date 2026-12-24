//! Four read-only pages, each drawn from a page model (forge plan §4.8).

use melt_ui::read_only_page::{EntityModel, FieldModel, ReadOnlyPageModel, ViewContent, ViewModel};
use serde_json::Value;
use uuid::Uuid;

use super::api::{self, Effect};
use super::build_cache::StoreStats;
use super::ci::RunRow;
use super::ci_memory::{Predictions, StepRow};
use super::code::{BranchRow, CommitRow, SHORT_ID_LEN};
use super::queue::{Question, QueueEntry};
use super::tickets::{Ticket, TicketDetail, DEFAULT_TEMPLATE_FIELDS};
use super::views::{Dress, BOARD_PAGE, BOARD_TITLE, STYLE_SHEET};
use super::workflows::RegisteredWorkflow;
use super::{Component, ForgeError, Unsupported};

// Plan: platform-forge-pages (forge plan §4.8; decisions 1, 6 and 7); it waits on platform-forge-project-reader-role
//       and melt-ui-read-only-page-surface
// Intent: CODE, CI, TICKETS and QUEUE, monospace and read-only, fixed for the prototype and generated later.
// Approach: each page is a `melt_ui::read_only_page::ReadOnlyPageModel`: catalog entities, their fields and table
//           views. The model has no action type, so a page cannot hold a control that changes state. `text` draws a
//           fixed page from rows a caller supplies. `domain_spec` hands the same model to Melt as a Chord spec.
// Status: `text`, `html` and `domain_spec` are implemented, compile only, untested. `src/forge_worker.rs` fills the
//         rows and `src/forge_routes.rs` serves the page at `/projects/<id>/<page>` when the forge is on. `generated`
//         refuses: no generated surface has drawn one of these pages. Owner decision 22 (23 December 2026) lets an
//         agent set a project's look and add one board (`views.rs`). These pages keep every column, label and row:
//         with the `pages` block on they gain three class names, one style sheet and the BOARD tab, and nothing else.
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
                field("ran", "ran in"),
            ],
        },
        // CI memory in shadow (forge plan §4.6): flowd's log, step by step. Every check still runs.
        EntityModel {
            name: "MemoryStep",
            read_operation: "ci.memory_log",
            fields: &[
                field("commit", "commit"),
                field("step_id", "step"),
                field("predicted", "predicted"),
                field("outcome", "outcome"),
                field("seconds", "seconds"),
                field("why", "why"),
                field("read", "read"),
            ],
        },
        EntityModel {
            name: "MemoryTotals",
            read_operation: "ci.memory_log",
            fields: &[
                field("mode", "mode"),
                field("steps", "steps"),
                field("predicted_reuse", "predicted reuse"),
                field("hits", "hits"),
                field("misses", "misses"),
                field("saved_seconds", "seconds a reuse would have saved"),
                field("clean_days", "clean days of 14"),
            ],
        },
        EntityModel {
            name: "MemoryApproval",
            read_operation: "ci.memory_log",
            fields: &[field("missing", "before any check may be skipped")],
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
            columns: &[
                "request_id",
                "commit_short_id",
                "commit_subject",
                "view",
                "ran",
            ],
            opens: None,
        },
        ViewModel {
            id: "memory",
            title: "ci memory, in shadow: every check still runs",
            entity: "MemoryTotals",
            columns: &[
                "mode",
                "steps",
                "predicted_reuse",
                "hits",
                "misses",
                "saved_seconds",
                "clean_days",
            ],
            opens: None,
        },
        ViewModel {
            id: "memory_steps",
            title: "predicted against what happened, newest run first",
            entity: "MemoryStep",
            columns: &[
                "commit",
                "step_id",
                "predicted",
                "outcome",
                "seconds",
                "why",
                "read",
            ],
            opens: None,
        },
        ViewModel {
            id: "memory_approval",
            title: "the approval rule",
            entity: "MemoryApproval",
            columns: &["missing"],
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
                field("waits_for", "waits for"),
            ],
        },
        EntityModel {
            name: "Landing",
            read_operation: "queue.landings",
            fields: &[
                field("ticket", "ticket"),
                field("trunk_short_id", "trunk"),
                field("run", "run"),
                field("receipt", "receipt"),
            ],
        },
        EntityModel {
            name: "Question",
            read_operation: "queue.questions",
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
                field("budget", "size limit"),
                field("entries", "crates stored"),
                field("hits", "hits"),
                field("misses", "misses"),
            ],
        },
        // The builds that read the store (forge plan §4.7 item 9): what each borrowed and what it compiled itself.
        EntityModel {
            name: "CacheJob",
            read_operation: "cache.stats",
            fields: &[
                field("commit", "commit"),
                field("kind", "build"),
                field("ticket", "ticket"),
                field("borrowed", "borrowed"),
                field("compiled", "compiled"),
                field("own_bytes", "own bytes, removed"),
                field("added_bytes", "added to the store"),
            ],
        },
    ],
    views: &[
        ViewModel {
            id: "waiting",
            title: "waiting",
            entity: "QueueEntry",
            columns: &["ticket", "branch", "head_short_id", "waits_for"],
            opens: Some("questions"),
        },
        ViewModel {
            id: "landed",
            title: "landed",
            entity: "Landing",
            columns: &["ticket", "trunk_short_id", "run", "receipt"],
            opens: None,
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
            columns: &["bytes", "budget", "entries", "hits", "misses"],
            opens: None,
        },
        ViewModel {
            id: "cache_jobs",
            title: "builds that read the store, newest first",
            entity: "CacheJob",
            columns: &[
                "commit",
                "kind",
                "ticket",
                "borrowed",
                "compiled",
                "own_bytes",
                "added_bytes",
            ],
            opens: None,
        },
    ],
};

// Plan: forge prototype plan, owner decision 20 (23 December 2026): one ticket is a fixed read-only page too.
// Intent: a person reads what a ticket says (problem, criteria, test plan, handoff, risk, touchpoints) without a
//         generated surface. `studio.publish` and `studio.steer` stay unsupported (owner decision 1, and decision 22,
//         which adds a board through the forge's own `pages` operations and offers neither).
// Approach: a fifth model, reached from a TICKETS row and not from the tabs. A long field is wrapped by Platform
//           into rows of one cell, because the model draws tables of single-line cells. Nothing of a ticket is markup.
// Status: implemented, compile only, untested. Opened once by hand on the development host's demo.
/// One ticket: what it is, where it stands in the queue, its criteria, each field, and the tickets it overlaps.
pub const TICKET: ReadOnlyPageModel = ReadOnlyPageModel {
    id: "ticket",
    title: "TICKET",
    entities: &[
        EntityModel {
            name: "Ticket",
            read_operation: "tickets.read",
            fields: &[
                field("id", "ticket"),
                field("state", "state"),
                field("branch", "branch"),
                field("title", "title"),
            ],
        },
        EntityModel {
            name: "QueueEntry",
            read_operation: "queue.read",
            fields: &[
                field("position", "position"),
                field("head_short_id", "head"),
                field("waits_for", "waits for"),
            ],
        },
        EntityModel {
            name: "Criterion",
            read_operation: "tickets.read",
            fields: &[
                field("done", "done"),
                field("group", "group"),
                field("item", "item"),
                field("text", "criterion and evidence"),
            ],
        },
        EntityModel {
            name: "FieldText",
            read_operation: "tickets.read",
            fields: &[field("line", "text")],
        },
        EntityModel {
            name: "Overlap",
            read_operation: "tickets.overlaps",
            fields: &[
                field("ticket", "other ticket"),
                field("path", "path both write"),
            ],
        },
    ],
    views: &[
        ViewModel {
            id: "ticket",
            title: "ticket",
            entity: "Ticket",
            columns: &["id", "state", "branch", "title"],
            opens: None,
        },
        ViewModel {
            id: "queue",
            title: "queue position",
            entity: "QueueEntry",
            columns: &["position", "head_short_id", "waits_for"],
            opens: None,
        },
        ViewModel {
            id: "problem",
            title: "problem",
            entity: "FieldText",
            columns: &["line"],
            opens: None,
        },
        ViewModel {
            id: "criteria",
            title: "criteria",
            entity: "Criterion",
            columns: &["done", "group", "item", "text"],
            opens: None,
        },
        ViewModel {
            id: "criteria_text",
            title: "criteria as written",
            entity: "FieldText",
            columns: &["line"],
            opens: None,
        },
        ViewModel {
            id: "test_plan",
            title: "test_plan",
            entity: "FieldText",
            columns: &["line"],
            opens: None,
        },
        ViewModel {
            id: "handoff",
            title: "handoff",
            entity: "FieldText",
            columns: &["line"],
            opens: None,
        },
        ViewModel {
            id: "risk",
            title: "risk",
            entity: "FieldText",
            columns: &["line"],
            opens: None,
        },
        ViewModel {
            id: "touchpoints",
            title: "touchpoints",
            entity: "FieldText",
            columns: &["line"],
            opens: None,
        },
        ViewModel {
            id: "overlaps",
            title: "overlaps",
            entity: "Overlap",
            columns: &["ticket", "path"],
            opens: None,
        },
    ],
};

/// The widest line of a wrapped field. The model cuts a cell at 72 characters.
const WRAP: usize = 72;
/// The most lines one field prints. The rest is read with `tickets.read`.
const MAX_FIELD_LINES: usize = 200;

/// `text` as lines of at most `width` characters. A line break stays one, and a long word is cut.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut now = String::new();
        for word in line.split(' ') {
            let mut word: Vec<char> = word.chars().collect();
            if !now.is_empty() && now.chars().count() + 1 + word.len() > width {
                out.push(std::mem::take(&mut now));
            }
            while word.len() > width {
                out.push(word.drain(..width).collect());
            }
            if !now.is_empty() {
                now.push(' ');
            }
            now.extend(word);
        }
        out.push(now);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    out
}

/// Where a ticket stands in the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuePlace {
    /// From 1.
    pub position: usize,
    pub of: usize,
    pub head_oid: String,
    pub waits_for: Option<String>,
}

/// The other ticket and one path both write. Then the tickets that could not be compared.
pub type TicketOverlaps = (Vec<(String, String)>, Vec<String>);

/// What the ticket page shows. Each field is one read's answer.
#[derive(Debug, Clone)]
pub struct TicketRows {
    pub detail: Answer<TicketDetail>,
    /// `None` inside: the ticket is not in the queue.
    pub place: Answer<Option<QueuePlace>>,
    /// The tickets this one overlaps ([`TicketOverlaps`]).
    pub overlaps: Answer<TicketOverlaps>,
}

impl TicketRows {
    fn content(&self, view: &str) -> ViewContent {
        let gone = |e: &ForgeError| ViewContent::Unavailable(e.to_string());
        let detail = match &self.detail {
            Ok(d) => d,
            Err(e) => return gone(e),
        };
        let lines = |text: &str| {
            let mut rows: Vec<Vec<String>> =
                wrap(text, WRAP).into_iter().map(|l| vec![l]).collect();
            if rows.len() > MAX_FIELD_LINES {
                rows.truncate(MAX_FIELD_LINES);
                rows.push(vec![
                    "(cut here: an agent reads the whole field with tickets.read)".into(),
                ]);
            }
            if rows.is_empty() {
                rows.push(vec!["(empty)".into()]);
            }
            ViewContent::Rows(rows)
        };
        match view {
            "ticket" => {
                let t = &detail.ticket;
                ViewContent::Rows(vec![vec![
                    t.id.clone(),
                    t.state.as_str().to_string(),
                    t.branch.clone(),
                    t.title.clone(),
                ]])
            }
            "queue" => match &self.place {
                Err(e) => gone(e),
                Ok(None) => ViewContent::Rows(vec![vec![
                    "not in the queue".into(),
                    String::new(),
                    String::new(),
                ]]),
                Ok(Some(p)) => ViewContent::Rows(vec![vec![
                    format!("{} of {}", p.position, p.of),
                    short(&p.head_oid),
                    p.waits_for.clone().unwrap_or_default(),
                ]]),
            },
            "criteria" => {
                let mut rows = Vec::new();
                for c in &detail.criteria {
                    let mark = if c.done { "[x]" } else { "[ ]" };
                    let width = WRAP - 10;
                    for (i, line) in wrap(&c.text, width).into_iter().enumerate() {
                        let first = i == 0;
                        rows.push(vec![
                            if first {
                                mark.to_string()
                            } else {
                                String::new()
                            },
                            if first {
                                c.group.clone()
                            } else {
                                String::new()
                            },
                            if first { c.item.clone() } else { String::new() },
                            line,
                        ]);
                    }
                    let evidence = c.evidence.as_deref().filter(|e| !e.trim().is_empty());
                    let proof = match (evidence, c.done) {
                        (Some(e), _) => format!("evidence: {e}"),
                        (None, true) => "evidence: none recorded".to_string(),
                        (None, false) => "evidence: none yet".to_string(),
                    };
                    for line in wrap(&proof, width).into_iter().take(MAX_FIELD_LINES) {
                        rows.push(vec![
                            String::new(),
                            String::new(),
                            String::new(),
                            format!("  {line}"),
                        ]);
                    }
                }
                ViewContent::Rows(rows)
            }
            "overlaps" => match &self.overlaps {
                Err(e) => gone(e),
                Ok((found, not_compared)) => {
                    let mut rows: Vec<Vec<String>> = found
                        .iter()
                        .map(|(t, p)| vec![t.clone(), p.clone()])
                        .collect();
                    for t in not_compared {
                        rows.push(vec![
                            t.clone(),
                            "(not compared: its branch could not be read)".into(),
                        ]);
                    }
                    ViewContent::Rows(rows)
                }
            },
            "criteria_text" => lines(
                detail
                    .fields
                    .get("criteria")
                    .map(String::as_str)
                    .unwrap_or(""),
            ),
            name if DEFAULT_TEMPLATE_FIELDS.contains(&name) => {
                lines(detail.fields.get(name).map(String::as_str).unwrap_or(""))
            }
            _ => ViewContent::Unavailable("no such view".into()),
        }
    }
}

/// The ticket page as monospace text.
pub fn ticket_text(data: &TicketRows) -> Result<String, ForgeError> {
    let content: Vec<(&str, ViewContent)> = TICKET
        .views
        .iter()
        .map(|view| (view.id, data.content(view.id)))
        .collect();
    TICKET
        .render_text(&content)
        .map_err(|e| ForgeError::failed("forge_page_model_invalid", e))
}

/// The ticket page as an HTML document: [`ticket_text`] in one `pre`, with the tabs and a link back. It holds no
/// form, no button and no script, and every character of the ticket is escaped: a ticket's markup is shown as text.
pub fn ticket_html(
    project: Uuid,
    data: &TicketRows,
    dress: Option<&Dress>,
) -> Result<String, ForgeError> {
    let base = format!("/projects/{project}");
    let mut tabs: Vec<String> = PAGES
        .iter()
        .map(|p| link(&format!("{base}/{}", p.id), p.title))
        .collect();
    if dress.is_some() {
        tabs.push(link(&format!("{base}/{BOARD_PAGE}"), BOARD_TITLE));
    }
    let mut out = format!("{}\n\n", tabs.join("  "));
    for line in ticket_text(data)?.lines() {
        out.push_str(&escape(line));
        out.push('\n');
    }
    out.push_str(&format!(
        "\n{}\n\nThis page is read-only. An agent changes a ticket with tickets.edit and ticks a criterion with tickets.complete_criterion.\n",
        link(&format!("{base}/tickets"), "all tickets")
    ));
    if let Some(line) = dress.and_then(Dress::line) {
        out.push_str(&format!("{}\n", escape(&line)));
    }
    Ok(document(TICKET.title, &out, dress))
}

/// A fixed page's document. With no dress it is the page as it was before owner decision 22, byte for byte. With one
/// it carries the look's three class names and Platform's one style sheet, which the page's policy names by hash.
fn document(title: &str, pre: &str, dress: Option<&Dress>) -> String {
    if let Some(dress) = dress {
        return format!(
            "<!doctype html>\n<html lang=\"en\" class=\"{}\">\n<head>\n<meta charset=\"utf-8\">\n\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
             <meta name=\"robots\" content=\"noindex\">\n<title>{}</title>\n\
             <style>{STYLE_SHEET}</style>\n</head>\n<body>\n<pre>{pre}</pre>\n</body>\n</html>\n",
            dress.look.classes(),
            escape(title)
        );
    }
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex\">\n<title>{}</title>\n\
         <style>html {{ background: #fff; color: #000; }} pre {{ font: 14px/1.4 monospace; margin: 1rem; }} \
         a {{ color: #000; }}</style>\n</head>\n<body>\n<pre>{pre}</pre>\n</body>\n</html>\n",
        escape(title)
    )
}

/// One landing Platform finished, as its audit record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedRow {
    pub ticket: String,
    pub trunk_oid: String,
    pub run: String,
    pub install_profile: String,
    /// The receipt is not from a protected flowd: a landing the prototype setting let through (forge prototype plan,
    /// owner decisions 12 and 14).
    pub unprotected: bool,
    /// What the landing's run selected, when it asked Sharp's trace (owner decision 24): `selected` with the
    /// trace's digest, or `everything`. Empty for a run that asked for no selection.
    pub selection: String,
}

impl LandedRow {
    /// What the page prints for the receipt. An unprotected one is never printed as a plain profile name.
    pub fn receipt_label(&self) -> String {
        let receipt = if self.unprotected {
            format!("UNPROTECTED ({}, prototype only)", self.install_profile)
        } else {
            self.install_profile.clone()
        };
        // A landing on a run that left checks out says so beside its receipt.
        if self.selection.is_empty() {
            receipt
        } else {
            format!("{receipt}. Checks: {}", self.selection)
        }
    }
}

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
    pub landed: Option<Answer<Vec<LandedRow>>>,
    pub questions: Option<Answer<Vec<Question>>>,
    pub store: Option<Answer<StoreStats>>,
    /// flowd's shadow log of the project's runs (`ci.memory_log`).
    pub memory: Option<Answer<Predictions>>,
}

/// The most steps of the log the CI page prints.
const MEMORY_STEPS_SHOWN: usize = 60;
/// The longest cell of the log on the CI page.
const MEMORY_CELL: usize = 96;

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
    /// The rows of `entity` as the first view of it shows them: the view's id, the field of each cell, and the rows.
    /// `None` when no page shows the entity or its read was not made. A board's table is drawn from this, so it shows
    /// what a fixed page shows and nothing more (`views.rs`).
    pub fn entity_rows(
        &self,
        entity: &str,
    ) -> Option<(&'static str, &'static [&'static str], ViewContent)> {
        let view = PAGES
            .into_iter()
            .flat_map(|p| p.views)
            .find(|v| v.entity == entity)?;
        Some((view.id, view.columns, self.content(view.id)?))
    }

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
                    // What ran the steps and what they used, as flowd reported it.
                    r.ran_line(),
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
                vec![
                    e.ticket.clone(),
                    e.branch.clone(),
                    short(&e.head_oid),
                    e.waits_for.clone().unwrap_or_default(),
                ]
            }),
            "landed" => rows(&self.landed, |l| {
                vec![
                    l.ticket.clone(),
                    short(&l.trunk_oid),
                    l.run.clone(),
                    l.receipt_label(),
                ]
            }),
            "questions" => rows(&self.questions, |q| {
                vec![q.ticket.clone(), q.path.clone(), short(&q.term)]
            }),
            "memory" => rows(&self.memory.clone().map(|a| a.map(|p| vec![p])), |p| {
                let t = p.totals();
                let clean = p
                    .approval
                    .as_ref()
                    .map(|a| a.by_declared_inputs.clean_secs.max(a.counted.clean_secs));
                vec![
                    p.mode().to_string(),
                    t.steps.to_string(),
                    t.predicted_reuse.to_string(),
                    t.hits.to_string(),
                    t.misses.to_string(),
                    (t.saved_millis / 1000).to_string(),
                    clean.map_or("not stated".to_string(), |s| {
                        format!("{:.2}", s as f64 / 86_400.0)
                    }),
                ]
            }),
            "memory_steps" => {
                let steps = self.memory.clone().map(|a| {
                    a.map(|p| p.step_rows().into_iter().take(MEMORY_STEPS_SHOWN).collect())
                });
                let cell = |text: &str| text.chars().take(MEMORY_CELL).collect::<String>();
                rows(&steps, |s: &StepRow| {
                    vec![
                        s.commit.clone(),
                        s.step_id.clone(),
                        s.predicted.to_string(),
                        s.outcome.to_string(),
                        s.millis
                            .map_or("-".to_string(), |m| format!("{:.1}", m as f64 / 1000.0)),
                        cell(&s.why),
                        cell(&s.read),
                    ]
                })
            }
            "memory_approval" => {
                let missing = self
                    .memory
                    .clone()
                    .map(|a| a.map(|p| p.approval.map(|a| a.missing).unwrap_or_default()));
                rows(&missing, |m: &String| {
                    vec![m.chars().take(2 * MEMORY_CELL).collect()]
                })
            }
            "cache" => rows(&self.store.clone().map(|a| a.map(|s| vec![s])), |s| {
                vec![
                    s.bytes.to_string(),
                    s.budget_bytes
                        .map_or_else(|| "not known".to_string(), |b| b.to_string()),
                    s.entries.to_string(),
                    s.hits.to_string(),
                    s.misses.to_string(),
                ]
            }),
            "cache_jobs" => rows(
                &self
                    .store
                    .clone()
                    .map(|a| a.map(|s| s.jobs.into_iter().take(40).collect())),
                |j: &super::build_cache::JobUse| {
                    vec![
                        j.commit.chars().take(12).collect(),
                        j.kind.clone(),
                        j.ticket.clone().unwrap_or_default(),
                        j.borrowed.to_string(),
                        j.compiled.to_string(),
                        j.own_bytes.to_string(),
                        j.added_bytes.map(|b| b.to_string()).unwrap_or_default(),
                    ]
                },
            ),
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

/// Where a page's links lead. A link is a GET and nothing else.
#[derive(Debug, Clone, Default)]
pub struct Nav {
    pub project: Uuid,
    /// The project's repositories. Only CODE lists them.
    pub repositories: Vec<String>,
    /// The repository and the branch CODE shows.
    pub repository: Option<String>,
    pub branch: Option<String>,
    /// Links to the next part of a list: what to call it, and the query that reads it.
    pub more: Vec<(&'static str, String)>,
    /// The project's look and the BOARD tab, while the forge's `pages` block is on (owner decision 22). `None` draws
    /// the page as it was before.
    pub dress: Option<Dress>,
}

/// The page with this id.
pub fn page(id: &str) -> Option<&'static ReadOnlyPageModel> {
    PAGES.into_iter().find(|p| p.id == id)
}

/// `text` for HTML content or a quoted attribute. A control or direction character becomes U+FFFD, as in a page's cells.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}' => out.push(char::REPLACEMENT_CHARACTER),
            c if c.is_control() => out.push(char::REPLACEMENT_CHARACTER),
            c => out.push(c),
        }
    }
    out
}

/// `text` as one query value or path segment.
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn link(href: &str, label: &str) -> String {
    format!("<a href=\"{}\">{}</a>", escape(href), escape(label))
}

/// One page as an HTML document: [`text`] in one `pre`, black on white, with links and nothing else. It holds no form,
/// no button and no script. Every value from a repository, a ticket or an error is escaped.
pub fn html(page: &ReadOnlyPageModel, data: &PageRows, nav: &Nav) -> Result<String, ForgeError> {
    let body = text(page, data)?;
    let base = format!("/projects/{}", nav.project);
    let mut out = String::new();
    let mut tabs: Vec<String> = PAGES
        .iter()
        .map(|p| {
            if p.id != page.id {
                link(&format!("{base}/{}", p.id), p.title)
            } else if nav.dress.is_some() {
                format!("<b class=\"tab\">{}</b>", escape(p.title))
            } else {
                escape(p.title)
            }
        })
        .collect();
    if nav.dress.is_some() {
        tabs.push(link(&format!("{base}/{BOARD_PAGE}"), BOARD_TITLE));
    }
    out.push_str(&tabs.join("  "));
    out.push_str("\n\n");
    if page.id == CODE.id {
        let of_repository = |name: &str| format!("{base}/code?repository={}", encode(name));
        let names: Vec<String> = nav
            .repositories
            .iter()
            .map(|name| link(&of_repository(name), name))
            .collect();
        out.push_str(&format!("repositories  {}\n", names.join("  ")));
        if let Some(name) = &nav.repository {
            out.push_str(&format!("repository    {}\n", escape(name)));
        }
        if let Some(branch) = &nav.branch {
            out.push_str(&format!("branch        {}\n", escape(branch)));
        }
        out.push('\n');
    }
    // A branch's row leads to its commits. The rows of a view follow its title and its header line, in order. A title
    // starts at the margin and a row never does, so a row cannot pass for a title.
    let branches = match (&data.branches, &nav.repository) {
        (Some(Ok(rows)), Some(name)) => Some((rows, name)),
        _ => None,
    };
    // A ticket's row leads to its page. The rows are in the order `content` sorted them in.
    let ticket_ids: Vec<String> = match &data.tickets {
        Some(Ok(tickets)) if page.id == TICKETS.id => {
            let mut sorted: Vec<&Ticket> = tickets.iter().collect();
            sorted.sort_by(|a, b| (a.state, &a.id).cmp(&(b.state, &b.id)));
            sorted.into_iter().map(|t| t.id.clone()).collect()
        }
        _ => Vec::new(),
    };
    let mut row_of_tickets: Option<usize> = None;
    let mut row_of_branches: Option<usize> = None;
    for line in body.lines() {
        if !line.starts_with(' ') {
            row_of_branches = (page.id == CODE.id && line == "branches").then_some(0);
            row_of_tickets = (page.id == TICKETS.id && line == "tickets").then_some(0);
        } else if let Some(n) = row_of_tickets {
            row_of_tickets = Some(n + 1);
            if let Some(id) = n.checked_sub(1).and_then(|i| ticket_ids.get(i)) {
                let href = format!("{base}/tickets/{}", encode(id));
                out.push_str(&format!("  {}\n", link(&href, line.trim_start())));
                continue;
            }
        } else if let (Some(n), Some((rows, name))) = (row_of_branches, branches) {
            row_of_branches = Some(n + 1);
            if let Some(row) = n.checked_sub(1).and_then(|i| rows.get(i)) {
                let href = format!(
                    "{base}/code?repository={}&branch={}",
                    encode(name),
                    encode(&row.name)
                );
                out.push_str(&format!("  {}\n", link(&href, line.trim_start())));
                continue;
            }
        }
        out.push_str(&escape(line));
        out.push('\n');
    }
    for (label, query) in &nav.more {
        out.push_str(&format!(
            "\n{}\n",
            link(&format!("{base}/{}?{query}", page.id), label)
        ));
    }
    if let Some(line) = nav.dress.as_ref().and_then(Dress::line) {
        out.push_str(&format!("\n{}\n", escape(&line)));
    }
    Ok(document(page.title, &out, nav.dress.as_ref()))
}

/// Everything wrong with the page models as data: a broken reference inside a model, an entity whose read is not
/// in `api::OPERATIONS`, or one whose read is a command. An empty answer says the table and the models agree. It
/// says nothing about what a route answers.
pub fn model_errors() -> Vec<String> {
    let mut errors = Vec::new();
    for page in PAGES.into_iter().chain([&TICKET]) {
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
        "platform-forge-pages",
    )
    .because("the spec is well formed, and no generated surface is published for it")
    .into())
}
