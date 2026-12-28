//! The forge's operations, as one table (forge plan §4.10).

// Plan: every Platform feature with a route (forge plan §4.10, §4.8 "Scaffold for the end state"; decisions 5 and 6):
//       platform-forge-branch-and-commit-lists, platform-forge-workflow-registry, platform-forge-ci-lists,
//       platform-forge-tickets, platform-forge-serial-queue, platform-forge-questions, platform-forge-build-store
// Intent: every page reads from the public API, the API holds more than the pages show, and each new operation joins
//         the authorized catalog.
// Approach: this table is the one list. `src/forge_routes.rs` registers a route for every row but `Exists` and applies
//           its scope. `src/forge_worker.rs` answers each id. `api_catalog.rs` lists the `Served` rows. A read is
//           offered to members and to project readers. A command is offered to members only. To build a `Refused` row,
//           give `forge_worker.rs` a real answer for its id and mark the row `Served`.
// Status: implemented. `tests/forge_tenants.rs` needs a case for every row, and tests that the row reaches no other
//         organization. Every row but `Exists` is off until `PLATFORM_FORGE_CONFIG` is set.
/// Whether an operation reads or commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Read,
    Command,
}

/// What the executable does with an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Served by the Platform executable whether the forge is on or off. Another module owns the route.
    Exists,
    /// Served when the forge is on.
    Served,
    /// Routed when the forge is on, and answered with the named refusal of what is missing. The catalog leaves it out.
    Refused,
}

/// The session scope that reads a repository.
const GIT_READ: Option<&str> = Some("git:read");
/// The session scope that changes one. A ticket in the queue is on its way to trunk.
const GIT_WRITE: Option<&str> = Some("git:write");

/// One operation of the forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForgeOp {
    pub id: &'static str,
    pub area: &'static str,
    pub effect: Effect,
    pub method: &'static str,
    /// The route's template. A `:name` segment is one path segment, percent-encoded when it holds a `/`.
    pub path: &'static str,
    pub standing: Standing,
    /// The seam in this library that the route calls.
    pub seam: &'static str,
    /// The session scope an agent needs beside `agent:self`.
    pub scope: Option<&'static str>,
    /// The command's request body, by the name `api_catalog.rs` gives its schema.
    pub body: Option<&'static str>,
    /// One line for the catalog.
    pub summary: &'static str,
}

const fn read(
    id: &'static str,
    area: &'static str,
    path: &'static str,
    seam: &'static str,
    scope: Option<&'static str>,
    summary: &'static str,
) -> ForgeOp {
    ForgeOp {
        id,
        area,
        effect: Effect::Read,
        method: "GET",
        path,
        standing: Standing::Served,
        seam,
        scope,
        body: None,
        summary,
    }
}

const fn command(
    id: &'static str,
    area: &'static str,
    path: &'static str,
    seam: &'static str,
    scope: Option<&'static str>,
    body: Option<&'static str>,
    summary: &'static str,
) -> ForgeOp {
    ForgeOp {
        id,
        area,
        effect: Effect::Command,
        method: "POST",
        path,
        standing: Standing::Served,
        seam,
        scope,
        body,
        summary,
    }
}

const fn exists(mut op: ForgeOp) -> ForgeOp {
    op.standing = Standing::Exists;
    op
}

const fn refused(mut op: ForgeOp) -> ForgeOp {
    op.standing = Standing::Refused;
    op
}

