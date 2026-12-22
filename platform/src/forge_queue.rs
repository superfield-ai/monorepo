//! The worker's side of the serial merge queue: it composes the candidate of the ticket at the head of the line and files
//! the one CI run whose green lands it (`docs/prototypes/forge-prototype-plan.md` §4.3, §4.5 and §4.9 step 6).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use superfield_platform::forge::config::ForgeConfig;
use superfield_platform::forge::members::{queue_run_key, require_queue_run_billing};
use superfield_platform::forge::queue::{filing_for, MergeQueue, QueuedCandidate};
use superfield_platform::forge::ForgeError;
use uuid::Uuid;

use crate::forge_worker::configured_project;
use crate::requests::{admit, Admitter, Kind, QueueRun, Submission};

/// The time between two looks at the lines. A look at a line that did not move costs two calls to the plan service.
const EVERY: Duration = Duration::from_secs(30);
/// The most tickets one look takes past, when each one leaves the line with a question or a moved branch.
const MAX_PASSED: usize = 20;
/// The `operation` of a queue's run. An agent's run names its own.
const OPERATION: &str = "queue-candidate";

// Plan: platform-forge-serial-queue and platform-forge-queue-actor-and-billing (forge plan §4.3 "What starts a run",
//       §4.5 "Order of work", §4.9 steps 6 and 7)
// Intent: a ticket in the line is tested with no agent asking. A ticket with a conflict nobody can settle leaves the line,
//         and the tickets behind it continue.
// Approach: one thread in the worker. ctl owns the line and composes. The run is an ordinary service request under the
//           entering agent, so quota, price, balance and receipt rules are the ones every request has, and its audit row
//           names `system:forge-queue`. One candidate and one workflow have one idempotency key, so a repeated look files
//           and bills nothing twice. Only the head of the line is tested: the queue is serial first.
// Status: implemented, compile only, untested. Off until a project's configuration has `runs_queue`. It lands nothing:
//         an agent asks for that with `queue.land`. A red head waits until its agent leaves the line or pushes again.
/// Look at every configured line now and after each interval, for as long as the worker lives. It does nothing when no
/// project has `runs_queue`.
pub fn spawn(pool: melt_pg::Pool, forge: Arc<ForgeConfig>, admitter: Admitter) {
    if forge.queue_projects().next().is_none() {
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
        let Some(head) = line.first() else {
            return Ok(());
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
            origin: String::new(),
            caller_scopes: Vec::new(),
            tenant_override: None,
        };
        submission.check()?;
        return match admit(admitter, pool, submission, Some(&run)) {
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
