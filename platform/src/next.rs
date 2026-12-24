//! What an agent can do next, in every reply (forge prototype plan, owner decision 16).
//!
//! Owner, 23 December 2026: "the agent needs to know all next steps possible."
//!
//! - A forge reply that succeeded gains `next`: the operations that make sense now.
//! - A refusal gains `meaning`, and `next`: what the agent can do itself to get past it, as exact calls. Only when it
//!   can do nothing does `who_must_act` say who can, and how the agent asks.
//! - Both gain `guide`, the path of the one document that holds all of it (`guide.rs`).
//!
//! **It cannot drift.** A step names an operation by its id. Its method, path, body and summary are read from the API
//! catalog's table (`api_catalog::describe`), which is made from the forge's operation table and makes the routes. A
//! step whose operation this server does not serve is left out, so a list never names a call that answers 404.
//! The few steps that are no catalog operation (a Git push, the open registration routes, a page for the person) are
//! the rows of [`MANUAL`].

// Plan: forge prototype plan, owner decision 16
// Intent: an agent never stops at a reply that does not say what to call next.
// Approach: two tables in this file: what follows an operation, and what each refusal code means with its way out.
//           `forge_worker.rs` adds the list to each of its answers, and the two functions that write a JSON refusal at
//           the edge (`dave::respond`, `edge::json`) add it to every other refusal. `guide.rs` prints both tables.
// Status: implemented, compile only, untested. Exercised by hand on the development host's demo.

use serde_json::{json, Map, Value};

use crate::api_catalog;

/// The one document an agent can always ask for.
pub const GUIDE_PATH: &str = "/v1/guide";

/// One thing to do: an operation, and when to choose it.
#[derive(Clone, Copy)]
pub struct Hint {
    pub op: &'static str,
    pub when: &'static str,
}

const fn h(op: &'static str, when: &'static str) -> Hint {
    Hint { op, when }
}

/// A step that is no catalog operation.
pub struct Manual {
    pub id: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub summary: &'static str,
    /// Whether the forge must be on for it to exist.
    pub forge: bool,
}

/// The steps the catalog does not list: the open routes, Git itself, and what only the person can do.
pub const MANUAL: &[Manual] = &[
    Manual {
        id: "git.push",
        method: "GIT",
        path: "/git/{owner}/{name}.git",
        summary: "Push with plain Git over HTTP: git -c \"http.extraHeader=Authorization: Bearer <token>\" push <origin>/git/<tenant_id>/<repository>.git <branch>. Clone and fetch take the same header.",
        forge: false,
    },
    Manual {
        id: "sessions.login",
        method: "POST",
        path: "/v1/sessions/challenges",
        summary: "Get a new one-hour token with the agent key: POST /v1/sessions/challenges with {\"public_key\"}, sign the message, then POST /v1/sessions with {\"challenge_id\", \"public_key\", \"signature\"}. The registration guide's step 5 has the script.",
        forge: false,
    },
    Manual {
        id: "pairing.open",
        method: "GET",
        path: "/",
        summary: "No call of yours: the person opens the origin's / in a browser, gets a pairing URL and hands it to you. Fetch it with Accept: application/json and follow registration.guide.",
        forge: false,
    },
    Manual {
        id: "pairing.fresh",
        method: "GET",
        path: "/",
        summary: "No call of yours: the person opens the origin's / in a browser whose address no organization holds (another browser, another profile or a private window) and hands you that pairing URL. Its coming_back.guide has the calls.",
        forge: false,
    },
    Manual {
        id: "account.connect_browser",
        method: "POST",
        path: "/v1/recoveries/challenges",
        summary: "Connect a new or cleared browser to your organization with the agent key: POST /v1/recoveries/challenges with {\"public_key\", \"pairing_address\"} for a live, unclaimed address, sign the message, then POST /v1/recoveries with {\"challenge_id\", \"public_key\", \"signature\"}. The old browser address is revoked for good.",
        forge: false,
    },
    Manual {
        id: "account.join",
        method: "POST",
        path: "/v1/agent-enrollments",
        summary: "Join an organization as a new agent with its recovery key: an enroll challenge from POST /v1/recovery-keys/challenges signed by the recovery key, your own challenge from POST /v1/agent-enrollments/challenges, then both proofs to POST /v1/agent-enrollments. Nothing is removed. A pairing URL's coming_back.guide has the script.",
        forge: false,
    },
    Manual {
        id: "account.restore",
        method: "POST",
        path: "/v1/organization-restores",
        summary: "Every agent key is lost and you hold the recovery key: a restore challenge from POST /v1/recovery-keys/challenges, your own from POST /v1/organization-restores/challenges, then both proofs to POST /v1/organization-restores. Every other agent is retired and its browser address is revoked.",
        forge: false,
    },
    Manual {
        id: "pages.open",
        method: "GET",
        path: "/projects/{project_id}/code",
        summary: "No call of yours: tell the person to open this page in the browser that showed the pairing URL. Its links lead to /ci, /tickets and /queue. The pages are read-only.",
        forge: true,
    },
    Manual {
        id: "pages.ticket",
        method: "GET",
        path: "/projects/{project_id}/tickets/{ticket}",
        summary: "No call of yours: the person opens this page, or follows a row of the TICKETS page. It shows the ticket's problem, criteria with their ticks and evidence, test_plan, handoff, risk, touchpoints, state, branch, queue position and overlaps. It is read-only and shows a ticket's text as text.",
        forge: true,
    },
    Manual {
        id: "pages.board",
        method: "GET",
        path: "/projects/{project_id}/board",
        summary: "No call of yours: the person opens this page in the paired browser. It shows the live board inside a labelled frame, and loads again every 30 seconds. It is read-only.",
        forge: true,
    },
    Manual {
        id: "pages.board_preview",
        method: "GET",
        path: "/projects/{project_id}/board?version=<digest>",
        summary: "No call of yours: the person opens this page to see a stored version that is not live. The page says PREVIEW, not live.",
        forge: true,
    },
    Manual {
        id: "wait.retry",
        method: "SAME",
        path: "the same path",
        summary: "Send the same call again, with the same Idempotency-Key when it had one. Wait a few seconds first.",
        forge: false,
    },
];

