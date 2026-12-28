//! The Git worker's side of the forge: every `forge.*` operation (`docs/prototypes/forge-prototype-plan.md` §4.10).
//!
//! The edge authenticated the caller and checked its scope (`forge_routes.rs`). This side decides what the caller may
//! reach, because the repositories and the database are here:
//! - **Tenant.** An agent's tenant is looked up now. A browser must still be paired, by the check the billing page
//!   uses. A project or a repository of another tenant answers exactly as a missing one, `404 not_found`.
//! - **Role.** A browser reads a project only with a grant for it (`forge::config`). Without one the project answers as
//!   a missing one. A browser commands nothing: `members::Command` cannot be made for one.
//! - **Plan service.** Tickets, the queue and questions are ctl's. This module calls the project's plan service and
//!   keeps no copy. No database connection is held during a call.
//! - **Audit.** A command's audit row is written before the plan service is called. A command that cannot be recorded
//!   is not sent.
//!
//! The library (`superfield_platform::forge`) is the one copy of the forge's rules. This module holds only what needs
//! the executable: the database, the audit log and the answers' JSON.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use melt_core::ActorKind;
use melt_pg::PgError;
use melt_quic::Call;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use superfield_platform::forge::build_cache::{
    require_storage_price, BuildStore, STORAGE_SERVICE, STORAGE_UNIT,
};
use superfield_platform::forge::ci::{
    BegunLanding, ManifestDigest, ProtectedGreen, RunRef, RunRow, RunView, StoredGreen,
};
use superfield_platform::forge::ci_memory::{self, ChangeRange, PredictedRun, ProtectedReuse};
use superfield_platform::forge::code::{
    CodeReader, CommitRow, GitCodeReader, Listing, MAX_ROWS, SHORT_ID_LEN,
};
use superfield_platform::forge::config::ForgeConfig;
use superfield_platform::forge::members::{
    require_project_reader, BrowserRole, Command, Member, PairedBrowser, ReaderGrant,
};
use superfield_platform::forge::pages::{self, LandedRow, Nav, PageRows};
use superfield_platform::forge::plan_client::HostedPlanClient;
use superfield_platform::forge::queue::{
    Candidate, Landed, MergeEngine, MergeQueue, Question, QueueEntry, QueuePolicy, SharpEngine,
};
use superfield_platform::forge::tickets::{
    overlaps, CriterionAt, OpenTicket, PlanStore, Template, Ticket, TicketAt, WriteSet,
};
use superfield_platform::forge::views::{self, BoardView, Dress, PagesStore, ViewRefusal};
use superfield_platform::forge::workflows::{
    HeldWorkflow, RegisteredWorkflow, WorkflowDigest, WorkflowRegistry,
};
use superfield_platform::forge::{ForgeError, ProjectRef, RepoRef, ReposRoot};
use uuid::Uuid;

use crate::dave::{self, Answer};
use crate::registry::{uuid_shape, AuditRow};
use crate::worker::Config;

/// The largest operation the edge sends: a ticket's six fields of 64 KiB, and their JSON escapes.
pub const MAX_OP: usize = 1024 * 1024;
/// The rows of a list when the caller names no limit.
const DEFAULT_ROWS: usize = 50;
/// The most tickets one read asks the plan service or Git about, one call each.
const MAX_FAN_OUT: usize = 40;
/// The most paths one answer lists.
const MAX_PATHS: usize = 2000;

// Plan: platform-forge-branch-and-commit-lists, platform-forge-workflow-registry, platform-forge-ci-lists,
//       platform-forge-ci-memory, platform-forge-tickets, platform-forge-serial-queue, platform-forge-questions,
//       platform-forge-pages, platform-forge-project-reader-role (forge plan §4.1 to §4.6, §4.8, §4.10)
// Intent: agents read and command a project's code, tickets and queue by API, and a paired browser reads the same rows.
// Approach: `answer` is one match on the operation's id, the id `forge::api::OPERATIONS` gives it. The build store is the
//           one the configuration names, and it refuses by name without one.
// Status: implemented. `tests/forge_tenants.rs` holds every operation and page to one answer for a missing thing and
//         for another organization's. `tests/forge_landing.rs` tests a landing. What each operation computes is
//         otherwise untested. Off until `PLATFORM_FORGE_CONFIG` is set. The queue's own
//         thread composes (`forge_queue.rs`), and no route does. `queue.land` admits, and only behind a `ProtectedGreen`.
struct Forge {
    config: Arc<ForgeConfig>,
    pool: melt_pg::Pool,
    code: GitCodeReader,
    engine: SharpEngine,
}

/// Who asks: the principal the edge authenticated, with the tenant the database gives it now.
struct Who {
    tenant: Uuid,
    /// The agent, or `None` for a browser.
    agent: Option<Uuid>,
    /// The browser's pairing address, or `None` for an agent.
    address: Option<String>,
}

