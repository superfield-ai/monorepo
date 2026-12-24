//! The service request dispatcher: a durable outbox that moves each admitted request to exactly one scoped executor
//! operation and brings its result back (`platform/docs/architecture.md`, "Service request dispatch").
//!
//! **Rules this module keeps.**
//! - Identity comes first. Admission writes the request and its dispatch record in one transaction. The record
//!   holds the one `operation_id` every attempt uses, with the exact tool, policy, and source versions. Nothing is
//!   ever submitted under an ID the database does not hold.
//! - A dispatcher claims a record before it submits. The claim is a lease with a token and an expiry. Every write
//!   after the claim names the token, so a dispatcher that lost its lease changes nothing.
//! - A record is `submitted` only after the executor accepted its operation ID. A lost reply, a crash, or a timeout
//!   leaves it `claimed`. When the lease expires, the next dispatcher first looks up the same operation ID. It
//!   submits that same ID only when the executor never accepted it. It never makes a fresh ID to escape doubt.
//! - A terminal report must echo the pinned tool, policy, commit, and manifest digest. Its artifacts must match
//!   their digests. Otherwise the request fails, and nothing the executor sent is published.
//! - The result, its artifacts, the request status, and the record's status commit in one transaction.
//! - A canceled request's record turns `canceling`. Each step then reconciles the cancel (`cancellation.rs`) and
//!   never submits, polls for a result, or publishes one.
//! - Policy lives here. Transport lives in `executor.rs`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use melt_pg::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use melt_data::audit::AuditLog;

use crate::cancellation;
use crate::ci_runs;
use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};
use crate::executor::{Executor, Lookup, Operation, Report, Submit};
use crate::requests::{self, Kind};

/// The outbox. `request_id` is unique, so a request has one record and one executor identity.
pub const DDL: &[&str] = &[
    "create table if not exists service_request_dispatches (
        dispatch_id uuid primary key,
        request_id uuid not null unique references service_requests (request_id),
        tenant_id uuid not null references tenants (tenant_id),
        operation_id text not null unique check (operation_id ~ '^op-[0-9a-f-]{36}$'),
        tool_version text not null,
        policy_version text not null,
        commit_sha text not null check (commit_sha ~ '^[0-9a-f]{40}$'),
        snapshot_id uuid not null references source_snapshots (snapshot_id),
        manifest_digest text not null check (manifest_digest ~ '^[0-9a-f]{64}$'),
        status text not null default 'pending'
            check (status in ('pending', 'claimed', 'submitted', 'canceling', 'succeeded', 'failed', 'canceled')),
        executor text,
        attempts integer not null default 0,
        claim_token uuid,
        claim_expires_at timestamptz,
        submit_outcome text check (submit_outcome in ('accepted', 'unknown', 'refused')),
        last_error text,
        created_at timestamptz not null default now(),
        updated_at timestamptz not null default now(),
        submitted_at timestamptz,
        finished_at timestamptz
    )",
    "do $$
    begin
        alter table service_request_dispatches drop constraint if exists service_request_dispatches_status_check;
        alter table service_request_dispatches add constraint service_request_dispatches_status_check
            check (status in ('pending', 'claimed', 'submitted', 'canceling', 'succeeded', 'failed', 'canceled'));
    end $$",
];

/// The most artifacts one report may carry.
const MAX_ARTIFACTS: usize = 64;
/// How many records one sweep visits.
const SWEEP_BATCH: usize = 64;

/// What admission pins for one request.
pub struct Admission<'a> {
    pub request_id: &'a str,
    pub tenant_id: &'a str,
    pub tool_version: &'a str,
    pub policy_version: &'a str,
    pub commit_sha: &'a str,
    pub snapshot_id: &'a str,
    pub manifest_digest: &'a str,
}

/// Record the request's dispatch identity. Runs inside admission's transaction.
pub fn admit(c: &mut Connection, a: &Admission) -> Result<(), Answer> {
    let dispatch_id = uuid::Uuid::new_v4().to_string();
    let operation_id = format!("op-{dispatch_id}");
    c.query(
        "insert into service_request_dispatches (dispatch_id, request_id, tenant_id, operation_id, tool_version,
            policy_version, commit_sha, snapshot_id, manifest_digest)
         values ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::uuid, $9)
         on conflict (request_id) do nothing",
        &[
            Some(&dispatch_id),
            Some(a.request_id),
            Some(a.tenant_id),
            Some(&operation_id),
            Some(a.tool_version),
            Some(a.policy_version),
            Some(a.commit_sha),
            Some(a.snapshot_id),
            Some(a.manifest_digest),
        ],
    )
    .map_err(dave::pg)?;
    Ok(())
}

