//! Platform's side of the hosted plan contract: an HTTP client for the adapter program ctl owns (forge plan
//! §4.4, "Choice, from canon").
//!
//! It is shaped after `executor.rs`, the client of the flowd adapter. ctl's side is
//! `forge_core::hosted_plan` (the shapes) and `forge_ci::hosted_plan_adapter` (the route). Platform links no ctl
//! crate, so the wire names are written again here.
//!
//! **The contract.** `POST <base>/plan/calls` with a request that carries a `call_id`.
//! - `200` carries the reply. It must name the same schema and the same `call_id`, or the outcome is unknown.
//! - `501` names what ctl has not built.
//! - Any other `4xx` is a definite refusal that changed nothing. Its body has `retryable`: `409 lost_write` says
//!   another writer saved first, and the same call sent again may succeed. `409 stale_revision` wants a new read.
//! - `admit-candidate` lands a commit only on a pass that ctl reads from flowd itself. Nothing this client sends can stand
//!   in for it. With `one_run` the call also names flowd's attempt, so ctl knows which one to read. A program without
//!   `--landing-workflow` ignores the name and asks flowd's run ledger.
//! - `confirm-landing` says that ctl landed a candidate before. `park-failed-run` takes a ticket out of the line when
//!   flowd tells ctl that its run failed. A program too old for either answers `400`, which changed nothing.
//! - `register-workflow`, `list-workflows`, `resolve-workflow` and `read-reuse-predictions` are answered by the flowd
//!   behind ctl's program. A program that names no flowd answers `501`.
//! - `401` means the program wants a credential and did not get its own. The operator named the wrong file, or none.
//! - A `5xx`, a lost reply or a reply about another call leaves a write's outcome unknown. The caller repeats the
//!   same command with the same key. This client never retries.

use std::collections::BTreeMap;
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::ci::{ManifestDigest, ProtectedGreen};
use super::ci_memory::Predictions;
use super::members::Command;
use super::queue::{
    Composed, FailedRun, Landed, MergeQueue, Question, QueueEntry, QueuePolicy, QueuedCandidate,
};
use super::tickets::{
    Criterion, CriterionAt, OpenTicket, PlanStore, Ticket, TicketAt, TicketDetail, TicketState,
    Withdrawal,
};
use super::workflows::{
    HeldWorkflow, RegisteredWorkflow, ResolvedWorkflow, WorkflowDigest, WorkflowList,
    WorkflowRegistry,
};
use super::{Component, ForgeError, ProjectRef, Unsupported};

/// The contract's name. A copy of `forge_core::hosted_plan::HOSTED_PLAN_SCHEMA`.
pub const HOSTED_PLAN_SCHEMA: &str = "forgectl.hosted-plan.v0";
/// The largest reply this client reads.
const MAX_REPLY: u64 = 4 * 1024 * 1024;

// Plan: platform-forge-tickets, platform-forge-serial-queue, platform-forge-questions, platform-forge-workflow-registry
//       (forge plan §4.2, §4.4, §4.5); the other side is ctl-hosted-plan-adapter and
//       flowd-workflow-registration-by-call
// Intent: Platform reads and writes a project's plan and its queue, which forgectl owns.
// Approach: one client implements `PlanStore`, `MergeQueue` and `WorkflowRegistry`. The base URL must be an http loopback
//           address, because a call goes over plain HTTP. With `plan_credential_file` each call shows the secret in
//           that file, and `forgectl-hosted-plan --credential-file` admits nothing else. A write's `call_id` is the agent and the command's
//           own idempotency key, so a repeat is the same call.
// Status: implemented, compile only, untested. `config.rs` builds one per project from `PLATFORM_FORGE_CONFIG`, and
//         `src/forge_worker.rs` calls it. ctl's program `forgectl-hosted-plan` answers it
//         (`ctl/crates/hosted-plan`). Platform starts no such program: it needs a checkout with a plan store, which
//         only the operator can name.
/// The client. It holds no policy.
#[derive(Debug)]
pub struct HostedPlanClient {
    base: String,
    /// Holds the secret the adapter wants. `None` sends none.
    credential: Option<PathBuf>,
    /// Whether a call about a run names flowd's attempt. Off, a program too old to know that field still answers.
    names_attempts: bool,
    agent: ureq::Agent,
}

