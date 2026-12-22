//! The forge's operations, as one table (forge plan §4.10).

// Plan: every Platform feature with a route (forge plan §4.10, §4.8 "Scaffold for the end state"; decisions 5 and 6):
//       platform-forge-branch-and-commit-lists, platform-forge-workflow-registry, platform-forge-ci-lists,
//       platform-forge-tickets, platform-forge-serial-queue, platform-forge-questions, platform-forge-build-store
// Intent: every page reads from the public API, the API holds more than the pages show, and each new operation joins
//         the authorized catalog.
// Approach: each row here would become a row of `OPERATIONS` in the executable's `api_catalog.rs`, with its real gate,
//           when its route is built. A read is offered to members and, once the project reader role exists, to
//           browsers. A command is offered to members only.
// Status: a plan of names, not a catalog. No route serves the proposed paths, `api_catalog.rs` lists none of them,
//         and `GET /v1/catalog` is unchanged. Rows marked `Exists` name a route the executable already serves.
/// Whether an operation reads or commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Read,
    Command,
}

/// Whether the route is served today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Served by the Platform executable today.
    Exists,
    /// Named by the plan. No route serves it.
    Proposed,
}

/// One operation of the forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForgeOp {
    pub id: &'static str,
    pub area: &'static str,
    pub effect: Effect,
    pub method: &'static str,
    pub path: &'static str,
    pub standing: Standing,
    /// The seam in this library that the route would call.
    pub seam: &'static str,
}

const fn read(
    id: &'static str,
    area: &'static str,
    path: &'static str,
    seam: &'static str,
) -> ForgeOp {
    ForgeOp {
        id,
        area,
        effect: Effect::Read,
        method: "GET",
        path,
        standing: Standing::Proposed,
        seam,
    }
}

const fn command(
    id: &'static str,
    area: &'static str,
    path: &'static str,
    seam: &'static str,
) -> ForgeOp {
    ForgeOp {
        id,
        area,
        effect: Effect::Command,
        method: "POST",
        path,
        standing: Standing::Proposed,
        seam,
    }
}

const fn exists(mut op: ForgeOp) -> ForgeOp {
    op.standing = Standing::Exists;
    op
}

/// The operations of plan section 4.10. Paths of proposed rows are a proposal.
pub const OPERATIONS: &[ForgeOp] = &[
    // Code. The only command is a Git push, which is not an API operation.
    read(
        "code.branches",
        "code",
        "/v1/repos/:owner/:name/branches",
        "code::CodeReader::branches",
    ),
    read(
        "code.commits",
        "code",
        "/v1/repos/:owner/:name/branches/:branch/commits",
        "code::CodeReader::commits",
    ),
    // Workflows.
    read(
        "workflows.list",
        "workflows",
        "/v1/projects/:id/workflows",
        "workflows::WorkflowRegistry::list",
    ),
    read(
        "workflows.read",
        "workflows",
        "/v1/projects/:id/workflows/:digest",
        "workflows::WorkflowRegistry::read",
    ),
    command(
        "workflows.register",
        "workflows",
        "/v1/projects/:id/workflows",
        "workflows::WorkflowRegistry::register",
    ),
    // CI.
    read("ci.runs", "ci", "/v1/ci/runs", "ci::CiRuns::list"),
    exists(read("ci.run", "ci", "/v1/requests/:id", "ci::RunRow")),
    exists(command(
        "ci.submit",
        "ci",
        "/v1/ci/runs",
        "ci::CiRuns::file",
    )),
    exists(command(
        "ci.cancel",
        "ci",
        "/v1/requests/:id/cancel",
        "none: the executable serves it",
    )),
    // Tickets.
    read(
        "tickets.list",
        "tickets",
        "/v1/projects/:id/tickets",
        "tickets::PlanStore::open_tickets",
    ),
    read(
        "tickets.read",
        "tickets",
        "/v1/projects/:id/tickets/:ticket",
        "tickets::PlanStore::read",
    ),
    read(
        "tickets.write_set",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/write-set",
        "queue::MergeEngine::write_set",
    ),
    read(
        "tickets.overlaps",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/overlaps",
        "tickets::overlaps",
    ),
    command(
        "tickets.open",
        "tickets",
        "/v1/projects/:id/tickets",
        "tickets::PlanStore::open",
    ),
    command(
        "tickets.edit",
        "tickets",
        "/v1/projects/:id/tickets/:ticket",
        "tickets::PlanStore::edit",
    ),
    command(
        "tickets.close",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/close",
        "tickets::PlanStore::close",
    ),
    command(
        "tickets.apply_template",
        "tickets",
        "/v1/projects/:id/tickets/:ticket/template",
        "tickets::Template::check",
    ),
    // Queue.
    read(
        "queue.read",
        "queue",
        "/v1/projects/:id/queue",
        "queue::MergeQueue::line",
    ),
    read(
        "queue.candidate",
        "queue",
        "/v1/projects/:id/queue/candidates/:oid",
        "queue::MergeEngine::forecast",
    ),
    read(
        "queue.question",
        "queue",
        "/v1/projects/:id/queue/questions/:term",
        "queue::Question",
    ),
    command(
        "queue.enter",
        "queue",
        "/v1/projects/:id/queue",
        "queue::MergeQueue::enter",
    ),
    command(
        "queue.leave",
        "queue",
        "/v1/projects/:id/queue/:ticket/leave",
        "queue::MergeQueue::leave",
    ),
    command(
        "queue.answer",
        "queue",
        "/v1/projects/:id/queue/questions/:term/answer",
        "queue::MergeQueue::answer",
    ),
    command(
        "queue.set_policy",
        "queue",
        "/v1/projects/:id/queue/policy",
        "queue::MergeQueue::set_policy",
    ),
    // Cache.
    read(
        "cache.stats",
        "cache",
        "/v1/cache",
        "build_cache::BuildStore::stats",
    ),
    command(
        "cache.set_budget",
        "cache",
        "/v1/cache/budget",
        "build_cache::BuildStore::set_budget",
    ),
];

/// The operation with this id.
pub fn operation(id: &str) -> Option<&'static ForgeOp> {
    OPERATIONS.iter().find(|op| op.id == id)
}

/// Whether a browser could ever be offered `op`. A command never is (owner decision 6).
pub fn offered_to_browser(op: &ForgeOp) -> bool {
    op.effect == Effect::Read
}