/// The dispatch record of a queued request admitted before dispatch existed, created now from its pinned fields.
/// Answers the record's ID, or `None` when the request has no retained snapshot and cannot be dispatched.
pub fn ensure(c: &mut Connection, request_id: &str) -> Result<Option<String>, Answer> {
    if let Some(id) = dispatch_id_of(c, request_id)? {
        return Ok(Some(id));
    }
    let r = c
        .query(
            "select tenant_id::text, kind, policy_version, commit_sha, snapshot_id::text, manifest_digest, status
             from service_requests where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Err(dave::not_found());
    };
    let (Some(tenant), Some(kind), Some(policy), Some(sha), Some(snap), Some(digest)) = (
        row[0].as_deref(),
        row[1].as_deref().and_then(Kind::parse),
        row[2].as_deref(),
        row[3].as_deref(),
        row[4].as_deref(),
        row[5].as_deref(),
    ) else {
        return Ok(None);
    };
    if row[6].as_deref() != Some("queued") {
        return Ok(None);
    }
    admit(
        c,
        &Admission {
            request_id,
            tenant_id: tenant,
            tool_version: kind.tool_version(),
            policy_version: policy,
            commit_sha: sha,
            snapshot_id: snap,
            manifest_digest: digest,
        },
    )?;
    dispatch_id_of(c, request_id)
}

fn dispatch_id_of(c: &mut Connection, request_id: &str) -> Result<Option<String>, Answer> {
    let r = c
        .query(
            "select dispatch_id::text from service_request_dispatches where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    Ok(r.rows.first().and_then(|row| row[0].clone()))
}

/// The request's dispatch record as the public API shows it, scoped to the tenant.
pub fn doc(c: &mut Connection, request_id: &str, tenant: &str) -> Result<Option<Value>, Answer> {
    let r = c
        .query(
            "select dispatch_id::text, request_id::text, operation_id, executor, tool_version, policy_version,
                    commit_sha, snapshot_id::text, manifest_digest, status, attempts::text, submit_outcome,
                    last_error, claim_expires_at::text, created_at::text, updated_at::text, submitted_at::text,
                    finished_at::text
             from service_request_dispatches where request_id = $1::uuid and tenant_id = $2::uuid",
            &[Some(request_id), Some(tenant)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(None);
    };
    Ok(Some(json!({
        "dispatch_id": row[0],
        "request_id": row[1],
        "operation_id": row[2],
        "executor": row[3],
        "tool_version": row[4],
        "policy_version": row[5],
        "source": {
            "commit_sha": row[6],
            "snapshot_id": row[7],
            "manifest_digest": row[8],
        },
        "status": row[9],
        "attempts": row[10].as_deref().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0),
        "submit_outcome": row[11],
        "last_error": row[12],
        "claim_expires_at": row[13],
        "created_at": row[14],
        "updated_at": row[15],
        "submitted_at": row[16],
        "finished_at": row[17],
    })))
}

/// The dispatcher's policy and its executor.
pub struct Dispatcher {
    executor: Arc<dyn Executor>,
    root: PathBuf,
    claim_ttl: u64,
    /// Where each cancel's final outcome is recorded (`cancellation.rs`).
    audit: Option<Arc<AuditLog>>,
    /// The flowd receipt keys a green CI result must be signed by (`ci_runs.rs`).
    ci_keys: Arc<ci_runs::TrustedKeys>,
    /// PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14): the projects whose forge configuration has
    /// `prototype_only_accept_unprotected_flowd_receipt`. Empty without it, and then no developer receipt counts.
    prototype_unprotected_projects: Arc<Vec<String>>,
    /// PROTOTYPE ONLY: the same question for a project that is in no list, such as one that got its plan service after
    /// this worker started (owner decision 21). The forge's configuration answers it.
    prototype_unprotected_rule: Option<UnprotectedRule>,
}

/// Says whether a project takes a developer receipt (PROTOTYPE ONLY, `prototype_unprotected_rule`).
type UnprotectedRule = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// One record joined with its request, as a step reads it.
struct Row {
    dispatch_id: String,
    request_id: String,
    tenant: String,
    operation_id: String,
    tool_version: String,
    policy_version: String,
    commit_sha: String,
    snapshot_id: String,
    manifest_digest: String,
    status: String,
    claim_expired: bool,
    request_status: String,
    kind: String,
    repository: String,
    params: Value,
    project_id: Option<String>,
}

/// A terminal outcome to record.
struct Outcome {
    status: &'static str,
    summary: Option<String>,
    logs: String,
    /// Verified artifacts: name, MIME type, bytes, SHA-256.
    artifacts: Vec<(String, String, Vec<u8>, String)>,
    /// A succeeded CI outcome's verified receipt, recorded with the result (`ci_runs.rs`).
    ci_receipt: Option<ci_runs::Verified>,
    /// What the executor says ran the steps and what each used, cut down to the known fields (`ci_runs::facts_of`).
    ci_run: Option<Value>,
    /// Sharp's trace of a CI request that asked for a selection, with its summary and digest (`ci_runs::trace_of`).
    ci_trace: Option<(Value, Value, String)>,
}

impl Outcome {
    fn failed(error: &str, logs: String) -> Outcome {
        Outcome {
            status: "failed",
            summary: Some(error.to_string()),
            logs,
            artifacts: Vec::new(),
            ci_receipt: None,
            ci_run: None,
            ci_trace: None,
        }
    }
}

fn setting(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Err(_) => Ok(default),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=3600).contains(&n) => Ok(n),
            _ => Err(format!("{name} must be a whole number from 1 to 3600")),
        },
    }
}