/// The worker's side of every forge operation.
pub async fn worker_op(config: &Config, forge: &Arc<ForgeConfig>, mut call: Call) {
    let Ok(body) = call.read_body(MAX_OP).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.billing.clone(),
        config.audit.is_some(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (Some(ledger), true, Ok(input)) => {
            let repos = ReposRoot(config.root.join("repos"));
            let forge = Forge {
                config: forge.clone(),
                pool: ledger.pool.clone(),
                code: GitCodeReader {
                    repos: repos.clone(),
                },
                engine: SharpEngine { repos },
            };
            // Every step blocks: the database, `git`, Sharp and the plan service.
            dave::blocking(move || {
                let op = op.strip_prefix("forge.").unwrap_or("");
                let (status, mut doc) = forge.answer(op, &input).unwrap_or_else(|refusal| refusal);
                // Every answer says what the agent can call next (`next.rs`, owner decision 16). A page is for a
                // browser and holds no such list.
                if op != "page" {
                    let known = crate::next::Known {
                        project: input["project"].as_str(),
                        ticket: input["ticket"]
                            .as_str()
                            .or(input["body"]["ticket"].as_str()),
                        tenant: input["owner"].as_str(),
                        repository: input["name"].as_str(),
                    };
                    if status < 300 {
                        crate::next::after_success(op, &known, &mut doc, true);
                    } else {
                        crate::next::after_refusal(&known, &mut doc, true);
                    }
                }
                Ok((status, doc))
            })
            .await
            .unwrap_or_else(|refusal| refusal)
        }
        (_, _, Err(_)) => dave::fail(400, "bad_request"),
        // Without a database there is no tenant to answer for and no audit log.
        _ => dave::fail(503, "forge_unavailable"),
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

// ---- Refusals ----

/// A forge error as an answer. What a failure says about this host stays in the log.
pub(crate) fn refusal(e: ForgeError) -> Answer {
    match e {
        ForgeError::Unsupported(u) => (
            501,
            json!({ "error": u.code, "owner": u.owner.as_str(), "waits_on": u.waits_on,
                "detail": u.detail.as_deref().map(scrubbed) }),
        ),
        ForgeError::Refused {
            status,
            code,
            detail,
            retryable,
        } => (
            status,
            json!({ "error": code, "detail": scrubbed(&detail), "retryable": retryable }),
        ),
        ForgeError::Failed { code, detail } => {
            let (status, shown, retryable) = match code {
                "forge_unknown_branch" => (404, "the repository has no such branch".into(), false),
                "forge_no_default_branch" => {
                    (404, "the repository has no default branch".into(), false)
                }
                "forge_unknown_project" | "forge_not_a_project_reader" => {
                    return dave::not_found();
                }
                "forge_invalid_branch"
                | "forge_invalid_repository"
                | "forge_invalid_idempotency_key" => (400, clip(&detail, 300), false),
                "forge_stale_cursor"
                | "forge_branch_moved"
                | "forge_trunk_moved"
                | "forge_landing_refused"
                | "forge_no_protected_green"
                | "forge_no_interrupted_landing"
                | "forge_no_common_ancestor"
                | "forge_selection_measured_from_another_trunk"
                | "forge_check_selection_is_off"
                | "forge_selection_trace_missing"
                | "forge_candidate_not_on_superfield_remote" => (409, detail, false),
                "forge_unknown_workflow" => (404, detail, false),
                "forge_invalid_workflow" => (422, clip(&detail, 300), false),
                "forge_build_store_not_opened" | "forge_build_store_busy" => (409, detail, true),
                "forge_build_store_budget_invalid" => (422, detail, false),
                "forge_ticket_fields_invalid" => (422, clip(&detail, 2000), false),
                "forge_plan_unreachable" => {
                    eprintln!("forge: {code}: {detail}");
                    (503, "the plan service gave no answer".into(), true)
                }
                "forge_plan_outcome_unknown" => {
                    eprintln!("forge: {code}: {detail}");
                    let why = "the command may have taken effect. Send it again with the same Idempotency-Key";
                    (502, why.into(), true)
                }
                _ => {
                    eprintln!("forge: {code}: {detail}");
                    (500, "see the server's log".into(), false)
                }
            };
            (
                status,
                json!({ "error": code, "detail": shown, "retryable": retryable }),
            )
        }
    }
}

/// `e` with nothing in it about this host, for a page to print.
fn printable(e: ForgeError) -> ForgeError {
    match e {
        ForgeError::Failed { code, detail } => {
            let (_, doc) = refusal(ForgeError::Failed { code, detail });
            ForgeError::failed(code, doc["detail"].as_str().unwrap_or("not found"))
        }
        ForgeError::Refused {
            status,
            code,
            detail,
            retryable,
        } => ForgeError::Refused {
            status,
            code,
            detail: scrubbed(&detail),
            retryable,
        },
        e => e,
    }
}

/// What another program said, with no path or secret of this host in it.
fn scrubbed(text: &str) -> String {
    clip(&crate::requests::scrub_secrets_and_paths(text), 1000)
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn invalid(detail: impl std::fmt::Display) -> Answer {
    (
        400,
        json!({ "error": "invalid_body", "detail": detail.to_string() }),
    )
}

// ---- The operation's input ----

fn text<'a>(input: &'a Value, key: &str) -> &'a str {
    input[key].as_str().unwrap_or("")
}

/// The cursor and the row limit of a list.
fn paging(input: &Value) -> (Option<&str>, usize) {
    let limit = input["limit"]
        .as_u64()
        .map_or(DEFAULT_ROWS, |n| usize::try_from(n).unwrap_or(MAX_ROWS));
    (input["after"].as_str(), limit.clamp(1, MAX_ROWS))
}

/// The page of `items` after the one named `after`. `key` names an item. The items are in their final order.
fn page_of<T>(
    items: Vec<T>,
    after: Option<&str>,
    limit: usize,
    key: impl Fn(&T) -> &str,
) -> Result<Listing<T>, ForgeError> {
    let start = match after {
        None => 0,
        Some(after) => {
            let at = items.iter().position(|item| key(item) == after);
            at.ok_or_else(|| {
                ForgeError::failed("forge_stale_cursor", "read the list again from its start")
            })? + 1
        }
    };
    let more = items.len() > start + limit;
    let rows: Vec<T> = items.into_iter().skip(start).take(limit).collect();
    let next = rows.last().filter(|_| more).map(|row| key(row).to_string());
    Ok(Listing { rows, next })
}

fn short(oid: &str) -> String {
    oid.chars().take(SHORT_ID_LEN).collect()
}

/// A command's body. An unknown field is refused, because a dropped field is a lost write nobody hears about.
fn body<T: DeserializeOwned>(input: &Value) -> Result<T, Answer> {
    serde_json::from_value(input["body"].clone()).map_err(invalid)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenBody {
    ticket: String,
    branch: String,
    fields: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditBody {
    revision: String,
    fields: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AtBody {
    revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CriterionBody {
    revision: String,
    group: String,
    item: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceBody {
    revision: String,
    group: String,
    item: String,
    evidence: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WithdrawalBody {
    revision: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnterBody {
    ticket: String,
    /// The full object id the agent means. A branch that moved since is refused.
    head_oid: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterBody {
    name: String,
    /// The flow file's path in the repository.
    path: String,
    /// The flow file's text.
    file: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LandBody {
    /// The full object id the agent means. A candidate that was composed again is refused.
    candidate_oid: String,
    /// The CI run that made it green.
    request_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishBody {
    /// The full object id of the candidate whose landing was cut off.
    candidate_oid: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerBody {
    term: String,
    /// The object id of the blob that settles the conflict.
    resolution_blob: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckSelectionBody {
    prototype_select_checks: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LandingWorkflowBody {
    workflow_version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyBody {
    policy: String,
    #[serde(default)]
    split_budget: Option<u32>,
    #[serde(default)]
    lock_out_older_forgectl: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheBudgetBody {
    bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoBody {}

// ---- Answers' JSON ----

fn commit_json(row: &CommitRow) -> Value {
    json!({ "short_id": row.short_id, "subject": row.subject })
}

fn ticket_json(ticket: &Ticket) -> Value {
    json!({
        "id": ticket.id,
        "title": clip(&ticket.title, 300),
        "branch": ticket.branch,
        "state": ticket.state.as_str(),
        "revision": ticket.revision,
        "withdrawal": ticket.withdrawal.as_ref().map(|w| json!({
            "member": w.member, "reason": clip(&w.reason, 1000), "requested_at": w.requested_at,
        })),
    })
}

fn question_json(q: &Question) -> Value {
    json!({ "ticket": q.ticket, "term": q.term, "path": q.path })
}

fn workflow_json(held: &HeldWorkflow) -> Value {
    json!({
        "name": clip(&held.workflow.name, 300),
        "digest": held.workflow.digest.as_str(),
        "path": held.workflow.path,
        "step_ids": held.step_ids,
        "registered_at": held.registered_at,
    })
}

fn prediction_json(run: &PredictedRun) -> Value {
    let texts = |list: &[String]| list.iter().map(|b| scrubbed(b)).collect::<Vec<_>>();
    let earlier = |r: &ci_memory::EarlierRun| json!({ "execution_id": r.execution_id, "commit": short(&r.source_oid) });
    let checks: Vec<Value> = run
        .checks
        .iter()
        .map(|c| {
            let mut check = json!({
                "step_id": c.step_id, "runs": true,
                "would_reuse": c.would_reuse.as_ref().map(earlier),
                "runs_because": texts(&c.because),
                "passed": c.passed, "miss": c.miss,
                "predicted": if c.predicted_reuse() { "reuse" } else { "run" },
            });
            // A run of a registered workflow version: the prediction from the step's declared inputs.
            if let Some(i) = &c.inputs {
                check["by_declared_inputs"] = json!({
                    "declared": i.declared, "prediction": i.prediction, "because": texts(&i.because),
                    "source": i.source.as_ref().map(earlier), "changed_inputs": i.changed,
                    "outcome": i.outcome, "millis": i.millis, "miss_cause": texts(&i.miss_cause),
                    "read": i.reads.as_ref().map(|r| json!({
                        "paths": r.paths, "path_count": r.path_count, "gaps": r.gaps,
                        "outside_declared": r.outside_declared, "not_in_commit": r.not_in_commit,
                        "usable_for_a_later_prediction": r.usable,
                        "unusable_because": texts(&r.unusable_because),
                    })),
                });
            }
            check
        })
        .collect();
    json!({
        "execution_id": run.execution_id, "commit": short(&run.source_oid), "decided_at": run.decided_at,
        "workflow_version": run.workflow_version, "not_pinned": texts(&run.not_pinned), "checks": checks,
    })
}

/// `ci.memory_log`: flowd's shadow log of a project with its counts and the state of the approval rule. Platform
/// counts what flowd logged and decides nothing from it.
fn memory_log_json(p: &ci_memory::Predictions) -> Value {
    let t = p.totals();
    let sample = |s: &ci_memory::SampleState| {
        json!({
            "comparisons": s.comparisons, "hits": s.hits, "misses": s.misses,
            "first_at": s.first_at, "last_at": s.last_at,
            "clean_days": format!("{:.2}", s.clean_secs as f64 / 86_400.0), "days_asked": 14,
            "saved_seconds": s.hit_millis / 1000,
        })
    };
    let approval = p.approval.as_ref().map(|a| json!({
        "enforced": a.enforced,
        "rule": "A reuse counts only after a shadow sample of at least 14 days with no miss and the owner's approval of that sample, written in flowd's policy. Until then every check runs.",
        "counted_by_the_rule": sample(&a.counted),
        "by_declared_inputs": sample(&a.by_declared_inputs),
        "missing": a.missing.iter().map(|m| scrubbed(m)).collect::<Vec<_>>(),
    }));
    json!({
        "mode": p.mode(),
        "every_check_still_runs": !p.enforces(),
        "totals": {
            "runs": t.runs, "steps": t.steps, "predicted_reuse": t.predicted_reuse, "hits": t.hits,
            "misses": t.misses, "ran_with_no_reuse_predicted": t.ran, "pending": t.pending,
            "seconds_a_reuse_would_have_saved": t.saved_millis / 1000, "seconds_run": t.ran_millis / 1000,
        },
        "approval": approval,
        "runs": p.runs.iter().map(prediction_json).collect::<Vec<_>>(),
        "older_runs_left_out": p.more, "unreadable": p.unreadable,
        "how_to_read": "predicted is what flowd said before the step ran: reuse means an earlier result would have stood. The step ran anyway. hit: predicted reuse, and the step passed. miss: predicted reuse, and the step failed, which stops predictions for that step until an operator clears it. A step is predicted only when its flow file declares inputs: for it.",
    })
}

fn policy_json(policy: QueuePolicy) -> Value {
    let QueuePolicy::Serial { split_budget } = policy;
    json!({ "policy": "serial", "split_budget": split_budget })
}

fn run_json(run: &RunRow) -> Value {
    let mut doc = json!({
        "request_id": run.run.request_id.to_string(),
        "commit": commit_json(&run.commit),
        "workflow_digest": run.manifest.as_ref().map(ManifestDigest::as_str),
        "workflow_version": run.workflow.as_ref().map(WorkflowDigest::as_str),
        "result": run.view.as_str(),
        // Who the run names: the agent that filed it, or for the queue's own run (operation queue-candidate) the
        // agent that entered the ticket. The organization is billed, and the usage row names this agent.
        "requested_by": run.requested_by,
        "operation": run.operation,
        // What flowd reported really ran the steps (`docker` or `fastenv_exec`), and each step's profile, limits and
        // use. Null when nothing was reported. It is an account. It is not billed.
        "sandbox": run.ran.as_ref().map(|f| f["runtime"].clone()),
        "steps": run.ran.as_ref().map(|f| f["steps"].clone()),
        // Sharp's trace of the run, in short (owner decision 24): mode is selected or everything, each check says
        // whether it ran, and trace_digest names the whole trace, which requests.get answers. Null for a run that
        // asked for no selection, or has not ended.
        "selection": run.selection,
    });
    match &run.view {
        RunView::Failed { summary } => doc["summary"] = summary.as_str().into(),
        RunView::GreenByReceipt { receipt_digest } => {
            doc["receipt_digest"] = receipt_digest.as_str().into();
        }
        RunView::GreenByReuse {
            receipt_digest,
            reused_execution,
        } => {
            doc["receipt_digest"] = receipt_digest.as_str().into();
            doc["reused_execution_id"] = reused_execution.as_str().into();
        }
        _ => {}
    }
    doc
}

impl Forge {
    // ---- Who asks, and what it may reach ----

    fn connection(&self) -> Result<melt_pg::Pooled, Answer> {
        self.pool.get(Duration::from_secs(5)).map_err(dave::pg)
    }

    /// The principal, with the tenant the database gives it now. A retired agent or a revoked browser has none.
    fn who(&self, caller: &Value) -> Result<Who, Answer> {
        let mut c = self.connection()?;
        let (tenant, agent, address) = match caller["kind"].as_str() {
            Some("member") => {
                let agent = text(caller, "agent");
                if uuid_shape(agent).is_none() {
                    return Err(dave::fail(400, "bad_request"));
                }
                (
                    dave::tenant(&mut c, agent)?,
                    Uuid::parse_str(agent).ok(),
                    None,
                )
            }
            Some("browser") => {
                let address = text(caller, "address");
                let scopes: Vec<String> = caller["scopes"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let tenant = crate::api_catalog::browser_tenant(&mut c, address, &scopes)?;
                (tenant, None, Some(address.to_string()))
            }
            _ => return Err(dave::fail(400, "bad_request")),
        };
        let tenant = Uuid::parse_str(&tenant).map_err(dave::pg)?;
        Ok(Who {
            tenant,
            agent,
            address,
        })
    }

    /// The caller as a member, for one project.
    fn member(&self, who: &Who, project: &ProjectRef) -> Result<Member, Answer> {
        match (who.agent, &who.address) {
            (Some(agent_id), _) => Ok(Member::Agent {
                agent_id,
                tenant: who.tenant,
            }),
            // `who` read the pairing in the database on this request: the address is the unrevoked address of an
            // agent that still has this tenant. Such a browser is a team member (deduced from owner decision 10), so
            // it reads its tenant's projects. The operator's list is asked only when that grant does not apply.
            (None, Some(address)) => Ok(Member::Browser {
                tenant: who.tenant,
                role: ReaderGrant::for_team_member(
                    &PairedBrowser::checked_on_this_request(who.tenant),
                    project,
                )
                .map(BrowserRole::ProjectReader)
                .unwrap_or_else(|| self.config.browser_role(project, address)),
            }),
            (None, None) => Err(dave::not_found()),
        }
    }

    /// The project `id`, when it is the caller's tenant's and the caller may read it.
    fn project(&self, who: &Who, id: &str) -> Result<(ProjectRef, Member), Answer> {
        if uuid_shape(id).is_none() {
            return Err(dave::not_found());
        }
        let found = self
            .connection()?
            .query(
                "select 1 from projects where project_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(id), Some(&who.tenant.to_string())],
            )
            .map_err(dave::pg)?;
        if found.rows.is_empty() {
            return Err(dave::not_found());
        }
        let project = ProjectRef {
            tenant: who.tenant,
            project: Uuid::parse_str(id).map_err(|_| dave::not_found())?,
        };
        let member = self.member(who, &project)?;
        require_project_reader(&member, &project).map_err(refusal)?;
        Ok((project, member))
    }

    /// The names of a project's repositories.
    fn repositories(&self, project: &ProjectRef) -> Result<Vec<String>, Answer> {
        let r = self
            .connection()?
            .query(
                "select name from repos where project_id = $1::uuid and tenant_id = $2::uuid order by name",
                &[
                    Some(&project.project.to_string()),
                    Some(&project.tenant.to_string()),
                ],
            )
            .map_err(dave::pg)?;
        Ok(r.rows
            .into_iter()
            .filter_map(|row| row[0].clone())
            .collect())
    }

    /// The repository a path names. An agent reads any of its tenant's. A browser reads one that belongs to a project
    /// it was granted.
    fn repository(&self, who: &Who, owner: &str, name: &str) -> Result<RepoRef, Answer> {
        let tenant = who.tenant.to_string();
        if !owner.eq_ignore_ascii_case(&tenant) || !crate::wire::valid_repo_name(name) {
            return Err(dave::not_found());
        }
        let found = self
            .connection()?
            .query(
                "select project_id::text from repos where owner = $1 and name = $2 and tenant_id = $1::uuid",
                &[Some(&tenant), Some(name)],
            )
            .map_err(dave::pg)?;
        let row = found.rows.first().ok_or_else(dave::not_found)?;
        if who.agent.is_none() {
            self.project(who, row[0].as_deref().ok_or_else(dave::not_found)?)?;
        }
        Ok(RepoRef {
            tenant: who.tenant,
            name: name.to_string(),
        })
    }

    /// Give `project` its own plan service when the forge's file does not name it and `project_plans` is on (owner
    /// decision 15, `forge::project_plans`). It asks the database only for a project the file does not name.
    fn provision(&self, project: &ProjectRef) -> Result<(), ForgeError> {
        if self.config.names(project) || !self.config.starts_project_plans() {
            return Ok(());
        }
        let unavailable = || ForgeError::Refused {
            status: 503,
            code: "forge_unavailable".to_string(),
            detail: "the database gave no answer. Send the call again".to_string(),
            retryable: true,
        };
        let repositories = self.repositories(project).map_err(|_| unavailable())?;
        self.config
            .provision(project, &repositories, &self.code.repos)
    }

    /// The project's plan service, started first when it is one of this worker's own.
    fn plan(&self, project: &ProjectRef) -> Result<std::sync::Arc<HostedPlanClient>, ForgeError> {
        self.provision(project)?;
        self.config.plan(project)
    }

    /// The name of the repository the project's tickets are about.
    fn ticket_repository_name(&self, project: &ProjectRef) -> Result<String, ForgeError> {
        self.provision(project)?;
        self.config.repository(project)
    }

    /// The repository a project's tickets are about. The configuration names it, and it must still be the project's.
    fn ticket_repository(&self, project: &ProjectRef) -> Result<RepoRef, Answer> {
        let name = self.ticket_repository_name(project).map_err(refusal)?;
        if !self.repositories(project)?.contains(&name) {
            return Err(dave::fail(409, "forge_ticket_repository_not_in_project"));
        }
        Ok(RepoRef {
            tenant: project.tenant,
            name,
        })
    }

    /// Record one command, before anything it asks for happens.
    fn record(
        &self,
        op: &str,
        by: &Command,
        project: &ProjectRef,
        input: &Value,
    ) -> Result<(), Answer> {
        self.record_with(op, by, project, input, None)
    }

    /// [`Forge::record`] with the landing that begins now, so that `queue.finish_landing` can find it.
    fn record_with(
        &self,
        op: &str,
        by: &Command,
        project: &ProjectRef,
        input: &Value,
        landing: Option<&BegunLanding>,
    ) -> Result<(), Answer> {
        let mut detail = json!({
            "tenant_id": project.tenant.to_string(),
            "ticket": input["ticket"].as_str().or(input["body"]["ticket"].as_str()).map(|t| clip(t, 256)),
            "idempotency_key": by.key(),
            "recorded": "before the plan service was asked",
        });
        if let Some(landing) = landing {
            detail["landing"] = landing.to_json();
        }
        let row = AuditRow {
            action: format!("forge.{op}"),
            actor_id: format!("agent:{}", by.agent_id()),
            actor_kind: ActorKind::Agent,
            resource_type: "project".to_string(),
            resource_id: project.project.to_string(),
            detail: Some(detail),
        };
        self.connection()?
            .transaction::<_, PgError>(|tx| row.write(tx))
            .map_err(dave::pg)
    }

    // ---- Every operation ----

    fn answer(&self, op: &str, input: &Value) -> Result<Answer, Answer> {
        let who = self.who(&input["caller"])?;
        let project = text(input, "project");
        match op {
            "page" => self.page(&who, input),
            "code.branches" => {
                let repo = self.repository(&who, text(input, "owner"), text(input, "name"))?;
                let (after, limit) = paging(input);
                let list = self.code.branches(&repo, after, limit).map_err(refusal)?;
                let rows: Vec<Value> = list
                    .rows
                    .iter()
                    .map(|b| json!({ "name": b.name, "head": commit_json(&b.head) }))
                    .collect();
                Ok((200, json!({ "branches": rows, "next": list.next })))
            }
            "code.commits" => {
                let repo = self.repository(&who, text(input, "owner"), text(input, "name"))?;
                let (after, limit) = paging(input);
                let branch = text(input, "branch");
                let list = self
                    .code
                    .commits(&repo, branch, after, limit)
                    .map_err(refusal)?;
                let rows: Vec<Value> = list.rows.iter().map(commit_json).collect();
                Ok((
                    200,
                    json!({ "branch": branch, "commits": rows, "next": list.next }),
                ))
            }
            "ci.runs" => {
                let (project, _) = self.project(&who, project)?;
                let (after, limit) = paging(input);
                let list = self.runs(&project, after, limit)?;
                let rows: Vec<Value> = list.rows.iter().map(run_json).collect();
                Ok((200, json!({ "runs": rows, "next": list.next })))
            }
            "cache.stats" => self.cache_stats(&who),
            "cache.set_budget" => {
                let agent_id = who.agent.ok_or_else(dave::not_found)?;
                let member = Member::Agent {
                    agent_id,
                    tenant: who.tenant,
                };
                let by = Command::new(&member, text(input, "key")).map_err(refusal)?;
                self.set_cache_budget(&by, input)
            }
            // The look of a project's pages and its board (owner decision 22). The project is the caller's tenant's, as
            // for every other operation: another tenant's project is `not_found`, the answer an unknown one gets.
            op if op.starts_with("pages.") => {
                let (project, member) = self.project(&who, project)?;
                self.pages_op(op, &project, &member, input)
            }
            _ => {
                let (project, member) = self.project(&who, project)?;
                if input.get("key").is_some() {
                    self.command(op, &project, &member, input)
                } else {
                    self.read(op, &who, &project, input)
                }
            }
        }
    }

    // ---- The tenant's build store ----

    /// What the tenant's store holds. The store belongs to the tenant and not to one project, so a browser that reads
    /// any of the tenant's projects reads its size, as the QUEUE page shows it. Tickets of projects it may not read
    /// are named to agents only.
    fn cache_stats(&self, who: &Who) -> Result<Answer, Answer> {
        let mut c = self.connection()?;
        if let Some(address) = &who.address {
            if !catalog_shows_reads(&mut c, &self.config, &who.tenant.to_string(), address)? {
                return Err(dave::not_found());
            }
        }
        let priced = crate::billing::version_pricing(&mut c, STORAGE_SERVICE, STORAGE_UNIT)
            .map_err(dave::pg)?;
        drop(c);
        let stats = self
            .config
            .build_store()
            .and_then(|store| store.stats(who.tenant))
            .map_err(refusal)?;
        // The meter's own state, as the hourly sample left it. A whole unit is 10^9 bytes for 730 hours, and only a
        // whole unit is a ledger row (`platform/docs/billing.md`, "Stored bytes").
        let meter = self
            .config
            .build_store()
            .ok()
            .and_then(|s| s.tenant(who.tenant).read_meter::<Value>().ok().flatten());
        let mut doc = json!({
            "entries": stats.entries,
            "bytes": stats.bytes,
            "budget_bytes": stats.budget_bytes,
            "hits": stats.hits,
            "misses": stats.misses,
            "hit_percent": stats.hit_percent(),
            "written_by": "Only a build of trunk's own commit adds to the store. Every other job reads it and writes a store of its own, which is removed when the job ends.",
            "jobs": stats.jobs.iter().take(MAX_ROWS).map(|j| json!({
                "id": j.id, "commit": j.commit, "kind": j.kind, "ticket": j.ticket,
                "borrowed": j.borrowed, "own_hits": j.own_hits, "compiled": j.compiled,
                "own_bytes_removed": j.own_bytes, "added_bytes": j.added_bytes, "at_unix_secs": j.at_unix_secs,
            })).collect::<Vec<_>>(),
            "meter": meter,
            // Whether the bytes are metered. The refusal names the price that is missing.
            "metering": {
                "service": STORAGE_SERVICE,
                "unit": STORAGE_UNIT,
                "refused": require_storage_price(priced).err().map(|e| e.to_string()),
            },
        });
        if who.agent.is_some() {
            // `null` is "not known", and never "nothing".
            doc["bytes_added_by_ticket"] = json!(stats.bytes_added_by_ticket);
            doc["bytes_added_by_ticket_refused"] = json!(stats
                .bytes_added_by_ticket
                .is_none()
                .then_some(
                "forge_no_ticket_build_recorded: no ticket's build reads or fills the store yet"
            ));
        }
        Ok((200, json!({ "cache": doc })))
    }

    /// Set the size of the tenant's store. A store a build or a sweep is changing refuses at once, before the audit row.
    /// The row is written before the budget, as for every command.
    fn set_cache_budget(&self, by: &Command, input: &Value) -> Result<Answer, Answer> {
        let CacheBudgetBody { bytes } = body(input)?;
        let change = self
            .config
            .build_store()
            .and_then(|store| store.begin_budget(by, bytes))
            .map_err(refusal)?;
        let row = AuditRow {
            action: "forge.cache.set_budget".to_string(),
            actor_id: format!("agent:{}", by.agent_id()),
            actor_kind: ActorKind::Agent,
            resource_type: "tenant".to_string(),
            resource_id: by.tenant().to_string(),
            detail: Some(json!({
                "tenant_id": by.tenant().to_string(),
                "bytes": bytes,
                "idempotency_key": by.key(),
                "recorded": "before the budget was written",
            })),
        };
        self.connection()?
            .transaction::<_, PgError>(|tx| row.write(tx))
            .map_err(dave::pg)?;
        change.write().map_err(refusal)?;
        Ok((
            200,
            json!({ "budget_bytes": bytes, "applies": "when a landed build next warms the store" }),
        ))
    }

    // ---- Reads of one project ----

    fn read(
        &self,
        op: &str,
        who: &Who,
        project: &ProjectRef,
        input: &Value,
    ) -> Result<Answer, Answer> {
        let ticket = text(input, "ticket");
        let (after, limit) = paging(input);
        let doc = match op {
            "workflows.list" => {
                let (list, more) = self.workflows(project, after, limit).map_err(refusal)?;
                let rows: Vec<Value> = list.rows.iter().map(workflow_json).collect();
                json!({ "workflows": rows, "next": list.next, "older_versions_left_out": more })
            }
            "workflows.read" => {
                let digest = WorkflowDigest::parse(text(input, "digest"))
                    .ok_or_else(|| dave::fail(400, "invalid_workflow_version"))?;
                let held = self
                    .plan(project)
                    .and_then(|plan| WorkflowRegistry::read(plan.as_ref(), project, &digest))
                    .map_err(refusal)?;
                json!({ "workflow": workflow_json(&held) })
            }
            "ci.memory" => self.memory(who, project, ticket)?,
            "ci.memory_log" => {
                let predictions = self
                    .plan(project)
                    .and_then(|plan| plan.predictions(project))
                    .map_err(refusal)?;
                memory_log_json(&predictions)
            }
            "tickets.list" => {
                let list = self.tickets(project, after, limit).map_err(refusal)?;
                let rows: Vec<Value> = list.rows.iter().map(ticket_json).collect();
                json!({ "tickets": rows, "next": list.next })
            }
            "tickets.read" => {
                let detail = self
                    .plan(project)
                    .and_then(|plan| plan.detail(project, ticket))
                    .map_err(refusal)?;
                let mut doc = ticket_json(&detail.ticket);
                doc["fields"] = json!(detail.fields);
                doc["criteria"] = detail
                    .criteria
                    .iter()
                    .map(|c| {
                        json!({
                            "group": c.group, "item": c.item, "text": c.text, "done": c.done,
                            "completed_by": c.completed_by, "completed_at": c.completed_at,
                            "evidence": c.evidence,
                        })
                    })
                    .collect();
                json!({ "ticket": doc })
            }
            "tickets.write_set" => {
                let repo = self.ticket_repository(project)?;
                let ticket = self
                    .plan(project)
                    .and_then(|plan| PlanStore::read(plan.as_ref(), project, ticket))
                    .map_err(refusal)?;
                let (base, head, set) = self.write_set(&repo, &ticket.branch).map_err(refusal)?;
                json!({
                    "ticket": ticket.id,
                    "trunk": short(&base),
                    "head": short(&head),
                    "level": "path",
                    "paths": set.paths.iter().take(MAX_PATHS).collect::<Vec<_>>(),
                    "path_count": set.paths.len(),
                })
            }
            "tickets.overlaps" => self.overlaps(project, ticket)?,
            "queue.read" => {
                let plan = self.plan(project).map_err(refusal)?;
                let line = plan.line(project).map_err(refusal)?;
                let policy = plan.policy(project).map_err(refusal)?;
                let place: BTreeMap<String, usize> = line
                    .iter()
                    .enumerate()
                    .map(|(i, e)| (e.ticket.clone(), i + 1))
                    .collect();
                let list = page_of(line, after, limit, |e| &e.ticket).map_err(refusal)?;
                let rows: Vec<Value> = list
                    .rows
                    .iter()
                    .map(|e| {
                        json!({
                            "position": place.get(&e.ticket), "ticket": e.ticket, "branch": e.branch,
                            "head": short(&e.head_oid), "entered_by": e.entered_by.map(|id| id.to_string()),
                            // The ticket it depends on, which is not ahead of it any more. It has no candidate until then.
                            "waits_for": e.waits_for,
                        })
                    })
                    .collect();
                json!({ "policy": policy_json(policy), "entries": rows, "next": list.next })
            }
            "queue.candidate" => {
                let found = self
                    .plan(project)
                    .and_then(|plan| plan.candidate(project, ticket))
                    .map_err(refusal)?;
                // ctl's verdict is what ctl recorded. It is not a green: only a protected receipt makes one.
                match found {
                    // No candidate is not a refusal. The agent is told why, and what makes one.
                    None => {
                        let line = self
                            .plan(project)
                            .and_then(|plan| plan.line(project))
                            .map_err(refusal)?;
                        let at = line.iter().position(|e| e.ticket == ticket);
                        let why = match at {
                            Some(0) => "The ticket is at the head of the line. The queue composes its candidate within about 30 seconds, then runs the landing workflow on it. Read this again.".to_string(),
                            Some(n) => format!(
                                "The ticket is at position {} in the line, behind {}. The queue composes a candidate only for the ticket at the head, so this one gets its candidate when the tickets ahead have landed or left. Nothing is asked of you until then.",
                                n + 1, line[n - 1].ticket
                            ),
                            None => "The ticket is not in the line. If it was, read queue.question: a conflict or a failed run took it out. Otherwise enter it with queue.enter.".to_string(),
                        };
                        json!({ "candidate": null, "position": at.map(|n| n + 1), "waiting": why })
                    }
                    Some(c) => {
                        let runs = self.candidate_runs(project, &c.candidate_oid)?;
                        let stored = runs
                            .iter()
                            .any(|r| r["receipt_stored"] == true && r["landing_workflow"] == true);
                        let mut doc = json!({
                            "name": c.name, "trunk": short(&c.trunk_oid), "candidate": short(&c.candidate_oid),
                            "tickets": c.tickets, "ctl_recorded_verdict": c.verdict, "landed": c.landed,
                            // Who merged the tickets into this commit: `sharp` or `plain-git`. The commit says it too.
                            "composed_by": Some(c.composer.as_str()).filter(|c| !c.is_empty()),
                            // A stored receipt for this very commit under the project's landing workflow. `queue.land`
                            // verifies it again, and refuses one that is no longer fresh.
                            "green_by_receipt": stored,
                        });
                        // Plan: platform-forge-serial-queue (review of 1ecbaf46f, finding 2)
                        // Intent: an agent lands from this one read: `queue.land` takes `candidate_oid` and the
                        //         `request_id` of a run with `lands`. A browser keeps the short ids and gets no run id.
                        // Status: implemented, compile only, untested.
                        // Found on the demo, 23 December 2026: a ticket that entered again showed its old candidate
                        // with a run that `lands` for about 30 seconds, and `queue.land` then refused it.
                        let stale = !c.landed && !c.current;
                        let mut runs = runs;
                        if stale {
                            for run in &mut runs {
                                run["lands"] = false.into();
                            }
                            doc["stale"] = true.into();
                            doc["green_by_receipt"] = false.into();
                            doc["waiting"] = "This candidate is of an earlier entry of the ticket and lands nothing: the ticket left the line, or entered again at another commit. The queue composes a new candidate when the ticket is at the head of the line. Read this again until candidate_oid changes.".into();
                        }
                        if who.agent.is_some() {
                            doc["candidate_oid"] = c.candidate_oid.as_str().into();
                            doc["trunk_oid"] = c.trunk_oid.as_str().into();
                            doc["runs"] = runs.into();
                        }
                        json!({ "candidate": doc })
                    }
                }
            }
            "queue.landings" => {
                let rows: Vec<Value> = self
                    .landings(project)?
                    .iter()
                    .map(|l| {
                        json!({
                            "ticket": l.ticket, "trunk": short(&l.trunk_oid), "run": l.run,
                            "receipt_install_profile": l.install_profile, "unprotected": l.unprotected,
                            // Empty when the landing's run asked for no selection (owner decision 24).
                            "checks": l.selection,
                        })
                    })
                    .collect();
                json!({ "landings": rows })
            }
            "queue.questions" => {
                let list = self.questions(project, after).map_err(refusal)?;
                let rows: Vec<Value> = list.rows.iter().map(question_json).collect();
                json!({ "questions": rows, "next": list.next })
            }
            "queue.question" => {
                let plan = self.plan(project).map_err(refusal)?;
                let found = plan.question(project, ticket).map_err(refusal)?;
                let mut doc = json!({ "question": found.as_ref().map(question_json) });
                // A failed run parks a ticket too, and no answer brings it back. An agent has to see why it left.
                if found.is_none() {
                    let failed = plan.failed_run(project, ticket).map_err(refusal)?;
                    doc["failed_run"] = json!(failed.map(|f| json!({
                        "candidate": short(&f.candidate_oid), "trunk": short(&f.trunk_oid),
                        "run": f.run_id, "detail": scrubbed(&f.detail),
                    })));
                }
                doc
            }
            _ => return Err(dave::fail(404, "unknown_operation")),
        };
        Ok((200, doc))
    }

    /// A project's registered workflows, newest first, and whether flowd left older ones out.
    fn workflows(
        &self,
        project: &ProjectRef,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Listing<HeldWorkflow>, bool), ForgeError> {
        let list = WorkflowRegistry::list(self.plan(project)?.as_ref(), project)?;
        let page = page_of(list.workflows, after, limit, |w| w.workflow.digest.as_str())?;
        Ok((page, list.more))
    }

    /// What a ticket's change affects. Sharp reads the two commits, and flowd's log says what it would have reused.
    /// Neither lets a check skip. Only a reuse receipt that protected flowd signed for a request does, and the answer
    /// says whether one can be asked for and whether the head commit has one.
    fn memory(&self, who: &Who, project: &ProjectRef, ticket: &str) -> Result<Value, Answer> {
        let repo = self.ticket_repository(project)?;
        let plan = self.plan(project).map_err(refusal)?;
        let ticket = PlanStore::read(plan.as_ref(), project, ticket).map_err(refusal)?;
        let trunk = self.code.trunk(&repo).map_err(refusal)?.oid;
        let head = self.code.head_oid(&repo, &ticket.branch).map_err(refusal)?;
        // From where the branch left trunk, so what others landed since is not read as this change.
        let fork = self.code.fork_oid(&repo, &trunk, &head).map_err(refusal)?;
        let range = ChangeRange {
            repo: self.code.repos.dir(&repo).map_err(refusal)?,
            base_oid: fork,
            head_oid: head,
        };
        let effect = ci_memory::change_effect(&range).map_err(refusal)?;
        let unavailable = |e: ForgeError| {
            let (_, why) = refusal(e);
            json!({ "available": false, "why": why })
        };
        let tests = if self.config.symbol_selection() && who.agent.is_some() {
            match ci_memory::reached_tests(&range) {
                Ok(r) => {
                    json!({ "available": true, "tests": r.tests.iter().take(MAX_PATHS).collect::<Vec<_>>(),
                    "test_count": r.tests.len(), "doctests": r.doctests })
                }
                Err(e) => unavailable(e),
            }
        } else {
            // A selection compiles the change, so a browser's read never starts one.
            json!({ "available": false, "why": { "error": "forge_symbol_selection_not_run" } })
        };
        let takes_reuse = self
            .config
            .takes_reuse(&project.project.to_string(), &repo.name);
        // Both sides have to be on. An unreadable log is no word that flowd enforces.
        let mut reuse_is_on = false;
        let flowd = match plan.predictions(project) {
            Ok(p) => {
                reuse_is_on = takes_reuse && p.enforces();
                json!({
                    "available": true, "mode": p.mode(),
                    "run": p.of_commit(&range.head_oid).map(prediction_json),
                    "older_runs_left_out": p.more, "unreadable": p.unreadable,
                })
            }
            Err(e) => unavailable(e),
        };
        let some = |paths: &[String]| paths.iter().take(MAX_PATHS).cloned().collect::<Vec<_>>();
        let mut doc = json!({
            "ticket": ticket.id,
            "base": short(&range.base_oid),
            "head": short(&range.head_oid),
            "every_check_still_runs": !reuse_is_on,
            "changed": some(&effect.changed), "changed_count": effect.changed.len(),
            "equal_for_compiled_rust_tests": some(&effect.equal_by_meaning),
            "equal_count": effect.equal_by_meaning.len(),
            "rust_tests_reached": tests,
            "flowd_predictions": flowd,
        });
        // Only a project that takes reuse receipts says anything about one.
        if takes_reuse {
            doc["reused"] = match self.reuse_of(project, &repo, &range.head_oid)? {
                None => Value::Null,
                Some(Ok(reuse)) => json!({
                    "commit": short(reuse.commit_oid()),
                    "execution_id": reuse.reused_execution(),
                    "tested_commit": short(reuse.reused_commit()),
                }),
                Some(Err(e)) => unavailable(e),
            };
        }
        // Only a host that records builds says anything about them.
        if let Some(reads) = self.config.trunk_build_reads(project) {
            doc["trunk_build"] = match reads.last(project.tenant) {
                None => {
                    json!({ "available": false, "why": { "error": "forge_no_step_read_record" } })
                }
                Some(last) => {
                    // The record is about the commit that was built, so the change is read from there.
                    let since = ChangeRange {
                        base_oid: last.commit,
                        ..range
                    };
                    match ci_memory::forecast(&last.check, &since, Some(&last.records)) {
                        Ok(f) => json!({
                            "available": true, "since": short(&since.base_oid),
                            "looks_unaffected": f.looks_unaffected(),
                            "may_reach": some(&f.may_reach), "may_reach_count": f.may_reach.len(),
                        }),
                        Err(e) => unavailable(e),
                    }
                }
            };
        }
        Ok(doc)
    }

    /// The newest reuse that answered a run of `oid`, verified again. `None` when each run of it ran.
    fn reuse_of(
        &self,
        project: &ProjectRef,
        repo: &RepoRef,
        oid: &str,
    ) -> Result<Option<Result<ProtectedReuse, ForgeError>>, Answer> {
        let found = self
            .connection()?
            .query(
                "select r.request_id::text
                 from service_requests r
                 join ci_receipts c on c.request_id = r.request_id and c.tenant_id = r.tenant_id
                 where r.tenant_id = $1::uuid and r.project_id = $2::uuid and r.repository = $3 and r.kind = 'ci'
                   and r.commit_sha = $4 and r.status = 'succeeded' and c.reused_execution_id is not null
                 order by r.created_at desc, r.request_id desc limit 1",
                &[
                    Some(&project.tenant.to_string()),
                    Some(&project.project.to_string()),
                    Some(&repo.name),
                    Some(oid),
                ],
            )
            .map_err(dave::pg)?;
        let Some(id) = found.rows.first().and_then(|row| row[0].clone()) else {
            return Ok(None);
        };
        let run = RunRef {
            request_id: Uuid::parse_str(&id).map_err(dave::pg)?,
        };
        let row = self.green_row(project, repo, &id)?;
        Ok(Some(ProtectedReuse::prove(
            project,
            &row.stored(run),
            &receipt_keys()?,
            crate::ci_runs::now_secs(),
        )))
    }

    /// A project's open tickets, by id. A cursor is an id, and it need not be an open ticket any more.
    fn tickets(
        &self,
        project: &ProjectRef,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing<Ticket>, ForgeError> {
        let mut open = self.plan(project)?.open_tickets(project)?;
        open.retain(|t| after.is_none_or(|after| t.id.as_str() > after));
        open.sort_by(|a, b| a.id.cmp(&b.id));
        page_of(open, None, limit, |t| &t.id)
    }

    /// The open questions of a project. The plan service answers for one ticket at a time, so each page asks about
    /// some of the open tickets that wait outside the line. `next` names the last one asked about, so a page may be
    /// empty and still not be the last.
    fn questions(
        &self,
        project: &ProjectRef,
        after: Option<&str>,
    ) -> Result<Listing<Question>, ForgeError> {
        let plan = self.plan(project)?;
        let in_line: BTreeSet<String> = plan.line(project)?.into_iter().map(|e| e.ticket).collect();
        let mut open = plan.open_tickets(project)?;
        open.retain(|t| {
            !in_line.contains(&t.id) && after.is_none_or(|after| t.id.as_str() > after)
        });
        open.sort_by(|a, b| a.id.cmp(&b.id));
        let asked = page_of(open, None, MAX_FAN_OUT, |t| &t.id)?;
        let mut rows = Vec::new();
        for ticket in &asked.rows {
            rows.extend(plan.question(project, &ticket.id)?);
        }
        Ok(Listing {
            rows,
            next: asked.next,
        })
    }

    /// Trunk, the branch's head, and the paths the branch changes since it left trunk.
    fn write_set(
        &self,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<(String, String, WriteSet), ForgeError> {
        let trunk = self.code.trunk(repo)?.oid;
        let head = self.code.head_oid(repo, branch)?;
        let set = self.engine.write_set(repo, &trunk, &head)?;
        Ok((trunk, head, set))
    }

    /// The other open tickets that write what `ticket` writes. A ticket that could not be compared is named, so
    /// silence is never read as independence.
    fn overlaps(&self, project: &ProjectRef, ticket: &str) -> Result<Value, Answer> {
        let repo = self.ticket_repository(project)?;
        let plan = self.plan(project).map_err(refusal)?;
        let mine = PlanStore::read(plan.as_ref(), project, ticket).map_err(refusal)?;
        let mut others = plan.open_tickets(project).map_err(refusal)?;
        others.retain(|t| t.id != mine.id);
        others.sort_by(|a, b| a.id.cmp(&b.id));
        let (_, _, set) = self.write_set(&repo, &mine.branch).map_err(refusal)?;
        let (mut compared, mut not_compared) = (Vec::new(), Vec::new());
        for (i, other) in others.into_iter().enumerate() {
            if i >= MAX_FAN_OUT {
                not_compared.push(other.id);
                continue;
            }
            match self.write_set(&repo, &other.branch) {
                Ok((_, _, theirs)) => compared.push((other.id, theirs)),
                // Its branch is not on the remote, or Git could not read it.
                Err(_) => not_compared.push(other.id),
            }
        }
        let found: Vec<Value> = overlaps(&set, &compared)
            .into_iter()
            .map(|o| {
                json!({
                    "ticket": o.other_ticket, "path_count": o.paths.len(),
                    "paths": o.paths.iter().take(MAX_PATHS / MAX_FAN_OUT).collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(json!({
            "ticket": mine.id, "level": "path", "overlaps": found,
            "compared": compared.len(), "not_compared": not_compared,
        }))
    }

    /// A project's CI runs, newest first. Green needs the receipt Platform verified and stored for this very commit
    /// and workflow. A success with none is `unknown`.
    fn runs(
        &self,
        project: &ProjectRef,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Listing<RunRow>, Answer> {
        if after.is_some_and(|id| uuid_shape(id).is_none()) {
            return Err(refusal(ForgeError::failed(
                "forge_stale_cursor",
                "read the list again from its start",
            )));
        }
        let take = (limit + 1).to_string();
        let r = self
            .connection()?
            .query(
                "select r.request_id::text, r.repository, r.commit_sha, r.params->>'workflow_digest', r.status,
                        c.receipt_digest, s.summary, r.params->>'workflow_version', c.reused_execution_id,
                        r.agent_id::text, r.params->>'operation', f.facts::text, t.summary::text
                 from service_requests r
                 left join ci_run_traces t on t.request_id = r.request_id and t.tenant_id = r.tenant_id
                 left join ci_receipts c on c.request_id = r.request_id and c.tenant_id = r.tenant_id
                     and c.source_oid = r.commit_sha and c.manifest_digest = r.params->>'workflow_digest'
                 left join service_request_results s on s.request_id = r.request_id and s.tenant_id = r.tenant_id
                 left join ci_run_facts f on f.request_id = r.request_id and f.tenant_id = r.tenant_id
                 where r.tenant_id = $1::uuid and r.project_id = $2::uuid and r.kind = 'ci'
                   and ($3::uuid is null or (r.created_at, r.request_id) <
                       (select p.created_at, p.request_id from service_requests p
                        where p.request_id = $3::uuid and p.tenant_id = $1::uuid and p.project_id = $2::uuid))
                 order by r.created_at desc, r.request_id desc limit $4::bigint",
                &[
                    Some(&project.tenant.to_string()),
                    Some(&project.project.to_string()),
                    after,
                    Some(&take),
                ],
            )
            .map_err(dave::pg)?;
        let mut rows = r.rows;
        let more = rows.len() > limit;
        rows.truncate(limit);
        // Each repository is asked once for the subjects of its commits.
        let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in &rows {
            if let (Some(repo), Some(oid)) = (&row[1], &row[2]) {
                wanted.entry(repo.clone()).or_default().push(oid.clone());
            }
        }
        let mut commits: BTreeMap<String, CommitRow> = BTreeMap::new();
        for (name, oids) in wanted {
            let repo = RepoRef {
                tenant: project.tenant,
                name,
            };
            commits.extend(self.code.commit_rows(&repo, &oids).map_err(refusal)?);
        }
        let mut out = Vec::new();
        for row in rows {
            let field = |i: usize| row[i].clone().unwrap_or_default();
            let (id, oid) = (field(0), field(2));
            let request_id = Uuid::parse_str(&id).map_err(dave::pg)?;
            let summary = |what: &str| match row[6].as_deref() {
                Some(text) if !text.is_empty() => clip(text, 200),
                _ => what.to_string(),
            };
            let view = match (field(4).as_str(), &row[5]) {
                ("queued", _) => RunView::Queued,
                ("running", _) => RunView::Running,
                ("succeeded", Some(digest)) => match &row[8] {
                    None => RunView::GreenByReceipt {
                        receipt_digest: digest.clone(),
                    },
                    Some(attempt) => RunView::GreenByReuse {
                        receipt_digest: digest.clone(),
                        reused_execution: attempt.clone(),
                    },
                },
                ("failed", _) => RunView::Failed {
                    summary: summary("failed"),
                },
                ("expired", _) => RunView::Failed {
                    summary: summary("expired"),
                },
                ("canceled", _) => RunView::Canceled,
                ("cancel_pending" | "cleanup_pending", _) => RunView::Canceling,
                _ => RunView::Unknown,
            };
            let commit = commits.get(&oid).cloned().unwrap_or(CommitRow {
                short_id: short(&oid),
                subject: "(commit not in the repository)".to_string(),
            });
            out.push(RunRow {
                run: RunRef { request_id },
                commit,
                manifest: row[3].as_deref().and_then(ManifestDigest::parse),
                workflow: row[7].as_deref().and_then(WorkflowDigest::parse),
                view,
                requested_by: row[9].clone(),
                operation: row[10].clone(),
                ran: row[11]
                    .as_deref()
                    .and_then(|text| serde_json::from_str(text).ok()),
                selection: row[12]
                    .as_deref()
                    .and_then(|text| serde_json::from_str(text).ok()),
            });
        }
        let next = out
            .last()
            .filter(|_| more)
            .map(|run| run.run.request_id.to_string());
        Ok(Listing { rows: out, next })
    }

    // ---- The landing ----

    // Plan: platform-forge-serial-queue (forge plan §4.9 step 8; decision 2; PRD P5)
    // Intent: a green candidate lands, and nothing else does.
    // Approach: the agent names a candidate and the run of it. The proof is made here from the receipt the dispatcher
    //           stored: the run must be of this project and this commit, and of the one workflow the operator says trunk
    //           needs, as flowd resolves it now. `ProtectedGreen::prove` then verifies the receipt again. The remote is
    //           asked whether the landing can happen before ctl is told of it. ctl admits on its own second proof, a
    //           pass that it reads from flowd, and then the remote's trunk moves by compare-and-swap.
    // Status: implemented, and tested by `platform/tests/forge_landing.rs` with a flowd that is no install. No protected
    //         flowd exists on any host, so no receipt verifies and every landing is refused there. The two moves
    //         are not one transaction: when the second fails after the first, the same command with the same key
    //         finishes it while the receipt is fresh. `finish_landing` finishes it at any later time.
    /// The proof that the run `request_id` made `commit_oid` green. Any doubt is a refusal.
    fn protected_green(
        &self,
        project: &ProjectRef,
        repo: &RepoRef,
        request_id: &str,
        commit_oid: &str,
    ) -> Result<ProtectedGreen, Answer> {
        let workflow = self.config.landing_workflow(project).map_err(refusal)?;
        if uuid_shape(request_id).is_none() {
            return Err(invalid("request_id is not a request's id"));
        }
        let run = RunRef {
            request_id: Uuid::parse_str(request_id).map_err(invalid)?,
        };
        let row = self.green_row(project, repo, request_id)?;
        if row.commit_oid != commit_oid {
            return Err(no_green("run_of_another_commit"));
        }
        let resolved = self
            .plan(project)
            .and_then(|plan| plan.resolve(project, &workflow, commit_oid))
            .map_err(refusal)?;
        ProtectedGreen::prove(
            project,
            &resolved,
            &row.stored(run),
            &receipt_keys()?,
            crate::ci_runs::now_secs(),
            // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14).
            self.config
                .prototype_accepts_unprotected_receipt(&project.project.to_string()),
        )
        .map_err(refusal)
    }

    /// The CI runs of this project on one commit, newest first, at most twenty. `receipt_stored` is true when Platform
    /// verified and stored a receipt for this very commit and the run's own workflow digest. A reused result is not one:
    /// it lands nothing. `landing_workflow` is true for a run of the workflow whose green lands a candidate: one that named
    /// that version, or one that pins the same manifest digest as such a run. `lands` adds a stored receipt that is still
    /// fresh. `queue.land` checks all of it again.
    fn candidate_runs(&self, project: &ProjectRef, oid: &str) -> Result<Vec<Value>, Answer> {
        let r = self
            .connection()?
            .query(
                "select r.request_id::text, r.status, c.receipt_digest, r.params->>'workflow_version',
                        r.params->>'workflow_digest', c.receipt_created_at::text
                 from service_requests r
                 left join ci_receipts c on c.request_id = r.request_id and c.tenant_id = r.tenant_id
                     and c.source_oid = r.commit_sha and c.manifest_digest = r.params->>'workflow_digest'
                     and c.reused_execution_id is null
                 where r.tenant_id = $1::uuid and r.project_id = $2::uuid and r.kind = 'ci' and r.commit_sha = $3
                 order by r.created_at desc, r.request_id desc limit 20",
                &[
                    Some(&project.tenant.to_string()),
                    Some(&project.project.to_string()),
                    Some(oid),
                ],
            )
            .map_err(dave::pg)?;
        // With none configured no run lands anything.
        let landing = self.config.landing_workflow(project).ok();
        let landing = landing.as_ref().map(WorkflowDigest::as_str);
        let named = |row: &[Option<String>]| landing.is_some() && row[3].as_deref() == landing;
        let manifests: Vec<&str> = r
            .rows
            .iter()
            .filter(|row| named(row))
            .filter_map(|row| row[4].as_deref())
            .collect();
        let oldest = crate::ci_runs::now_secs()
            .saturating_sub(superfield_platform::ci_receipt::FRESHNESS_SECS);
        Ok(r.rows
            .iter()
            .map(|row| {
                let stored = row[1].as_deref() == Some("succeeded") && row[2].is_some();
                let of_landing =
                    named(row) || row[4].as_deref().is_some_and(|m| manifests.contains(&m));
                let created = row[5].as_deref().and_then(|t| t.parse::<u64>().ok());
                json!({
                    "request_id": row[0], "status": row[1], "receipt_stored": stored,
                    "workflow_version": row[3], "landing_workflow": of_landing,
                    "lands": stored && of_landing && created.is_some_and(|t| t >= oldest),
                })
            })
            .collect())
    }

    /// What Platform stored for a run of this project and this repository that it ended as green.
    fn green_row(
        &self,
        project: &ProjectRef,
        repo: &RepoRef,
        request_id: &str,
    ) -> Result<GreenRow, Answer> {
        let r = self
            .connection()?
            .query(
                "select r.commit_sha, r.params->>'workflow_digest', r.policy_version, c.receipt_digest, c.receipt::text
                 from service_requests r
                 join ci_receipts c on c.request_id = r.request_id and c.tenant_id = r.tenant_id
                 where r.request_id = $1::uuid and r.tenant_id = $2::uuid and r.project_id = $3::uuid
                   and r.repository = $4 and r.kind = 'ci' and r.status = 'succeeded'",
                &[
                    Some(request_id),
                    Some(&project.tenant.to_string()),
                    Some(&project.project.to_string()),
                    Some(&repo.name),
                ],
            )
            .map_err(dave::pg)?;
        let Some(row) = r.rows.first() else {
            return Err(no_green(
                "no run of this project with this id is green by a receipt",
            ));
        };
        let column = |i: usize| row[i].clone().unwrap_or_default();
        Ok(GreenRow {
            commit_oid: column(0),
            manifest: column(1),
            policy_version: column(2),
            receipt_digest: column(3),
            receipt: serde_json::from_str(&column(4)).map_err(|_| no_green("receipt_malformed"))?,
        })
    }

    /// Land the candidate of `ticket`.
    fn land(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        input: &Value,
    ) -> Result<Answer, Answer> {
        let b: LandBody = body(input)?;
        let repo = self.ticket_repository(project)?;
        let plan = self.plan(project).map_err(refusal)?;
        let candidate = plan
            .candidate(project, ticket)
            .map_err(refusal)?
            .filter(|c| c.candidate_oid == b.candidate_oid)
            .ok_or_else(|| dave::fail(409, "forge_candidate_replaced"))?;
        let oid = candidate.candidate_oid.clone();
        let green = self.protected_green(project, &repo, &b.request_id, &oid)?;
        // A run that left checks out is green only against the trunk its trace was measured from, and only while
        // the project still selects (owner decision 24). Any doubt about the trace refuses.
        if let Some(selection) = self.selection_of(project, &b.request_id)? {
            let refuse = |code: &'static str, detail: &'static str| {
                Err(refusal(ForgeError::failed(code, detail)))
            };
            match selection.mode.as_str() {
                "everything" => {}
                "selected" if selection.base_oid != candidate.trunk_oid => {
                    return refuse(
                        "forge_selection_measured_from_another_trunk",
                        "this run selected its checks against another trunk commit than the candidate's. Run the landing workflow on the candidate again",
                    );
                }
                "selected"
                    if !self
                        .config
                        .prototype_selects_checks(&project.project.to_string()) =>
                {
                    return refuse(
                        "forge_check_selection_is_off",
                        "this run left checks out, and the project has turned check selection off since. Run the landing workflow on the candidate again",
                    );
                }
                "selected" => {}
                _ => {
                    return refuse(
                        "forge_selection_trace_missing",
                        "this run asked for a selection and no trace of it is stored, so nothing says which checks it left out. Run the landing workflow on the candidate again with force_full_run",
                    );
                }
            }
        }
        self.engine.prepare(&repo).map_err(refusal)?;
        let trunk = self.code.trunk(&repo).map_err(refusal)?;
        self.engine
            .require_landable(&repo, &trunk, &candidate.trunk_oid, &oid)
            .map_err(refusal)?;
        let begun = BegunLanding::new(
            &green,
            &repo,
            &candidate.trunk_oid,
            crate::ci_runs::now_secs(),
        );
        self.record_with("queue.land", by, project, input, Some(&begun))?;
        let admitted = plan
            .admit(by, project, ticket, &oid, &green)
            .map_err(refusal)?;
        let mut done = self.move_remote(&repo, &candidate.trunk_oid, &oid, admitted, &green)?;
        done.1["selection"] = self.record_landed(by, project, ticket, &oid, &green)?;
        Ok(done)
    }

    // Plan: forge prototype plan section 4.6 and owner decision 24 (docs/prototypes/forge-prototype-plan.md)
    // Intent: a landing says whether the run behind it left checks out, and names the trace that says why.
    // Approach: the stored request holds what admission asked (`params.selection`), and `ci_run_traces` holds the
    //           trace's mode and digest. Both are read for this project and tenant only.
    // Status: prototype, compile only. Ran on the forge demo, no test.
    /// What the run `request_id` of this project asked of Sharp's trace, and what the stored trace says. `None` for a
    /// run that asked for no selection.
    fn selection_of(
        &self,
        project: &ProjectRef,
        request_id: &str,
    ) -> Result<Option<RunSelection>, Answer> {
        let r = self
            .connection()?
            .query(
                "select r.params->'selection'->>'base_oid', t.summary->>'mode', t.digest
                 from service_requests r
                 left join ci_run_traces t on t.request_id = r.request_id and t.tenant_id = r.tenant_id
                 where r.request_id = $1::uuid and r.tenant_id = $2::uuid and r.project_id = $3::uuid
                   and r.kind = 'ci' and r.params ? 'selection'",
                &[
                    Some(request_id),
                    Some(&project.tenant.to_string()),
                    Some(&project.project.to_string()),
                ],
            )
            .map_err(dave::pg)?;
        Ok(r.rows.first().map(|row| RunSelection {
            base_oid: row[0].clone().unwrap_or_default(),
            mode: row[1].clone().unwrap_or_else(|| "missing".to_string()),
            trace_digest: row[2].clone().unwrap_or_default(),
        }))
    }

    // Plan: platform-forge-serial-queue (forge plan §4.9 step 8; PRD P5)
    // Intent: a landing that moved the plan's trunk and not the remote's never stops the queue for good.
    // Approach: four things have to agree on one commit. The audit log holds the landing that `land` wrote after it proved
    //           the green. The stored receipt verifies again under today's keys, as of that moment. ctl says that its own
    //           trunk took the candidate on a pass of flowd's. The remote's trunk is still where that landing found it.
    //           Then the same compare-and-swap runs. Only the age of the receipt is not asked about again.
    // Status: implemented and tested (`platform/tests/forge_landing.rs`). An agent asks for it. Nothing asks by itself.
    /// Finish the landing of `ticket`'s candidate that was cut off between the two trunks. It begins none.
    fn finish_landing(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        input: &Value,
    ) -> Result<Answer, Answer> {
        let FinishBody { candidate_oid: oid } = body(input)?;
        let repo = self.ticket_repository(project)?;
        let plan = self.plan(project).map_err(refusal)?;
        let begun = self
            .begun_landing(project, ticket, &oid)?
            .filter(|begun| begun.repository == repo.name && begun.commit_oid == oid)
            .ok_or_else(|| {
                refusal(ForgeError::failed(
                    "forge_no_interrupted_landing",
                    "no landing of this candidate is recorded, so send queue.land",
                ))
            })?;
        self.engine.prepare(&repo).map_err(refusal)?;
        let trunk = self.code.trunk(&repo).map_err(refusal)?;
        self.engine
            .require_landable(&repo, &trunk, &begun.base_oid, &oid)
            .map_err(refusal)?;
        let row = self.green_row(project, &repo, &begun.run.request_id.to_string())?;
        let green = ProtectedGreen::prove_begun(
            &begun,
            &row.stored(begun.run),
            &receipt_keys()?,
            // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14).
            self.config
                .prototype_accepts_unprotected_receipt(&project.project.to_string()),
        )
        .map_err(refusal)?;
        self.record("queue.finish_landing", by, project, input)?;
        let admitted = plan
            .confirm_landing(by, project, ticket, &oid, &green)
            .map_err(refusal)?;
        let mut done = self.move_remote(&repo, &begun.base_oid, &oid, admitted, &green)?;
        done.1["selection"] = self.record_landed(by, project, ticket, &oid, &green)?;
        Ok(done)
    }

    /// The newest landing of `ticket` at `oid` that this service recorded before it asked ctl.
    fn begun_landing(
        &self,
        project: &ProjectRef,
        ticket: &str,
        oid: &str,
    ) -> Result<Option<BegunLanding>, Answer> {
        let found = self
            .connection()?
            .query(
                "select (detail->'landing')::text from audit_log
                 where action = 'forge.queue.land' and resource_type = 'project' and resource_id = $1
                   and result = 'allowed' and detail->>'tenant_id' = $2 and detail->>'ticket' = $3
                   and detail->'landing'->>'commit_oid' = $4
                 order by id desc limit 1",
                &[
                    Some(&project.project.to_string()),
                    Some(&project.tenant.to_string()),
                    Some(ticket),
                    Some(oid),
                ],
            )
            .map_err(dave::pg)?;
        Ok(found
            .rows
            .first()
            .and_then(|row| serde_json::from_str::<Value>(row[0].as_deref()?).ok())
            .and_then(|doc| BegunLanding::from_json(project, &doc)))
    }

    /// Move the remote's trunk from `base` to `oid`, after ctl's trunk took it.
    fn move_remote(
        &self,
        repo: &RepoRef,
        base: &str,
        oid: &str,
        admitted: Landed,
        green: &ProtectedGreen,
    ) -> Result<Answer, Answer> {
        if admitted.trunk_oid != oid {
            return Err(refusal(ForgeError::failed(
                "forge_plan_reply_unreadable",
                "the plan service landed another commit",
            )));
        }
        let composed = Candidate {
            trunk_oid: base.to_string(),
            candidate_oid: Some(oid.to_string()),
            merged: admitted.tickets,
            questions: Vec::new(),
            moved: Vec::new(),
            unrelated: Vec::new(),
            gated: false,
        };
        let landed = self.engine.land(repo, &composed, green).map_err(|e| {
            let (_, why) = refusal(e);
            (
                502,
                json!({ "error": "forge_landed_in_the_plan_only", "why": why, "retryable": true,
                    "detail": "the plan's trunk moved and the Superfield remote's did not. Send it again with the same Idempotency-Key, or send queue.finish_landing" }),
            )
        })?;
        Ok((
            200,
            json!({
                "trunk": short(&landed.trunk_oid), "tickets": landed.tickets,
                "run": green.run().request_id.to_string(), "workflow_version": green.workflow().as_str(),
                "receipt_digest": green.receipt_digest(),
                // An unprotected landing says so (prototype only, forge prototype plan, owner decisions 12 and 14).
                "receipt_install_profile": green.install_profile(),
                "unprotected": green.unprotected(),
            }),
        ))
    }

    // Plan: forge prototype plan §4.8 (QUEUE page) and owner decisions 12 and 14
    // Intent: a finished landing is on record with the kind of receipt behind it, so a page and an agent can show an
    //         unprotected one as unprotected.
    // Approach: one audit row after both trunks moved. `queue.landings` and the QUEUE page read these rows.
    // Status: implemented and tested (`platform/tests/forge_landing.rs`). A landing whose row cannot be written has still landed, and the
    //         command answers the storage error.
    /// Record that `ticket`'s candidate `oid` is on both trunks. Answers what the record says of the run's selection.
    fn record_landed(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        oid: &str,
        green: &ProtectedGreen,
    ) -> Result<Value, Answer> {
        let run_id = green.run().request_id.to_string();
        // Null for a run that asked for no selection. Otherwise `selective` is true when the run left the choice
        // of checks to Sharp's trace, and `trace_digest` names the stored trace, which `requests.get` answers.
        let selection = match self.selection_of(project, &run_id)? {
            None => Value::Null,
            Some(s) => json!({
                "selective": s.mode == "selected",
                "mode": s.mode,
                "measured_from": s.base_oid,
                "trace_digest": s.trace_digest,
                "trace_at": format!("/v1/requests/{run_id}"),
            }),
        };
        let row = AuditRow {
            action: "forge.queue.landed".to_string(),
            actor_id: format!("agent:{}", by.agent_id()),
            actor_kind: ActorKind::Agent,
            resource_type: "project".to_string(),
            resource_id: project.project.to_string(),
            detail: Some(json!({
                "tenant_id": project.tenant.to_string(),
                "ticket": clip(ticket, 256),
                "trunk_oid": oid,
                "request_id": green.run().request_id.to_string(),
                "receipt_digest": green.receipt_digest(),
                "receipt_install_profile": green.install_profile(),
                "unprotected": green.unprotected(),
                "selection": selection,
            })),
        };
        // A repeat of a landing finds it done and answers it again. It is one landing, so it has one row: `queue.landings`
        // and the QUEUE page would list it once for each repeat otherwise. The lock makes two repeats at once see one another.
        let (project_id, tenant_id) = (project.project.to_string(), project.tenant.to_string());
        self.connection()?
            .transaction::<_, PgError>(|tx| {
                tx.query(
                    "select pg_advisory_xact_lock(hashtextextended('forge.queue.landed:' || $1, 0))::text",
                    &[Some(&project_id)],
                )?;
                let held = tx.query(
                    "select 1 from audit_log
                     where action = 'forge.queue.landed' and resource_type = 'project' and resource_id = $1
                       and result = 'allowed' and detail->>'tenant_id' = $2 and detail->>'ticket' = $3
                       and detail->>'trunk_oid' = $4
                     limit 1",
                    &[
                        Some(&project_id),
                        Some(&tenant_id),
                        Some(&clip(ticket, 256)),
                        Some(oid),
                    ],
                )?;
                if held.rows.is_empty() {
                    row.write(tx)?;
                }
                Ok(())
            })
            .map_err(dave::pg)?;
        Ok(selection)
    }

    /// The landings Platform finished in `project`, newest first, at most `MAX_ROWS`.
    fn landings(&self, project: &ProjectRef) -> Result<Vec<LandedRow>, Answer> {
        let found = self
            .connection()?
            .query(
                "select detail::text from audit_log
                 where action = 'forge.queue.landed' and resource_type = 'project' and resource_id = $1
                   and result = 'allowed' and detail->>'tenant_id' = $2
                 order by id desc limit 100",
                &[
                    Some(&project.project.to_string()),
                    Some(&project.tenant.to_string()),
                ],
            )
            .map_err(dave::pg)?;
        Ok(found
            .rows
            .iter()
            .filter_map(|row| serde_json::from_str::<Value>(row[0].as_deref()?).ok())
            .map(|d| LandedRow {
                ticket: text(&d, "ticket").to_string(),
                trunk_oid: text(&d, "trunk_oid").to_string(),
                run: text(&d, "request_id").to_string(),
                install_profile: text(&d, "receipt_install_profile").to_string(),
                // A row that does not say is shown as unprotected: the page never claims more than the record.
                unprotected: d["unprotected"].as_bool().unwrap_or(true),
                selection: match (
                    d["selection"]["mode"].as_str(),
                    d["selection"]["trace_digest"].as_str(),
                ) {
                    (Some("selected"), Some(digest)) => {
                        format!("SELECTED by trace {}", clip(digest, 19))
                    }
                    (Some(mode), _) => mode.to_string(),
                    (None, _) => String::new(),
                },
            })
            .collect())
    }

    // ---- Commands ----

    /// One command of one agent. The plan service keeps the call's id, so the same key with the same body is the same
    /// command, and with another body it is refused.
    fn command(
        &self,
        op: &str,
        project: &ProjectRef,
        member: &Member,
        input: &Value,
    ) -> Result<Answer, Answer> {
        let by = Command::new(member, text(input, "key")).map_err(refusal)?;
        let ticket = text(input, "ticket");
        // What is not built refuses before anything is recorded.
        if op == "tickets.apply_template" {
            return Err((
                501,
                json!({
                    "error": "forge_ticket_templates_unbuilt", "owner": "platform",
                    "waits_on": "platform-forge-tickets",
                    "detail": "no project stores a template, and every ticket is checked against the default one",
                }),
            ));
        }
        let plan = self.plan(project).map_err(refusal)?;
        let at = |revision| TicketAt {
            id: ticket,
            revision,
        };
        let done = || (200, json!({ "ok": true }));
        let changed = |t: Ticket| (200, json!({ "ticket": ticket_json(&t) }));
        let answer = match op {
            "workflows.register" => {
                let b: RegisterBody = body(input)?;
                let proposed =
                    RegisteredWorkflow::propose(*project, &b.name, &b.path, b.file.as_bytes())
                        .map_err(refusal)?;
                self.record(op, &by, project, input)?;
                let held = plan.register(&by, &proposed, &b.file).map_err(refusal)?;
                let status = if held.created { 201 } else { 200 };
                (
                    status,
                    json!({ "workflow": workflow_json(&held), "created": held.created }),
                )
            }
            "queue.land" => self.land(&by, project, ticket, input)?,
            "queue.finish_landing" => self.finish_landing(&by, project, ticket, input)?,
            "tickets.open" => {
                let b: OpenBody = body(input)?;
                fields_ok(Template::default_fields().check(&b.fields))?;
                // A ticket is for a branch that was pushed.
                let repo = self.ticket_repository(project)?;
                self.code.head_oid(&repo, &b.branch).map_err(refusal)?;
                self.record(op, &by, project, input)?;
                let open = OpenTicket {
                    project: *project,
                    id: b.ticket,
                    branch: b.branch,
                    fields: b.fields,
                };
                let opened = plan.open(&by, &open).map_err(refusal)?;
                // Plan: platform-forge-tickets (forge plan §4.9 step 2; review of 1ecbaf46f, finding 3)
                // Intent: the agent that opens a ticket hears at once which open tickets write the same paths.
                // Status: implemented, compile only, untested. The ticket is open by now, so a comparison that
                //         fails is told and never read as "no overlap".
                let overlaps = match self.overlaps(project, &opened.id) {
                    Ok(found) => json!({ "available": true, "found": found }),
                    Err((_, why)) => json!({ "available": false, "why": why }),
                };
                (
                    201,
                    json!({ "ticket": ticket_json(&opened), "overlaps": overlaps }),
                )
            }
            "tickets.edit" => {
                let b: EditBody = body(input)?;
                fields_ok(Template::default_fields().check_named(&b.fields))?;
                self.record(op, &by, project, input)?;
                changed(
                    plan.edit(&by, project, at(&b.revision), &b.fields)
                        .map_err(refusal)?,
                )
            }
            "tickets.close" => {
                let b: AtBody = body(input)?;
                self.record(op, &by, project, input)?;
                plan.close(&by, project, at(&b.revision)).map_err(refusal)?;
                done()
            }
            "tickets.complete_criterion" | "tickets.set_criterion_evidence" => {
                let b: EvidenceBody = body(input)?;
                let criterion = CriterionAt {
                    group: &b.group,
                    item: &b.item,
                };
                self.record(op, &by, project, input)?;
                let at = at(&b.revision);
                changed(
                    if op == "tickets.complete_criterion" {
                        plan.complete_criterion(&by, project, at, criterion, &b.evidence)
                    } else {
                        plan.set_criterion_evidence(&by, project, at, criterion, &b.evidence)
                    }
                    .map_err(refusal)?,
                )
            }
            "tickets.reopen_criterion" => {
                let b: CriterionBody = body(input)?;
                let criterion = CriterionAt {
                    group: &b.group,
                    item: &b.item,
                };
                self.record(op, &by, project, input)?;
                changed(
                    plan.reopen_criterion(&by, project, at(&b.revision), criterion)
                        .map_err(refusal)?,
                )
            }
            "tickets.request_withdrawal" => {
                let b: WithdrawalBody = body(input)?;
                self.record(op, &by, project, input)?;
                changed(
                    plan.request_withdrawal(&by, project, at(&b.revision), &b.reason)
                        .map_err(refusal)?,
                )
            }
            "queue.enter" => {
                let b: EnterBody = body(input)?;
                // The queue takes the commit the agent means, as the Superfield remote holds it.
                let repo = self.ticket_repository(project)?;
                let branch = PlanStore::read(plan.as_ref(), project, &b.ticket)
                    .map_err(refusal)?
                    .branch;
                let head = self.code.head_oid(&repo, &branch).map_err(refusal)?;
                if !head.eq_ignore_ascii_case(&b.head_oid) {
                    let why = format!("{branch} is at {}, not at the commit named", short(&head));
                    return Err(refusal(ForgeError::failed("forge_branch_moved", why)));
                }
                // The merge engine trusts its own refs. A repository made before the forge was on is closed here.
                self.engine.prepare(&repo).map_err(refusal)?;
                self.record(op, &by, project, input)?;
                let position = plan
                    .enter(&by, project, &b.ticket, &head)
                    .map_err(refusal)?;
                (200, json!({ "ticket": b.ticket, "position": position }))
            }
            "queue.leave" => {
                let NoBody {} = body(input)?;
                self.record(op, &by, project, input)?;
                plan.leave(&by, project, ticket).map_err(refusal)?;
                done()
            }
            "queue.answer" => {
                let b: AnswerBody = body(input)?;
                let oid = &b.resolution_blob;
                if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err(invalid("resolution_blob is not a full object id"));
                }
                self.record(op, &by, project, input)?;
                plan.answer(&by, project, ticket, &b.term, oid)
                    .map_err(refusal)?;
                done()
            }
            "queue.set_policy" => {
                let b: PolicyBody = body(input)?;
                if b.policy != "serial" {
                    return Err(invalid("the only policy is serial"));
                }
                self.record(op, &by, project, input)?;
                let policy = QueuePolicy::Serial {
                    split_budget: b.split_budget,
                };
                let set = plan
                    .set_policy(&by, project, policy, b.lock_out_older_forgectl)
                    .map_err(refusal)?;
                (200, json!({ "policy": policy_json(set) }))
            }
            // Owner decision 21: the project's agent chooses the workflow whose green lands a candidate. It must be one
            // the project registered, which the plan service answers from flowd.
            "queue.set_landing_workflow" => {
                let b: LandingWorkflowBody = body(input)?;
                let digest = WorkflowDigest::parse(&b.workflow_version)
                    .ok_or_else(|| dave::fail(400, "invalid_workflow_version"))?;
                let held =
                    WorkflowRegistry::read(plan.as_ref(), project, &digest).map_err(refusal)?;
                self.record(op, &by, project, input)?;
                self.config
                    .set_landing_workflow(project, &digest)
                    .map_err(refusal)?;
                (
                    200,
                    json!({ "landing_workflow": workflow_json(&held), "trunk": "only a landing moves main from now on" }),
                )
            }
            // PROTOTYPE ONLY (owner decision 24): the project's agent turns check selection on or off. Off is the
            // default. Canon asks for an approved shadow report first, and this setting has none behind it.
            "ci.set_selection" => {
                let b: CheckSelectionBody = body(input)?;
                self.record(op, &by, project, input)?;
                self.config
                    .set_prototype_check_selection(project, b.prototype_select_checks)
                    .map_err(refusal)?;
                (
                    200,
                    json!({
                        "prototype_select_checks": b.prototype_select_checks,
                        "prototype_only": "this setting has no approved shadow report behind it. Each run's trace says what it left out and why",
                        "applies_to": "runs of a registered workflow filed from now on, the queue's own included. A step runs selected tests only when its flow file says select: rust-tests",
                    }),
                )
            }
            _ => return Err(dave::fail(404, "unknown_operation")),
        };
        Ok(answer)
    }

    // ---- The pages ----

    /// One page for a paired browser with the project reader role. Each read keeps its own answer, so a plan service
    /// that is down prints as unavailable and the rest of the page still shows.
    /// The page of one ticket (owner decision 20). An unknown ticket is no page. Every other failed read prints as
    /// unavailable in its own part of the page.
    fn ticket_page(&self, who: &Who, input: &Value) -> Result<Answer, Answer> {
        let (project, _) = self.project(who, text(input, "project"))?;
        let id = text(input, "ticket");
        let plan = self.plan(&project);
        let detail = plan.clone().and_then(|plan| plan.detail(&project, id));
        let unknown = |e: &ForgeError| match e {
            ForgeError::Refused { status, code, .. } => *status == 404 || code == "unknown_ticket",
            _ => false,
        };
        if detail.as_ref().is_err_and(unknown) {
            return Err(dave::not_found());
        }
        let place = plan
            .and_then(|plan| plan.line(&project))
            .map(|line: Vec<QueueEntry>| {
                let of = line.len();
                line.into_iter()
                    .enumerate()
                    .find(|(_, e)| e.ticket == id)
                    .map(|(i, e)| pages::QueuePlace {
                        position: i + 1,
                        of,
                        head_oid: e.head_oid,
                        waits_for: e.waits_for,
                    })
            });
        let overlaps = match self.overlaps(&project, id) {
            Ok(doc) => {
                let mut found = Vec::new();
                for o in doc["overlaps"].as_array().into_iter().flatten() {
                    let other = o["ticket"].as_str().unwrap_or("").to_string();
                    for p in o["paths"].as_array().into_iter().flatten() {
                        found.push((other.clone(), p.as_str().unwrap_or("").to_string()));
                    }
                }
                let not_compared = doc["not_compared"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect();
                Ok((found, not_compared))
            }
            Err((_, why)) => Err(ForgeError::failed(
                "forge_overlaps_unavailable",
                why["detail"]
                    .as_str()
                    .or(why["error"].as_str())
                    .unwrap_or("the comparison failed"),
            )),
        };
        let rows = pages::TicketRows {
            detail: detail.map_err(printable),
            place: place.map_err(printable),
            overlaps: overlaps.map_err(printable),
        };
        let dress = self.dress(&project);
        let html = pages::ticket_html(project.project, &rows, dress.as_ref()).map_err(refusal)?;
        Ok((200, json!({ "html": html, "sheet": dress.is_some() })))
    }

    fn page(&self, who: &Who, input: &Value) -> Result<Answer, Answer> {
        // A page is for a person. An agent reads the API.
        who.address.as_ref().ok_or_else(dave::not_found)?;
        if text(input, "page") == pages::TICKET.id {
            return self.ticket_page(who, input);
        }
        if text(input, "page") == views::BOARD_PAGE {
            return self.board_page(who, input);
        }
        let model = pages::page(text(input, "page")).ok_or_else(dave::not_found)?;
        let (project, _) = self.project(who, text(input, "project"))?;
        let query = |key: &str| input["query"][key].as_str().filter(|v| !v.is_empty());
        let mut rows = PageRows::default();
        let mut nav = Nav {
            project: project.project,
            ..Nav::default()
        };
        let after = query("after");
        // The rows of a list, and a link to what follows them.
        fn shown<T>(
            nav: &mut Nav,
            label: &'static str,
            prefix: &str,
            answer: Result<Listing<T>, ForgeError>,
        ) -> Result<Vec<T>, ForgeError> {
            let list = answer.map_err(printable)?;
            if let Some(next) = &list.next {
                nav.more
                    .push((label, format!("{prefix}={}", pages::encode(next))));
            }
            Ok(list.rows)
        }
        match model.id {
            "code" => {
                nav.repositories = self.repositories(&project)?;
                let name = match query("repository") {
                    Some(name) => {
                        let known = nav.repositories.iter().find(|r| *r == name);
                        Some(known.ok_or_else(dave::not_found)?.clone())
                    }
                    None => nav.repositories.first().cloned(),
                };
                if let Some(name) = name {
                    let repo = RepoRef {
                        tenant: project.tenant,
                        name: name.clone(),
                    };
                    let here = format!("repository={}", pages::encode(&name));
                    let branches = self.code.branches(&repo, after, DEFAULT_ROWS);
                    rows.branches = Some(shown(
                        &mut nav,
                        "more branches",
                        &format!("{here}&after"),
                        branches,
                    ));
                    // Trunk, until the reader opens another branch.
                    let branch = match query("branch") {
                        Some(branch) => Ok(branch.to_string()),
                        None => self.code.trunk(&repo).map(|t| {
                            let name = t.ref_name.strip_prefix("refs/heads/");
                            name.unwrap_or(&t.ref_name).to_string()
                        }),
                    };
                    let commits = branch.and_then(|branch| {
                        nav.branch = Some(branch.clone());
                        self.code
                            .commits(&repo, &branch, query("commits_after"), DEFAULT_ROWS)
                    });
                    let prefix = format!(
                        "{here}&branch={}&commits_after",
                        pages::encode(nav.branch.as_deref().unwrap_or(""))
                    );
                    rows.commits = Some(shown(&mut nav, "more commits", &prefix, commits));
                    nav.repository = Some(name);
                }
            }
            "ci" => {
                rows.workflows = Some(
                    self.workflows(&project, None, MAX_ROWS)
                        .map(|(list, _)| list.rows.into_iter().map(|w| w.workflow).collect())
                        .map_err(printable),
                );
                let runs = self.runs(&project, after, DEFAULT_ROWS)?;
                rows.runs = Some(shown(&mut nav, "more runs", "after", Ok(runs)));
                // CI memory in shadow: flowd's log of this project. A project with no log prints why.
                rows.memory = Some(
                    self.plan(&project)
                        .and_then(|plan| plan.predictions(&project))
                        .map_err(printable),
                );
            }
            "tickets" => {
                let list = self.tickets(&project, after, MAX_ROWS);
                rows.tickets = Some(shown(&mut nav, "more tickets", "after", list));
            }
            _ => {
                let line = self
                    .plan(&project)
                    .and_then(|plan| plan.line(&project))
                    .and_then(|line: Vec<QueueEntry>| {
                        page_of(line, after, MAX_ROWS, |e| &e.ticket)
                    });
                rows.line = Some(shown(&mut nav, "more waiting tickets", "after", line));
                rows.landed = Some(Ok(self.landings(&project)?));
                let questions = self.questions(&project, query("questions_after"));
                rows.questions = Some(shown(
                    &mut nav,
                    "more questions",
                    "questions_after",
                    questions,
                ));
                let store = self.config.build_store();
                let stats = store.and_then(|store| store.stats(project.tenant));
                rows.store = Some(stats.map_err(printable));
            }
        }
        nav.dress = self.dress(&project);
        let sheet = nav.dress.is_some();
        let html = pages::html(model, &rows, &nav).map_err(refusal)?;
        Ok((200, json!({ "html": html, "sheet": sheet })))
    }

    // ---- Agent pages: the look and the board (owner decision 22) ----

    /// The store of page documents, or the refusal of a server whose forge file has no `pages` block.
    fn pages_store(&self) -> Result<&PagesStore, Answer> {
        self.config.pages().ok_or_else(|| {
            (
                501,
                json!({ "error": "forge_pages_off", "owner": "platform",
                    "detail": "this server's forge file has no pages block, so no project's look or board can be set" }),
            )
        })
    }

    /// How a project's fixed pages are dressed. `None` while the `pages` block is off: the pages are then the ones
    /// they were. A live document that no longer passes the rules, or that cannot be read, gives the default look:
    /// a fixed page never fails because of what an agent stored.
    fn dress(&self, project: &ProjectRef) -> Option<Dress> {
        let store = self.config.pages()?;
        let live = store.live(project).ok().unwrap_or_default();
        let checked = live
            .live
            .as_deref()
            .and_then(|digest| store.version(project, digest).ok().flatten())
            .and_then(|v| views::check(&v.document).ok());
        Some(match checked {
            Some(checked) => Dress {
                look: checked.look,
                set_by: live.last().map(|m| m.by.clone()),
            },
            None => Dress::default(),
        })
    }

    /// One audit row of a `pages` command, written before the store changes. It names the agent, the project, the
    /// digest and the idempotency key, and never the text of a document or an entry.
    fn record_pages(
        &self,
        op: &str,
        by: &Command,
        project: &ProjectRef,
        mut detail: Value,
    ) -> Result<(), Answer> {
        detail["tenant_id"] = json!(project.tenant.to_string());
        detail["idempotency_key"] = json!(by.key());
        detail["recorded"] = json!("before the page store was changed");
        let row = AuditRow {
            action: format!("forge.{op}"),
            actor_id: format!("agent:{}", by.agent_id()),
            actor_kind: ActorKind::Agent,
            resource_type: "project".to_string(),
            resource_id: project.project.to_string(),
            detail: Some(detail),
        };
        self.connection()?
            .transaction::<_, PgError>(|tx| row.write(tx))
            .map_err(dave::pg)
    }

    /// Every `pages` operation of one project the caller may read. A command is an agent's (`Command::new` refuses a
    /// browser), and the edge already required `git:write` for the three that store.
    fn pages_op(
        &self,
        op: &str,
        project: &ProjectRef,
        member: &Member,
        input: &Value,
    ) -> Result<Answer, Answer> {
        let store = self.pages_store()?;
        let no = |r: ViewRefusal| (r.status, r.to_json());
        let base = format!("/projects/{}", project.project);
        let version_json = |v: &views::StoredVersion, live: &Option<String>| {
            json!({ "digest": v.digest, "created_by": v.created_by, "created_at": v.created_at,
                "live": live.as_deref() == Some(v.digest.as_str()) })
        };
        if input.get("key").is_none() {
            let (after, limit) = paging(input);
            let doc = match op {
                "pages.read" => {
                    let live = store.live(project).map_err(no)?;
                    let stored = match live.live.as_deref() {
                        Some(digest) => store.version(project, digest).map_err(no)?,
                        None => None,
                    };
                    // What a page would do with the live document now.
                    let state = match (&live.live, &stored) {
                        (None, _) => {
                            json!({ "shown": false, "why": "no document is live: the fixed pages have the default look and the board page says there is no board" })
                        }
                        (Some(_), None) => {
                            json!({ "shown": false, "why": "the live version cannot be read from the store" })
                        }
                        (Some(_), Some(v)) => match views::check(&v.document) {
                            Ok(checked) => json!({ "shown": true, "outline": checked.outline() }),
                            Err(r) => {
                                json!({ "shown": false, "why": "the live document breaks a rule of today", "refusal": r.to_json() })
                            }
                        },
                    };
                    json!({
                        "live": live.live,
                        "set_by": live.last().map(|m| json!({ "by": m.by, "at": m.at, "from": m.from })),
                        "document": stored.as_ref().map(|v| v.document.clone()),
                        "state": state,
                        "moves": live.moves.iter().take(10).map(|m| json!({ "at": m.at, "by": m.by, "from": m.from, "to": m.to })).collect::<Vec<_>>(),
                        "pages": {
                            "board": format!("{base}/{}", views::BOARD_PAGE),
                            "preview": format!("{base}/{}?version=<digest>", views::BOARD_PAGE),
                            "styled": pages::PAGES.iter().map(|p| format!("{base}/{}", p.id)).collect::<Vec<_>>(),
                            "opened_by": "a person, in the paired browser. An agent's session does not open a page.",
                        },
                        "vocabulary": views::vocabulary(),
                    })
                }
                "pages.versions" => {
                    let live = store.live(project).map_err(no)?.live;
                    let all = store.versions(project).map_err(no)?;
                    let list =
                        page_of(all, after, limit, |v| v.digest.as_str()).map_err(refusal)?;
                    json!({ "versions": list.rows.iter().map(|v| version_json(v, &live)).collect::<Vec<_>>(),
                        "live": live, "next": list.next })
                }
                "pages.version" => {
                    let digest = text(input, "digest");
                    let live = store.live(project).map_err(no)?.live;
                    let v = store
                        .version(project, digest)
                        .map_err(no)?
                        .ok_or_else(|| no(views::version_not_found(digest)))?;
                    let mut doc = version_json(&v, &live);
                    doc["document"] = v.document.clone();
                    doc["preview"] =
                        json!(format!("{base}/{}?version={}", views::BOARD_PAGE, v.digest));
                    json!({ "version": doc })
                }
                "pages.entries" => {
                    let mut all = store.entries(project).map_err(no)?;
                    if let Some(topic) = input["topic"].as_str() {
                        all.retain(|e| e.topic == topic);
                    }
                    let list = page_of(all, after, limit, |e| e.id.as_str()).map_err(refusal)?;
                    json!({ "entries": list.rows.iter().map(views::StoredEntry::to_json).collect::<Vec<_>>(),
                        "next": list.next })
                }
                _ => return Err(dave::not_found()),
            };
            return Ok((200, doc));
        }
        let by = Command::new(member, text(input, "key")).map_err(refusal)?;
        let actor = format!("agent:{}", by.agent_id());
        match op {
            // A preview: every rule runs and nothing is stored, so nothing is recorded.
            "pages.check" => {
                let checked = views::check(&input["body"]).map_err(no)?;
                Ok((
                    200,
                    json!({ "ok": true, "stored": false, "digest": checked.digest,
                    "bytes": checked.canonical.len(), "would_draw": checked.outline() }),
                ))
            }
            "pages.put" => {
                let checked = views::check(&input["body"]).map_err(no)?;
                self.record_pages(op, &by, project, json!({ "digest": checked.digest }))?;
                let (stored, created) = store.put(project, &checked, &actor).map_err(no)?;
                Ok((
                    if created { 201 } else { 200 },
                    json!({
                        "digest": stored.digest, "created": created, "live": false,
                        "created_by": stored.created_by, "created_at": stored.created_at,
                        "would_draw": checked.outline(),
                        "preview": format!("{base}/{}?version={}", views::BOARD_PAGE, stored.digest),
                    }),
                ))
            }
            "pages.publish" => {
                // Both fields are named, so that a body that forgot one never takes the board down.
                for field in ["digest", "expect_live"] {
                    if input["body"].get(field).is_none() {
                        return Err((
                            422,
                            json!({ "error": "forge_view_invalid", "detail": {
                            "rule": "field_required", "path": format!("/{field}"), "got": "none",
                            "allowed": "sha256: and 64 hex digits, or null" } }),
                        ));
                    }
                }
                let PublishBody {
                    digest,
                    expect_live,
                } = body(input)?;
                // A digest this project does not store is refused before anything is recorded.
                if let Some(digest) = digest.as_deref() {
                    if store.version(project, digest).map_err(no)?.is_none() {
                        return Err(no(views::version_not_found(digest)));
                    }
                }
                // A publish that would move nothing, or that names the wrong live digest, is answered from what
                // is live now, and leaves no audit row: the row says a pointer was about to move. The store checks
                // the same two things again under its lock.
                let now = store.live(project).map_err(no)?.live;
                if now == digest {
                    return Ok((
                        200,
                        json!({
                            "live": now, "previous": now, "changed": false,
                            "board": format!("{base}/{}", views::BOARD_PAGE),
                        }),
                    ));
                }
                if now != expect_live {
                    return Err((
                        409,
                        json!({ "error": "forge_view_live_moved",
                        "detail": { "live": now, "expect_live": expect_live } }),
                    ));
                }
                self.record_pages(
                    op,
                    &by,
                    project,
                    json!({ "digest": digest, "expect_live": expect_live }),
                )?;
                let done = store
                    .publish(project, digest.as_deref(), expect_live.as_deref(), &actor)
                    .map_err(no)?;
                Ok((
                    200,
                    json!({
                        "live": done.live, "previous": done.previous, "changed": done.changed,
                        "board": format!("{base}/{}", views::BOARD_PAGE),
                        "rollback": "pages.publish with digest set to previous and expect_live set to live",
                    }),
                ))
            }
            "pages.post_entry" => {
                let fields = views::check_entry(&input["body"]).map_err(no)?;
                self.record_pages(op, &by, project, json!({ "topic": fields.0 }))?;
                let (entry, repeat) = store
                    .post_entry(project, fields, &actor, by.key())
                    .map_err(no)?;
                Ok((
                    if repeat { 200 } else { 201 },
                    json!({ "entry": entry.to_json(), "repeat": repeat,
                    "shown": "at the next load of a live board that binds the topic" }),
                ))
            }
            _ => Err(dave::not_found()),
        }
    }

    /// `/projects/<id>/board`: the live board, or with `version` a stored one that is not live. The rows of a table
    /// are the reads the fixed pages make, for the same reader.
    fn board_page(&self, who: &Who, input: &Value) -> Result<Answer, Answer> {
        let store = self.config.pages().ok_or_else(dave::not_found)?;
        let (project, _) = self.project(who, text(input, "project"))?;
        let dress = self.dress(&project).unwrap_or_default();
        let done = |view: &BoardView<'_>| {
            let html = views::board_html(project.project, &dress, view);
            Ok((200, json!({ "html": html, "sheet": true })))
        };
        let not_shown = |r: ViewRefusal| BoardView::NotShown(r.line());
        let live = match store.live(&project) {
            Ok(live) => live.live,
            Err(r) => return done(&not_shown(r)),
        };
        let asked = input["query"]["version"].as_str().filter(|v| !v.is_empty());
        let Some(digest) = asked.map(str::to_string).or(live.clone()) else {
            return done(&BoardView::None);
        };
        let stored = match store.version(&project, &digest) {
            Ok(Some(stored)) => stored,
            // A version the reader asked for and this project does not store is no page.
            Ok(None) if asked.is_some() => return Err(dave::not_found()),
            Ok(None) => {
                return done(&BoardView::NotShown(
                    "the live version cannot be read".into(),
                ))
            }
            Err(r) => return done(&not_shown(r)),
        };
        let checked = match views::check(&stored.document) {
            Ok(checked) => checked,
            Err(r) => return done(&not_shown(r)),
        };
        let Some(board) = checked.board.as_ref() else {
            return done(&BoardView::None);
        };
        let mut rows = PageRows::default();
        for entity in board.bound_entities() {
            match entity.as_ref() {
                "Branch" => {
                    // The project's first repository, as the CODE page opens.
                    let listed = match self.repositories(&project)?.into_iter().next() {
                        Some(name) => self
                            .code
                            .branches(
                                &RepoRef {
                                    tenant: project.tenant,
                                    name,
                                },
                                None,
                                DEFAULT_ROWS,
                            )
                            .map(|l| l.rows)
                            .map_err(printable),
                        None => Ok(Vec::new()),
                    };
                    rows.branches = Some(listed);
                }
                "Workflow" => {
                    rows.workflows = Some(
                        self.workflows(&project, None, DEFAULT_ROWS)
                            .map(|(list, _)| list.rows.into_iter().map(|w| w.workflow).collect())
                            .map_err(printable),
                    );
                }
                "Run" => rows.runs = Some(Ok(self.runs(&project, None, DEFAULT_ROWS)?.rows)),
                "Ticket" => {
                    rows.tickets = Some(
                        self.tickets(&project, None, DEFAULT_ROWS)
                            .map(|l| l.rows)
                            .map_err(printable),
                    );
                }
                "QueueEntry" => {
                    rows.line = Some(
                        self.plan(&project)
                            .and_then(|plan| plan.line(&project))
                            .map_err(printable),
                    );
                }
                "Landing" => rows.landed = Some(Ok(self.landings(&project)?)),
                "Question" => {
                    rows.questions = Some(
                        self.questions(&project, None)
                            .map(|l| l.rows)
                            .map_err(printable),
                    );
                }
                "CacheStats" => {
                    let stats = self
                        .config
                        .build_store()
                        .and_then(|s| s.stats(project.tenant));
                    rows.store = Some(stats.map_err(printable));
                }
                _ => {}
            }
        }
        let entries = store.entries(&project).map_err(|r| r.line());
        done(&BoardView::Board {
            checked: &checked,
            stored: &stored,
            preview: live.as_deref() != Some(digest.as_str()),
            entries,
            rows: &rows,
        })
    }
}

/// The body of `pages.publish`. Both fields must be named, and each may be null.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishBody {
    digest: Option<String>,
    expect_live: Option<String>,
}

/// The stored half of a green run (`StoredGreen`).
/// What one run asked of Sharp's trace, and what its stored trace says (`Forge::selection_of`).
struct RunSelection {
    /// The trunk commit admission pinned.
    base_oid: String,
    /// `selected`, `everything`, `not_reported`, or `missing` when no trace is stored.
    mode: String,
    trace_digest: String,
}

struct GreenRow {
    commit_oid: String,
    manifest: String,
    policy_version: String,
    receipt_digest: String,
    receipt: Value,
}

impl GreenRow {
    fn stored(&self, run: RunRef) -> StoredGreen<'_> {
        StoredGreen {
            run,
            commit_oid: &self.commit_oid,
            manifest: &self.manifest,
            policy_version: &self.policy_version,
            receipt_digest: &self.receipt_digest,
            receipt: &self.receipt,
        }
    }
}

fn no_green(why: &str) -> Answer {
    refusal(ForgeError::failed("forge_no_protected_green", why))
}

/// The receipt keys the operator trusts now. A host with none proves nothing.
fn receipt_keys() -> Result<crate::ci_runs::TrustedKeys, Answer> {
    let keys = crate::ci_runs::TrustedKeys::from_env()
        .map_err(|_| no_green("the trusted receipt keys cannot be read"))?;
    if keys.is_empty() {
        return Err(no_green("this host trusts no receipt key"));
    }
    Ok(keys)
}

fn fields_ok(errors: Vec<String>) -> Result<(), Answer> {
    if errors.is_empty() {
        return Ok(());
    }
    Err(refusal(ForgeError::failed(
        "forge_ticket_fields_invalid",
        errors.join("; "),
    )))
}

/// The tenant of a project a worker's own thread serves, and the repository its configuration names when that is still the
/// project's. A request finds its project through its caller instead (`Forge::project`).
pub(crate) fn configured_project(
    c: &mut melt_pg::Connection,
    forge: &ForgeConfig,
    id: Uuid,
) -> Result<(ProjectRef, RepoRef), String> {
    let found = c
        .query(
            "select tenant_id::text from projects where project_id = $1::uuid",
            &[Some(&id.to_string())],
        )
        .map_err(|e| e.to_string())?;
    let tenant = found
        .rows
        .first()
        .and_then(|row| Uuid::parse_str(row[0].as_deref()?).ok())
        .ok_or("no such project")?;
    let project = ProjectRef {
        tenant,
        project: id,
    };
    let name = forge.repository(&project).map_err(|e| e.to_string())?;
    let held = c
        .query(
            "select 1 from repos where project_id = $1::uuid and tenant_id = $2::uuid and name = $3",
            &[Some(&id.to_string()), Some(&tenant.to_string()), Some(&name)],
        )
        .map_err(|e| e.to_string())?;
    if held.rows.is_empty() {
        return Err(format!("{name} is not a repository of the project"));
    }
    let repo = RepoRef {
        tenant,
        name: name.to_string(),
    };
    Ok((project, repo))
}

/// Whether a browser's catalog lists the forge reads: its tenant has a project, which a paired browser reads
/// (deduced from owner decision 10), or the operator's list names it for one of the tenant's projects. The caller has
/// just checked the pairing (`api_catalog::browser_tenant`).
pub(crate) fn catalog_shows_reads(
    c: &mut melt_pg::Connection,
    forge: &ForgeConfig,
    tenant: &str,
    address: &str,
) -> Result<bool, Answer> {
    let any = c
        .query(
            "select 1 from projects where tenant_id = $1::uuid limit 1",
            &[Some(tenant)],
        )
        .map_err(dave::pg)?;
    if !any.rows.is_empty() {
        return Ok(true);
    }
    for project in forge.projects_read_by(address) {
        let found = c
            .query(
                "select 1 from projects where project_id = $1::uuid and tenant_id = $2::uuid",
                &[Some(&project.to_string()), Some(tenant)],
            )
            .map_err(dave::pg)?;
        if !found.rows.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}
