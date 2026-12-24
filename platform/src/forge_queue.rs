//! The worker's side of the serial merge queue: it composes the candidate of the ticket at the head of the line and files
//! the one CI run whose green lands it (`docs/prototypes/forge-prototype-plan.md` §4.3, §4.5 and §4.9 step 6).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use superfield_platform::forge::config::ForgeConfig;
use superfield_platform::forge::members::{queue_run_key, require_queue_run_billing};
use superfield_platform::forge::queue::{filing_for, MergeQueue, QueuedCandidate};
use superfield_platform::forge::{ForgeError, ProjectRef};
use uuid::Uuid;

use crate::forge_worker::configured_project;
use crate::requests::{admit, Admitter, Kind, QueueRun, Submission};

/// The time between two looks at the lines. A look at a line that did not move costs two calls to the plan service.
const EVERY: Duration = Duration::from_secs(30);
/// The most tickets one look takes past, when each one leaves the line with a question or a moved branch.
const MAX_PASSED: usize = 20;
/// The `operation` of a queue's run. An agent's run names its own.
const OPERATION: &str = "queue-candidate";
/// The artifact in which ctl's flowd adapter leaves flowd's own state of an attempt.
const ATTEMPT: &str = "attempt.json";

// Plan: platform-forge-serial-queue and platform-forge-queue-actor-and-billing (forge plan §4.3 "What starts a run",
//       §4.5 "Order of work", §4.9 steps 6 and 7)
// Intent: a ticket in the line is tested with no agent asking. A ticket with a conflict nobody can settle leaves the line,
//         and the tickets behind it continue. One that depends on it waits in its place, and the ones behind that continue.
// Approach: one thread in the worker. ctl owns the line and composes. The run is an ordinary service request under the
//           entering agent, so quota, price, balance and receipt rules are the ones every request has, and its audit row
//           names `system:forge-queue`. One candidate and one workflow have one idempotency key, so a repeated look files
//           and bills nothing twice. Only the head of the line is tested: the queue is serial first.
//           A head whose run failed leaves the line when the project has `parks_failed_runs`: Platform only says which run
//           it means, and ctl asks flowd whether a check failed. A run that never judged the commit parks nobody.
// Status: implemented, compile only, untested. Off until a project's configuration has `runs_queue`. It lands nothing:
//         an agent asks for that with `queue.land`. Without `parks_failed_runs` a red head waits until its agent leaves
//         the line or pushes again. The head's candidate holds one ticket, so its failure never needs a split. No split
//         is started for a longer candidate: `forgectl queue-split` does that by hand.
/// Look at every configured line now and after each interval, for as long as the worker lives. It does nothing when no
/// project has `runs_queue`.
pub fn spawn(pool: melt_pg::Pool, forge: Arc<ForgeConfig>, admitter: Admitter) {
    if !forge.may_run_queues() {
        return;
    }
    std::thread::spawn(move || {
        // A line that waits for the same reason says it once.
        let mut said: BTreeMap<Uuid, String> = BTreeMap::new();
        loop {
            for project in forge.queue_projects() {
                match step(&pool, &forge, &admitter, project) {
                    Ok(()) => {
                        said.remove(&project);
                    }
                    Err(why) => {
                        if said.get(&project) != Some(&why) {
                            eprintln!("forge: queue of project {project}: {why}");
                            said.insert(project, why);
                        }
                    }
                }
            }
            std::thread::sleep(EVERY);
        }
    });
}