/// How often the worker sweeps the outbox, from `PLATFORM_DISPATCH_INTERVAL_SECS` (default 5).
pub fn interval_from_env() -> Result<Duration, String> {
    setting("PLATFORM_DISPATCH_INTERVAL_SECS", 5).map(Duration::from_secs)
}

impl Dispatcher {
    /// The dispatcher for `executor`, with the claim lease from `PLATFORM_DISPATCH_CLAIM_TTL_SECS` (default 60).
    /// The lease must outlast one executor call, so a live dispatcher keeps its claim while it waits.
    pub fn from_env(
        root: PathBuf,
        executor: Arc<dyn Executor>,
        executor_timeout: Duration,
    ) -> Result<Dispatcher, String> {
        let claim_ttl = setting("PLATFORM_DISPATCH_CLAIM_TTL_SECS", 60)?;
        if claim_ttl <= executor_timeout.as_secs() {
            return Err(
                "PLATFORM_DISPATCH_CLAIM_TTL_SECS must be longer than PLATFORM_EXECUTOR_TIMEOUT_SECS".into(),
            );
        }
        Ok(Dispatcher {
            executor,
            root,
            claim_ttl,
            audit: None,
            ci_keys: Arc::default(),
            prototype_unprotected_projects: Arc::default(),
            prototype_unprotected_rule: None,
        })
    }

    /// The same dispatcher, trusting `keys` for CI receipts.
    /// PROTOTYPE ONLY: the projects that take an unprotected flowd receipt (`forge/config.rs`).
    pub fn with_prototype_unprotected_projects(mut self, projects: Vec<String>) -> Dispatcher {
        self.prototype_unprotected_projects = Arc::new(projects);
        self
    }