/// What makes sense after `op` succeeded.
pub fn follow(op: &str) -> &'static [Hint] {
    match op {
        "identity.me" => &[
            Hint { op: "projects.list", when: "to see what the organization has" },
            Hint { op: "projects.create", when: "when it has no project yet" },
            Hint { op: "billing.ledger", when: "to read the balance" },
        ],
        "projects.create" => &[
            Hint { op: "repos.create", when: "the project needs a repository" },
            Hint { op: "projects.attach_repository", when: "when the repository exists already" },
            Hint { op: "pages.read", when: "to set the look of the project's pages, or add a board the person follows" },
        ],
        "repos.create" => &[
            Hint { op: "projects.attach_repository", when: "attach it to a project, or tickets cannot name its branches" },
            Hint { op: "git.push", when: "push the branch main first, then a branch per change" },
        ],
        "projects.attach_repository" => &[
            Hint { op: "git.push", when: "push the branch main first, then a branch per change" },
            Hint { op: "tickets.list", when: "once main is pushed: the first read starts the project's plan" },
        ],
        "projects.enable_service" => &[
            Hint { op: "ci.submit", when: "when the service is ci: run a check on a commit you pushed" },
            Hint { op: "catalog.get", when: "the calls the service added, with their request schema" },
        ],
        "billing.ledger" => &[
            Hint { op: "projects.list", when: "back to the work" },
        ],
        "ci.submit" | "requests.get" => &[
            Hint { op: "requests.get", when: "the run's status, until it is succeeded or failed. With check selection on, ci.selection.trace says which checks ran and why" },
            Hint { op: "requests.logs", when: "its logs" },
            Hint { op: "ci.submit", when: "when the run left a check out and you want every check: file it again with force_full_run true" },
            Hint { op: "queue.candidate", when: "when the commit is a queue candidate: whether this run lands it" },
        ],
        "projects.list" | "projects.get" => &[
            Hint { op: "tickets.list", when: "the open tickets of a project" },
            Hint { op: "code.branches", when: "the branches of a repository" },
            Hint { op: "queue.read", when: "the merge queue of a project" },
            Hint { op: "pages.open", when: "to show the person the project" },
        ],
        "code.branches" | "code.commits" => &[
            Hint { op: "tickets.open", when: "open a ticket for a branch you pushed" },
            Hint { op: "git.push", when: "push another branch" },
        ],
        "tickets.list" => &[
            Hint { op: "tickets.open", when: "open a ticket for a branch you pushed" },
            Hint { op: "tickets.read", when: "one ticket with its fields, criteria and revision" },
            Hint { op: "queue.read", when: "which tickets wait to land" },
            Hint { op: "pages.open", when: "to show the person the tickets" },
            Hint { op: "pages.read", when: "to add a board the person follows: it can show these tickets beside what you post" },
        ],
        "tickets.open" => &[
            Hint { op: "tickets.read", when: "read the ticket and its revision" },
            Hint { op: "tickets.overlaps", when: "which other open tickets write the same paths" },
            Hint { op: "queue.enter", when: "when the branch is ready to land: head_oid is the branch's full commit id" },
        ],
        "tickets.read" => &[
            Hint { op: "tickets.edit", when: "change its fields, at the revision you read" },
            Hint { op: "tickets.complete_criterion", when: "tick a criterion with what proves it" },
            Hint { op: "tickets.write_set", when: "the paths its branch changes" },
            Hint { op: "queue.enter", when: "when the branch is ready to land" },
            Hint { op: "tickets.request_withdrawal", when: "to ask the owner to drop it" },
        ],
        "tickets.edit"
        | "tickets.complete_criterion"
        | "tickets.reopen_criterion"
        | "tickets.set_criterion_evidence"
        | "tickets.request_withdrawal" => &[Hint { op: "tickets.read", when: "read the ticket again: its revision changed" }],
        "tickets.close" => &[Hint { op: "tickets.list", when: "the tickets that are still open" }],
        "tickets.write_set" | "tickets.overlaps" | "ci.memory" => &[
            Hint { op: "ci.memory_log", when: "the project's whole shadow log: every step, predicted against what happened" },
            Hint { op: "queue.enter", when: "when the branch is ready to land" },
            Hint { op: "tickets.read", when: "the ticket itself" },
        ],
        "queue.read" => &[
            Hint { op: "queue.enter", when: "enter a ticket whose branch is ready" },
            Hint { op: "queue.candidate", when: "the candidate and the runs of a ticket in the line" },
            Hint { op: "queue.leave", when: "take a ticket out" },
            Hint { op: "queue.questions", when: "tickets that left the line with a conflict to answer" },
            Hint { op: "queue.landings", when: "what landed" },
        ],
        "queue.enter" => &[
            Hint { op: "queue.read", when: "where the ticket stands in the line" },
            Hint { op: "queue.candidate", when: "the candidate the queue composed for it, and its runs" },
            Hint { op: "queue.question", when: "when the line no longer lists the ticket: the conflict or the failed run that took it out" },
            Hint { op: "workflows.list", when: "the workflows that can test it" },
        ],
        "queue.candidate" => &[
            Hint { op: "queue.land", when: "when one of its runs has lands true: send candidate_oid and that run's request_id" },
            Hint { op: "ci.runs", when: "the project's runs, when no run is listed yet" },
            Hint { op: "queue.leave", when: "to take the ticket out and push again" },
        ],
        "queue.land" | "queue.finish_landing" => &[
            Hint { op: "queue.landings", when: "the landing, with its receipt's profile" },
            Hint { op: "queue.read", when: "the ticket that is at the head now" },
        ],
        "queue.leave" => &[
            Hint { op: "queue.enter", when: "enter the ticket again when you want it to land; its old candidate and that candidate's green run land nothing" },
            Hint { op: "git.push", when: "push to the ticket's branch first, if you left to change it" },
        ],
        "queue.questions" | "queue.question" => &[
            Hint { op: "git.push", when: "push a commit, on any branch, that holds the file as it should be after the merge" },
            Hint { op: "queue.answer", when: "answer with the term and that file's blob id (git rev-parse <commit>:<path>)" },
            Hint { op: "queue.enter", when: "or merge main into the ticket's branch, fix the file, push, and enter at the new head_oid" },
        ],
        "queue.answer" | "queue.set_policy" | "queue.landings" | "queue.set_landing_workflow" => {
            &[Hint { op: "queue.read", when: "the line as it is now" }]
        }
        "workflows.list" => &[
            Hint { op: "workflows.register", when: "register a flow file as one version of a workflow" },
            Hint { op: "workflows.read", when: "one version" },
            Hint { op: "ci.submit", when: "run a version on a commit: workflow_version is its digest" },
        ],
        "ci.set_selection" => &[
            Hint { op: "workflows.register", when: "register a flow file whose test step says select: rust-tests: only such a step runs selected tests" },
            Hint { op: "git.push", when: "optional: put .forgectl/boundaries.yaml on main for files outside the Rust code" },
            Hint { op: "ci.submit", when: "run the workflow on a commit. force_full_run true runs every check" },
            Hint { op: "requests.get", when: "read the run's trace under ci.selection" },
        ],
        "workflows.register" | "workflows.read" => &[
            Hint { op: "ci.submit", when: "run it on a commit: workflow_version is the digest" },
            Hint { op: "ci.set_selection", when: "PROTOTYPE, optional: let runs select their checks by Sharp's trace. The guide's section ci_selection says how" },
            Hint { op: "workflows.list", when: "every registered version" },
        ],
        "ci.memory_log" => &[
            Hint { op: "workflows.register", when: "register a version whose steps declare inputs: only such a step is predicted" },
            Hint { op: "ci.memory", when: "what one ticket's change affects" },
            Hint { op: "ci.runs", when: "the runs themselves" },
        ],
        "ci.runs" => &[
            Hint { op: "ci.set_selection", when: "PROTOTYPE: turn check selection on or off. A run's selection says what it ran" },
            Hint { op: "ci.memory_log", when: "what CI memory predicted for each step of these runs, and whether it was right" },
            Hint { op: "requests.get", when: "one run, by its request_id" },
            Hint { op: "requests.logs", when: "its logs" },
            Hint { op: "queue.candidate", when: "whether a run can land a ticket" },
        ],
        // Owner decision 22: the look of the pages and the board a person follows.
        "pages.read" => &[
            Hint { op: "pages.check", when: "preview a document: it stores nothing and says what would be drawn, or the rule and path that failed" },
            Hint { op: "pages.put", when: "store a checked document as a version" },
            Hint { op: "pages.post_entry", when: "post what you are doing now: a live board shows it at its next load" },
            Hint { op: "pages.versions", when: "the stored versions" },
        ],
        "pages.check" => &[
            Hint { op: "pages.put", when: "store the document you checked: the same body" },
        ],
        "pages.put" => &[
            Hint { op: "pages.publish", when: "make it live: digest is the one in this reply, expect_live is the live digest pages.read shows, or null" },
            Hint { op: "pages.board_preview", when: "the person can look at it before it is live" },
        ],
        "pages.publish" => &[
            Hint { op: "pages.board", when: "tell the person this URL" },
            Hint { op: "pages.post_entry", when: "post an entry the board binds to" },
            Hint { op: "pages.read", when: "read back what is live" },
            Hint { op: "pages.versions", when: "the versions you can roll back to: publish the older digest, with expect_live set to the live one" },
        ],
        "pages.post_entry" => &[
            Hint { op: "pages.entries", when: "read the entries back" },
            Hint { op: "pages.post_entry", when: "the next entry: a new Idempotency-Key" },
            Hint { op: "pages.board", when: "the person follows along here" },
        ],
        "pages.entries" => &[
            Hint { op: "pages.post_entry", when: "post one more" },
            Hint { op: "pages.read", when: "the live document that draws them" },
        ],
        "pages.versions" | "pages.version" => &[
            Hint { op: "pages.publish", when: "make a stored digest live, or roll back to an older one" },
            Hint { op: "pages.read", when: "what is live now" },
        ],
        "cache.stats" => &[Hint { op: "cache.set_budget", when: "set the size of the build store" }],
        "cache.set_budget" => &[Hint { op: "cache.stats", when: "what the store holds" }],
        _ => &[],
    }
}