/// Bring one line to the point where the candidate at its head has its run.
fn step(
    pool: &melt_pg::Pool,
    forge: &ForgeConfig,
    admitter: &Admitter,
    id: Uuid,
) -> Result<(), String> {
    let said = |e: ForgeError| e.to_string();
    let (project, repo) = {
        let mut c = pool
            .get(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        configured_project(&mut c, forge, id)?
    };
    let plan = forge.plan(&project).map_err(said)?;
    let workflow = forge.landing_workflow(&project).map_err(said)?;
    for _ in 0..MAX_PASSED {
        let line = plan.line(&project).map_err(said)?;
        // A ticket whose dependency left the line has no candidate, and ctl leaves it out of the ones behind it.
        let Some(head) = line.iter().find(|e| e.waits_for.is_none()) else {
            return match line.first() {
                None => Ok(()),
                Some(first) => Err(format!(
                    "no ticket has a candidate: {} waits for {}",
                    first.ticket,
                    first.waits_for.as_deref().unwrap_or("nothing")
                )),
            };
        };
        // Who pays is known before anything is composed.
        let filing = filing_for(project.tenant, head).map_err(said)?;
        require_queue_run_billing(&filing).map_err(said)?;
        let composed = plan.compose(&project, &head.ticket).map_err(said)?;
        let Some(candidate) = composed.candidate else {
            if composed.parked.is_empty() && composed.moved.is_empty() {
                return Err(format!("{} has no candidate", head.ticket));
            }
            // The head left the line with a question, or because its branch moved. The next ticket is the head now.
            continue;
        };
        if candidate.landed {
            return Ok(());
        }
        require_head_alone(&candidate, &head.ticket)?;
        let run = QueueRun {
            filing: &filing,
            ticket: &head.ticket,
        };
        let submission = Submission {
            agent: filing.entered_by.to_string(),
            kind: Kind::Ci,
            idempotency_key: queue_run_key(&candidate.candidate_oid, workflow.as_str())
                .map_err(said)?,
            repository: repo.name.clone(),
            commit_sha: candidate.candidate_oid.clone(),
            param: OPERATION.to_string(),
            workflow_digest: None,
            workflow_version: Some(workflow.as_str().to_string()),
            force_full_run: false,
            origin: String::new(),
            caller_scopes: Vec::new(),
            tenant_override: None,
        };
        submission.check()?;
        return match admit(admitter, pool, submission, Some(&run)) {
            Ok((_, doc)) if doc["status"] == "failed" && forge.parks_failed_runs(&project) => {
                let request = doc["request_id"].as_str().unwrap_or("");
                let attempt =
                    failed_attempt(pool, admitter, &project, &candidate.candidate_oid, request)
                        .map_err(|why| format!("{} keeps its place: {why}", head.ticket))?;
                plan.park_failed_run(
                    &project,
                    &head.ticket,
                    &candidate.candidate_oid,
                    Some(&attempt),
                )
                .map_err(said)?;
                // The next ticket is the head now.
                continue;
            }
            Ok(_) => Ok(()),
            // A 402 body holds the tenant's payment link, so only the refusal's name is logged. A candidate that is not on
            // the remote is `commit_not_on_superfield_remote`: `forgectl-hosted-plan --remote` publishes it.
            Err((status, doc)) => Err(format!(
                "the run of {} was not filed: {status} {}",
                head.ticket,
                doc["error"].as_str().unwrap_or("with no reason")
            )),
        };
    }
    Ok(())
}

/// flowd's attempt of the failed request `request`, from the `attempt.json` its report left. An error, with the reason,
/// while another run may still land the candidate: one of the same commit and the same pinned manifest that is waiting,
/// running, or green by a receipt that is still fresh. A run of another workflow lands nothing, nor does a reused result, a
/// stale receipt, or a run that was cancelled or whose end nobody knows. An error too when the report left no attempt,
/// because then nobody can ask flowd what happened.
fn failed_attempt(
    pool: &melt_pg::Pool,
    admitter: &Admitter,
    project: &ProjectRef,
    commit: &str,
    request: &str,
) -> Result<String, String> {
    let tenant = project.tenant.to_string();
    let id = project.project.to_string();
    let mut c = pool
        .get(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    let oldest = crate::ci_runs::now_secs()
        .saturating_sub(superfield_platform::ci_receipt::FRESHNESS_SECS)
        .to_string();
    let other = c
        .query(
            "select o.request_id::text, o.status from service_requests o
             join service_requests f on f.request_id = $4::uuid and f.tenant_id = o.tenant_id
                 and f.params->>'workflow_digest' = o.params->>'workflow_digest'
             where o.tenant_id = $1::uuid and o.project_id = $2::uuid and o.kind = 'ci' and o.commit_sha = $3
               and o.request_id <> f.request_id
               and (o.status in ('queued', 'running')
                   or o.status = 'succeeded' and exists (select 1 from ci_receipts c
                       where c.request_id = o.request_id and c.tenant_id = o.tenant_id
                         and c.reused_execution_id is null and c.receipt_created_at >= $5::bigint))
             order by o.created_at desc limit 1",
            &[
                Some(&tenant),
                Some(&id),
                Some(commit),
                Some(request),
                Some(&oldest),
            ],
        )
        .map_err(|e| e.to_string())?;
    if let Some(row) = other.rows.first() {
        let text = |i: usize| row[i].as_deref().unwrap_or("unknown");
        return Err(format!(
            "run {} of the same candidate and workflow is {}, so it may still land",
            text(0),
            text(1)
        ));
    }
    let kept = c
        .query(
            "select sha256, incarnation from service_request_artifacts
             where request_id = $1::uuid and name = $2 and deleted_at is null",
            &[Some(request), Some(ATTEMPT)],
        )
        .map_err(|e| e.to_string())?;
    drop(c);
    let none = || format!("the failed run {request} left no attempt of flowd's to ask about");
    let row = kept.rows.first().ok_or_else(none)?;
    let (Some(sha256), Some(incarnation)) = (&row[0], &row[1]) else {
        return Err(none());
    };
    let path = admitter
        .root
        .join("artifacts")
        .join(&tenant)
        .join(request)
        .join(incarnation)
        .join(ATTEMPT);
    let bytes = std::fs::read(&path).map_err(|_| none())?;
    if hex::encode(Sha256::digest(&bytes)) != sha256.to_ascii_lowercase() {
        return Err(none());
    }
    let state: Value = serde_json::from_slice(&bytes).map_err(|_| none())?;
    let attempt = state["execution_id"].as_str().ok_or_else(none)?;
    Ok(attempt.to_string())
}

/// The candidate of the head holds the head's ticket and no other, so its one run names one agent.
fn require_head_alone(candidate: &QueuedCandidate, ticket: &str) -> Result<(), String> {
    if candidate.tickets.len() == 1 && candidate.tickets[0] == ticket {
        Ok(())
    } else {
        Err(format!(
            "the candidate of {ticket} at the head of the line holds other tickets"
        ))
    }
}
