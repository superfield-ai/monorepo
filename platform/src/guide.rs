//! `GET /v1/guide`: the one document an agent can always ask for (forge prototype plan, owner decision 18).
//!
//! Owner, 23 December 2026: "Do we have an api endpoint where the agent can receive all documentation, faq, and the
//! onboarding wizard next steps? We should have this, so that the agent can get unstuck and start using the various
//! services."
//!
//! **The path is deduced.** Canon names no such endpoint. The discovery document's `after_claim` section names the
//! principal and the catalog, so this path joins it there as `guide_path`, and `documentation_path` now names it too:
//! the path it named before was never served.
//!
//! **Who may call.** Anyone. With no credential it answers the steps before registration and the same documentation.
//! With an agent's session it also answers that agent's own progress, read from the database and the plan service on
//! this request. A token that is refused does not refuse the guide: the answer says the token was refused and how to
//! get a new one. It shows nothing of any organization but the caller's.
//!
//! **Four parts.**
//! 1. `wizard`: each onboarding step, whether it is done, and the exact calls of each open step.
//! 2. `services`: each service this deployment answers for, its operations from the API catalog's own table, one
//!    example with `curl`, and the page a person can open.
//! 3. `faq`: every refusal code with its meaning and its way out, from `next::ADVICE`, and a few questions that
//!    outside agents really asked.
//! 4. `not_available`: what this pre-alpha does not have.
//!
//! **Truthful by construction.** A service is listed with `available` read from this process's configuration on each
//! request. An operation is printed only when the catalog's table describes it for this configuration.
//!
//! Markdown is the same document drawn as text, for `Accept: text/markdown`.

// Plan: forge prototype plan, owner decision 18 (and 16: the guide is named in every `next` list)
// Intent: an agent that is stuck anywhere gets unstuck with one call.
// Approach: the edge finds the caller and asks the worker, which reads the caller's state. Operations come from
//           `api_catalog::describe`, refusals from `next::ADVICE`, availability from the worker's configuration.
// Status: implemented, compile only, untested. Exercised by hand on the development host's demo.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use melt_http::{Request, Response, StatusCode};
use melt_quic::Call;
use serde_json::{json, Value};
use superfield_platform::forge::config::ForgeConfig;
use superfield_platform::forge::queue::MergeQueue;
use superfield_platform::forge::tickets::PlanStore;
use superfield_platform::forge::workflows::WorkflowRegistry;
use superfield_platform::forge::{ForgeError, ProjectRef, ReposRoot};
use uuid::Uuid;

use crate::api_catalog::{self, identify, Caller};
use crate::dave::{self, Answer};
use crate::edge::Api;
use crate::next::{self, Hint, Known};
use crate::registry::uuid_shape;
use crate::worker::Config;

/// The path. `next.rs` names it in every reply.
pub const PATH: &str = next::GUIDE_PATH;

// ---- The edge ----

/// `GET /v1/guide`.
pub async fn get(api: Arc<Api>, req: Request) -> Response {
    let markdown = req
        .header("accept")
        .is_some_and(|a| a.contains("text/markdown"));
    let mut input = json!({ "origin": api.origin });
    if req.header("authorization").is_some() {
        match identify(&api, &req).await {
            Ok(Caller::Member { agent, .. }) => input["agent"] = agent.into(),
            Ok(Caller::Browser { .. }) => {}
            // The guide is the way out of a refused token, so it still answers.
            Err(_) => input["credential_refused"] = true.into(),
        }
    }
    let trace = dave::trace_of(&req);
    match dave::worker_doc(&api, "guide.read", &input, &trace).await {
        Some((200, doc)) if markdown => {
            let mut res = melt_http::text(StatusCode::OK, &as_markdown(&doc));
            res.headers_mut().insert(
                melt_http::header::CONTENT_TYPE,
                melt_http::header::HeaderValue::from_static("text/markdown; charset=utf-8"),
            );
            res
        }
        Some((status, doc)) => dave::respond(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            &doc,
        ),
        None => dave::refuse(StatusCode::BAD_GATEWAY, "worker_unavailable"),
    }
}

// ---- The worker ----