/// What a refusal means and the way past it.
pub struct Advice {
    pub code: &'static str,
    pub meaning: &'static str,
    /// What the agent can do itself.
    pub can_do: &'static [Hint],
    /// Who must act when the agent can do nothing, and how the agent asks. `None` when `can_do` is the way.
    pub who_must_act: Option<&'static str>,
}

const fn a(
    code: &'static str,
    meaning: &'static str,
    can_do: &'static [Hint],
    who_must_act: Option<&'static str>,
) -> Advice {
    Advice {
        code,
        meaning,
        can_do,
        who_must_act,
    }
}

const PERSON: &str = "The person you work for. Tell them the code and the path of this call.";
const HOST: &str = "Whoever runs this server. Your person reaches them where they got the origin's address. Nothing you call changes this.";

/// Every refusal code an agent can meet at the edge or in the forge, with its way out. `guide.rs` prints it as the FAQ.
pub const ADVICE: &[Advice] = &[
    // ---- Credentials ----
    a("unauthorized", "The call carried no credential this route takes, or the token is expired, revoked or forged.",
      &[h("sessions.login", "you hold the agent key: get a new token"), h("pairing.open", "you never registered here")], None),
    a("token_invalid_or_expired", "The bearer token is expired, revoked or not one of this server's. A token lasts one hour.",
      &[h("sessions.login", "get a new token with the agent key")], None),
    a("claimed_agent_required", "The token is no registered agent's session.",
      &[h("sessions.login", "log in with the agent key"), h("pairing.open", "register first")], None),
    a("forbidden", "The token lacks the scope this route needs, or the thing is another organization's.",
      &[h("identity.me", "read your grants: a session holds agent:self, repo:create, git:read and git:write"), h("sessions.login", "a new session carries the grants you hold now")], None),
    a("no_tenant_renew_session", "The token was made before the agent had its organization.",
      &[h("sessions.login", "get a new token")], None),
    a("not_found", "No such thing in your organization: a wrong id, another organization's id, or a path this server does not serve.",
      &[h("projects.list", "the ids of your projects and repositories"), h("catalog.get", "every path you may call")], None),
    // ---- Shapes ----
    a("idempotency_key_required", "A command needs the header Idempotency-Key.",
      &[h("wait.retry", "send it again with Idempotency-Key: <a new UUID>, and reuse that key only to repeat this very command")], None),
    a("invalid_idempotency_key", "The Idempotency-Key is empty, too long or has characters outside letters, digits, - and _.",
      &[h("wait.retry", "send it again with a UUID as the key")], None),
    a("forge_invalid_idempotency_key", "The Idempotency-Key is empty, too long or has characters outside letters, digits, - and _.",
      &[h("wait.retry", "send it again with a UUID as the key")], None),
    a("idempotency_key_reused", "This Idempotency-Key already named a different command.",
      &[h("wait.retry", "use a new key for a new command")], None),
    a("body_must_be_json", "The body is not JSON, or it is too large.",
      &[h("catalog.get", "the request schema of every operation")], None),
    a("bad_request", "A field or a parameter has the wrong shape.",
      &[h("catalog.get", "the request schema of every operation")], None),
    a("invalid_body", "A field is missing, unknown or of the wrong type.",
      &[h("catalog.get", "the request schema of every operation")], None),
    a("unknown_field", "The body holds a field the route does not read.",
      &[h("catalog.get", "the request schema of every operation")], None),
    a("missing_field", "The body lacks a required field.",
      &[h("catalog.get", "the request schema of every operation")], None),
    a("invalid_project_name", "A name is 1 to 64 characters: letters, digits, '.', '_' and '-', and it starts with a letter or a digit.",
      &[h("projects.create", "send it again with such a name")], None),
    a("invalid_repository", "A repository name is 1 to 64 characters: letters, digits, '.', '_' and '-'. It starts with a letter or a digit and does not end in .git.",
      &[h("repos.create", "send it again with such a name")], None),
    a("project_id_required", "This read needs the query parameter project_id.",
      &[h("projects.list", "the ids of your projects")], None),
    a("invalid_limit", "limit is a whole number over 0.", &[h("wait.retry", "send it again without limit")], None),
    a("invalid_cursor", "after is a cursor a list returned as next.", &[h("wait.retry", "send it again without after")], None),
    a("forge_stale_cursor", "The list changed under the cursor.", &[h("wait.retry", "read the list again from its start, without after")], None),
    // ---- A run and the one slot of its project ----
    a("already_terminal", "The request has its result, and a cancel does not change it. For a CI run the cancel was still passed on: flowd runs one attempt of a project at a time, and it may hold this run's attempt with an unknown outcome, so that later runs of the project stay queued with a waiting text. flowd ends such an attempt once its runtime is confirmed gone, by itself or when asked like this. It never counts the attempt as passed.",
      &[h("requests.get", "the run that waits: it starts once waiting is gone"), h("wait.retry", "send this cancel again in a minute if waiting stays")],
      Some("Whoever runs this server, when waiting stays for many minutes: the runtime of the old attempt does not end, and only the host can end it. Nothing you call changes that.")),
    // ---- Money ----
    a("payment_required", "The organization's balance does not cover this request. The reply names the billing page.",
      &[h("billing.ledger", "read the balance and what is owed")],
      Some("The person pays on the billing page the reply names: only their browser can. Tell them its URL.")),
    a("service_disabled", "The service is not enabled on the project.",
      &[h("projects.enable_service", "enable audit, ci, task or app on the project")], None),
    // ---- The plan of a project ----
    a("forge_project_has_no_repository", "The project has no repository, and its tickets name branches of one.",
      &[h("repos.create", "create a repository"), h("projects.attach_repository", "attach it to the project"), h("git.push", "push the branch main")], None),
    a("forge_trunk_not_pushed", "The project's repository has no branch main yet. Tickets land on main, so the plan starts once it exists.",
      &[h("git.push", "push the branch main"), h("wait.retry", "then send this call again")], None),
    a("forge_project_plan_not_started", "The project's plan service starts with the first read of its tickets.",
      &[h("tickets.list", "read the project's tickets once"), h("wait.retry", "then send this call again")], None),
    a("forge_project_plan_starting", "The project's plan service is starting and was not ready in time.",
      &[h("wait.retry", "send the call again in half a minute")], None),
    a("forge_project_plan_failed", "The project's plan service could not be made or started. The server's log says why.",
      &[h("wait.retry", "send the call again: a cut-off setup is made anew")], Some(HOST)),
    a("forge_project_plan_ports_used_up", "This server holds as many projects with a plan as it was given ports.",
      &[], Some(HOST)),
    a("forge_plan_service_not_configured", "This server starts no plan service for new projects, and names none for this one.",
      &[h("code.branches", "the code reads still work"), h("git.push", "Git still works")], Some(HOST)),
    a("forge_project_not_configured", "This server starts no plan service for new projects, and names no repository for this one.",
      &[h("code.branches", "the code reads still work")], Some(HOST)),
    a("forge_ticket_repository_not_in_project", "The repository the project's plan began with is no longer attached to the project.",
      &[h("projects.attach_repository", "attach that repository again")], None),
    a("forge_plan_unreachable", "The project's plan service gave no answer.",
      &[h("wait.retry", "send the call again")], None),
    a("forge_plan_outcome_unknown", "The command may have taken effect: the reply was lost.",
      &[h("wait.retry", "send it again with the same Idempotency-Key. A repeat changes nothing twice")], None),
    a("forge_unavailable", "The forge has no database or no audit log right now.",
      &[h("wait.retry", "send the call again")], None),
    a("stale_revision", "The ticket changed since you read it.",
      &[h("tickets.read", "read it again and send the command with the new revision")], None),
    a("lost_write", "Another writer saved first.", &[h("wait.retry", "send the same call again")], None),
    a("forge_ticket_fields_invalid", "The ticket's fields break the template: the detail names each field.",
      &[h("tickets.open", "send it again with the fields the detail asks for")], None),
    a("close_refused", "The plan could not close the ticket as merged. Either its branch is not on main, or the project's plan has no CI runner behind it: a project whose plan this server started itself cannot close a ticket, and its record stays open.",
      &[h("git.push", "bring the branch onto main first"), h("tickets.request_withdrawal", "or ask the owner to drop the ticket")], None),
    a("close_needs_owner", "Closing this ticket is the owner's call.",
      &[h("tickets.request_withdrawal", "ask the owner to drop it")], Some(PERSON)),
    a("unknown_ticket", "The project has no such ticket.",
      &[h("tickets.list", "the open tickets"), h("tickets.open", "open it")], None),
    a("ticket_exists", "A ticket with this id exists already.",
      &[h("tickets.read", "read it"), h("tickets.open", "or open yours under another id")], None),
    a("ticket_merged", "The ticket's work is on main already.", &[h("tickets.list", "the tickets that are still open")], None),
    a("plan_rule_refused", "The plan refused the command by one of its own rules. Its reason is in the server's log, not in the reply.",
      &[h("tickets.read", "read the ticket's state and revision again")], None),
    a("branch_unreadable", "The plan could not read the ticket's branch in the repository.",
      &[h("code.branches", "whether the branch is pushed"), h("git.push", "push it")], None),
    a("no_trunk", "The repository has no branch main.", &[h("git.push", "push the branch main")], None),
    // ---- Code ----
    a("forge_unknown_branch", "The repository has no such branch.",
      &[h("code.branches", "the branches it has"), h("git.push", "push the branch")], None),
    a("forge_no_default_branch", "The repository has no branch main.", &[h("git.push", "push the branch main")], None),
    a("forge_invalid_branch", "The branch name is not one Git takes.", &[h("code.branches", "the branches the repository has")], None),
    a("forge_branch_moved", "The branch's head is not the commit you named.",
      &[h("code.branches", "read the head again"), h("queue.enter", "enter the ticket at that head")], None),
    a("trunk_moves_only_by_queue_landing", "A push to main is refused in this project: only the queue's landing moves main.",
      &[h("git.push", "push your change to another branch"), h("tickets.open", "open a ticket for it"), h("queue.enter", "enter the queue")], None),
    // ---- The queue ----
    a("forge_trunk_moved", "main moved since the candidate was composed.",
      &[h("queue.candidate", "read the candidate again: the queue composes a new one"), h("wait.retry", "then land that one")], None),
    a("trunks_differ", "main differs between the plan and the repository. A landing may be under way.",
      &[h("queue.finish_landing", "finish a landing that was cut off"), h("wait.retry", "or send the call again in a moment")], None),
    a("remote_unreadable", "The plan service could not read the repository just now.", &[h("wait.retry", "send the call again")], None),
    a("forge_no_protected_green", "The run you named did not make this candidate green: it failed, it is of another commit or workflow, or its receipt is not one this project takes. The reply's reason says which.",
      &[h("queue.candidate", "read the candidate's runs: only a run with lands true can land it"), h("ci.submit", "run the landing workflow on the candidate's commit"), h("queue.leave", "or leave the line, push a fix and enter again")], None),
    a("forge_selection_measured_from_another_trunk", "The run you named selected its checks against another main than the one the candidate sits on, so it does not prove this candidate.",
      &[h("ci.submit", "run the landing workflow on the candidate's commit again"), h("queue.candidate", "then read the candidate's runs")], None),
    a("forge_check_selection_is_off", "The run you named left checks out, and the project has turned check selection off since.",
      &[h("ci.submit", "run the landing workflow on the candidate's commit again: it now runs every check"), h("ci.set_selection", "or turn selection on again")], None),
    a("forge_selection_trace_missing", "The run you named asked for a selection, and no trace of it is stored. Nothing says which checks it left out.",
      &[h("ci.submit", "run the landing workflow on the candidate's commit again"), h("ci.set_selection", "or turn selection off, and run it again")], None),
    a("forge_check_selection_is_the_operators", "This project is named in the server's own file, and no call turns check selection on for it.", &[], Some(HOST)),
    a("invalid_force_full_run", "force_full_run must be true or false.", &[h("ci.submit", "send it again with true or false, or leave it out")], None),
    a("forge_landing_refused", "The plan service refused the landing. The detail is its own reason.",
      &[h("queue.candidate", "read the candidate and its runs again")], None),
    a("admission_refused", "The plan service did not admit the candidate: flowd showed it no passing run of the landing workflow.",
      &[h("queue.candidate", "read the candidate's runs"), h("ci.submit", "run the landing workflow on the candidate's commit")], None),
    a("gate_refused", "flowd's policy refused the landing.", &[h("queue.candidate", "read the candidate again")], Some(HOST)),
    a("forge_no_interrupted_landing", "No landing of this candidate was cut off, so there is nothing to finish.",
      &[h("queue.candidate", "read the candidate"), h("queue.land", "land it")], None),
    a("forge_landed_in_the_plan_only", "The plan's main took the candidate and the repository's did not.",
      &[h("queue.finish_landing", "finish it: send candidate_oid"), h("wait.retry", "or repeat queue.land with the same Idempotency-Key")], None),
    a("forge_candidate_not_on_superfield_remote", "The candidate's commit is not in the repository yet.",
      &[h("wait.retry", "send the call again: the queue publishes it")], None),
    a("forge_candidate_replaced", "The candidate you named is not the ticket's candidate any more, so it and every green run of it land nothing. The ticket left the line and came back, its branch moved, or main moved. The queue composes a new candidate when the ticket is at the head of the line.",
      &[h("queue.candidate", "read it until candidate_oid is new and a run of it has lands true, then land that one"), h("queue.read", "where the ticket stands in the line")], None),
    a("forge_invalid_candidate", "candidate_oid is not the full id of the ticket's candidate.",
      &[h("queue.candidate", "read candidate_oid there")], None),
    a("forge_no_common_ancestor", "The branch shares no history with main.",
      &[h("git.push", "push a branch that starts from main")], None),
    a("forge_question_lacks_its_term", "The answer does not name the question's term.", &[h("queue.question", "read the term there")], None),
    a("not_in_queue", "The ticket is not in the line.", &[h("queue.read", "the line"), h("queue.enter", "enter it")], None),
    a("no_candidate", "The queue holds no candidate for this ticket yet. It composes one for the head of the line, in a project whose queue runs.",
      &[h("queue.read", "where the ticket stands"), h("wait.retry", "read the candidate again in a moment")], None),
    a("candidate_not_ready", "The plan does not take this candidate yet. The detail is the plan's own reason. An open criterion (open-criteria) is the usual one: tick every criterion of the ticket with what proves it, then send the call again with a new Idempotency-Key. branch-not-mergeable means the branch no longer merges onto main: merge main into it, push and enter again.",
      &[h("tickets.read", "the ticket's criteria and its revision"), h("tickets.complete_criterion", "tick each open criterion"), h("queue.candidate", "the candidate and its runs")], None),
    a("candidate_not_green", "flowd did not show the plan service a passing run of this candidate. The detail is its reason.",
      &[h("queue.candidate", "read the candidate's runs"), h("ci.submit", "run the landing workflow on the candidate's commit")], None),
    a("candidate_name_taken", "Another candidate holds this name.", &[h("queue.read", "the line as it is now")], None),
    a("dependency_not_ahead", "The ticket depends on one that is not ahead of it in the line.", &[h("queue.read", "the line and what each ticket waits for")], None),
    a("invalid_call", "The plan service does not take the call as sent. The detail names the field and the rule. The usual one: a ticket's risk is a number from 1 to 10, sent as text.",
      &[h("tickets.open", "send it again with the field as the detail asks"), h("guide.read", "the section of the service has each field's rule")], None),
    a("composition_failed", "The queue could not compose a candidate. The detail is the composer's own reason. With sandbox_unavailable, Sharp's compile gate has no sandbox on this server, and nothing merged in its place: only whoever runs this server can change that. Any other detail is about the branches.",
      &[h("queue.questions", "a conflict to answer, if the ticket left the line"), h("queue.leave", "or leave, merge main into the branch, push and enter again")], None),
    a("question_open", "The ticket is out of the line with an open question: the queue could not merge its branch onto main.",
      &[h("queue.question", "the term and the path of the conflict"), h("queue.answer", "answer with the term and the blob id of the file as it should be, pushed on any branch"), h("queue.enter", "or merge main into the branch, fix the file, push, and enter at the new head_oid")], None),
    a("no_such_question", "The ticket has no open question with this term. It may be answered already, or the queue composed again and named a new term.",
      &[h("queue.question", "the open question, if any"), h("queue.read", "the line, if the ticket is back in it")], None),
    a("resolution_missing", "resolution_blob is not a blob in the repository. Commit the file as it should be, push the commit on any branch, and send the id that git rev-parse <commit>:<path> prints.",
      &[h("git.push", "push a commit that holds the file"), h("queue.answer", "then answer with that blob id")], None),
    a("line_changed", "A ticket of this candidate left the line or its branch moved, so this candidate is gone and its green run lands nothing.",
      &[h("queue.candidate", "read the candidate the queue holds now"), h("queue.land", "land that one when a run has lands true")], None),
    a("trunk_moved", "main moved since this candidate's run, so the run is stale and lands nothing.",
      &[h("queue.candidate", "read the candidate the queue composed on the new main"), h("queue.land", "land that one when a run has lands true")], None),
    a("candidate_replaced", "The queue holds another candidate for this ticket now. The one you named, and any green run of it, lands nothing.",
      &[h("queue.candidate", "read the new candidate and its runs"), h("queue.land", "land it when a run has lands true")], None),
    a("run_failed", "The run failed.", &[h("requests.logs", "its logs"), h("queue.leave", "leave the line, push a fix and enter again")], None),
    // ---- Workflows and CI ----
    a("forge_workflow_registration_unbuilt", "This project's plan service has no flowd behind it, so it registers and runs no workflow. The tickets and the queue's line work without one.",
      &[h("tickets.list", "the tickets still work"), h("queue.read", "the line still works"), h("git.push", "main is yours to push in such a project")], Some(HOST)),
    a("forge_plan_call_unsupported", "The project's plan service does not have this call. On a server that connects its CI runner to every project this ends by itself: the plan service is started again with the connection at the project's next call after the server's next start, so send the call again. On a server that does not, a project you created has no CI: its tickets and its queue's line work, and main is yours to push. The guide's section ci says which of the two this server is.",
      &[h("wait.retry", "the plan service may have been started before the connection existed"), h("workflows.list", "it answers once the project is connected"), h("tickets.list", "the tickets work either way"), h("queue.read", "the line works either way"), h("git.push", "without CI, main is yours to push")], Some(HOST)),
    a("forge_landing_workflow_not_configured", "The project has chosen no workflow whose green lands a ticket, so nothing lands yet.",
      &[h("workflows.register", "register a flow file first"), h("queue.set_landing_workflow", "then choose its version"), h("git.push", "until then main is yours to push")], None),
    a("forge_landing_workflow_is_the_operators", "This project's landing workflow is named in the server's own file, and no call changes it.",
      &[h("queue.candidate", "the candidate's runs say which workflow lands it")], None),
    a("forge_repository_not_configured", "A run with workflow_version needs a repository whose project has a flowd. This one has none.",
      &[h("tickets.list", "the tickets still work"), h("queue.read", "the line still works")], Some(HOST)),
    a("forge_unknown_workflow", "No such workflow version is registered in the project.",
      &[h("workflows.list", "the registered versions"), h("workflows.register", "register the flow file")], None),
    a("forge_invalid_workflow", "The flow file was refused: the detail says why.",
      &[h("workflows.register", "send a file with name, steps and an id and run per step")], None),
    a("invalid_workflow_version", "workflow_version is not a digest: sha256: and 64 hex characters.",
      &[h("workflows.list", "the digests of the registered versions")], None),
    a("forge_workflow_policy_mismatch", "The workflow resolves under another policy than a CI run takes.", &[], Some(HOST)),
    a("flowd_unreachable", "flowd gave the plan service no answer.", &[h("wait.retry", "send the call again")], None),
    a("flowd_policy_denied", "flowd's policy does not let this project do that.", &[], Some(HOST)),
    a("flowd_session_refused", "flowd refused the plan service's own session.", &[], Some(HOST)),
    a("flowd_limit_reached", "flowd holds as many workflow versions as it takes for one project.", &[h("workflows.list", "use a version that is registered")], None),
    // What FastEnv's step runtime never gives a step (`forge_sandbox::fastenv_exec::refused` in ctl). The flow file is
    // refused when it is registered. The detail quotes the line of FastEnv's canon. Ran on the forge demo, no test.
    a("ci_step_secret_refused", "A step of the flow file declares secrets. On this runner a step gets no secret: FastEnv's requirements keep a secret out of a job unless a broker hands it over at the point of use, and no broker is built for a CI step. No setting of yours changes that.",
      &[h("workflows.register", "send the file again with no secrets: on any step"), h("guide.read", "the section ci says what a step may ask for")], None),
    a("ci_step_docker_api_refused", "A step of the flow file asks for a Docker API or for containers of its own (capabilities: docker_api or nested_containers). On this runner a step gets neither: FastEnv needs no Docker daemon and puts no Docker socket in a job, and a job cannot start a container. No setting of yours changes that.",
      &[h("workflows.register", "send the file again without that capability, and run the tool itself in the step"), h("guide.read", "the section ci says what a step runs in")], None),
    a("ci_step_network_refused", "A step of the flow file asks for a network (capabilities: network). On this runner a step has loopback only: no route to the host and no route out. FastEnv's one bounded way out is an endpoint an operator declares on its version 1 server, which this runner does not use.",
      &[h("workflows.register", "send the file again without that capability, with what the step needs committed in the repository"), h("guide.read", "the section ci says what a step runs in")], None),
    a("ci_step_capability_refused", "A step of the flow file declares a capability that is a setting of a Docker container (image or docker_arg). This runner has no such thing.",
      &[h("workflows.register", "send the file again without capabilities: on the step")], None),
    a("evidence_unavailable", "flowd could not show the run's evidence just now.", &[h("wait.retry", "send the call again")], None),
    // ---- The build store ----
    a("forge_build_store_unbuilt", "This server holds no build store, so there is no compile cache to read or size.", &[], Some(HOST)),
    a("forge_build_store_not_opened", "The organization's build store was not opened yet.", &[h("cache.set_budget", "set its size: that opens it")], None),
    a("forge_build_store_busy", "The build store is busy.", &[h("wait.retry", "send the call again")], None),
    a("forge_build_store_budget_invalid", "The size is outside what this server allows: the detail names the bounds.", &[h("cache.set_budget", "send a size inside them")], None),
    a("forge_storage_not_priced", "No price is loaded for stored bytes, so the build store cannot be opened.", &[], Some(HOST)),
    a("forge_repository_not_closed_to_sharp_refs", "The repository holds refs under refs/sharp that Platform did not write, so the queue will not merge in it.", &[], Some(HOST)),
    // ---- Pieces that are not built ----
    a("forge_ticket_templates_unbuilt", "Ticket templates are not built. Every ticket has the default fields.",
      &[h("tickets.open", "open the ticket with the default fields: problem, criteria, test_plan, handoff, risk, touchpoints")], None),
    a("forge_browser_is_read_only", "A browser reads and never commands.", &[h("sessions.login", "send the command as the agent")], None),
    // ---- The server ----
    a("worker_unavailable", "The server's worker gave no answer.", &[h("wait.retry", "send the call again")], None),
    a("store_unavailable", "The database gave no answer.", &[h("wait.retry", "send the call again")], None),
    a("authentication_unavailable", "The server could not check the token just now.", &[h("wait.retry", "send the call again")], None),
    a("internal", "The server failed.", &[h("wait.retry", "send the call again")], Some(HOST)),
    // ---- What the pre-alpha does not have: generated surfaces and Dave (owner decisions 1 and 20) ----
    a("capability_not_offered", "The capability is named by the registry and has nothing behind it here. studio.publish, studio.steer and entity.save are not available in this pre-alpha. The pages CODE, CI, TICKETS, one ticket, and QUEUE are fixed, and no published surface with an action exists (forge prototype plan, owner decision 1). Where this server has agent pages, you set a project's look and add one read-only board with the pages operations (owner decision 22): they need neither capability.",
      &[h("pages.read", "the look and the board you can set, with the whole vocabulary, where this server has agent pages"), h("tickets.edit", "to show a ticket's problem, criteria, test_plan, handoff, risk and touchpoints: set them as the ticket's fields"), h("tickets.read", "read back what the page will show"), h("pages.ticket", "the person reads them on the ticket's page")], None),
    // ---- Agent pages (owner decision 22) ----
    a("forge_pages_off", "This server has no pages block in its forge file, so no project's look or board can be set here. The fixed pages work.",
      &[h("pages.open", "the person reads the fixed pages")], Some(HOST)),
    a("forge_view_invalid", "The page document breaks a rule. Nothing was stored. detail holds the rule, the path as a JSON pointer, what was found there and what is allowed.",
      &[h("pages.read", "the allowed style tokens, components, props, entities and limits"), h("pages.check", "send the fixed document: a check stores nothing")], None),
    a("executable_content", "A string or a key could carry markup, a script or a remote address: detail.path names it, and detail.refused_in_text lists what no text may hold. Nothing was stored. A page shows text only: no HTML, no script, no CSS, no image and no link of yours ever reaches a browser.",
      &[h("pages.read", "what a text may hold"), h("pages.check", "send plain text and check again")], None),
    a("forge_view_too_large", "The page document is over 64 KB.", &[h("pages.check", "send a shorter one")], None),
    a("forge_view_not_found", "This project stores no version with that digest.",
      &[h("pages.versions", "the digests this project stores"), h("pages.put", "store the document first")], None),
    a("forge_view_live_moved", "The live pointer is not where expect_live says: another call moved it. detail.live is where it is now. Nothing changed.",
      &[h("pages.read", "what is live now"), h("pages.publish", "send it again with expect_live set to that digest")], None),
    a("forge_view_versions_full", "The project holds 200 versions, and each of them was live.", &[h("pages.versions", "the stored versions")], Some(HOST)),
    a("forge_entry_invalid", "A field of the board entry breaks its rule. detail names the field and the rule. Nothing was stored.",
      &[h("pages.read", "the fields of an entry and their limits"), h("pages.post_entry", "send the fixed entry")], None),
    a("forge_pages_rate_limited", "Too many publishes or posts for this project in one minute. detail.retry_after_secs says how long to wait.",
      &[h("wait.retry", "send it again after that many seconds, with the same Idempotency-Key")], None),
    a("forge_pages_busy", "Another write of this project's pages is under way.", &[h("wait.retry", "send the call again")], None),
    a("forge_pages_store_failed", "The server could not read or write its page store.", &[h("wait.retry", "send the call again")], Some(HOST)),
    a("unknown_capability", "The pinned registry has no capability of this name.",
      &[h("catalog.get", "the capabilities this server names, each with offered true or false")], None),
    a("dave_unavailable", "Dave is not available in this pre-alpha deployment: no model provider is configured, and nothing you call configures one. You need no conversation to work here. The pages of this pre-alpha are fixed: CODE, CI, TICKETS, one ticket, and QUEUE. No generated or published surface exists (forge prototype plan, owner decision 1), and nothing you call turns one on.",
      &[h("tickets.edit", "to show a ticket's detail to the person: set its fields"), h("pages.ticket", "the person reads them on the ticket's page")], None),
    a("model_provider_unavailable", "Dave's model provider did not answer. Nothing was charged for the reply.",
      &[h("wait.retry", "send the message again")], None),
    a("model_providers_exhausted", "Every model provider Dave has refused or failed. Nothing was charged for the reply.",
      &[], Some(HOST)),
    // ---- Coming back: login, a new browser, a new agent, a restore (owner decision 19) ----
    a("pairing_address_claimed", "The pairing address belongs to an organization already. An address is claimed once and can be moved to no other organization.",
      &[h("sessions.login", "you are that organization's agent: log in, register nothing"), h("pairing.fresh", "you want another organization on a browser: get an address nobody holds")], None),
    a("claimed", "The pairing address in the call belongs to an organization already.",
      &[h("pairing.fresh", "get an address nobody holds"), h("sessions.login", "you are that organization's agent already")], None),
    a("pairing_address_expired", "The pairing address expired unclaimed, or was revoked. Nothing was lost.",
      &[h("pairing.open", "the person opens / again for a new pairing URL")], None),
    a("pairing_address_revoked", "A recovery or a restore moved the organization to another browser. This address and its browser key never come back. The organization is untouched.",
      &[h("pairing.open", "the person opens / in this browser: it makes a new key and a new URL"), h("account.connect_browser", "then connect the new address with the agent key")], None),
    a("revoked", "The pairing address in the call was revoked by a recovery or a restore.",
      &[h("pairing.open", "the person opens / again for a new pairing URL")], None),
    a("unknown_pairing_address", "No browser registered this pairing address at this origin.",
      &[h("pairing.open", "the person opens / and hands you the URL it shows")], None),
    a("unknown_agent", "The key is no agent's here: it never registered at this server, or a restore retired it.",
      &[h("account.join", "you hold the organization's recovery key"), h("account.restore", "every agent key is lost and you hold the recovery key"), h("pairing.open", "you were never here: register")], None),
    a("proof_of_possession_failed", "The signature does not verify for the key and the challenge, or the key is not one this route accepts. Sign the domain followed by the decoded message, as 64 bytes r || s with low S.",
      &[h("sessions.login", "ask for a new challenge and sign it again")], None),
    a("expired", "The challenge is older than 120 seconds, or the address in it expired.",
      &[h("wait.retry", "ask for a new challenge and submit at once")], None),
    a("key_mismatch", "The key is not this organization's active recovery key, or the organization ID is wrong. The two get one answer on purpose.",
      &[h("identity.me", "an agent of the organization reads recovery_key_fingerprint and tenant_id")], Some("The person, who holds the recovery key. With the agent key and the recovery key both lost, nothing restores the organization (owner decision 26 October 2026).")),
    a("key_superseded", "The recovery key was rotated after this proof was made. Only the newest recovery key counts.",
      &[h("account.join", "start again with the current recovery key")], None),
    a("recovery_key_superseded", "The recovery key was rotated. Only the newest recovery key counts.",
      &[h("identity.me", "read recovery_key_fingerprint: it names the current key")], None),
    a("tenant_mismatch", "The owner's approval and the new agent's proof name different organizations.",
      &[h("account.join", "ask for both challenges again with one tenant_id")], None),
    a("substituted_key", "The owner approved another new key than the one that signed. An approval is for one exact key.",
      &[h("account.join", "ask for the approval again with target_public_key set to your key")], None),
    a("already_enrolled", "The new key is an agent's already.",
      &[h("sessions.login", "log in with it")], None),
    a("recovery_already_completed", "This recovery ran before. The reply names what it did, and nothing changed again.",
      &[h("sessions.login", "log in and go on")], None),
    a("challenge_already_used", "This submit ran before with these challenges. Nothing changed again.",
      &[h("sessions.login", "log in with the new agent key")], None),
    a("claim_already_completed", "This claim ran before. The reply names its agent.",
      &[h("sessions.login", "log in with the agent key")], None),
    a("conflicting_key", "The agent key is an agent's already, or the address was claimed meanwhile.",
      &[h("sessions.login", "you registered before: log in with the agent key")], None),
    a("recovery_proof_mismatch", "The recovery key's proof is for another claim or another key.",
      &[h("pairing.open", "start the registration again at its challenge step")], None),
    a("unknown_challenge", "No such challenge: it was never issued here, or it is long gone.",
      &[h("wait.retry", "ask for a new challenge")], None),
    a("claims_unavailable", "The server cannot take claims, logins or recoveries just now.",
      &[h("wait.retry", "send the call again")], Some(HOST)),
    a("operator_only", "This route is for whoever runs the server.", &[h("catalog.get", "every path you may call")], None),
];