#[derive(Deserialize)]
struct WireTicket {
    id: String,
    branch: String,
    title: String,
    state: String,
    revision: String,
    #[serde(default)]
    withdrawal: Option<Withdrawal>,
}

/// The part of a `read-ticket` reply that lists the criteria.
#[derive(Deserialize)]
struct WireCriteria {
    criteria: Vec<Criterion>,
}

/// The part of a `read-ticket` reply that holds the ticket's text.
#[derive(Deserialize)]
struct WireDetail {
    fields: BTreeMap<String, String>,
    criteria: Vec<Criterion>,
}

/// `forge_flowd_protocol::GateFlowPin`.
#[derive(Deserialize)]
struct WireFlow {
    name: String,
    path: String,
    digest: String,
}

/// `forge_flowd_protocol::forge_host::RegisteredWorkflow`. Its `registered_by` is flowd's session, which is ctl's
/// program and no member, so it is not read.
#[derive(Deserialize)]
struct WireWorkflow {
    flow: WireFlow,
    registered_at: u64,
    created: bool,
    step_ids: Vec<String>,
}

impl WireWorkflow {
    fn held(self, project: &ProjectRef) -> Result<HeldWorkflow, ForgeError> {
        let digest = WorkflowDigest::parse(&self.flow.digest)
            .ok_or_else(|| unreadable("a workflow's digest is not a version's name"))?;
        Ok(HeldWorkflow {
            workflow: RegisteredWorkflow {
                project: *project,
                digest,
                name: self.flow.name,
                path: self.flow.path,
            },
            step_ids: self.step_ids,
            registered_at: self.registered_at,
            created: self.created,
        })
    }
}

/// `forge_flowd_protocol::forge_host::ResolvedWorkflow`.
#[derive(Deserialize)]
struct WireResolved {
    manifest_digest: String,
    required_step_ids: Vec<String>,
    policy_version: String,
}

#[derive(Deserialize)]
struct WirePolicy {
    policy: String,
    #[serde(default)]
    split_budget: Option<u32>,
}

impl WirePolicy {
    fn policy(self) -> Result<QueuePolicy, ForgeError> {
        match self.policy.as_str() {
            "serial" => Ok(QueuePolicy::Serial {
                split_budget: self.split_budget,
            }),
            other => Err(unreadable(format!("unknown queue policy {other:?}"))),
        }
    }
}

#[derive(Deserialize)]
struct WireQueueEntry {
    ticket: String,
    branch: String,
    branch_sha: String,
    entered_by: Option<String>,
    /// Absent from a `forgectl-hosted-plan` that does not say it.
    waits_for: Option<String>,
}

impl WireTicket {
    fn ticket(self) -> Result<Ticket, ForgeError> {
        let state = TicketState::parse(&self.state)
            .ok_or_else(|| unreadable(format!("unknown state {:?}", self.state)))?;
        Ok(Ticket {
            id: self.id,
            branch: self.branch,
            title: self.title,
            state,
            revision: self.revision,
            withdrawal: self.withdrawal,
        })
    }
}

fn unreadable(detail: impl std::fmt::Display) -> ForgeError {
    ForgeError::failed("forge_plan_reply_unreadable", detail)
}