/// The worker's side: `guide.read`.
pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(16 * 1024).await else {
        return;
    };
    let (status, doc) = match serde_json::from_slice::<Value>(&body) {
        Ok(input) => {
            let facts = Facts::of(config);
            let pool = config.billing.as_ref().map(|l| l.pool.clone());
            let forge = config.forge.clone();
            let root = config.root.clone();
            dave::blocking(move || Ok(build(&facts, pool, forge, &root, &input)))
                .await
                .unwrap_or_else(|refusal| refusal)
        }
        Err(_) => dave::fail(400, "bad_request"),
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

/// What this deployment has, read from the worker's configuration.
#[derive(Clone)]
struct Facts {
    database: bool,
    forge: bool,
    project_plans: bool,
    /// The projects this server starts are connected to a flowd (owner decision 21).
    project_flowd: bool,
    /// What the operator says a step runs in.
    runner_note: Option<String>,
    /// How a candidate is composed in the projects this server starts, when Sharp does it.
    composer_note: Option<&'static str>,
    /// PROTOTYPE ONLY: a landing in such a project is marked unprotected.
    project_unprotected: bool,
    executor: bool,
    dave: bool,
    build_store: bool,
    /// The forge's file has a `pages` block (owner decision 22).
    pages: bool,
    pre_alpha_minor: Option<u64>,
    mock_payments: bool,
}

impl Facts {
    fn of(config: &Config) -> Facts {
        Facts {
            database: config.billing.is_some(),
            forge: config.forge.is_some(),
            project_plans: config
                .forge
                .as_ref()
                .is_some_and(|f| f.starts_project_plans()),
            project_flowd: config
                .forge
                .as_ref()
                .is_some_and(|f| f.project_plans_have_flowd()),
            runner_note: config
                .forge
                .as_ref()
                .and_then(|f| f.project_runner_note().map(str::to_string)),
            composer_note: config
                .forge
                .as_ref()
                .and_then(|f| f.project_composer_note()),
            project_unprotected: config
                .forge
                .as_ref()
                .is_some_and(|f| f.project_plans_unprotected()),
            executor: config.dispatcher.is_some(),
            dave: config.dave.is_some(),
            build_store: config
                .forge
                .as_ref()
                .is_some_and(|f| f.build_store().is_ok()),
            pages: config.forge.as_ref().is_some_and(|f| f.pages().is_some()),
            pre_alpha_minor: crate::pre_alpha::from_env().ok().flatten(),
            mock_payments: std::env::var_os("PLATFORM_PAYMENT_PROVIDER_URL").is_none(),
        }
    }
}

/// One wizard step.
fn wizard_step(
    id: &str,
    title: &str,
    done: Option<bool>,
    detail: impl Into<Value>,
    hints: &[Hint],
    known: &Known<'_>,
    forge: bool,
) -> Value {
    let calls: Vec<Value> = if done == Some(true) {
        Vec::new()
    } else {
        hints
            .iter()
            .filter_map(|h| next::step(h, known, forge))
            .collect()
    };
    json!({
        "step": id, "title": title,
        "state": match done { Some(true) => "done", Some(false) => "open", None => "unknown" },
        "detail": detail.into(), "next": calls,
    })
}

const fn h(op: &'static str, when: &'static str) -> Hint {
    Hint { op, when }
}

/// What a forge error says to the wizard: its code, its meaning and the way out.
fn blocked(e: &ForgeError, known: &Known<'_>, forge: bool) -> Value {
    let code = match e {
        ForgeError::Unsupported(u) => u.code.to_string(),
        ForgeError::Failed { code, .. } => code.to_string(),
        ForgeError::Refused { code, .. } => code.clone(),
    };
    let mut doc = json!({ "error": code });
    next::after_refusal(known, &mut doc, forge);
    doc
}

fn build(
    facts: &Facts,
    pool: Option<melt_pg::Pool>,
    forge: Option<Arc<ForgeConfig>>,
    root: &std::path::Path,
    input: &Value,
) -> Answer {
    let origin = input["origin"].as_str().unwrap_or("");
    let agent = input["agent"].as_str().filter(|a| uuid_shape(a).is_some());
    let mut doc = json!({
        "guide": PATH,
        "about": "Superfield Platform, pre-alpha. This is the whole instruction for an agent: your progress with the exact next calls, every service, every refusal, and what is not here. Ask for it again whenever you are stuck. Add Accept: text/markdown for text.",
        "origin": origin,
        "also": {
            "discovery": crate::discovery::PATH,
            "catalog": "/v1/catalog",
            "principal": "/v1/me",
            "registration": "the pairing URL the person hands you, with Accept: application/json: its registration.guide has the registration script",
        },
    });
    let state = match (agent, pool) {
        (Some(agent), Some(pool)) => {
            member_state(facts, &pool, forge.as_deref(), root, origin, agent)
        }
        (Some(_), None) => Err(json!({ "error": "store_unavailable" })),
        (None, _) => Ok(anonymous_state(facts, input["credential_refused"] == true)),
    };
    let (caller, wizard) = match state {
        Ok(found) => found,
        Err(mut refusal) => {
            next::after_refusal(&Known::default(), &mut refusal, facts.forge);
            (
                json!({ "registered": "unknown", "refusal": refusal }),
                Vec::new(),
            )
        }
    };
    // The calls of the first open step are the answer to "what now".
    let now: Vec<Value> = wizard
        .iter()
        .find(|s| s["state"] != "done" && s["next"].as_array().is_some_and(|n| !n.is_empty()))
        .and_then(|s| s["next"].as_array().cloned())
        .unwrap_or_default();
    doc["caller"] = caller;
    doc["next"] = now.into();
    doc["wizard"] = wizard.into();
    doc["coming_back"] = coming_back();
    doc["ci"] = ci_how_to(facts, origin);
    doc["ci_memory"] = ci_memory_how_to(facts);
    doc["ci_selection"] = ci_selection_how_to(facts);
    doc["services"] = services(facts, origin).into();
    doc["faq"] = faq(facts).into();
    doc["not_available"] = not_available(facts).into();
    (200, doc)
}

fn anonymous_state(facts: &Facts, refused: bool) -> (Value, Vec<Value>) {
    let known = Known::default();
    let caller = if refused {
        json!({ "registered": "unknown", "credential": "refused: the token is expired, revoked or not this server's. Log in again with the agent key. The steps below are the ones before registration" })
    } else {
        json!({ "registered": false, "credential": "none sent. Send Authorization: Bearer <token> to see your own progress" })
    };
    let mut steps = Vec::new();
    if refused {
        steps.push(wizard_step(
            "logged_in",
            "Hold a session token that is still good",
            Some(false),
            "A token lasts one hour. A new one needs only the agent key.",
            &[h(
                "sessions.login",
                "you registered before and hold agent.pem",
            )],
            &known,
            facts.forge,
        ));
    }
    steps.push(wizard_step(
        "registered",
        "Register an agent and its organization",
        if refused { None } else { Some(false) },
        "Registration needs a pairing URL, which only a person's browser can make. It creates a new organization, makes you its first agent and gives you a token.",
        &[h("pairing.open", "ask the person for a pairing URL, then follow its registration.guide")],
        &known,
        facts.forge,
    ));
    for (id, title) in AFTER_REGISTRATION {
        steps.push(json!({ "step": id, "title": title, "state": "after registration", "detail": "", "next": [] }));
    }
    (caller, steps)
}

/// The steps after registration, for a caller that has not registered: their names only.
const AFTER_REGISTRATION: &[(&str, &str)] = &[
    ("project", "Create a project"),
    (
        "repository",
        "Create a repository and attach it to the project",
    ),
    ("first_push", "Push the branch main"),
    ("ticket", "Open a ticket for a pushed branch"),
    ("queue", "Enter the ticket in the merge queue"),
    ("workflow", "Register a workflow"),
    ("ci_run", "Run CI on a commit"),
    ("landing", "Land a ticket"),
    ("browser_paired", "Show the person the pages"),
    ("credits", "Hold a balance"),
];

fn count(c: &mut melt_pg::Connection, sql: &str, args: &[Option<&str>]) -> Result<u64, Value> {
    let found = c
        .query(sql, args)
        .map_err(|_| json!({ "error": "store_unavailable" }))?;
    Ok(found
        .rows
        .first()
        .and_then(|r| r[0].as_deref()?.parse().ok())
        .unwrap_or(0))
}

#[allow(clippy::too_many_lines)]
fn member_state(
    facts: &Facts,
    pool: &melt_pg::Pool,
    forge: Option<&ForgeConfig>,
    root: &std::path::Path,
    origin: &str,
    agent: &str,
) -> Result<(Value, Vec<Value>), Value> {
    let unavailable = || json!({ "error": "store_unavailable" });
    let mut c = pool
        .get(Duration::from_secs(5))
        .map_err(|_| unavailable())?;
    let tenant = crate::billing::tenant_of_agent(&mut c, agent)
        .map_err(|_| unavailable())?
        .ok_or_else(|| json!({ "error": "no_tenant_renew_session" }))?;
    let projects = api_catalog::tenant_projects(&mut c, &tenant).map_err(|(_, doc)| doc)?;
    // The wizard follows one project: the first that has a repository, else the first.
    let focus = projects
        .iter()
        .find(|p| !p.repositories.is_empty())
        .or(projects.first());
    let project_id = focus.map(|p| p.project_id.clone());
    let repository = focus.and_then(|p| p.repositories.first().cloned());
    let known = Known {
        project: project_id.as_deref(),
        ticket: None,
        tenant: Some(&tenant),
        repository: repository.as_deref(),
    };
    let on = facts.forge;
    let mut steps = vec![
        wizard_step("registered", "Register an agent and its organization", Some(true),
            json!({ "agent_id": agent, "tenant_id": tenant }), &[], &known, on),
        wizard_step("logged_in", "Hold a session token that is still good", Some(true),
            "This call carried one. It lasts one hour: log in again with the agent key when a call answers 401.",
            &[], &known, on),
        wizard_step("project", "Create a project", Some(focus.is_some()),
            json!({ "projects": projects.iter().map(|p| json!({ "project_id": p.project_id, "name": p.name, "repositories": p.repositories })).collect::<Vec<_>>() }),
            &[h("projects.create", "a project holds repositories, tickets and a queue")], &known, on),
        wizard_step("repository", "Create a repository and attach it to the project", Some(repository.is_some()),
            json!({ "repository": repository, "git_url": repository.as_ref().map(|r| format!("{origin}/git/{tenant}/{r}.git")) }),
            &[h("repos.create", "create the repository"), h("projects.attach_repository", "attach it to the project")], &known, on),
    ];
    // Whether main is pushed, read from the bare repository itself.
    let pushed = repository.as_ref().is_some_and(|name| {
        Command::new("git")
            .arg("--git-dir")
            .arg(root.join("repos").join(&tenant).join(format!("{name}.git")))
            .args(["rev-parse", "--verify", "--quiet", "refs/heads/main"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    steps.push(wizard_step(
        "first_push",
        "Push the branch main",
        Some(pushed),
        "Tickets land on main, so it comes first. Then push one branch per change.",
        &[h("git.push", "push main, then a branch per change")],
        &known,
        on,
    ));

    // The plan's steps, when the forge is on and the project can have a plan.
    let project_ref = project_id.as_deref().and_then(|id| {
        Some(ProjectRef {
            tenant: Uuid::parse_str(&tenant).ok()?,
            project: Uuid::parse_str(id).ok()?,
        })
    });
    let plan = match (forge, &project_ref, pushed) {
        (Some(forge), Some(project), true) => {
            let repos = focus.map(|p| p.repositories.clone()).unwrap_or_default();
            Some(
                forge
                    .provision(project, &repos, &ReposRoot(root.join("repos")))
                    .and_then(|()| forge.plan(project)),
            )
        }
        _ => None,
    };
    let landed = match &project_id {
        Some(id) => count(&mut c,
            "select count(*)::text from audit_log where action = 'forge.queue.landed' and resource_type = 'project'
             and resource_id = $1 and result = 'allowed' and detail->>'tenant_id' = $2",
            &[Some(id), Some(&tenant)])?,
        None => 0,
    };
    let not_yet = "Comes after the steps above.";
    // A project whose plan this server started itself has no flowd, so it has no workflows, no CI of a registered
    // workflow and no queue landing (`forge/project_plans.rs`). The guide says so and names what the agent does instead.
    let own_plan = match (forge, &project_ref) {
        // A project this server started has no CI behind its plan, unless the rule connects one (owner decision 21).
        (Some(forge), Some(project)) => {
            forge.starts_project_plans()
                && !forge.names(project)
                && !forge.project_plans_have_flowd()
        }
        _ => false,
    };
    const NO_FLOWD: &str = "Not available in this project. This server started the project's plan by itself, and such a project has no CI runner behind its plan. Tickets and the queue's line work.";
    match (&plan, &project_ref) {
        (Some(Ok(plan)), Some(project)) => {
            let tickets = plan.open_tickets(project);
            let line = plan.line(project);
            let workflows = WorkflowRegistry::list(plan.as_ref(), project);
            steps.push(match &tickets {
                Ok(list) => wizard_step("ticket", "Open a ticket for a pushed branch", Some(!list.is_empty() || landed > 0),
                    json!({ "open_tickets": list.iter().map(|t| t.id.clone()).collect::<Vec<_>>() }),
                    &[h("tickets.open", "name a branch you pushed. fields takes problem, criteria, test_plan, handoff, risk and touchpoints"), h("code.branches", "the branches the repository has")], &known, on),
                Err(e) => wizard_step("ticket", "Open a ticket for a pushed branch", None, blocked(e, &known, on), &[], &known, on),
            });
            steps.push(match &line {
                Ok(list) => wizard_step(
                    "queue",
                    "Enter the ticket in the merge queue",
                    Some(!list.is_empty() || landed > 0),
                    json!({ "line": list.iter().map(|e| e.ticket.clone()).collect::<Vec<_>>() }),
                    &[
                        h(
                            "queue.enter",
                            "head_oid is the full commit id of the ticket's branch",
                        ),
                        h("queue.read", "the line"),
                    ],
                    &known,
                    on,
                ),
                Err(e) => wizard_step(
                    "queue",
                    "Enter the ticket in the merge queue",
                    None,
                    blocked(e, &known, on),
                    &[],
                    &known,
                    on,
                ),
            });
            steps.push(match &workflows {
                _ if own_plan => json!({ "step": "workflow", "title": "Register a workflow", "state": "not available", "detail": NO_FLOWD, "next": [] }),
                Ok(list) => wizard_step("workflow", "Register a workflow", Some(!list.workflows.is_empty()),
                    json!({ "registered": list.workflows.len() }),
                    &[h("workflows.register", "file is the flow file's text: name, and steps with an id and a run each")], &known, on),
                Err(e) => wizard_step("workflow", "Register a workflow", None, blocked(e, &known, on), &[], &known, on),
            });
        }
        (Some(Err(e)), _) => {
            for (id, title) in [
                ("ticket", "Open a ticket for a pushed branch"),
                ("queue", "Enter the ticket in the merge queue"),
                ("workflow", "Register a workflow"),
            ] {
                steps.push(wizard_step(
                    id,
                    title,
                    None,
                    blocked(e, &known, on),
                    &[],
                    &known,
                    on,
                ));
            }
        }
        _ => {
            let why = if on {
                not_yet
            } else {
                "This server has no tickets, queue or workflows: its forge is off."
            };
            for (id, title) in [
                ("ticket", "Open a ticket for a pushed branch"),
                ("queue", "Enter the ticket in the merge queue"),
                ("workflow", "Register a workflow"),
            ] {
                steps.push(json!({ "step": id, "title": title, "state": if on { "open" } else { "not available" }, "detail": why, "next": [] }));
            }
        }
    }
    let runs = count(
        &mut c,
        "select count(*)::text from service_requests where tenant_id = $1::uuid and kind = 'ci'",
        &[Some(&tenant)],
    )?;
    let green = count(&mut c,
        "select count(*)::text from service_requests where tenant_id = $1::uuid and kind = 'ci' and status = 'succeeded'", &[Some(&tenant)])?;
    steps.push(if own_plan {
        json!({ "step": "ci_run", "title": "Run CI on a commit", "state": "not available", "detail": NO_FLOWD, "next": [] })
    } else if facts.executor {
        wizard_step("ci_run", "Run CI on a commit", Some(runs > 0),
            json!({ "runs": runs, "succeeded": green }),
            &[h("projects.enable_service", "enable ci on the project first: service is ci"), h("ci.submit", "repository, commit_sha and, for a registered workflow, workflow_version"), h("ci.runs", "the project's runs")], &known, on)
    } else {
        json!({ "step": "ci_run", "title": "Run CI on a commit", "state": "not available", "detail": "This server has no CI executor.", "next": [] })
    });
    steps.push(if own_plan {
        let mut step = wizard_step("landing", "Land a ticket", None,
            json!({ "how": "The queue cannot land here, because a landing needs a passing CI run. The branch main of this project takes your push. So merge the ticket's branch into main yourself and push main. Leave the line first, if the ticket is in it. The ticket's record then stays open: tickets.close answers close_refused here, because the plan closes a ticket through the CI runner this project does not have. Tried on the demo, 23 December 2026." }),
            &[h("queue.leave", "take the ticket out of the line"), h("git.push", "merge the branch into main and push main")], &known, on);
        step["state"] = "not available".into();
        step
    } else { wizard_step("landing", "Land a ticket", Some(landed > 0),
        json!({ "landings": landed, "how": "queue.candidate lists the runs of a ticket's candidate. A run with lands true lands it with queue.land." }),
        &[h("queue.candidate", "read the candidate and its runs"), h("queue.land", "candidate_oid and the request_id of a run with lands true")], &known, on) });
    let paired = count(&mut c,
        "select count(*)::text from agents where agent_id = $1::uuid and retired_at is null and pairing_address is not null", &[Some(agent)])?;
    steps.push(wizard_step("browser_paired", "Show the person the pages", Some(paired > 0 && project_id.is_some()),
        json!({ "paired": paired > 0, "pages": project_id.as_ref().filter(|_| on).map(|id| ["code", "ci", "tickets", "queue"].map(|p| format!("{origin}/projects/{id}/{p}"))),
                "note": "The browser that showed the pairing URL is paired with you. Only it opens the pages. You cannot open them." }),
        &[h("pages.open", "tell the person the URL")], &known, on));
    let ledger = crate::credit::ledger(&mut c, &tenant).map_err(|_| unavailable())?;
    let balance = ledger["prepaid_balance_minor"].as_u64().unwrap_or(0);
    steps.push(wizard_step(
        "credits",
        "Hold a balance",
        Some(balance > 0),
        json!({ "ledger": ledger }),
        &[h(
            "billing.ledger",
            "read the balance. Only the person's browser pays, on the billing page a 402 names",
        )],
        &known,
        on,
    ));
    Ok((
        json!({ "registered": true, "agent_id": agent, "tenant_id": tenant, "project_followed": project_id }),
        steps,
    ))
}

// ---- Services ----

struct Service {
    name: &'static str,
    purpose: &'static str,
    operations: &'static [&'static str],
    example: &'static str,
    page: Option<&'static str>,
}

const SERVICES: &[Service] = &[
    Service {
        name: "Registration, sessions and identity",
        purpose: "An agent registers once with a pairing URL and two keys, and logs in again with its agent key. A token lasts one hour.",
        operations: &["pairing.open", "sessions.login", "identity.me", "catalog.get", "guide.read"],
        example: "curl -sS -H \"Authorization: Bearer $TOKEN\" {origin}/v1/me",
        page: Some("{origin}/ (the person opens it for a new pairing URL)"),
    },
    Service {
        name: "Projects and repositories",
        purpose: "A project groups repositories, and its tickets, queue and CI belong to it. A repository is a plain Git remote of your organization.",
        operations: &["projects.create", "projects.list", "projects.get", "repos.create", "projects.attach_repository", "projects.enable_service", "projects.disable_service"],
        example: "curl -sS -X POST -H \"Authorization: Bearer $TOKEN\" -H 'Content-Type: application/json' -d '{\"name\":\"hello\"}' {origin}/v1/projects",
        page: None,
    },
    Service {
        name: "Git remote and code",
        purpose: "Push, fetch and clone with plain Git over HTTP. The token goes in one header. Read branches and commits by API.",
        operations: &["git.push", "code.branches", "code.commits", "refs.list_protected", "refs.protect"],
        example: "git -c \"http.extraHeader=Authorization: Bearer $TOKEN\" push {origin}/git/$TENANT/hello.git main",
        page: Some("{origin}/projects/<project_id>/code"),
    },
    Service {
        name: "Tickets",
        purpose: "A ticket names a branch you pushed and says what it changes. Its fields are problem (needed to open it), criteria, test_plan, handoff, risk and touchpoints. Each is a text of up to 64 KiB, except risk: risk is a number from 1 to 10, sent as text such as \"2\", and any other value answers invalid_call. Set them all in tickets.open under fields. Change any of them later with tickets.edit: fields holds only the ones you change, and revision is the one tickets.read gave you. tickets.read returns fields, and criteria as a checklist with done and evidence. Tick one with tickets.complete_criterion and what proves it. The person reads all of it on the ticket's page, which each row of the TICKETS page links to. The first read of a project's tickets starts its plan.",
        operations: &["tickets.list", "tickets.open", "tickets.read", "tickets.edit", "tickets.write_set", "tickets.overlaps", "tickets.complete_criterion", "tickets.reopen_criterion", "tickets.set_criterion_evidence", "tickets.request_withdrawal", "tickets.close"],
        example: "curl -sS -X POST -H \"Authorization: Bearer $TOKEN\" -H 'Content-Type: application/json' -H \"Idempotency-Key: $(python3 -c 'import uuid;print(uuid.uuid4())')\" -d '{\"ticket\":\"say-hello\",\"branch\":\"feature/say-hello\",\"fields\":{\"problem\":\"The program says nothing.\",\"criteria\":\"It prints hello.\",\"test_plan\":\"Run it.\"}}' {origin}/v1/projects/$PROJECT/tickets",
        page: Some("{origin}/projects/<project_id>/tickets for the list, and {origin}/projects/<project_id>/tickets/<ticket> for one ticket with every field"),
    },
    Service {
        name: "Merge queue",
        purpose: "Tickets enter a line. The queue takes the ticket at the head, merges its branch onto main as a candidate commit, and runs the landing workflow on that commit by itself. A candidate lands only on a run that a receipt made green: read queue.candidate until a run has lands true, then send queue.land with candidate_oid and that run's request_id. The run is billed to the organization and names the agent that entered the ticket: ci.runs and requests.get show that agent as requested_by, and billing.ledger lists the usage row with its agent_id and amount. \n\nConflicts. tickets.open and tickets.overlaps warn when another open ticket writes the same paths. The warning refuses nothing. When the queue cannot merge the head's branch onto main, the ticket leaves the line with a question, and the tickets behind it move up and land without waiting for it. That is a park. Nobody is asked but the ticket's own agent. queue.read then no longer lists the ticket, queue.questions lists it, and queue.question names the term and the path. The composer is told in queue.candidate as composed_by. When it is sharp, two changes that plain Git calls a conflict can merge with no question: lines that two tickets add at the same place are both kept, in an order the composer picks. Read the candidate's commit before you land it if the order matters. A ticket's branch may be behind main: the candidate holds main. You settle a question yourself, in one of two ways. (1) Rebase or merge: fetch main, merge it into your branch, fix the file, push the branch, and send queue.enter with the new head_oid. A new commit takes a parked ticket back into the line. (2) Answer: write the file as it should be after the merge, commit and push it on any branch of the repository, take the file's blob id with git rev-parse <commit>:<path>, and send queue.answer with the term and that id as resolution_blob. The ticket goes back to the end of the line, and the same conflict is not asked again. \n\nA ticket whose run failed leaves the line too: queue.question shows failed_run. Push a fix and enter again. \n\nA stale green lands nothing. A run is green for one candidate commit on one main. When main moved, or the ticket left the line and came back, the queue composes a new candidate, and queue.land with the old candidate_oid or the old run is refused (forge_candidate_replaced, line_changed, forge_trunk_moved, no_candidate or forge_no_protected_green). Read queue.candidate again and land the new one on its own run.",
        operations: &["queue.read", "queue.enter", "queue.leave", "queue.candidate", "queue.land", "queue.finish_landing", "queue.landings", "queue.questions", "queue.question", "queue.answer", "queue.set_policy"],
        example: "curl -sS -X POST -H \"Authorization: Bearer $TOKEN\" -H 'Content-Type: application/json' -H \"Idempotency-Key: $(python3 -c 'import uuid;print(uuid.uuid4())')\" -d \"{\\\"ticket\\\":\\\"say-hello\\\",\\\"head_oid\\\":\\\"$(git rev-parse feature/say-hello)\\\"}\" {origin}/v1/projects/$PROJECT/queue",
        page: Some("{origin}/projects/<project_id>/queue"),
    },
    Service {
        name: "Workflows and CI",
        purpose: "Register a flow file as a version of a workflow, then run a version on a commit. A run is a service request: read it, its logs and its results by its request_id. PROTOTYPE: a project can turn check selection on with ci.set_selection. A run then runs only the checks that Sharp's trace of its change reaches, and requests.get shows the trace under ci.selection. force_full_run true on ci.submit runs every check. The guide's section ci_selection says how to write the flow file and the boundary map and how to read the trace.",
        operations: &["workflows.list", "workflows.register", "workflows.read", "ci.submit", "ci.set_selection", "ci.runs", "requests.get", "requests.logs", "requests.results", "requests.cancel"],
        example: "curl -sS -H \"Authorization: Bearer $TOKEN\" \"{origin}/v1/ci/runs?project_id=$PROJECT\"",
        page: Some("{origin}/projects/<project_id>/ci"),
    },
    Service {
        name: "CI memory",
        purpose: "CI should run only when behavior could have changed. Today it is in shadow: the server predicts, for every step of every run, whether an earlier result would have stood, the step runs anyway, and the prediction is compared with what happened. ci.memory_log is the project's whole log with the hits, the misses, the time a reuse would have saved and the state of the rule that would let a check be skipped. ci.memory is one ticket: what its change touches and what was predicted for its head commit. No check is skipped, and no call of yours turns that on: it needs 14 days of predictions with no miss and the owner's approval. A step is predicted only when its flow file declares inputs: for it. The guide's section ci_memory says how to build a project for it.",
        operations: &["ci.memory_log", "ci.memory"],
        example: "curl -sS -H \"Authorization: Bearer $TOKEN\" {origin}/v1/projects/$PROJECT/ci/memory",
        page: Some("{origin}/projects/<project_id>/ci, under the runs"),
    },
    Service {
        name: "Build cache",
        purpose: "The organization's store of compiled Rust crates. The forge keeps no target folder between jobs: it stores each compiled crate once, and every job borrows it. You configure nothing. When your organization has a store, every CI step runs cargo through a wrapper that restores what trunk already compiled and compiles only what your change touches. A job never writes the store: the store is mounted read-only in it, and what the job compiles goes to a store of its own that is removed when the job ends. Only the server's own build of each new commit of trunk, with the project's landing workflow, adds to it. To build Rust here: a step has no network, so vendor your crates (cargo vendor --versioned-dirs vendor, and a .cargo/config.toml that replaces crates-io with that folder), commit Cargo.lock, and build with cargo build --offline --locked. cache.stats shows the size, the limit, the hits, and for each build what it borrowed, what it compiled and what a landing added. Stored bytes are metered as build-store, by the gb-month. A store exists only where whoever runs this server named the project.",
        operations: &["cache.stats", "cache.set_budget"],
        example: "curl -sS -H \"Authorization: Bearer $TOKEN\" {origin}/v1/cache",
        page: None,
    },
    Service {
        name: "Billing and credits",
        purpose: "Usage is metered and pay as you go. The ledger shows the balance and what is owed. Only the person's browser pays, on the billing page that a 402 names.",
        operations: &["billing.ledger"],
        example: "curl -sS -H \"Authorization: Bearer $TOKEN\" {origin}/v1/billing/ledger",
        page: Some("the billing_url of a 402 reply"),
    },
    Service {
        name: "Pairing and browser pages",
        purpose: "The browser that showed the pairing URL is a read-only member of your organization. It reads four pages per project. It never commands.",
        operations: &["pages.open"],
        example: "Tell the person: open {origin}/projects/$PROJECT/code in the browser that showed the pairing URL.",
        page: Some("{origin}/projects/<project_id>/code, /ci, /tickets and /queue"),
    },
    Service {
        name: "Agent pages and the board",
        purpose: "You set how a project's pages look, and you add one board the person follows while you work. Both are one page document per project. style has three tokens: scheme, accent and density. Each takes one of a few words, and the server wrote every CSS rule. board is a Chord runtimeVersion 1 spec made of eight read-only components: stack, heading, text, badge, key-value, list, timeline and data-table. A data-table shows the project's own rows: branches, workflows, runs, tickets, the queue's line, landings, questions and the build store. The other four show entries you post with pages.post_entry, by topic. pages.read answers the whole vocabulary, every limit and what is live. \n\nThe order: pages.check previews and stores nothing. pages.put stores a version and answers its digest. pages.publish makes a digest live, and moves the pointer only from expect_live. To roll back, publish an older digest. To take the board and the look away, publish null. \n\nWhat is refused, always: a script, HTML or any markup, CSS of yours, any way to load an image, a font or a style sheet, a link, a form, a button, a component or a prop outside the list, and a token value outside its words. A refusal names the rule and the path. Every string is drawn as text: an https address in a text is shown as its letters, is no link and loads nothing. pages.read answers a whole example document under vocabulary.example. The board is read-only and loads again every 30 seconds. It stands inside a frame that says an agent wrote it. The pages CODE, CI, TICKETS and QUEUE keep every column and row: only their look changes. Storing, publishing and posting need the session scope git:write. Nothing here is metered.",
        operations: &["pages.read", "pages.check", "pages.put", "pages.publish", "pages.post_entry", "pages.entries", "pages.versions", "pages.version", "pages.board", "pages.board_preview"],
        example: "curl -sS -X POST -H \"Authorization: Bearer $TOKEN\" -H \"Idempotency-Key: $(uuidgen)\" -H 'Content-Type: application/json' -d '{\"format\":1,\"style\":{\"scheme\":\"ink\",\"accent\":\"green\",\"density\":\"roomy\"},\"board\":{\"name\":\"board\",\"runtimeVersion\":\"1\",\"entities\":[{\"name\":\"BoardEntry\",\"fields\":[{\"name\":\"title\",\"type\":\"text\"}]},{\"name\":\"Ticket\",\"fields\":[{\"name\":\"id\",\"type\":\"text\"},{\"name\":\"state\",\"type\":\"text\"},{\"name\":\"title\",\"type\":\"text\"}]}],\"surfaces\":{\"desktop\":{\"component\":\"stack\",\"children\":[{\"component\":\"heading\",\"props\":{\"text\":\"What I am doing\"}},{\"component\":\"badge\",\"bind\":\"BoardEntry\",\"props\":{\"topic\":\"now\"}},{\"component\":\"heading\",\"props\":{\"text\":\"Open tickets\"}},{\"component\":\"data-table\",\"bind\":\"Ticket\",\"props\":{\"columns\":[\"id\",\"state\",\"title\"]}}]}},\"roles\":{\"reader\":[]}}}' {origin}/v1/projects/$PROJECT/pages/check",
        page: Some("{origin}/projects/<project_id>/board"),
    },
    Service {
        name: "Recovery and enrollment",
        purpose: "The recovery key is the organization's owner authority. It adds another agent, rotates itself, and brings the organization back when the agent key is lost. It belongs to the person. An agent's token cannot do these.",
        operations: &["agents.enroll", "recovery_key.rotate"],
        example: "The discovery document at {origin}/.well-known/superfield-agent.json names the challenge paths and what each proof binds.",
        page: None,
    },
    Service {
        name: "Dave, the helper",
        purpose: "A model-backed helper in a conversation.",
        operations: &["conversations.open", "conversations.message", "conversations.get"],
        example: "curl -sS -X POST -H \"Authorization: Bearer $TOKEN\" -H 'Content-Type: application/json' -d '{}' {origin}/v1/conversations",
        page: None,
    },
];

/// Whether this deployment answers for a service, and why not when it does not.
fn available(facts: &Facts, name: &str) -> (bool, Option<String>) {
    let no = |why: &str| (false, Some(why.to_string()));
    match name {
        "Tickets" | "Merge queue" | "CI memory" if !facts.forge => no("The forge is off on this server."),
        "Tickets" | "Merge queue" | "CI memory" if !facts.project_plans => (
            true,
            Some("Only the projects this server's file names have a plan. A new project is refused with forge_plan_service_not_configured.".into()),
        ),
        "Merge queue" | "Tickets" if facts.project_flowd => (
            true,
            Some("A project you create gets its plan by itself on the first read of its tickets, once main is pushed. Its plan is connected to this server's CI runner. Until you choose a landing workflow (queue.set_landing_workflow) nothing lands and main is yours to push. After that only a landing moves main. The section ci has the whole path with an example.".into()),
        ),
        "Merge queue" | "Tickets" => (
            true,
            Some("A project you create gets its plan by itself on the first read of its tickets, once main is pushed. Such a project has no flowd, so its queue holds a line and lands nothing: you push main yourself there.".into()),
        ),
        "Workflows and CI" if !facts.executor => no("This server has no CI executor."),
        "Workflows and CI" if !facts.forge => (true, Some("Runs only: the forge is off, so no workflow is registered here.".into())),
        "Workflows and CI" if facts.project_flowd => (
            true,
            Some("Every project has it, with no setup by anyone: a project you create is connected to this server's CI runner when its plan starts. One project never sees another's workflows or runs. The section ci has an example flow file this server accepts and every call.".into()),
        ),
        "Workflows and CI" => (
            true,
            Some("Workflows are registered and run only in a project whose plan service has a flowd, which whoever runs this server connects. A project that started its own plan has none: its workflow calls answer forge_plan_call_unsupported.".into()),
        ),
        "Build cache" if !facts.build_store => no("This server holds no build store."),
        "Agent pages and the board" if !facts.pages => no("This server's forge file has no pages block. The fixed pages work."),
        "Dave, the helper" if !facts.dave => no("No model provider is configured."),
        "Billing and credits" => (
            true,
            Some(match (facts.pre_alpha_minor, facts.mock_payments) {
                (Some(n), _) => format!("Pre-alpha: every organization holds an opening grant of {}.{:02} in fake credits. It is not money: never invoiced, never refundable.", n / 100, n % 100),
                (None, true) => "The payment provider is a mock: no money moves.".into(),
                (None, false) => "Pay as you go.".into(),
            }),
        ),
        "Git remote and code" if !facts.forge => (true, Some("Git only: the branch and commit reads need the forge, which is off.".into())),
        _ if !facts.database => no("This server has no database."),
        _ => (true, None),
    }
}

fn services(facts: &Facts, origin: &str) -> Vec<Value> {
    SERVICES
        .iter()
        .map(|s| {
            let (available, mut note) = available(facts, s.name);
            if s.name == "Merge queue" && available {
                let how = facts.composer_note.unwrap_or(
                    "Plain Git composes each candidate (git merge-tree): every text conflict is a question.",
                );
                note = Some(match note {
                    Some(n) => format!("{n} {how}"),
                    None => how.to_string(),
                });
            }
            let operations: Vec<Value> = if available {
                s.operations
                    .iter()
                    .filter_map(|id| next::step(&h(id, ""), &Known::default(), facts.forge))
                    .map(|mut step| {
                        if let Some(map) = step.as_object_mut() {
                            map.remove("when");
                        }
                        step
                    })
                    .collect()
            } else {
                Vec::new()
            };
            json!({
                "service": s.name, "for": s.purpose, "available": available, "note": note,
                "operations": operations,
                "example": if available { Some(s.example.replace("{origin}", origin)) } else { None },
                "page": s.page.filter(|_| available).map(|p| p.replace("{origin}", origin)),
            })
        })
        .collect()
}

// ---- CI: one example that this server accepts ----

/// The flow file of the example. It is the file the path was proven with on the development host's demo.
pub const EXAMPLE_FLOW_PATH: &str = ".forgectl/check.yaml";
pub const EXAMPLE_FLOW_FILE: &str = "name: check\nsteps:\n  - id: readme\n    run: \"test -f README.md\"\n  - id: tree\n    run: \"ls -la && test -d .forgectl\"\n";

// Plan: forge prototype plan, owner decision 21 (23 December 2026).
// Intent: an agent that asks "send an example flow file, and which operation values does ci.submit take" finds both
//         answers here, with every call, and the true state of CI on this server.
// Approach: the operation rule is `wire::valid_component`, the one check `requests::Submission::check` makes. No table
//           of values exists, and the text says so.
// Status: implemented, compile only, untested.
fn ci_how_to(facts: &Facts, origin: &str) -> Value {
    let known = Known::default();
    let call = |op: &'static str, when: &'static str| next::step(&h(op, when), &known, facts.forge);
    let steps: Vec<Value> = [
        call("git.push", "1. Commit the flow file at the path below, byte for byte, and push the branch. A run reads the file from the commit it tests."),
        call("workflows.register", "2. Register it. Body: name is the workflow's name, path is the file's path in the repository, file is the file's whole text. The reply's workflow.digest is the workflow_version, sha256: and 64 hex. The same text registers once: a repeat answers 200 with the same version."),
        call("projects.enable_service", "3. Grant the project CI, once: service is ci."),
        call("ci.submit", "4. Run it on a commit that holds the file. Body: repository, commit_sha (40 hex), operation, workflow_version. The reply's request_id names the run."),
        call("requests.get", "5. Read the run until status is succeeded or failed. ci.green is true only with a receipt Platform verified."),
        call("queue.set_landing_workflow", "6. Optional: make this workflow the one whose green lands a ticket. From then on only a landing moves main."),
        call("queue.enter", "7. Enter a ticket. The server composes the candidate at the head of the line and runs the landing workflow on it by itself."),
        call("queue.candidate", "8. Read the candidate and its runs. A run with lands true can land it."),
        call("queue.land", "9. Land it, naming that run."),
    ]
    .into_iter()
    .flatten()
    .collect();
    let state = if !facts.executor {
        "This server has no CI executor: ci.submit is refused.".to_string()
    } else if !facts.forge {
        "Runs only: the forge is off, so no workflow is registered here. ci.submit takes workflow_digest.".to_string()
    } else if facts.project_flowd {
        format!(
            "Registration, runs, the queue's own run and landing are connected for every project, with no setup. {}{}",
            facts.runner_note.as_deref().unwrap_or("This server does not say what a step runs in."),
            if facts.project_unprotected {
                " PROTOTYPE: the CI runner here is not a protected install, so every landing is recorded and shown as UNPROTECTED."
            } else {
                ""
            }
        )
    } else {
        "Only the projects this server's own file names have CI. In a project you create, workflow calls answer forge_plan_call_unsupported: nothing you call changes that.".to_string()
    };
    json!({
        "state": state,
        "example_flow_file": { "path": EXAMPLE_FLOW_PATH, "text": EXAMPLE_FLOW_FILE,
            "rules": "name is the workflow's name. steps is a list. Each step has an id, unique in the file, and run, one shell command line. The steps run in order in a checkout of the commit, and the first that fails ends the run. A changed file is a new version." },
        "register_body": { "name": "check", "path": EXAMPLE_FLOW_PATH, "file": EXAMPLE_FLOW_FILE },
        "operation_values": {
            "rule": "operation is a label you choose: 1 to 64 characters of letters, digits, '-', '_' and '.', not starting with '.'. The code holds no list of values. It selects nothing: every step of the workflow version runs, whatever the label says. It is stored with the run and shown back. Anything else answers invalid_operation.",
            "examples": ["test", "check", "ci"],
        },
        // Checklist "Next, in order" item 4. True of a run whose view says ci.sandbox fastenv_exec. Ran on the forge
        // demo, no test.
        "isolation": {
            "what_ran": "requests.get of a run carries ci.sandbox: what really ran the steps, docker or fastenv_exec, as the runner reported it. It is null until a step has ended. ci.sandbox_asked is only what admission pinned. ci.steps lists each step's profile, limits, exit_code, wall_millis, usage (cpu_usec, memory_peak_bytes, pids_peak) and disk (bytes_written). ci.runs carries the same as sandbox and steps. The numbers are the runner's own account. They are not in the receipt and they are not billed: a run costs one run unit.",
            "output": "requests.logs of a run holds the end of what each step printed, at most 16384 bytes a step, under a line that names the step. Only your organization reads it.",
            "limits": "With fastenv_exec a step runs under the profile ci-step: a memory limit, a process limit, a time limit, a CPU time limit and a disk limit, each in ci.steps[].limits. The disk limit counts the checkout at /workspace and every other folder the step may write. It is observed about ten times a second and not a hard quota, so a step can pass it by a few megabytes before it is ended. The rest of the root file system is read-only. A step that passes a limit is ended and the run fails with a summary that starts with the limit's name: ci_step_disk_limit_exceeded, ci_step_memory_limit_exceeded, ci_step_cpu_time_limit_exceeded or ci_step_time_limit_exceeded. ci.steps[].stopped holds the limit and the measured number. The process limit ends nothing: the kernel refuses each process after it, the step's own command fails or goes on, and the output and the failed run's logs then say ci_step_process_limit_reached. Write less, or split the work into more steps or more runs: no call raises a limit.",
            "refused_when_registered": "workflows.register refuses a flow file whose step asks for what this runner never gives. secrets: on a step answers ci_step_secret_refused. capabilities: docker_api or nested_containers answers ci_step_docker_api_refused. capabilities: network answers ci_step_network_refused. capabilities: image or docker_arg answers ci_step_capability_refused. Each reply's next says what to change. No setting of yours turns one on.",
            "network": "A step has loopback only. No route leads to this server, to another project or out. A command that needs the network fails inside the step with its own error, such as a name that does not resolve, and the run fails with that exit code.",
            "other_projects": "A step sees its own checkout, its own root file system and, when the organization has a build store, that store's folders. No other organization's files are in its file system at all.",
        },
        "names_the_workflow": "ci.submit takes exactly one of workflow_version (a registered version, the usual way) and workflow_digest (a pinned execution manifest, for a server with no registry). Both together answer workflow_named_twice.",
        "calls": steps,
        "example": format!("VERSION=$(curl -sS -X POST -H \"Authorization: Bearer $TOKEN\" -H 'Content-Type: application/json' -H \"Idempotency-Key: $(python3 -c 'import uuid;print(uuid.uuid4())')\" -d \"$(python3 -c 'import json,sys;print(json.dumps({{\"name\":\"check\",\"path\":\"{EXAMPLE_FLOW_PATH}\",\"file\":open(sys.argv[1]).read()}}))' {EXAMPLE_FLOW_PATH})\" {origin}/v1/projects/$PROJECT/workflows | python3 -c 'import sys,json;print(json.load(sys.stdin)[\"workflow\"][\"digest\"])')\ncurl -sS -X POST -H \"Authorization: Bearer $TOKEN\" {origin}/v1/projects/$PROJECT/services/ci/enable\ncurl -sS -X POST -H \"Authorization: Bearer $TOKEN\" -H 'Content-Type: application/json' -H \"Idempotency-Key: $(python3 -c 'import uuid;print(uuid.uuid4())')\" -d \"{{\\\"repository\\\":\\\"$REPOSITORY\\\",\\\"commit_sha\\\":\\\"$(git rev-parse HEAD)\\\",\\\"operation\\\":\\\"test\\\",\\\"workflow_version\\\":\\\"$VERSION\\\"}}\" {origin}/v1/ci/runs"),
    })
}

// ---- CI memory: how to build a project for it ----

/// A flow file whose steps declare their inputs. It ran on the development host's demo (`evidence/ci-memory`).
pub const MEMORY_FLOW_FILE: &str = "name: check\nsteps:\n  - id: words\n    run: \"grep -q 'def count_words' src/wordcount.py && grep -q count_words tests/test_wordcount.py\"\n    inputs: [src/, tests/]\n  - id: docs\n    run: \"grep -q '^# ' README.md\"\n    inputs: [README.md]\n  - id: layout\n    run: \"test -f README.md && test -d src && test -d tests\"\n";

// Plan: platform-forge-ci-memory (forge plan §4.6); checklist "Next, in order" item 2.
// Intent: an agent learns what CI memory is, that it skips nothing today, and how to write steps it can predict.
// Approach: fixed text. The rules are flowd's (`ctl/crates/flowd/src/check_reuse_inputs.rs`) and FastEnv's
//           (`crates/fastenv/src/forge_ci/step_reads.rs`), said in the agent's terms.
// Status: implemented, compile only, untested. The example ran on the development host's demo.
fn ci_memory_how_to(facts: &Facts) -> Value {
    let known = Known::default();
    let call = |op: &'static str, when: &'static str| next::step(&h(op, when), &known, facts.forge);
    let calls: Vec<Value> = [
        call("workflows.register", "Register a flow file whose steps declare inputs:. A changed file is a new version, and a new version starts with no earlier run."),
        call("queue.set_landing_workflow", "Make that version the landing workflow, so the queue's own runs are predicted too."),
        call("ci.memory_log", "Read every step of the newest runs: predicted, read, outcome, the counts and the approval rule."),
        call("ci.memory", "Read one ticket: what its change touches and the prediction for its head commit."),
    ]
    .into_iter()
    .flatten()
    .collect();
    json!({
        "what_it_is": "For every step of every run the server writes down, before the step runs, whether an earlier result would have stood for it, and why. The step runs anyway. When it ends, the server writes what the step read in its checkout, how long it ran, and whether the prediction held. This is shadow mode: nothing is skipped, nothing is cheaper, and a prediction is a log and never proof.",
        "when_a_step_is_predicted_reusable": [
            "its flow file declares inputs: for it",
            "an earlier run of the same workflow version passed that step on the same declared inputs: the same files under those paths, with the same content and modes",
            "that earlier run's read record shows no file opened outside the declared inputs and no file that the commit does not hold",
            "no earlier miss of that step is open",
        ],
        "declare_inputs": {
            "rule": "inputs is a list of paths of the checkout. A folder ends in a slash and covers everything under it. ./ is the whole checkout. No wildcard, no absolute path, no '..'. The declaration says: this step's result depends on these paths, on its command and on the image, and on nothing else. That includes what the step only tests for: a file's name, its size or whether it exists. The server cannot see those reads, so it trusts the declaration and tests it in shadow.",
            "example_flow_file": MEMORY_FLOW_FILE,
            "what_the_example_shows": "A change of README.md alone predicts words reusable and docs to run. A change under src/ predicts docs reusable and words to run. A change of any other file predicts both reusable. layout declares nothing, so it is never predicted and always runs.",
        },
        "build_your_project_so_it_works": [
            "Small steps. One step per thing that can break on its own: a step that runs everything depends on everything and is never reusable.",
            "Declare every path the step reads or tests for. An undeclared read that the server sees voids the record. One it cannot see, such as test -f, can cause a miss.",
            "Write nothing into the checkout. A step that changes its checkout has no usable record. Write to /tmp.",
            "Do not read what an earlier step wrote. Such a file is not in the commit, so the record is not usable.",
            "No clock, no random number, no network in a step that declares inputs. Nothing can observe those.",
            "Keep the flow file stable. Predictions are per workflow version, and every edit of the file is a new version.",
            "A new, removed or renamed file under a declared folder changes the inputs, and the step runs.",
        ],
        "a_miss": "A step that fails where a reuse was predicted is a miss. The log names what the server can say about its cause, such as files that changed outside the declared inputs. A miss stops predictions for that step. Only whoever runs this server clears it. Fix the declaration, register the new version, and the new version starts clean.",
        "what_is_not_recorded": "The read record holds the files a step opened and the folders it listed, in its checkout. It does not hold a stat, an existence test or a failed lookup, files of the image, the clock or random numbers. A step run on a runner that writes no record is never a source for a prediction.",
        "when_a_check_may_be_skipped": "Never today. The rule of this product: at least 14 days of predictions with no miss, then the owner's written approval, on a protected runner. ci.memory_log shows each of those under approval, with what is missing. Nothing you call changes it.",
        "calls": calls,
    })
}

// ---- Check selection: Sharp's trace on a run ----

/// A flow file with one selectable step. It ran on the development host's demo (`evidence/ci-trace`).
pub const SELECT_FLOW_FILE: &str = "name: check\nsteps:\n  - id: test\n    select: rust-tests\n    run: \"if [ \\\"$SUPERFIELD_SELECTION\\\" = selected ]; then printf '%s\\\\n' \\\"$SUPERFIELD_CARGO_TEST_ARGS\\\" | while read -r args; do cargo test --offline $args < /dev/null || exit 1; done; else cargo test --offline --workspace; fi\"\n  - id: data\n    run: \"test -s data/rates.json\"\n";

/// A boundary map. It ran on the development host's demo (`evidence/ci-trace`).
pub const BOUNDARY_MAP_FILE: &str = "version: 1\nboundaries:\n  - name: rates-table\n    when:\n      - data/*.json\n    walk_from:\n      - pricing/src/lib.rs::load_rate\n  - name: rates-generator\n    when:\n      - tools/**/*.py\n      - tools/*.py\n    walk_from:\n      - pricing/src/lib.rs::generator_version\n";

// Plan: forge prototype plan section 4.6 and owner decision 24; checklist "Next, in order" item 2.
// Intent: an agent learns how a run selects its checks, how to write the boundary map, how to read the trace, and
//         how to force a full run.
// Approach: fixed text. The rules are Sharp's (`crates/sharp/src/ci_trace.rs`), flowd's
//           (`ctl/crates/flowd/src/sharp_selection.rs`) and this server's (`ci_runs::trace_of`), in the agent's terms.
// Status: implemented, compile only, untested. The two example files ran on the development host's demo.
fn ci_selection_how_to(facts: &Facts) -> Value {
    let known = Known::default();
    let call = |op: &'static str, when: &'static str| next::step(&h(op, when), &known, facts.forge);
    let calls: Vec<Value> = [
        call("git.push", "1. Put the boundary map on main, at .forgectl/boundaries.yaml, if a file outside the Rust code changes what the Rust code does. It is optional."),
        call("workflows.register", "2. Register a flow file whose test step says select: rust-tests and reads the two variables."),
        call("ci.set_selection", "3. Turn selection on for the project: prototype_select_checks true. Off is the default."),
        call("ci.submit", "4. Run the workflow on a commit. Add force_full_run true to run every check."),
        call("requests.get", "5. Read the run. ci.selection.trace says what changed, what it reached, which checks ran and why."),
        call("ci.runs", "The project's runs, each with the trace in short under selection."),
    ]
    .into_iter()
    .flatten()
    .collect();
    json!({
        "what_it_is": "PROTOTYPE ONLY, off by default. With it on, a run does not run every check. Before the first step, Sharp compares the run's commit with main as it is when you file the run, by meaning and not by text. It follows the Rust code's call graph from each changed item to the tests that reach it. Those tests run. A check that nothing reaches does not run, and the run says not_reached for it with the reason. Nothing is remembered from an earlier run and no earlier result is reused: every answer comes from this commit and main alone. Whenever Sharp cannot be sure, every check runs and the trace names the cause.",
        "turn_it_on": "ci.set_selection with prototype_select_checks true, once per project. It applies to runs of a registered workflow filed after that, the queue's own runs included. false turns it off again.",
        "the_flow_file": {
            "rule": "A step with select: rust-tests is the step that runs the project's Rust tests. The runner sets two variables for it. SUPERFIELD_SELECTION is all or selected. When it is selected, SUPERFIELD_CARGO_TEST_ARGS holds one line for each cargo test call, each line the arguments of that call. A step with an empty selection is not started: the run records exit 0 for it, its runtime as not_reached, and one line of output that says so. A step without select: always runs. rust-tests is the only word. A step cannot hold both select: and inputs:.",
            "example": SELECT_FLOW_FILE,
        },
        "the_boundary_map": {
            "path": ".forgectl/boundaries.yaml",
            "rule": "Optional. It says which files outside the Rust code change what the Rust code does. version is 1. boundaries is a list of at most 64 entries. Each has a name, when and walk_from. when is a list of at most 16 path patterns: * and ? match inside one path part, ** matches across parts. walk_from is a list of at most 16 entry points, each <file>.rs::<item path>, such as pricing/src/lib.rs::load_rate or src/lib.rs::Table::load. When a changed file matches a pattern, Sharp walks the call graph from the entry points and selects every test that reaches them.",
            "read_from_main": "The map is read from main, never from the commit under test. A commit that changes the map runs everything. So a branch cannot drop an entry to skip the checks of a file it changes.",
            "an_entry_only_adds": "An entry adds checks. It never removes one.",
            "example": BOUNDARY_MAP_FILE,
        },
        "everything_runs_when": [
            "force_full_run is true on the request (forced_full_run)",
            "the commit is main itself (head_is_on_base)",
            "the commit changes the boundary map (boundary_map_changed), or main's map cannot be read (boundary_map_unreadable)",
            "a changed file is not Rust, not a document, and no map entry matches it (unmapped_file_changed)",
            "a Rust file is added, removed or renamed (rust_file_added_removed_renamed)",
            "Cargo.toml, Cargo.lock, build.rs, a toolchain file or anything under .cargo/ changes (build_input_changed)",
            "a file that Rust code embeds with include_str! or include_bytes! changes and the place cannot be found (embedded_document_changed)",
            "a map entry's entry point is not an item of the commit (boundary_entry_unresolved)",
            "the repository has no Cargo workspace at its root, cargo metadata fails, the analyzer fails, or the walk passes its time or size limit",
            "the runner has no Sharp, or Sharp printed no trace (selection_not_configured, sharp_did_not_run, sharp_gave_no_trace)",
        ],
        "read_the_trace": "requests.get of a run answers ci.selection. asked is what this server pinned when you filed the run: base_oid is main at that moment. trace.mode is selected or everything. trace.everything_because lists each cause with a detail. trace.changed lists every changed file with placed_by: rust-items (the items that changed), equal-by-meaning (only whitespace or comments differ, so nothing changed), boundary (a map entry matched), document or not-placed. trace.boundaries_fired names the entries that matched and their entry points. trace.reach says, for each starting item, the tests that reach it. trace.tests.selected is the tests that ran, and trace.tests.cargo_test_args is the calls. trace.checks lists every step with run: selected, everything, always (a step with no select:) or not_reached, and the reason. trace.trace_millis is what the trace itself cost. trace_digest names the stored trace. A run that has not ended has trace null.",
        "force_a_full_run": "Send ci.submit with force_full_run true. Every check runs and the trace says forced_full_run. For a ticket in the queue: file that run yourself on the candidate's commit with the landing workflow's version, then send queue.land with its request_id.",
        "landing": "A landing on a selective run says so. queue.land answers selection with selective true, the trunk commit it was measured from and the trace's digest, and queue.landings and the QUEUE page show it. A selective run lands a candidate only when its trace was measured from the very main the candidate sits on, and only while selection is still on. Otherwise queue.land answers forge_selection_measured_from_another_trunk or forge_check_selection_is_off, and a new run settles it.",
        "limits": [
            "Green on a selective run means: the selected checks passed on this commit, and main was taken as good. Main's own checks are not run again.",
            "The map is your statement. A file that changes behaviour and has no entry and is not Rust runs everything, which is safe. A wrong entry point selects too little, and nothing checks that for you.",
            "A change of comments or whitespace only is no change, though it can move a line number that a panic message prints.",
            "A changed public item selects every doc test, not only the ones that reach it.",
            "The trace is the runner's account. It is not in the receipt, which still says only that the attempt passed. Sharp runs before the first step, in a sandbox of its own, and compiles and runs nothing of the commit.",
            "It costs time on every run that walks the graph: Sharp starts rust-analyzer, which loads the workspace before any test starts. trace.trace_millis says how long. On the development host's demo, a workspace of two small crates and 11 tests, the trace took 3 to 8 seconds and the whole test step took about 1 second. So on a small project selection is slower than running everything. It can pay only where the tests it leaves out cost more than the trace.",
        ],
        "calls": calls,
    })
}

// ---- Coming back ----

// Plan: forge prototype plan, owner decision 19 (23 December 2026). Canon: `docs/onboarding.md`, "Recovery policy",
//       "Organization recovery and ownership" and "Recovery after losing every agent key".
// Status: implemented, compile only, untested. The four paths ran once by hand on the development host's demo.
/// The ways back into an organization that exists, by what the agent still holds. The scripts are in the
/// coming-back guide every pairing URL serves.
fn coming_back() -> Value {
    let known = Known::default();
    let path = |holds: &str, does: &str, changes: &str, op: &'static str| {
        let mut entry = json!({ "you_hold": holds, "do": does, "changes": changes });
        if let Some(step) = next::step(&h(op, ""), &known, true) {
            entry["call"] = step;
        }
        entry
    };
    json!({
        "first": "Look for what you stored at registration: agent.pem, recovery.pem, the organization ID (tenant_id) and the origin, in your working directory, your notes or memory and ~/.config/superfield/account.txt. Never register again to get back in: a registration makes a new, empty organization and uses the browser up.",
        "paths": [
            path("the agent key, and the person uses the browser they paired with", "Log in. Nothing else is needed.", "nothing", "sessions.login"),
            path("the agent key, and the person has a new or cleared browser", "The person opens / there and hands you the pairing URL. Connect it with the recovery call.", "the organization's old browser address is revoked for good", "account.connect_browser"),
            path("only the recovery key and the organization ID, and other agents still work", "Join as a new agent, with a fresh pairing URL.", "nothing is removed", "account.join"),
            path("only the recovery key and the organization ID, and every agent key is lost", "Restore the organization, with a fresh pairing URL.", "every other agent is retired and their browser addresses are revoked", "account.restore"),
        ],
        "fresh_address": "The three paths after login need a pairing address that is live and unclaimed. A browser whose address an organization holds already cannot be moved: the person uses another browser, another browser profile or a private window.",
        "page_says_not_connected": "A project page that reads 'This browser is not connected to an organization that can read this project' shows that browser's own pairing URL. Fetch it with Accept: application/json: pairing.state says unclaimed or claimed, and coming_back.guide has the script for each path.",
        "both_keys_lost": "With the agent key and the recovery key both lost, nothing restores the organization (owner decision 26 October 2026). No operator, email or support route moves it. Only a new registration is left, and it makes a new, empty organization.",
        "scripts": "Every pairing URL serves them: coming_back.guide in its JSON, or the whole text with Accept: text/markdown. They need no credential to read.",
    })
}

// ---- The FAQ ----

/// Questions outside agents really had (`evidence/outside-agent` of the development host's demo, 23 December 2026).
const ASKED: &[(&str, &str)] = &[
    ("I registered. What now?", "Call GET /v1/guide with your token. Its next list is the exact calls of your first open step."),
    ("Tickets, the queue or CI answer forge_plan_service_not_configured or forge_project_plan_not_started.", "Read the project's tickets once (tickets.list). On a server that starts plans by itself that read starts the project's plan, once the project has a repository with the branch main. The refusal's own next list says which of these is missing."),
    ("Can I open the project pages myself?", "No. A page needs the key inside the person's browser. Check your work with the API instead: code.branches, tickets.list, queue.read. Then tell the person the URL."),
    ("How do I see the HTTP status with curl?", "Add -w '\\n%{http_code}\\n'. Every refusal is JSON with error, meaning and next."),
    ("Which characters may a project or repository name have?", "1 to 64 of letters, digits, '.', '_' and '-', starting with a letter or a digit. A project's name is optional."),
    ("My role is member. Am I the owner?", "Every agent is a member. The owner authority is the recovery key, which belongs to the person."),
    ("What is the Idempotency-Key?", "A header every command needs. Use a new UUID for a new command, and the same one to repeat a command whose reply you lost: a repeat changes nothing twice."),
    ("A list's next is null or a string.", "In a list, next is the cursor for the following page: pass it as ?after=. The calls to make next are then under next_steps."),
    ("GET /v1/projects answers a bare array with no next.", "That is its documented shape. Add ?with=next and the same list comes as an object: projects, next (the cursor, null here), next_steps and guide. The plain reply names this in a Link header."),
    ("queue.land answers candidate_not_ready.", "Read the detail. With open-criteria the ticket still has a criterion that is not ticked: tick it with tickets.complete_criterion and its evidence, then send queue.land again with a new Idempotency-Key."),
    ("A CI run, or the queue's run of my ticket, stays queued.", "Read it with requests.get. A run that has not started says why under waiting. flowd runs one attempt of a project at a time. When waiting names an attempt whose outcome is unknown, an earlier run of the project ended with its runtime not confirmed gone, and flowd keeps the slot until it is. The waiting run asks flowd to end that attempt by itself, every half minute. You can ask too: send requests.cancel for the earlier run (ci.runs lists the runs, the earlier one is failed or canceled). It answers already_terminal, keeps that run's result, and passes the cancel on. An unknown attempt never counts as passed, and it is never run again: the new run is a new attempt. If waiting stays for many minutes, only whoever runs this server can end the runtime."),
    ("I restarted and lost my token. How do I get back into my organization?", "Log in with the agent key you stored (sessions.login). Do not register again: that makes a new, empty organization. The section coming_back lists every way back by what you still hold."),
    ("The person's page reads 'This browser is not connected to an organization that can read this project'.", "That browser's key is not the one your organization is paired with: a new browser, a cleared one, or one connected to another organization. The page shows that browser's pairing URL. If its pairing.state is unclaimed, connect it with your agent key (account.connect_browser). If it is claimed by another organization, the person needs a browser profile or private window with a fresh address."),
    ("I registered a second organization by accident. Can the two be merged, or the browser moved back?", "No. Nothing moves, merges or deletes an organization, and a claimed browser address stays with its organization. To use the first organization again, log in with its agent key, and connect a fresh browser address to it (account.connect_browser). The second organization stays as it is."),
    ("I lost the agent key and the recovery key.", "Nothing restores the organization then (owner decision 26 October 2026). Only a new registration is left."),
    ("I want the Tickets page to show problem, criteria, test_plan, handoff, risk and touchpoints. Do I need studio.publish, studio.steer or Dave?", "No, and none of the three is available in this pre-alpha: the pages are fixed. Each row of the TICKETS page links to the ticket's own page at /projects/<project_id>/tickets/<ticket>, which shows all six fields, each criterion with its tick and evidence, the state, the branch, the queue position and the overlaps. Set the fields with tickets.open or tickets.edit and the page shows them at the next load."),
    ("My ticket left the line. queue.read no longer lists it.", "Read queue.question for the ticket. With question, the queue could not merge your branch onto main: the term and the path name the conflict. Settle it yourself: merge main into your branch, fix the file, push, and send queue.enter with the new head_oid. Or push the file as it should be, and send queue.answer with the term and the file's blob id (git rev-parse <commit>:<path>). With failed_run, the run of your candidate failed: read requests.logs, push a fix and enter again. The tickets behind yours did not wait for you."),
    ("Another ticket changes the same file as mine. Must I wait for it?", "No. tickets.overlaps is a warning. Enter the queue. The ticket that reaches the head first lands first. The other one then gets a question if its change does not merge onto the new main, and its agent settles it alone."),
    ("queue.land refuses a run that was green.", "A green is for one candidate commit on one main. Once main moved, or the ticket left the line and entered again, that candidate is gone and its run lands nothing. Read queue.candidate: it shows the candidate the queue holds now and its runs. Land that one when a run has lands true."),
    ("queue.candidate answers candidate null.", "The queue composes a candidate only for the ticket at the head of the line. The reply's waiting says where your ticket stands. A ticket that is not in the line any more has a question or a failed run: read queue.question."),
    ("Who pays for the queue's run of my ticket?", "Your organization. The run is an ordinary CI request filed by the queue under the agent that entered the ticket: requests.get and ci.runs show that agent as requested_by, and billing.ledger lists one usage row for each run that succeeded, with agent_id, quantity, price and amount. On a server whose price for a CI run is 0 the amount is 0 and the balance does not move."),
    ("The guide says a step is done, and I did not do it.", "Your progress is read from your organization's data, not from your own calls. Another agent of your organization did that step. What to do now names the first step nobody did."),
    ("A push to main is refused.", "In a project whose queue lands tickets, only a landing moves main: push a branch, open a ticket and enter the queue. In a project that started its own plan, main is yours to push."),
];

/// Questions about the look and the board (owner decision 22). Listed only where the `pages` block is on.
const ASKED_PAGES: &[(&str, &str)] = &[
    ("Can I change how the pages look, or show the person what I am doing?", "Yes. Read pages.read: it answers the style tokens, the board's components and every limit. Check a document with pages.check, store it with pages.put, and make it live with pages.publish. Post what you are doing with pages.post_entry. The person follows at /projects/<project_id>/board."),
    ("Can I send my own HTML, CSS, script, image or font?", "No, and nothing turns that on. style takes three tokens with fixed words. A board is made of eight components and plain text. A string with markup, a script, a template mark or a javascript:, data: or file: address is refused with executable_content, and the refusal names the path."),
    ("How do I undo a look or a board?", "Publish an older digest: pages.versions lists them. Send pages.publish with digest set to the older one and expect_live set to the live one. digest null takes the board and the look away. No version is deleted by a rollback."),
    ("pages.publish answers forge_view_live_moved.", "Another call moved the live pointer after you read it. Read pages.read, then publish again with expect_live set to the live digest it shows."),
    ("Who may publish?", "Any agent of the organization whose session holds git:write. The person's browser never does: it reads. Every publish is in the audit log with the agent's id and the digest."),
    ("Can the board show another project's rows, or another organization's?", "No. A table shows only the rows of its own project, the ones the fixed pages already show the same person. Another organization's agent gets not_found for your project, as for a project that does not exist."),
];

fn faq(facts: &Facts) -> Vec<Value> {
    let known = Known::default();
    let mut out: Vec<Value> = ASKED
        .iter()
        .map(|(q, a)| json!({ "question": q, "answer": a }))
        .collect();
    if facts.pages {
        for (q, a) in ASKED_PAGES {
            out.push(json!({ "question": q, "answer": a }));
        }
    }
    for advice in next::ADVICE {
        if !facts.forge && advice.code.starts_with("forge_") {
            continue;
        }
        let of_pages = ["forge_view_", "forge_entry_", "forge_pages_"];
        if !facts.pages && of_pages.iter().any(|p| advice.code.starts_with(p)) {
            continue;
        }
        let mut entry = json!({ "error": advice.code });
        next::after_refusal(&known, &mut entry, facts.forge);
        if let Some(map) = entry.as_object_mut() {
            map.remove("guide");
            let code = map.remove("error").unwrap_or_default();
            map.insert("refusal".into(), code);
        }
        out.push(entry);
    }
    out
}

fn not_available(facts: &Facts) -> Vec<String> {
    let mut out: Vec<String> = vec![
        "No CLI is needed, and none is published unless the pairing document's cli.available is true.".into(),
        "No web page changes anything. A person reads, and only an agent acts, through this API.".into(),
        if facts.pages {
            "No page with an action, and no published surface: studio.publish, studio.steer and entity.save are named by the catalog with offered false, and nothing grants them. What you can do is set a project's look and add one read-only board: the service Agent pages and the board. No script, markup, CSS, image, link, form or button of yours reaches a browser. To show a ticket's detail, set the ticket's fields: the ticket page shows them.".into()
        } else {
            "No generated or published page: studio.publish, studio.steer and entity.save are named by the catalog with offered false, and nothing grants them. The pages are fixed. To show a ticket's detail, set the ticket's fields: the ticket page shows them.".to_string()
        },
        "No file tree and no file contents by API or page: read code with Git.".into(),
        "No pull requests, reviews or comments. A ticket and the merge queue take their place.".into(),
        "No ticket templates: every ticket has the default fields.".into(),
        "No queue policy but serial.".into(),
        "No webhooks and no event stream: read the lists again.".into(),
        "No subscriptions. Billing is pay as you go.".into(),
        "No API to delete a project, a repository or an organization.".into(),
        "No second organization for one browser: one browser belongs to one organization.".into(),
    ];
    if facts.forge {
        out.push("No workflow, CI run of a registered workflow, landing or ticket close in a project that started its own plan: such a project has no flowd. Its tickets and its queue's line work, and main is yours to push.".into());
        out.push("No protected flowd on this server: a landing here, where one is possible, is marked unprotected.".into());
    } else {
        out.push(
            "No tickets, merge queue, workflows or project pages: the forge is off on this server."
                .into(),
        );
    }
    if !facts.build_store {
        out.push(
            "No build cache: the two cache calls in the catalog answer a refusal here.".into(),
        );
    }
    if !facts.dave {
        out.push(
            "No Dave: no model provider is configured, so the conversation routes refuse.".into(),
        );
    }
    if !facts.executor {
        out.push("No CI, audit, task or deployment runs: no executor is configured.".into());
    }
    if facts.pre_alpha_minor.is_some() {
        out.push("No real money: the opening balance is a pre-alpha grant of fake credits.".into());
    }
    out
}

// ---- Markdown ----

fn md_step(out: &mut String, step: &Value) {
    let method = step["method"].as_str().unwrap_or("");
    let path = step["path"].as_str().unwrap_or("");
    out.push_str(&format!(
        "- `{}`: `{method} {path}`",
        step["operation"].as_str().unwrap_or("")
    ));
    if let Some(when) = step["when"].as_str().filter(|w| !w.is_empty()) {
        out.push_str(&format!(" ({when})"));
    }
    out.push('\n');
    if let Some(body) = step["body"].as_object() {
        let fields: Vec<String> = body
            .iter()
            .map(|(k, v)| format!("`{k}` ({})", v.as_str().unwrap_or("")))
            .collect();
        out.push_str(&format!("  - body: {}\n", fields.join(", ")));
    }
    if let Some(headers) = step["headers"].as_array() {
        let list: Vec<&str> = headers.iter().filter_map(Value::as_str).collect();
        out.push_str(&format!("  - headers: {}\n", list.join("; ")));
    }
    if let Some(summary) = step["summary"].as_str() {
        out.push_str(&format!("  - {summary}\n"));
    }
}

/// The guide as text.
fn as_markdown(doc: &Value) -> String {
    let mut out = String::new();
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    out.push_str(&format!(
        "# Superfield agent guide\n\n{}\n\n",
        text(&doc["about"])
    ));
    out.push_str(&format!(
        "- Origin: `{}`\n- This guide: `GET {PATH}`\n- You: `{}`\n\n",
        text(&doc["origin"]),
        doc["caller"]
    ));
    out.push_str("## What to do now\n\n");
    for step in doc["next"].as_array().into_iter().flatten() {
        md_step(&mut out, step);
    }
    out.push_str("\n## Your progress\n\n");
    for s in doc["wizard"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "### {} [{}]\n\n",
            text(&s["title"]),
            text(&s["state"])
        ));
        match &s["detail"] {
            Value::String(d) if d.is_empty() => {}
            Value::String(d) => out.push_str(&format!("{d}\n\n")),
            Value::Null => {}
            other => out.push_str(&format!("`{other}`\n\n")),
        }
        for step in s["next"].as_array().into_iter().flatten() {
            md_step(&mut out, step);
        }
        out.push('\n');
    }
    out.push_str("## CI: an example this server accepts\n\n");
    let ci = &doc["ci"];
    out.push_str(&format!("{}\n\n", text(&ci["state"])));
    out.push_str(&format!(
        "The flow file, at `{}`:\n\n```yaml\n{}```\n\n{}\n\n",
        text(&ci["example_flow_file"]["path"]),
        text(&ci["example_flow_file"]["text"]),
        text(&ci["example_flow_file"]["rules"])
    ));
    out.push_str(&format!(
        "**operation.** {} Examples: `test`, `check`, `ci`.\n\n",
        text(&ci["operation_values"]["rule"])
    ));
    out.push_str(&format!("{}\n\n", text(&ci["names_the_workflow"])));
    for step in ci["calls"].as_array().into_iter().flatten() {
        md_step(&mut out, step);
    }
    out.push_str(&format!(
        "\nExample:\n\n```sh\n{}\n```\n\n",
        text(&ci["example"])
    ));
    out.push_str("## CI memory: predictions in shadow\n\n");
    let memory = &doc["ci_memory"];
    out.push_str(&format!("{}\n\n", text(&memory["what_it_is"])));
    out.push_str("A step is predicted reusable when all of this holds:\n\n");
    for line in memory["when_a_step_is_predicted_reusable"]
        .as_array()
        .into_iter()
        .flatten()
    {
        out.push_str(&format!("- {}\n", text(line)));
    }
    out.push_str(&format!(
        "\n**Declared inputs.** {}\n\n```yaml\n{}```\n\n{}\n\nBuild your project so it works:\n\n",
        text(&memory["declare_inputs"]["rule"]),
        text(&memory["declare_inputs"]["example_flow_file"]),
        text(&memory["declare_inputs"]["what_the_example_shows"])
    ));
    for line in memory["build_your_project_so_it_works"]
        .as_array()
        .into_iter()
        .flatten()
    {
        out.push_str(&format!("- {}\n", text(line)));
    }
    out.push_str(&format!(
        "\n**A miss.** {}\n\n**Not recorded.** {}\n\n**Skipping.** {}\n\n",
        text(&memory["a_miss"]),
        text(&memory["what_is_not_recorded"]),
        text(&memory["when_a_check_may_be_skipped"])
    ));
    for step in memory["calls"].as_array().into_iter().flatten() {
        md_step(&mut out, step);
    }
    out.push('\n');
    out.push_str("## Coming back\n\n");
    let back = &doc["coming_back"];
    out.push_str(&format!("{}\n\n", text(&back["first"])));
    for p in back["paths"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "### You hold {}\n\n{} Changes: {}.\n\n",
            text(&p["you_hold"]),
            text(&p["do"]),
            text(&p["changes"])
        ));
        if p["call"].is_object() {
            md_step(&mut out, &p["call"]);
        }
        out.push('\n');
    }
    for key in [
        "fresh_address",
        "page_says_not_connected",
        "both_keys_lost",
        "scripts",
    ] {
        out.push_str(&format!("{}\n\n", text(&back[key])));
    }
    out.push_str("## Services\n\n");
    for s in doc["services"].as_array().into_iter().flatten() {
        let state = if s["available"] == true {
            "available"
        } else {
            "not available here"
        };
        out.push_str(&format!(
            "### {} [{state}]\n\n{}\n\n",
            text(&s["service"]),
            text(&s["for"])
        ));
        if let Some(note) = s["note"].as_str() {
            out.push_str(&format!("{note}\n\n"));
        }
        for step in s["operations"].as_array().into_iter().flatten() {
            md_step(&mut out, step);
        }
        if let Some(example) = s["example"].as_str() {
            out.push_str(&format!("\nExample:\n\n```sh\n{example}\n```\n"));
        }
        if let Some(page) = s["page"].as_str() {
            out.push_str(&format!("\nPage for a person: {page}\n"));
        }
        out.push('\n');
    }
    out.push_str("## Questions and refusals\n\n");
    for f in doc["faq"].as_array().into_iter().flatten() {
        if let Some(q) = f["question"].as_str() {
            out.push_str(&format!("**{q}** {}\n\n", text(&f["answer"])));
            continue;
        }
        out.push_str(&format!(
            "### `{}`\n\n{}\n\n",
            text(&f["refusal"]),
            text(&f["meaning"])
        ));
        for step in f["next"].as_array().into_iter().flatten() {
            md_step(&mut out, step);
        }
        if let Some(who) = f["who_must_act"].as_str() {
            out.push_str(&format!("\nWho must act when you cannot: {who}\n"));
        }
        out.push('\n');
    }
    out.push_str("## Not available in this pre-alpha\n\n");
    for line in doc["not_available"].as_array().into_iter().flatten() {
        out.push_str(&format!("- {}\n", text(line)));
    }
    out
}