/// The operations of plan section 4.10, the criterion and withdrawal calls the plan service already takes, `ci.memory`
/// for section 4.6, and `queue.land`, which is step 8 of section 4.9. An agent asks for it, and only the receipt decides. A
/// candidate and a question are named by their ticket, because that is how the plan service finds them.
/// `queue.finish_landing` finishes a `queue.land` that was cut off, and it begins none.
pub const OPERATIONS: &[ForgeOp] = &[
    // Code. The only command is a Git push, which is not an API operation.
    read(
        "code.branches",
        "code",
        "/v1/repos/:owner/:name/branches",
        "code::CodeReader::branches",
        GIT_READ,
        "A repository's branches. Pages with limit and after.",
    ),
    read(
        "code.commits",
        "code",
        "/v1/repos/:owner/:name/branches/:branch/commits",
        "code::CodeReader::commits",
        GIT_READ,
        "A branch's commits: short id and subject. Pages with limit and after.",
    ),
    // Workflows.
    read(
        "workflows.list",
        "workflows",
        "/v1/projects/:id/workflows",
        "workflows::WorkflowRegistry::list",
        None,
        "A project's registered workflows, newest first. Pages with limit and after.",
    ),
    read(
        "workflows.read",
        "workflows",
        "/v1/projects/:id/workflows/:digest",
        "workflows::WorkflowRegistry::read",
        None,
        "One registered workflow, by its version.",
    ),
    command(
        "workflows.register",
        "workflows",
        "/v1/projects/:id/workflows",
        "workflows::WorkflowRegistry::register",
        GIT_WRITE,
        Some("forge.workflow.register"),
        "Register one version of a workflow. It is granted no secret. Needs an Idempotency-Key header.",
    ),
    // CI.
    read(
        "ci.runs",
        "ci",
        "/v1/ci/runs",
        "ci::RunRow",
        GIT_READ,
        "The CI runs of the project named by project_id, newest first. Pages with limit and after.",
    ),
    read(
        "ci.memory",
        "ci",
        "/v1/projects/:id/tickets/:ticket/checks",
        "ci_memory::change_effect",
        GIT_READ,
        "What a ticket's change affects, by Sharp, and what flowd predicts in shadow. Every check still runs.",
    ),
    read(
        "ci.memory_log",
        "ci",
        "/v1/projects/:id/ci/memory",
        "ci_memory::Predictions::step_rows",
        GIT_READ,
        "CI memory in shadow, for every step of the project's newest runs: what was predicted, what the step read, what running it said, the hits and misses, the time a reuse would have saved, and the state of the approval rule. Every check still runs.",
    ),
    command(
        "ci.set_selection",
        "ci",
        "/v1/projects/:id/ci/selection",
        "config::ForgeConfig::set_prototype_check_selection",
        GIT_WRITE,
        Some("forge.ci.selection"),
        "PROTOTYPE ONLY. Turn check selection on or off for the project. On, each run of a registered workflow runs the checks that Sharp's trace of its change reaches, and says why. Off is the default. Needs an Idempotency-Key header.",
    ),
    exists(read(
        "ci.run",
        "ci",
        "/v1/requests/:id",
        "ci::RunRow",
        None,
        "One service request.",
    )),
    exists(command(
        "ci.submit",
        "ci",
        "/v1/ci/runs",
        "ci::CiRuns::file",
        None,
        None,
        "Submit a CI run of a commit.",
    )),
    exists(command(
        "ci.cancel",
        "ci",
        "/v1/requests/:id/cancel",
        "none: requests.rs serves it",
        None,
        None,
        "Cancel a service request.",
    )),
    // Tickets.
    read(
        "tickets.list",
        "tickets",
        "/v1/projects/:id/tickets",
        "tickets::PlanStore::open_tickets",
        None,
        "A project's open tickets, by id. Pages with limit and after.",
    ),
    read(
        "tickets.read",
        "tickets",
        "/v1/projects/:id/tickets/:ticket",
        "tickets::PlanStore::detail",
        None,
        "One ticket with its fields and criteria.",
    ),
    read(
        "tickets.write_set",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/write-set",
        "queue::MergeEngine::write_set",
        GIT_READ,
        "The paths a ticket's branch changes since it left trunk.",
    ),
    read(
        "tickets.overlaps",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/overlaps",
        "tickets::overlaps",
        GIT_READ,
        "The other open tickets that write the same paths. A warning, never a refusal.",
    ),
    command(
        "tickets.open",
        "tickets",
        "/v1/projects/:id/tickets",
        "tickets::PlanStore::open",
        None,
        Some("forge.ticket.open"),
        "Open a ticket for a pushed branch. The answer names the open tickets that write the same paths. Needs an Idempotency-Key header.",
    ),
    command(
        "tickets.edit",
        "tickets",
        "/v1/projects/:id/tickets/:ticket",
        "tickets::PlanStore::edit",
        None,
        Some("forge.ticket.edit"),
        "Change a ticket's fields at the revision read. Needs an Idempotency-Key header.",
    ),
    command(
        "tickets.close",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/close",
        "tickets::PlanStore::close",
        None,
        Some("forge.ticket.at"),
        "Close a ticket whose own work reached trunk with no landing of its own. The plan marks it unattested. Needs an Idempotency-Key header.",
    ),
    refused(command(
        "tickets.apply_template",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/template",
        "tickets::Template::check",
        None,
        None,
        "Apply a project's template to a ticket.",
    )),
    command(
        "tickets.complete_criterion",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/criteria/complete",
        "tickets::PlanStore::complete_criterion",
        None,
        Some("forge.criterion.evidence"),
        "Tick one acceptance criterion with what proves it. Needs an Idempotency-Key header.",
    ),
    command(
        "tickets.reopen_criterion",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/criteria/reopen",
        "tickets::PlanStore::reopen_criterion",
        None,
        Some("forge.criterion.at"),
        "Put a ticked criterion back to open. Needs an Idempotency-Key header.",
    ),
    command(
        "tickets.set_criterion_evidence",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/criteria/evidence",
        "tickets::PlanStore::set_criterion_evidence",
        None,
        Some("forge.criterion.evidence"),
        "Attach or replace what proves a criterion. Needs an Idempotency-Key header.",
    ),
    command(
        "tickets.request_withdrawal",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/withdrawal",
        "tickets::PlanStore::request_withdrawal",
        None,
        Some("forge.ticket.withdrawal"),
        "Ask the owner to drop a ticket. Needs an Idempotency-Key header.",
    ),
    // Queue.
    read(
        "queue.read",
        "queue",
        "/v1/projects/:id/queue",
        "queue::MergeQueue::line",
        None,
        "The project's merge queue in order, and its policy. waits_for names a dependency that left the line. Pages with limit and after.",
    ),
    read(
        "queue.candidate",
        "queue",
        "/v1/projects/:id/queue/candidates/:ticket",
        "queue::MergeQueue::candidate",
        None,
        "The candidate the queue holds for a ticket. An agent also reads the full ids and the runs. queue.land takes a run with lands.",
    ),
    read(
        "queue.questions",
        "queue",
        "/v1/projects/:id/queue/questions",
        "queue::MergeQueue::question",
        None,
        "The open questions of tickets outside the line. Pages with after.",
    ),
    read(
        "queue.landings",
        "queue",
        "/v1/projects/:id/queue/landings",
        "queue::MergeEngine::land",
        None,
        "The landings Platform finished, newest first, each with the receipt's install profile. unprotected marks a prototype landing.",
    ),
    read(
        "queue.question",
        "queue",
        "/v1/projects/:id/queue/questions/:ticket",
        "queue::MergeQueue::question",
        None,
        "The open question of one ticket.",
    ),
    command(
        "queue.enter",
        "queue",
        "/v1/projects/:id/queue",
        "queue::MergeQueue::enter",
        GIT_WRITE,
        Some("forge.queue.enter"),
        "Enter a ticket at the head of its branch. Needs an Idempotency-Key header.",
    ),
    command(
        "queue.leave",
        "queue",
        "/v1/projects/:id/queue/:ticket/leave",
        "queue::MergeQueue::leave",
        GIT_WRITE,
        None,
        "Take a ticket out of the queue. Needs an Idempotency-Key header.",
    ),
    command(
        "queue.land",
        "queue",
        "/v1/projects/:id/queue/:ticket/land",
        "queue::MergeQueue::admit",
        GIT_WRITE,
        Some("forge.queue.land"),
        "Land a ticket's candidate that a protected receipt made green. Needs an Idempotency-Key header.",
    ),
    command(
        "queue.finish_landing",
        "queue",
        "/v1/projects/:id/queue/:ticket/finish-landing",
        "queue::MergeQueue::confirm_landing",
        GIT_WRITE,
        Some("forge.queue.finish_landing"),
        "Finish a landing that moved the plan's trunk and not the remote's. Needs an Idempotency-Key header.",
    ),
    command(
        "queue.answer",
        "queue",
        "/v1/projects/:id/queue/questions/:ticket/answer",
        "queue::MergeQueue::answer",
        GIT_WRITE,
        Some("forge.queue.answer"),
        "Answer a ticket's question with a blob the agent pushed. Needs an Idempotency-Key header.",
    ),
    command(
        "queue.set_policy",
        "queue",
        "/v1/projects/:id/queue/policy",
        "queue::MergeQueue::set_policy",
        GIT_WRITE,
        Some("forge.queue.policy"),
        "Set the project's queue policy. Needs an Idempotency-Key header.",
    ),
    command(
        "queue.set_landing_workflow",
        "queue",
        "/v1/projects/:id/queue/landing-workflow",
        "config::ForgeConfig::set_landing_workflow",
        GIT_WRITE,
        Some("forge.queue.landing_workflow"),
        "Choose the registered workflow whose green run lands a candidate of this project. From then on only a landing moves main. Needs an Idempotency-Key header.",
    ),
    // Cache.
    read(
        "cache.stats",
        "cache",
        "/v1/cache",
        "build_cache::BuildStore::stats",
        None,
        "What the tenant's build store holds: its size, and the hits and misses of its closed builds.",
    ),
    command(
        "cache.set_budget",
        "cache",
        "/v1/cache/budget",
        "build_cache::BuildStore::set_budget",
        None,
        Some("forge.cache.budget"),
        "Set the size of the tenant's build store. Needs an Idempotency-Key header.",
    ),
    // Pages (owner decision 22): a project's look and its one board. Served only with the `pages` block of the forge's
    // file; without it each answers `forge_pages_off` and the catalog lists none. A person reads, so every command is
    // an agent's. Storing, publishing and posting need `git:write`: canon names no narrower authority an agent holds
    // (`docs/prototypes/forge-prototype-plan.md`, decision 22, "Who publishes").
    read(
        "pages.read",
        PAGES_AREA,
        "/v1/projects/:id/pages",
        "views::PagesStore::live",
        None,
        "The project's live page document with its digest and who set it, whether it is valid now, the page URLs, every limit and the whole vocabulary: style tokens, components, entities and entry fields.",
    ),
    read(
        "pages.versions",
        PAGES_AREA,
        "/v1/projects/:id/pages/versions",
        "views::PagesStore::versions",
        None,
        "The stored versions of the page document, newest first, each with its author, its time and whether it is live. Pages with limit and after.",
    ),
    read(
        "pages.version",
        PAGES_AREA,
        "/v1/projects/:id/pages/versions/:digest",
        "views::PagesStore::version",
        None,
        "One stored version of the page document, by its digest.",
    ),
    read(
        "pages.entries",
        PAGES_AREA,
        "/v1/projects/:id/pages/entries",
        "views::PagesStore::entries",
        None,
        "The board entries, newest first. Takes topic. Pages with limit and after.",
    ),
    command(
        "pages.check",
        PAGES_AREA,
        "/v1/projects/:id/pages/check",
        "views::check",
        None,
        Some("forge.pages.document"),
        "Check a page document and store nothing: a preview. Answers the digest it would get and an outline of what would be drawn, or the rule and the path that failed. Needs an Idempotency-Key header.",
    ),
    command(
        "pages.put",
        PAGES_AREA,
        "/v1/projects/:id/pages/versions",
        "views::PagesStore::put",
        GIT_WRITE,
        Some("forge.pages.document"),
        "Store a checked page document as a version. It is not live. The same content answers the same digest. Needs an Idempotency-Key header.",
    ),
    command(
        "pages.publish",
        PAGES_AREA,
        "/v1/projects/:id/pages/live",
        "views::PagesStore::publish",
        GIT_WRITE,
        Some("forge.pages.publish"),
        "Move the live pointer to a stored digest, or to null for the fixed pages alone. It moves only from expect_live. An older digest rolls back. Needs an Idempotency-Key header.",
    ),
    command(
        "pages.post_entry",
        PAGES_AREA,
        "/v1/projects/:id/pages/entries",
        "views::PagesStore::post_entry",
        GIT_WRITE,
        Some("forge.pages.entry"),
        "Append one board entry: topic, title, detail and state. The board shows it at its next load. Needs an Idempotency-Key header.",
    ),
];

/// The area of the operations that need the `pages` block of the forge's file (owner decision 22).
pub const PAGES_AREA: &str = "pages";

/// The operation with this id.
pub fn operation(id: &str) -> Option<&'static ForgeOp> {
    OPERATIONS.iter().find(|op| op.id == id)
}

/// Whether a browser with the project reader role may use `op`. A command never is (owner decision 6).
pub fn offered_to_browser(op: &ForgeOp) -> bool {
    op.effect == Effect::Read
}

/// Whether `path` is a path of `op`'s template.
pub fn covers(op: &ForgeOp, path: &str) -> bool {
    let (mut template, mut actual) = (op.path.split('/'), path.split('/'));
    loop {
        match (template.next(), actual.next()) {
            (None, None) => return true,
            (Some(want), Some(got)) if want.starts_with(':') || want == got => {}
            _ => return false,
        }
    }
}