impl HostedPlanClient {
    /// A client of the adapter at `base`, such as `http://127.0.0.1:7071`. Any other shape is refused. `credential` names
    /// the file with the adapter's secret, which has to hold one now.
    pub fn new(
        base: &str,
        timeout: Duration,
        credential: Option<PathBuf>,
    ) -> Result<HostedPlanClient, ForgeError> {
        let addr = base
            .strip_prefix("http://")
            .and_then(|rest| rest.parse::<SocketAddr>().ok())
            .filter(|addr| addr.ip().is_loopback());
        if addr.is_none() {
            return Err(ForgeError::failed(
                "forge_plan_adapter_not_loopback",
                "the adapter's address must be http:// and a loopback address with a port",
            ));
        }
        let client = HostedPlanClient {
            base: base.to_string(),
            credential,
            names_attempts: false,
            agent: ureq::AgentBuilder::new()
                .timeout(timeout)
                .redirects(0)
                .build(),
        };
        client.authorization()?;
        Ok(client)
    }

    /// Name flowd's attempt in each call about a run, so that one run serves ctl's check and Platform's.
    pub fn naming_attempts(mut self, on: bool) -> HostedPlanClient {
        self.names_attempts = on;
        self
    }

    /// `call` about a run, with flowd's attempt in it when this client names attempts.
    fn about_run(&self, mut call: Value, execution_id: Option<&str>) -> Value {
        if let Some(id) = execution_id.filter(|_| self.names_attempts) {
            call["execution_id"] = id.into();
        }
        call
    }

    /// The header that shows the adapter's secret. The file is read again for each call, so a new secret needs no restart.
    fn authorization(&self) -> Result<Option<String>, ForgeError> {
        let Some(file) = &self.credential else {
            return Ok(None);
        };
        let unusable = |why: String| {
            ForgeError::failed(
                "forge_plan_credential_unreadable",
                format!("{}: {why}", file.display()),
            )
        };
        let text = std::fs::read_to_string(file).map_err(|e| unusable(e.to_string()))?;
        let secret = text.trim();
        if secret.is_empty() || !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(unusable("it holds no one-word secret".to_string()));
        }
        Ok(Some(format!("Bearer {secret}")))
    }

    /// One call. `write` says what a lost answer means.
    fn call(
        &self,
        call_id: &str,
        project: &ProjectRef,
        write: bool,
        call: Value,
    ) -> Result<Value, ForgeError> {
        let lost = |detail: String| {
            let code = if write {
                "forge_plan_outcome_unknown"
            } else {
                "forge_plan_unreachable"
            };
            ForgeError::failed(code, detail)
        };
        let body = json!({
            "schema": HOSTED_PLAN_SCHEMA,
            "call_id": call_id,
            "project": project.project.to_string(),
            "call": call,
        });
        let mut post = self
            .agent
            .post(&format!("{}/plan/calls", self.base))
            .set("Content-Type", "application/json");
        if let Some(value) = self.authorization()? {
            post = post.set("Authorization", &value);
        }
        let sent = post.send_string(&body.to_string());
        let (status, response) = match sent {
            Ok(r) => (r.status(), r),
            Err(ureq::Error::Status(status, r)) => (status, r),
            Err(e) => return Err(lost(e.to_string())),
        };
        let mut bytes = Vec::new();
        if let Err(e) = response
            .into_reader()
            .take(MAX_REPLY)
            .read_to_end(&mut bytes)
        {
            return Err(lost(e.to_string()));
        }
        let doc: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let text = |key: &str| doc[key].as_str().unwrap_or("").to_string();
        match status {
            200 if doc["schema"] == HOSTED_PLAN_SCHEMA && doc["call_id"] == call_id => {
                Ok(doc["reply"].clone())
            }
            501 => Err(Unsupported::new(
                "forge_plan_call_unsupported",
                Component::Ctl,
                "ctl-hosted-plan-adapter",
            )
            .because(format!("{}: {}", text("error"), text("detail")))
            .into()),
            // This service's own mistake, and no answer to the agent that asked.
            401 => Err(ForgeError::failed(
                "forge_plan_credential_refused",
                text("detail"),
            )),
            // The configuration sends this project to a program that serves another one.
            404 if doc["error"] == "unknown_project" => Err(ForgeError::failed(
                "forge_plan_service_serves_another_project",
                text("detail"),
            )),
            // Only a body with a stable name is the adapter's own refusal.
            400..=499 if doc["error"].is_string() => Err(ForgeError::Refused {
                status,
                code: text("error"),
                detail: text("detail"),
                retryable: doc["retryable"] == true,
            }),
            400..=499 => Err(ForgeError::failed(
                "forge_plan_call_refused",
                format!("the adapter answered {status} with no reason"),
            )),
            _ => Err(lost(format!("the adapter answered {status}"))),
        }
    }

    fn read_call(&self, project: &ProjectRef, call: Value) -> Result<Value, ForgeError> {
        self.call(&format!("read-{}", Uuid::new_v4()), project, false, call)
    }

    fn write_call(
        &self,
        by: &Command,
        project: &ProjectRef,
        call: Value,
    ) -> Result<Value, ForgeError> {
        if by.tenant() != project.tenant {
            return Err(ForgeError::failed(
                "forge_unknown_project",
                "the project belongs to no tenant of this agent",
            ));
        }
        // Two agents may choose the same key, so the agent's id is part of the call's id.
        self.call(
            &format!("{}-{}", by.agent_id(), by.key()),
            project,
            true,
            call,
        )
    }
}