    /// PROTOTYPE ONLY: a rule that says whether a project outside the list takes an unprotected flowd receipt.
    pub fn with_prototype_unprotected_rule(
        mut self,
        rule: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> Dispatcher {
        self.prototype_unprotected_rule = Some(rule);
        self
    }

    pub fn with_ci_keys(mut self, keys: Arc<ci_runs::TrustedKeys>) -> Dispatcher {
        self.ci_keys = keys;
        self
    }

    /// The same dispatcher, recording each cancel's final outcome in `audit`.
    pub fn with_audit(mut self, audit: Arc<AuditLog>) -> Dispatcher {
        self.audit = Some(audit);
        self
    }

    /// One reconciliation step for the request's pending cancel, then the audit of every final outcome not yet
    /// recorded.
    pub fn reconcile_cancel(&self, c: &mut Connection, request_id: &str) -> Result<(), Answer> {
        cancellation::reconcile(c, self.executor.as_ref(), request_id)?;
        cancellation::audit_outcomes(c, self.audit.as_deref())
    }

    /// Pass a cancel on to the executor for a CI request that already has its result. The result does not change.
    /// The executor asks flowd to end the attempt the run left, when flowd has not reported it ended.
    pub fn cancel_leftover(&self, c: &mut Connection, request_id: &str) -> Result<(), String> {
        let r = c
            .query(
                "select d.operation_id from service_request_dispatches d
                 join service_requests r on r.request_id = d.request_id
                 where d.request_id = $1::uuid and r.kind = 'ci' and d.submit_outcome is not null",
                &[Some(request_id)],
            )
            .map_err(|e| e.to_string())?;
        match r.rows.first().and_then(|row| row[0].clone()) {
            Some(operation) => self.executor.cancel(&operation),
            None => Ok(()),
        }
    }

    /// Visit every record that has work: create records for queued requests that lack one, then step each pending
    /// record, each claim whose lease expired, and each submitted operation. Answers how many it visited.
    pub fn sweep(&self, c: &mut Connection) -> Result<usize, Answer> {
        // Crash recovery for admission: end every reservation whose request or lease is over (`payments.rs`).
        crate::payments::reconcile(c, None).map_err(dave::pg)?;
        let missing = c
            .query(
                "select r.request_id::text from service_requests r
                 where r.status = 'queued' and r.snapshot_id is not null
                   and not exists (select 1 from service_request_dispatches d where d.request_id = r.request_id)
                 order by r.created_at limit $1::int",
                &[Some(&SWEEP_BATCH.to_string())],
            )
            .map_err(dave::pg)?;
        for row in &missing.rows {
            if let Some(id) = row[0].as_deref() {
                ensure(c, id)?;
            }
        }
        let due = c
            .query(
                "select dispatch_id::text from service_request_dispatches
                 where status in ('pending', 'submitted', 'canceling')
                    or (status = 'claimed' and claim_expires_at < now())
                 order by updated_at limit $1::int",
                &[Some(&SWEEP_BATCH.to_string())],
            )
            .map_err(dave::pg)?;
        let ids: Vec<String> = due.rows.iter().filter_map(|r| r[0].clone()).collect();
        for id in &ids {
            if let Err((status, e)) = self.step(c, id) {
                eprintln!("dispatch: step {id}: {status} {e}");
            }
        }
        cancellation::audit_outcomes(c, self.audit.as_deref())?;
        // A cancel this sweep ended, or a retention expiry, made a snapshot due. Release it on this schedule, so no
        // caller has to run the retention cleanup for the disk to come back.
        requests::release_due_snapshots(c, &self.root)?;
        Ok(ids.len())
    }

    fn load(&self, c: &mut Connection, dispatch_id: &str) -> Result<Row, Answer> {
        let r = c
            .query(
                "select d.dispatch_id::text, d.request_id::text, d.tenant_id::text, d.operation_id, d.tool_version,
                        d.policy_version, d.commit_sha, d.snapshot_id::text, d.manifest_digest, d.status,
                        (d.claim_expires_at is not null and d.claim_expires_at < now())::text,
                        r.status, r.kind, r.repository, r.params::text, r.project_id::text
                 from service_request_dispatches d join service_requests r on r.request_id = d.request_id
                 where d.dispatch_id = $1::uuid",
                &[Some(dispatch_id)],
            )
            .map_err(dave::pg)?;
        let row = r.rows.first().ok_or_else(dave::not_found)?;
        let text = |i: usize| row[i].clone().unwrap_or_default();
        Ok(Row {
            dispatch_id: text(0),
            request_id: text(1),
            tenant: text(2),
            operation_id: text(3),
            tool_version: text(4),
            policy_version: text(5),
            commit_sha: text(6),
            snapshot_id: text(7),
            manifest_digest: text(8),
            status: text(9),
            claim_expired: row[10].as_deref() == Some("true"),
            request_status: text(11),
            kind: text(12),
            repository: text(13),
            params: serde_json::from_str(&text(14)).unwrap_or(Value::Null),
            project_id: row[15].clone(),
        })
    }

    /// Advance one record by one step. Safe to run from any number of dispatchers at once.
    pub fn step(&self, c: &mut Connection, dispatch_id: &str) -> Result<(), Answer> {
        let d = self.load(c, dispatch_id)?;
        match d.status.as_str() {
            "succeeded" | "failed" | "canceled" => return Ok(()),
            "canceling" => return self.reconcile_cancel(c, &d.request_id),
            _ => {}
        }
        // The request ended by another path: a cancel. No customer route publishes a result (PLAT-N-1).
        if cancellation::canceling_or_canceled(&d.request_status) {
            // A cancel records the request and this record together, so this is a record the cancel did not move.
            // Treat it as the cancel would have.
            c.query(
                "update service_request_dispatches
                 set status = case when status = 'pending' then 'canceled' else 'canceling' end,
                     claim_token = null, updated_at = now(),
                     finished_at = case when status = 'pending' then now() end
                 where dispatch_id = $1::uuid and status in ('pending', 'claimed', 'submitted')",
                &[Some(&d.dispatch_id)],
            )
            .map_err(dave::pg)?;
            return self.reconcile_cancel(c, &d.request_id);
        }
        // A request that reached a terminal status outside the dispatcher and a cancel. No path does that now: the
        // dispatcher alone records a result, and expiry applies only to a request whose result or cancel is
        // recorded. The guard stays so a future path cannot leave a live record behind. A new path that ends a
        // running request must stop its executor and record usage for the time run, as a cancel does, before it
        // relies on this branch.
        match d.request_status.as_str() {
            "succeeded" | "failed" | "expired" | "unknown" => {
                let ended = if d.request_status == "succeeded" {
                    "succeeded"
                } else {
                    "failed"
                };
                // The request ended outside the result path. Its admission reservation ends with it, once.
                crate::payments::reconcile_request(c, &d.request_id).map_err(dave::pg)?;
                c.query(
                    "update service_request_dispatches
                     set status = $2, last_error = 'request_ended_elsewhere', claim_token = null,
                         claim_expires_at = null, finished_at = now(), updated_at = now()
                     where dispatch_id = $1::uuid and status in ('pending', 'claimed', 'submitted')",
                    &[Some(&d.dispatch_id), Some(ended)],
                )
                .map_err(dave::pg)?;
                return Ok(());
            }
            _ => {}
        }
        match d.status.as_str() {
            "submitted" => self.poll(c, &d),
            "claimed" if !d.claim_expired => Ok(()),
            _ => self.claim_and_submit(c, d),
        }
    }

    fn claim_and_submit(&self, c: &mut Connection, mut d: Row) -> Result<(), Answer> {
        let token = uuid::Uuid::new_v4().to_string();
        let claimed = c
            .query(
                "update service_request_dispatches
                 set status = 'claimed', claim_token = $2::uuid,
                     claim_expires_at = now() + $3::int * interval '1 second',
                     attempts = attempts + 1, executor = $4, updated_at = now()
                 where dispatch_id = $1::uuid
                   and (status = 'pending' or (status = 'claimed' and claim_expires_at < now()))
                 returning attempts::text",
                &[
                    Some(&d.dispatch_id),
                    Some(&token),
                    Some(&self.claim_ttl.to_string()),
                    Some(self.executor.name()),
                ],
            )
            .map_err(dave::pg)?;
        let Some(row) = claimed.rows.first() else {
            // Another dispatcher holds it.
            return Ok(());
        };
        let attempts: u64 = row[0].as_deref().and_then(|s| s.parse().ok()).unwrap_or(1);

        if defeat::on(Hook::FreshOperationIdOnRetry) && attempts > 1 {
            // DEFEAT HOOK (test build only, `defeat.rs`): erase the doubt with fresh work instead of asking about
            // the operation it holds.
            d.operation_id = format!("op-{}", uuid::Uuid::new_v4());
            c.query(
                "update service_request_dispatches set operation_id = $3
                 where dispatch_id = $1::uuid and claim_token = $2::uuid",
                &[Some(&d.dispatch_id), Some(&token), Some(&d.operation_id)],
            )
            .map_err(dave::pg)?;
        } else {
            // A crash, a lost reply, or an expired lease may have left the operation with the executor. Ask about
            // the same ID before anything is submitted.
            match self.executor.query(&d.operation_id) {
                Ok(Lookup::Found(report)) => {
                    if self.mark_submitted(c, &d, &token)? {
                        return self.apply(c, &d, *report);
                    }
                    return Ok(());
                }
                Ok(Lookup::Absent) => {}
                Err(e) => return self.note(c, &d, &token, &format!("lookup_failed: {e}"), None),
            }
        }

        // The operation reads the retained source the request pinned, never a branch.
        if let Err((_, e)) =
            requests::verify_retained_source(&self.root, &d.tenant, &d.repository, &d.snapshot_id)
        {
            let code = e["error"].as_str().unwrap_or("retained_source_missing");
            return self.finish(c, &d, Outcome::failed(code, String::new()));
        }

        // A cancel may have taken the record since the claim. The lease holder then submits nothing. A cancel that
        // lands after this check finds the submission in flight, and waits out the lease before it trusts a lookup.
        if !self.still_held(c, &d, &token)? {
            return Ok(());
        }

        if defeat::on(Hook::MarkDispatchedBeforeIdentity) {
            // DEFEAT HOOK (test build only, `defeat.rs`): claim the work is downstream before the executor holds
            // its identity.
            self.mark_submitted(c, &d, &token)?;
        }

        let op = Operation {
            operation_id: d.operation_id.clone(),
            dispatch_id: d.dispatch_id.clone(),
            request_id: d.request_id.clone(),
            tenant_id: d.tenant.clone(),
            project_id: d.project_id.clone(),
            kind: d.kind.clone(),
            repository: d.repository.clone(),
            commit_sha: d.commit_sha.clone(),
            snapshot_id: d.snapshot_id.clone(),
            manifest_digest: d.manifest_digest.clone(),
            tool_version: d.tool_version.clone(),
            policy_version: d.policy_version.clone(),
            params: d.params.clone(),
        };
        match self.executor.submit(&op) {
            Submit::Accepted => {
                self.mark_submitted(c, &d, &token)?;
                Ok(())
            }
            Submit::Unknown { detail } => {
                // Nobody knows whether the executor holds it. The lease runs out, and the next step asks.
                self.note(c, &d, &token, &detail, Some("unknown"))
            }
            Submit::Refused { status, detail } => {
                c.query(
                    "update service_request_dispatches set submit_outcome = 'refused'
                     where dispatch_id = $1::uuid and claim_token = $2::uuid",
                    &[Some(&d.dispatch_id), Some(&token)],
                )
                .map_err(dave::pg)?;
                self.finish(
                    c,
                    &d,
                    Outcome::failed(
                        &format!("executor_refused_{status}: {detail}"),
                        String::new(),
                    ),
                )
            }
        }
    }

    /// True while the record is claimed under `token`.
    fn still_held(&self, c: &mut Connection, d: &Row, token: &str) -> Result<bool, Answer> {
        let r = c
            .query(
                "select 1 from service_request_dispatches
                 where dispatch_id = $1::uuid and claim_token = $2::uuid and status = 'claimed'",
                &[Some(&d.dispatch_id), Some(token)],
            )
            .map_err(dave::pg)?;
        Ok(!r.rows.is_empty())
    }

    /// `claimed` to `submitted`, only for the lease holder. The request starts running.
    fn mark_submitted(&self, c: &mut Connection, d: &Row, token: &str) -> Result<bool, Answer> {
        let moved = c
            .query(
                "update service_request_dispatches
                 set status = 'submitted', submit_outcome = 'accepted', submitted_at = coalesce(submitted_at, now()),
                     claim_token = null, claim_expires_at = null, last_error = null, updated_at = now()
                 where dispatch_id = $1::uuid and claim_token = $2::uuid and status = 'claimed'
                 returning 1",
                &[Some(&d.dispatch_id), Some(token)],
            )
            .map_err(dave::pg)?;
        if moved.rows.is_empty() {
            return Ok(false);
        }
        c.query(
            "update service_requests set status = 'running' where request_id = $1::uuid and status = 'queued'",
            &[Some(&d.request_id)],
        )
        .map_err(dave::pg)?;
        Ok(true)
    }

    /// Record why a claimed step stopped, only for the lease holder. The record stays claimed until its lease
    /// expires.
    fn note(
        &self,
        c: &mut Connection,
        d: &Row,
        token: &str,
        error: &str,
        outcome: Option<&str>,
    ) -> Result<(), Answer> {
        c.query(
            "update service_request_dispatches
             set last_error = $3, submit_outcome = coalesce($4, submit_outcome), updated_at = now()
             where dispatch_id = $1::uuid and claim_token = $2::uuid",
            &[
                Some(&d.dispatch_id),
                Some(token),
                Some(&requests::scrub_secrets_and_paths(error)),
                outcome,
            ],
        )
        .map_err(dave::pg)?;
        Ok(())
    }

    fn poll(&self, c: &mut Connection, d: &Row) -> Result<(), Answer> {
        let error = match self.executor.query(&d.operation_id) {
            Ok(Lookup::Found(report)) => return self.apply(c, d, *report),
            // The executor accepted this ID and then lost it. Platform never resubmits accepted work under a fresh
            // ID. The record stays submitted and says so.
            Ok(Lookup::Absent) => "executor_lost_operation".to_string(),
            Err(e) => format!("lookup_failed: {e}"),
        };
        c.query(
            "update service_request_dispatches set last_error = $2, updated_at = now()
             where dispatch_id = $1::uuid and status = 'submitted'",
            &[
                Some(&d.dispatch_id),
                Some(&requests::scrub_secrets_and_paths(&error)),
            ],
        )
        .map_err(dave::pg)?;
        Ok(())
    }

    /// Act on what the executor reported for the record's operation.
    fn apply(&self, c: &mut Connection, d: &Row, report: Report) -> Result<(), Answer> {
        if report.operation_id != d.operation_id {
            return self.poll_error(c, d, "executor_named_another_operation");
        }
        match report.status.as_str() {
            "queued" | "running" => {
                // An operation that has not started may say what it waits for. The request's document shows it as
                // `waiting` (`requests.rs`), so a run behind a held slot is not a silent queue.
                let waiting = report
                    .summary
                    .as_deref()
                    .filter(|s| report.status == "queued" && s.starts_with("waiting "))
                    .map(requests::scrub_secrets_and_paths);
                c.query(
                    "update service_request_dispatches set last_error = $2, updated_at = now()
                     where dispatch_id = $1::uuid and status = 'submitted'",
                    &[Some(d.dispatch_id.as_str()), waiting.as_deref()],
                )
                .map_err(dave::pg)?;
                Ok(())
            }
            "succeeded" | "failed" => {
                let receipt = report.receipt.clone();
                // A CI report's account of what ran. It is kept whatever the outcome, and it decides nothing.
                let ran = report
                    .run
                    .as_ref()
                    .filter(|_| d.kind == "ci")
                    .and_then(ci_runs::facts_of);
                // Sharp's trace, for a request whose admission asked for a selection. Kept whatever the outcome.
                let trace = (d.kind == "ci")
                    .then(|| ci_runs::trace_of(&d.params, &d.commit_sha, report.selection.as_ref()))
                    .flatten();
                let mut outcome = verify(d, report);
                outcome.ci_run = ran;
                outcome.ci_trace = trace;
                if d.kind == "ci" && outcome.status == "succeeded" {
                    outcome = self.check_ci_receipt(d, receipt.as_ref(), outcome);
                }
                self.finish(c, d, outcome)
            }
            _ => self.poll_error(c, d, "executor_status_unknown"),
        }
    }

    /// A succeeded CI report stays succeeded only with a receipt that binds this request. Otherwise the request
    /// fails with the refusal, and nothing the executor sent is published (`ci_runs.rs`).
    fn check_ci_receipt(&self, d: &Row, receipt: Option<&Value>, outcome: Outcome) -> Outcome {
        if defeat::on(Hook::TrustCiSuccessClaim) {
            // DEFEAT HOOK (test build only, `defeat.rs`): take the executor's success without its receipt.
            return outcome;
        }
        let Some(binding) = ci_runs::binding(
            d.project_id.as_deref(),
            &d.commit_sha,
            &d.params,
            &d.policy_version,
            d.project_id.as_ref().is_some_and(|p| {
                self.prototype_unprotected_projects.contains(p)
                    || self
                        .prototype_unprotected_rule
                        .as_ref()
                        .is_some_and(|rule| rule(p))
            }),
        ) else {
            return Outcome::failed("ci_receipt_refused: request_unbound", String::new());
        };
        // Only a request that admission pinned for it takes a reuse. For any other one `verify` refuses that schema.
        let takes_reuse = d.params[ci_runs::REUSE_FIELD].as_bool() == Some(true);
        let now = ci_runs::now_secs();
        let verified = match receipt.filter(|r| takes_reuse && ci_runs::is_reuse(r)) {
            Some(reuse) => ci_runs::verify_reuse(reuse, &binding, &self.ci_keys, now),
            None => ci_runs::verify(receipt, &binding, &self.ci_keys, now),
        };
        match verified {
            Ok(v) => Outcome {
                ci_receipt: Some(v),
                ..outcome
            },
            Err(reason) => Outcome::failed(&format!("ci_receipt_refused: {reason}"), String::new()),
        }
    }

    fn poll_error(&self, c: &mut Connection, d: &Row, error: &str) -> Result<(), Answer> {
        c.query(
            "update service_request_dispatches set last_error = $2, updated_at = now()
             where dispatch_id = $1::uuid and status in ('claimed', 'submitted')",
            &[Some(&d.dispatch_id), Some(error)],
        )
        .map_err(dave::pg)?;
        Ok(())
    }

    /// Record the terminal outcome: artifacts, result, request status, and record status, in one transaction.
    fn finish(&self, c: &mut Connection, d: &Row, outcome: Outcome) -> Result<(), Answer> {
        match self.finish_once(c, d, &outcome) {
            Ok(()) => Ok(()),
            // An artifact the quotas refuse fails the request with nothing published.
            Err((413, e)) => {
                let code = format!(
                    "executor_artifact_rejected: {}",
                    e["limit"].as_str().unwrap_or("quota_exceeded")
                );
                self.finish_once(c, d, &Outcome::failed(&code, outcome.logs.clone()))
            }
            Err(e) => Err(e),
        }
    }

    fn finish_once(&self, c: &mut Connection, d: &Row, outcome: &Outcome) -> Result<(), Answer> {
        let incarnation = &d.operation_id;
        c.batch_execute("begin").map_err(dave::pg)?;
        let done = (|| -> Result<(), Answer> {
            // Lock order everywhere: the request row, then its dispatch record (`cancellation.rs`).
            let r = c
                .query(
                    "select status from service_requests where request_id = $1::uuid for update",
                    &[Some(&d.request_id)],
                )
                .map_err(dave::pg)?;
            let request_status = r.rows.first().ok_or_else(dave::not_found)?[0].clone();
            let r = c
                .query(
                    "select status from service_request_dispatches where dispatch_id = $1::uuid for update",
                    &[Some(&d.dispatch_id)],
                )
                .map_err(dave::pg)?;
            let dispatch_status = r.rows.first().ok_or_else(dave::not_found)?[0].clone();
            // Someone else ended it first: another dispatcher, or a cancel, which stops the executor itself.
            if !matches!(request_status.as_deref(), Some("queued" | "running"))
                || !matches!(
                    dispatch_status.as_deref(),
                    Some("pending" | "claimed" | "submitted")
                )
            {
                return Ok(());
            }
            // A CI receipt makes one request green. One already used by another request fails this one, and
            // nothing the executor sent is published.
            let refusal = match &outcome.ci_receipt {
                Some(v) => ci_runs::record(c, &d.tenant, &d.request_id, v)?,
                None => None,
            };
            let refused = refusal
                .map(|why| Outcome::failed(&format!("ci_receipt_refused: {why}"), String::new()));
            if let Some(facts) = &outcome.ci_run {
                ci_runs::record_facts(c, &d.tenant, &d.request_id, facts)?;
            }
            if let Some(trace) = &outcome.ci_trace {
                ci_runs::record_trace(c, &d.tenant, &d.request_id, trace)?;
            }
            let outcome = refused.as_ref().unwrap_or(outcome);
            let reused = outcome
                .ci_receipt
                .as_ref()
                .is_some_and(|v| v.reused.is_some());
            let mut names = Vec::new();
            for (name, mime, bytes, sha) in &outcome.artifacts {
                requests::store_artifact(
                    c,
                    &self.root,
                    &d.tenant,
                    d.project_id.as_deref(),
                    &d.request_id,
                    incarnation,
                    name,
                    mime,
                    bytes,
                    Some(sha),
                )?;
                names.push((name.clone(), sha.clone()));
            }
            let recorded = requests::record_result(
                c,
                &d.tenant,
                d.project_id.as_deref(),
                &d.request_id,
                incarnation,
                outcome.status,
                outcome.summary.as_deref(),
                &outcome.logs,
                &names,
                30,
            );
            let last_error = match recorded {
                // Nothing ran, so nothing is billed (`billing.md`, "A reused result"). The reservation is released below.
                Ok(_) if outcome.status == "succeeded" && reused => None,
                Ok(_) if outcome.status == "succeeded" => {
                    // A finished run is billed once, under the usage identity admission pinned.
                    requests::record_completion_usage(c, &d.request_id)?;
                    None
                }
                Ok(_) => Some(outcome.summary.clone().unwrap_or_default()),
                Err((409, _)) => Some("result_already_published".to_string()),
                Err(e) => return Err(e),
            };
            // The admission reservation ends in this transaction, once: settled by the usage just recorded, or
            // released by a failed run.
            crate::payments::reconcile_request(c, &d.request_id).map_err(dave::pg)?;
            c.query(
                "update service_request_dispatches
                 set status = $2, last_error = $3, claim_token = null, claim_expires_at = null,
                     finished_at = now(), updated_at = now()
                 where dispatch_id = $1::uuid",
                &[
                    Some(&d.dispatch_id),
                    Some(outcome.status),
                    last_error.as_deref(),
                ],
            )
            .map_err(dave::pg)?;
            Ok(())
        })();
        match done {
            Ok(()) => c.batch_execute("commit").map(|_| ()).map_err(dave::pg),
            Err(e) => {
                let _ = c.batch_execute("rollback");
                // Bytes written for a result that did not commit are not served. Remove them.
                let _ = std::fs::remove_dir_all(
                    self.root
                        .join("artifacts")
                        .join(&d.tenant)
                        .join(&d.request_id)
                        .join(incarnation),
                );
                Err(e)
            }
        }
    }
}

/// Turn a terminal report into an outcome. A report that does not echo the pinned versions, or whose artifacts do
/// not match their digests, becomes a failure that publishes nothing the executor sent.
fn verify(d: &Row, report: Report) -> Outcome {
    let pinned = [
        ("tool_version", &report.tool_version, &d.tool_version),
        ("policy_version", &report.policy_version, &d.policy_version),
        ("commit_sha", &report.commit_sha, &d.commit_sha),
        (
            "manifest_digest",
            &report.manifest_digest,
            &d.manifest_digest,
        ),
    ];
    for (field, got, want) in pinned {
        if got.as_deref() != Some(want.as_str()) {
            return Outcome::failed(
                &format!("executor_version_mismatch: {field}"),
                String::new(),
            );
        }
    }
    if report.artifacts.len() > MAX_ARTIFACTS {
        return Outcome::failed("executor_artifact_rejected: too_many", report.logs);
    }
    let mut artifacts = Vec::new();
    for a in &report.artifacts {
        if !requests::valid_artifact_name(&a.name)
            || artifacts.iter().any(|(n, _, _, _)| n == &a.name)
        {
            return Outcome::failed("executor_artifact_rejected: invalid_name", report.logs);
        }
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&a.content_base64) else {
            return Outcome::failed("executor_artifact_rejected: invalid_base64", report.logs);
        };
        let sha = hex::encode(Sha256::digest(&bytes));
        if a.sha256 != sha {
            return Outcome::failed("executor_artifact_rejected: checksum_mismatch", report.logs);
        }
        let mime = a
            .mime_type
            .clone()
            .filter(|m| {
                m.len() <= 127
                    && m.split_once('/').is_some_and(|(t, s)| {
                        !t.is_empty()
                            && !s.is_empty()
                            && m.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"/.+-".contains(&b))
                    })
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        artifacts.push((a.name.clone(), mime, bytes, sha));
    }
    if report.status == "succeeded" {
        Outcome {
            status: "succeeded",
            summary: report.summary,
            logs: report.logs,
            artifacts,
            ci_receipt: None,
            ci_run: None,
            ci_trace: None,
        }
    } else {
        Outcome {
            status: "failed",
            summary: report.error.or(report.summary),
            logs: report.logs,
            artifacts,
            ci_receipt: None,
            ci_run: None,
            ci_trace: None,
        }
    }
}

/// Run the dispatcher for as long as the worker lives.
pub fn spawn_loop(dispatcher: Arc<Dispatcher>, pool: melt_pg::Pool, every: Duration) {
    std::thread::spawn(move || loop {
        match pool.get(Duration::from_secs(5)) {
            Ok(mut c) => {
                if let Err((status, e)) = dispatcher.sweep(&mut c) {
                    eprintln!("dispatch: sweep: {status} {e}");
                }
            }
            Err(e) => eprintln!("dispatch: database: {e}"),
        }
        std::thread::sleep(every);
    });
}