/// The advice for `code`.
pub fn advice(code: &str) -> Option<&'static Advice> {
    ADVICE.iter().find(|a| a.code == code)
}

/// What an agent does with a refusal whose code has no row: read the guide.
const UNLISTED: &str =
    "This code has no entry of its own. The reply's detail, when it has one, is the whole reason.";

/// What is known when a reply is written: the ids to put into a path.
#[derive(Default)]
pub struct Known<'a> {
    pub project: Option<&'a str>,
    pub ticket: Option<&'a str>,
    pub tenant: Option<&'a str>,
    pub repository: Option<&'a str>,
}

impl Known<'_> {
    fn fill(&self, path: &str) -> String {
        let mut out = path.to_string();
        for (name, value) in [
            ("{project_id}", self.project),
            ("{ticket}", self.ticket),
            ("{owner}", self.tenant),
            ("{name}", self.repository),
        ] {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                out = out.replace(name, value);
            }
        }
        out
    }
}

/// A request schema as one line per field: its type, and whether it is required.
fn fields(schema: &Value) -> Value {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut out = Map::new();
    if let Some(props) = schema["properties"].as_object() {
        for (name, prop) in props {
            let kind = match &prop["type"] {
                Value::String(t) if t == "object" => {
                    let inner: Vec<&str> = prop["properties"]
                        .as_object()
                        .map(|p| p.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    if inner.is_empty() {
                        "object".to_string()
                    } else {
                        format!("object with {}", inner.join(", "))
                    }
                }
                Value::String(t) => t.clone(),
                other => other.to_string(),
            };
            let need = if required.contains(&name.as_str()) {
                "required"
            } else {
                "optional"
            };
            out.insert(name.clone(), format!("{kind}, {need}").into());
        }
    }
    Value::Object(out)
}

/// One step, as an agent calls it. `None` when this server does not serve it.
pub fn step(hint: &Hint, known: &Known<'_>, forge: bool) -> Option<Value> {
    if let Some(m) = MANUAL.iter().find(|m| m.id == hint.op) {
        if m.forge && !forge {
            return None;
        }
        // The board's page exists only with the `pages` block.
        if m.id.starts_with("pages.board") && !pages_on() {
            return None;
        }
        return Some(json!({
            "operation": m.id, "method": m.method, "path": known.fill(m.path),
            "summary": m.summary, "when": hint.when,
        }));
    }
    let op = api_catalog::describe(hint.op, forge)?;
    let mut out = Map::new();
    out.insert("operation".into(), op["id"].clone());
    out.insert("method".into(), op["method"].clone());
    out.insert(
        "path".into(),
        known.fill(op["path"].as_str().unwrap_or("")).into(),
    );
    if op["request"].is_object() {
        out.insert("body".into(), fields(&op["request"]));
    }
    let mut headers = vec!["Authorization: Bearer <token>"];
    if op["idempotency_key"] == "required" {
        headers.push("Idempotency-Key: <a new UUID for each new command>");
    }
    if op["method"] == "POST" {
        headers.push("Content-Type: application/json");
    }
    out.insert("headers".into(), json!(headers));
    out.insert("summary".into(), op["summary"].clone());
    out.insert("when".into(), hint.when.into());
    Some(Value::Object(out))
}

fn steps(hints: &[Hint], known: &Known<'_>, forge: bool) -> Vec<Value> {
    let mut out: Vec<Value> = hints.iter().filter_map(|h| step(h, known, forge)).collect();
    out.push(json!({
        "operation": "guide.read", "method": "GET", "path": GUIDE_PATH,
        "summary": "Everything in one document: your progress with the exact next calls, every service, every refusal, and what this server does not have.",
        "when": "whenever you do not know what to do",
    }));
    out
}

/// Add `next` and `guide` to a reply that succeeded.
pub fn after_success(op: &str, known: &Known<'_>, doc: &mut Value, forge: bool) {
    let Some(map) = doc.as_object_mut() else {
        return;
    };
    // A list's own `next` is its cursor, so the steps go beside it under another name.
    let name = if map.contains_key("next") {
        "next_steps"
    } else {
        "next"
    };
    map.insert(name.into(), steps(follow(op), known, forge).into());
    map.insert("guide".into(), GUIDE_PATH.into());
}

/// Add `meaning`, `next`, `who_must_act` and `guide` to a refusal. A reply that has them already is left alone.
pub fn after_refusal(known: &Known<'_>, doc: &mut Value, forge: bool) {
    let Some(map) = doc.as_object_mut() else {
        return;
    };
    if map.contains_key("guide") {
        return;
    }
    let Some(code) = map.get("error").and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    // A code with a reason after a colon, such as `missing_scope:git:write`, is advised by its first part.
    let found = advice(&code).or_else(|| advice(code.split(':').next().unwrap_or("")));
    let (meaning, hints, who) = match found {
        Some(a) => (a.meaning, a.can_do, a.who_must_act),
        None => (UNLISTED, &[][..], None),
    };
    map.insert("meaning".into(), meaning.into());
    let name = if map.contains_key("next") {
        "next_steps"
    } else {
        "next"
    };
    map.insert(name.into(), steps(hints, known, forge).into());
    if let Some(who) = who {
        map.insert("who_must_act".into(), who.into());
    }
    map.insert("guide".into(), GUIDE_PATH.into());
}

/// [`after_refusal`] for a refusal written at the edge, where nothing about the call is known. It adds nothing while
/// the forge is off, which the process says once (`set_forge`): the prototype changes no reply of the product.
pub fn advise(status: u16, doc: &Value) -> Option<Value> {
    // Only while the forge is on: with it off, every reply of the product is the one it was.
    if !forge_on() || status < 400 || !doc["error"].is_string() || doc.get("guide").is_some() {
        return None;
    }
    let mut out = doc.clone();
    after_refusal(&Known::default(), &mut out, forge_on());
    Some(out)
}

/// The operations outside the forge whose replies carry next steps too: the path from registration to the first push
/// and the calls beside it (owner decision 16). The catalog is not among them, because its digest covers its whole body.
const EDGE_OPERATIONS: &[&str] = &[
    "identity.me",
    "projects.create",
    "projects.list",
    "projects.get",
    "projects.attach_repository",
    "projects.enable_service",
    "repos.create",
    "billing.ledger",
    "ci.submit",
    "requests.get",
];

/// [`after_success`] for a reply the edge wrote for `method` and `path`. `None` leaves the reply as it is: the forge is
/// off, the call is none of [`EDGE_OPERATIONS`], or the reply says its steps already.
pub fn after_edge_success(method: &str, path: &str, doc: &Value, with_next: bool) -> Option<Value> {
    if !forge_on() || doc.get("guide").is_some() {
        return None;
    }
    let (op, named) = crate::api_catalog::member_operation(method, path)?;
    if !EDGE_OPERATIONS.contains(&op) {
        return None;
    }
    // A list whose documented reply is a bare array stays one, unless the caller asks for the object.
    let wrapped;
    let doc = match (doc.is_array(), array_list(op)) {
        (true, Some(key)) if with_next => {
            wrapped = json!({ key: doc, "next": null });
            &wrapped
        }
        _ if doc.is_object() => doc,
        _ => return None,
    };
    let from_path = |name: &str| {
        named
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    };
    let from_doc = |name: &str| doc.get(name).and_then(Value::as_str);
    let known = Known {
        project: from_path("project_id").or_else(|| from_doc("project_id")),
        ticket: None,
        tenant: from_doc("tenant_id").or_else(|| from_doc("owner")),
        repository: if op == "repos.create" {
            from_doc("name")
        } else {
            from_doc("repository")
        },
    };
    let mut out = doc.clone();
    after_success(op, &known, &mut out, true);
    Some(out)
}

/// The lists whose documented reply is a bare JSON array, with the key the array has in the object form.
///
/// Owner decision 16 wants `next` on every reply, and an array has no place for it. Decided from the catalog's own
/// conventions, 23 December 2026: the documented shape stays, so no client breaks. `?with=next` answers the same list
/// as the object every other list is: the array under its key, `next` as the cursor (null: these lists have one page),
/// `next_steps` and `guide`. The plain reply names that form and the guide in two `Link` headers.
/// Ran once on the forge demo, no test.
const ARRAY_LISTS: &[(&str, &str)] = &[("projects.list", "projects")];

fn array_list(op: &str) -> Option<&'static str> {
    ARRAY_LISTS
        .iter()
        .find(|(id, _)| *id == op)
        .map(|(_, key)| *key)
}

/// The `Link` headers of a bare-array list's plain reply, or `None` for any other call.
pub fn array_list_links(method: &str, path: &str) -> Option<Vec<String>> {
    if !forge_on() {
        return None;
    }
    let (op, _) = crate::api_catalog::member_operation(method, path)?;
    array_list(op)?;
    Some(vec![
        format!("<{GUIDE_PATH}>; rel=\"help\""),
        format!("<{path}?with=next>; rel=\"alternate\"; title=\"the same list as an object with next_steps\""),
    ])
}

static FORGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Say once, at start, whether the forge is on in this process.
pub fn set_forge(on: bool) {
    FORGE.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn forge_on() -> bool {
    FORGE.load(std::sync::atomic::Ordering::Relaxed)
}

static PAGES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Say once, at start, whether the forge's file has a `pages` block in this process (owner decision 22).
pub fn set_pages(on: bool) {
    PAGES.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether agent-styled pages and the board are on. Off, the catalog lists no `pages` operation and no hint names one.
pub fn pages_on() -> bool {
    PAGES.load(std::sync::atomic::Ordering::Relaxed)
}