/// The ticket of a `ticket` reply.
fn ticket_in(reply: &Value) -> Result<Ticket, ForgeError> {
    part::<WireTicket>(reply, "ticket", "ticket")?.ticket()
}

/// The field `name` of a reply of kind `kind`.
fn part<T: DeserializeOwned>(reply: &Value, kind: &str, name: &str) -> Result<T, ForgeError> {
    if reply["reply"] != kind {
        return Err(unreadable(format!("the reply is not a {kind} reply")));
    }
    serde_json::from_value(reply[name].clone()).map_err(unreadable)
}

fn landed(reply: &Value) -> Result<Landed, ForgeError> {
    Ok(Landed {
        trunk_oid: part(reply, "landed", "trunk_oid")?,
        tickets: part(reply, "landed", "tickets")?,
    })
}

fn done(reply: &Value) -> Result<(), ForgeError> {
    if reply["reply"] == "done" {
        Ok(())
    } else {
        Err(unreadable("the reply is not a done reply"))
    }
}

impl HostedPlanClient {
    /// What flowd predicted in shadow about this project's runs. It is a log and never evidence.
    pub fn predictions(&self, project: &ProjectRef) -> Result<Predictions, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "read-reuse-predictions" }))?;
        let found: Predictions = part(&reply, "reuse-predictions", "predictions")?;
        found.require_log_of(project)?;
        Ok(found)
    }
}

impl WorkflowRegistry for HostedPlanClient {
    fn register(
        &self,
        by: &Command,
        workflow: &RegisteredWorkflow,
        flow_file: &str,
    ) -> Result<HeldWorkflow, ForgeError> {
        if WorkflowDigest::of(flow_file.as_bytes()) != workflow.digest {
            return Err(ForgeError::failed(
                "forge_invalid_workflow",
                "the digest does not name this file",
            ));
        }
        let project = &workflow.project;
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "register-workflow",
                "flow": {
                    "name": workflow.name,
                    "path": workflow.path,
                    "digest": workflow.digest.as_str(),
                },
                "file": flow_file,
                "member": by.agent_id().to_string(),
            }),
        )?;
        let held = part::<WireWorkflow>(&reply, "workflow", "workflow")?.held(project)?;
        if held.workflow.digest != workflow.digest {
            return Err(unreadable("the reply is about another workflow"));
        }
        Ok(held)
    }

    fn list(&self, project: &ProjectRef) -> Result<WorkflowList, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "list-workflows" }))?;
        Ok(WorkflowList {
            workflows: part::<Vec<WireWorkflow>>(&reply, "workflows", "workflows")?
                .into_iter()
                .map(|w| w.held(project))
                .collect::<Result<_, _>>()?,
            more: part(&reply, "workflows", "more")?,
        })
    }

    fn read(
        &self,
        project: &ProjectRef,
        digest: &WorkflowDigest,
    ) -> Result<HeldWorkflow, ForgeError> {
        let list = self.list(project)?;
        let found = list
            .workflows
            .into_iter()
            .find(|w| w.workflow.digest == *digest);
        match found {
            Some(held) => Ok(held),
            None if !list.more => Err(ForgeError::failed(
                "forge_unknown_workflow",
                "the project registered no such version",
            )),
            // flowd lists its newest versions only and has no call that reads one, so absence here proves nothing.
            None => Err(Unsupported::new(
                "forge_workflow_older_than_the_list",
                Component::Ctl,
                "a flowd call that reads one version",
            )
            .because(
                "flowd left older versions out of its list, and this one is not among the newest",
            )
            .into()),
        }
    }

    fn resolve(
        &self,
        project: &ProjectRef,
        version: &WorkflowDigest,
        commit_oid: &str,
    ) -> Result<ResolvedWorkflow, ForgeError> {
        let reply = self.read_call(
            project,
            json!({
                "call": "resolve-workflow",
                "version": version.as_str(),
                "source_oid": commit_oid,
            }),
        )?;
        let found: WireResolved = part(&reply, "resolved-workflow", "resolved")?;
        Ok(ResolvedWorkflow {
            version: version.clone(),
            commit_oid: commit_oid.to_string(),
            manifest: ManifestDigest::parse(&found.manifest_digest)
                .ok_or_else(|| unreadable("the manifest digest is not a sha256 digest"))?,
            required_step_ids: found.required_step_ids,
            policy_version: found.policy_version,
        })
    }
}

impl PlanStore for HostedPlanClient {
    fn open(&self, by: &Command, ticket: &OpenTicket) -> Result<Ticket, ForgeError> {
        let reply = self.write_call(
            by,
            &ticket.project,
            json!({
                "call": "open-ticket",
                "ticket": ticket.id,
                "branch": ticket.branch,
                "fields": ticket.fields,
                "member": by.agent_id().to_string(),
            }),
        )?;
        ticket_in(&reply)
    }

    fn edit(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        fields: &BTreeMap<String, String>,
    ) -> Result<Ticket, ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "edit-ticket",
                "ticket": ticket.id,
                "revision": ticket.revision,
                "fields": fields,
                "member": by.agent_id().to_string(),
            }),
        )?;
        ticket_in(&reply)
    }

    fn close(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
    ) -> Result<(), ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "close-ticket",
                "ticket": ticket.id,
                "revision": ticket.revision,
                "member": by.agent_id().to_string(),
            }),
        )?;
        done(&reply)
    }

    fn read(&self, project: &ProjectRef, id: &str) -> Result<Ticket, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "read-ticket", "ticket": id }))?;
        ticket_in(&reply)
    }

    fn criteria(&self, project: &ProjectRef, id: &str) -> Result<Vec<Criterion>, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "read-ticket", "ticket": id }))?;
        Ok(part::<WireCriteria>(&reply, "ticket", "ticket")?.criteria)
    }

    fn detail(&self, project: &ProjectRef, id: &str) -> Result<TicketDetail, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "read-ticket", "ticket": id }))?;
        let text = part::<WireDetail>(&reply, "ticket", "ticket")?;
        Ok(TicketDetail {
            ticket: ticket_in(&reply)?,
            fields: text.fields,
            criteria: text.criteria,
        })
    }

    fn complete_criterion(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        criterion: CriterionAt<'_>,
        evidence: &str,
    ) -> Result<Ticket, ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "complete-criterion",
                "ticket": ticket.id,
                "revision": ticket.revision,
                "group": criterion.group,
                "item": criterion.item,
                "evidence": evidence,
                "member": by.agent_id().to_string(),
            }),
        )?;
        ticket_in(&reply)
    }

    fn reopen_criterion(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        criterion: CriterionAt<'_>,
    ) -> Result<Ticket, ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "reopen-criterion",
                "ticket": ticket.id,
                "revision": ticket.revision,
                "group": criterion.group,
                "item": criterion.item,
                "member": by.agent_id().to_string(),
            }),
        )?;
        ticket_in(&reply)
    }

    fn set_criterion_evidence(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        criterion: CriterionAt<'_>,
        evidence: &str,
    ) -> Result<Ticket, ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "set-criterion-evidence",
                "ticket": ticket.id,
                "revision": ticket.revision,
                "group": criterion.group,
                "item": criterion.item,
                "evidence": evidence,
                "member": by.agent_id().to_string(),
            }),
        )?;
        ticket_in(&reply)
    }

    fn request_withdrawal(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: TicketAt<'_>,
        reason: &str,
    ) -> Result<Ticket, ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "request-withdrawal",
                "ticket": ticket.id,
                "revision": ticket.revision,
                "reason": reason,
                "member": by.agent_id().to_string(),
            }),
        )?;
        ticket_in(&reply)
    }

    fn open_tickets(&self, project: &ProjectRef) -> Result<Vec<Ticket>, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "list-tickets" }))?;
        part::<Vec<WireTicket>>(&reply, "tickets", "tickets")?
            .into_iter()
            .map(WireTicket::ticket)
            .collect()
    }
}

impl MergeQueue for HostedPlanClient {
    fn enter(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        head_oid: &str,
    ) -> Result<usize, ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "queue-enter",
                "ticket": ticket,
                "branch_sha": head_oid,
                "entered_by": by.agent_id().to_string(),
            }),
        )?;
        part(&reply, "queue-position", "position")
    }

    fn leave(&self, by: &Command, project: &ProjectRef, ticket: &str) -> Result<(), ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "queue-leave",
                "ticket": ticket,
                "member": by.agent_id().to_string(),
            }),
        )?;
        done(&reply)
    }

    fn line(&self, project: &ProjectRef) -> Result<Vec<QueueEntry>, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "read-queue" }))?;
        part::<Vec<WireQueueEntry>>(&reply, "queue", "entries")?
            .into_iter()
            .map(|e| {
                let entered_by = e
                    .entered_by
                    .map(|id| Uuid::parse_str(&id).map_err(unreadable))
                    .transpose()?;
                Ok(QueueEntry {
                    ticket: e.ticket,
                    branch: e.branch,
                    head_oid: e.branch_sha,
                    entered_by,
                    waits_for: e.waits_for,
                })
            })
            .collect()
    }

    fn park(&self, project: &ProjectRef, question: &Question) -> Result<(), ForgeError> {
        // The queue parks, and no agent asks for it. The ticket and the term name it, so a repeat is the same call.
        let reply = self.call(
            &format!("park-{}-{}", question.ticket, question.term),
            project,
            true,
            json!({
                "call": "queue-park",
                "ticket": question.ticket,
                "term": question.term,
                "path": question.path,
            }),
        )?;
        done(&reply)
    }

    fn answer(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        term: &str,
        resolution_blob_oid: &str,
    ) -> Result<(), ForgeError> {
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "answer-question",
                "ticket": ticket,
                "term": term,
                "resolution_blob": resolution_blob_oid,
                "member": by.agent_id().to_string(),
            }),
        )?;
        done(&reply)
    }

    fn question(&self, project: &ProjectRef, ticket: &str) -> Result<Option<Question>, ForgeError> {
        let reply = self.read_call(
            project,
            json!({ "call": "read-question", "ticket": ticket }),
        )?;
        part(&reply, "question", "question")
    }

    fn compose(&self, project: &ProjectRef, ticket: &str) -> Result<Composed, ForgeError> {
        // ctl answers this from the line as it is, so a repeat needs no id of its own.
        let reply = self.call(
            &format!("compose-{}", Uuid::new_v4()),
            project,
            true,
            json!({ "call": "compose-candidate", "ticket": ticket }),
        )?;
        Ok(Composed {
            candidate: part(&reply, "candidate", "candidate")?,
            parked: part(&reply, "candidate", "parked")?,
            moved: part(&reply, "candidate", "moved")?,
        })
    }

    fn candidate(
        &self,
        project: &ProjectRef,
        ticket: &str,
    ) -> Result<Option<QueuedCandidate>, ForgeError> {
        let reply = self.read_call(
            project,
            json!({ "call": "read-candidate", "ticket": ticket }),
        )?;
        part(&reply, "candidate", "candidate")
    }

    fn admit(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        candidate_oid: &str,
        green: &ProtectedGreen,
    ) -> Result<Landed, ForgeError> {
        green.require(project, candidate_oid)?;
        // The receipt is not sent: ctl trusts no word of a caller about a green, and asks flowd itself.
        let call = json!({
            "call": "admit-candidate",
            "ticket": ticket,
            "candidate_oid": candidate_oid,
            "member": by.agent_id().to_string(),
        });
        let call = self.about_run(call, Some(green.execution_id()));
        landed(&self.write_call(by, project, call)?)
    }

    fn confirm_landing(
        &self,
        by: &Command,
        project: &ProjectRef,
        ticket: &str,
        candidate_oid: &str,
        green: &ProtectedGreen,
    ) -> Result<Landed, ForgeError> {
        green.require(project, candidate_oid)?;
        let call = json!({
            "call": "confirm-landing",
            "ticket": ticket,
            "candidate_oid": candidate_oid,
            "member": by.agent_id().to_string(),
        });
        let call = self.about_run(call, Some(green.execution_id()));
        landed(&self.write_call(by, project, call)?)
    }

    fn park_failed_run(
        &self,
        project: &ProjectRef,
        ticket: &str,
        candidate_oid: &str,
        execution_id: Option<&str>,
    ) -> Result<(), ForgeError> {
        let call = json!({
            "call": "park-failed-run",
            "ticket": ticket,
            "candidate_oid": candidate_oid,
        });
        // ctl answers this from the line as it is, so a repeat needs no id of its own.
        let id = format!("park-failed-{}", Uuid::new_v4());
        done(&self.call(&id, project, true, self.about_run(call, execution_id))?)
    }

    fn failed_run(
        &self,
        project: &ProjectRef,
        ticket: &str,
    ) -> Result<Option<FailedRun>, ForgeError> {
        let reply = self.read_call(
            project,
            json!({ "call": "read-question", "ticket": ticket }),
        )?;
        part(&reply, "question", "failed_run")
    }

    fn policy(&self, project: &ProjectRef) -> Result<QueuePolicy, ForgeError> {
        let reply = self.read_call(project, json!({ "call": "read-queue-policy" }))?;
        part::<WirePolicy>(&reply, "queue-policy", "policy")?.policy()
    }

    fn set_policy(
        &self,
        by: &Command,
        project: &ProjectRef,
        policy: QueuePolicy,
        lock_out_older_forgectl: bool,
    ) -> Result<QueuePolicy, ForgeError> {
        let QueuePolicy::Serial { split_budget } = policy;
        let reply = self.write_call(
            by,
            project,
            json!({
                "call": "set-queue-policy",
                "policy": { "policy": "serial", "split_budget": split_budget },
                "lock_out_older_forgectl": lock_out_older_forgectl,
                "member": by.agent_id().to_string(),
            }),
        )?;
        part::<WirePolicy>(&reply, "queue-policy", "policy")?.policy()
    }
}
