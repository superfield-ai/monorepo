//! Request cancellation and its reconciliation (`platform/docs/architecture.md`, "Request cancellation").
//!
//! **Rules this module keeps.**
//! - A cancel is a durable record before it is an effect. `POST /v1/requests/<id>/cancel` writes one cancellation
//!   row, the request's status, and its dispatch record in one transaction, under the request's row lock. A repeat
//!   answers that row and changes nothing.
//! - A cancel names one exact execution incarnation: the dispatch record's `operation_id`. A caller may pin it with
//!   `incarnation`. A cancel that names any other incarnation is refused with `409 stale_incarnation` and changes
//!   nothing. Platform only ever asks the executor to stop the operation ID the record holds.
//! - Only the owning tenant reaches a request. Another tenant's request answers the same `404` as a missing one.
//! - Nothing claims success early. A request whose operation the executor may hold is `cancel_pending` until the
//!   executor reports it stopped, then `cleanup_pending` until that report's inventory lists no child and no
//!   credential grant. Only then is it `interrupted`. A request no executor ever held is `canceled`. An operation
//!   the executor accepted and then lost leaves the request `unknown`, never `canceled`.
// SCOUT(platform-remove-caller-as-executor-routes) EDIT: with the caller result routes gone, only the dispatcher
// records a result; drop 'or the API', and 'no path publishes a result or artifact' now holds because no caller route
// exists.
//! - The first terminal outcome wins. A result the dispatcher or the API records before the cancel keeps the
//!   request, and the cancel answers `409 already_terminal`. After the cancel, no path publishes a result or
//!   artifact for the request and nothing bills it.
//! - Every final outcome stays: the cancellation row is kept, and each request and final outcome is written to
//!   the append-only `audit_log`.

use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::AuditLog;
use melt_pg::Connection;
use serde_json::{json, Value};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};
use crate::executor::{Executor, Inventory, Lookup};
use crate::requests;

/// The cancellation records. One per request; `state` moves only from a pending state to a final one.
pub const DDL: &[&str] = &[
    "create table if not exists service_request_cancellations (
        request_id uuid primary key references service_requests (request_id),
        tenant_id uuid not null references tenants (tenant_id),
        requested_by uuid not null,
        operation_id text check (operation_id is null or operation_id ~ '^op-[0-9a-f-]{36}$'),
        prior_status text not null,
        dispatch_status text,
        state text not null
            check (state in ('cancel_pending', 'cleanup_pending', 'canceled', 'interrupted', 'unknown')),
        executor_status text,
        inventory jsonb,
        attempts integer not null default 0,
        last_error text,
        requested_at timestamptz not null default now(),
        updated_at timestamptz not null default now(),
        finished_at timestamptz,
        audited_at timestamptz,
        check ((finished_at is null) = (state in ('cancel_pending', 'cleanup_pending')))
    )",
    "create index if not exists service_request_cancellations_open
        on service_request_cancellations (updated_at) where finished_at is null",
];

/// True for a cancellation state that still waits on the executor.
pub fn pending(state: &str) -> bool {
    matches!(state, "cancel_pending" | "cleanup_pending")
}

/// True for a request status that only a cancel sets. Such a request takes no new result, artifact, or execution.
pub fn canceling_or_canceled(status: &str) -> bool {
    matches!(
        status,
        "cancel_pending" | "cleanup_pending" | "canceled" | "interrupted"
    )
}

/// What one cancel call did.
pub struct Recorded {
    /// True when this call recorded the cancel. False for a repeat.
    pub new: bool,
    pub state: String,
}

/// Record a cancel of `request_id` for `agent` of `tenant`, in one transaction. A request no executor may hold ends
/// `canceled` at once. One the executor may hold turns `cancel_pending`, and its dispatch record turns `canceling`.
pub fn request(
    c: &mut Connection,
    tenant: &str,
    agent: &str,
    request_id: &str,
    incarnation: Option<&str>,
) -> Result<Recorded, Answer> {
    c.batch_execute("begin").map_err(dave::pg)?;
    match request_locked(c, tenant, agent, request_id, incarnation) {
        Ok(r) => {
            c.batch_execute("commit").map_err(dave::pg)?;
            Ok(r)
        }
        Err(e) => {
            let _ = c.batch_execute("rollback");
            Err(e)
        }
    }
}

fn request_locked(
    c: &mut Connection,
    tenant: &str,
    agent: &str,
    request_id: &str,
    incarnation: Option<&str>,
) -> Result<Recorded, Answer> {
    // Lock order everywhere: the request row, then its dispatch record, then its cancellation row.
    let r = c
        .query(
            "select status from service_requests where request_id = $1::uuid and tenant_id = $2::uuid for update",
            &[Some(request_id), Some(tenant)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Err(dave::not_found());
    };
    let status = row[0].clone().unwrap_or_default();
    let d = c
        .query(
            "select status, operation_id, submit_outcome from service_request_dispatches
             where request_id = $1::uuid for update",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let dispatch = d.rows.first().map(|row| (row[0].clone(), row[1].clone()));
    let operation_id = dispatch.as_ref().and_then(|(_, op)| op.clone());
    if let Some(inc) = incarnation {
        if operation_id.as_deref() != Some(inc) {
            return Err((
                409,
                json!({ "error": "stale_incarnation", "operation_id": operation_id }),
            ));
        }
    }
    let existing = c
        .query(
            "select state from service_request_cancellations where request_id = $1::uuid for update",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    if let Some(row) = existing.rows.first() {
        return Ok(Recorded {
            new: false,
            state: row[0].clone().unwrap_or_default(),
        });
    }
    if status != "queued" && status != "running" {
        return Err((
            409,
            json!({ "error": "already_terminal", "status": status }),
        ));
    }
    let dispatch_status = dispatch.as_ref().and_then(|(s, _)| s.clone());
    // The executor may hold the operation only once a dispatcher claimed it. A pending record never left Platform.
    let downstream = matches!(dispatch_status.as_deref(), Some("claimed" | "submitted"));
    let state = if downstream {
        "cancel_pending"
    } else {
        "canceled"
    };
    c.query(
        "insert into service_request_cancellations (request_id, tenant_id, requested_by, operation_id, prior_status,
            dispatch_status, state, finished_at)
         values ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, case when $7 = 'canceled' then now() end)",
        &[
            Some(request_id),
            Some(tenant),
            Some(agent),
            operation_id.as_deref(),
            Some(&status),
            dispatch_status.as_deref(),
            Some(state),
        ],
    )
    .map_err(dave::pg)?;
    // SCOUT(platform-request-storage-released-and-bounded) EDIT: when `state` is "canceled" (nothing downstream), set
    // `expires_at` on this request and on its `source_snapshots` row here, so retention cleanup releases the
    // snapshot directory and its pin ref.
    // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: when `state` is "canceled" (not downstream),
    // release the request's admission reservation (its usage identity) here, in this transaction, whether or not a
    // dispatch row exists, exactly once. A queued request with no dispatch row yet (the dispatch sweep creates rows
    // lazily) skips the `dispatch_status.is_some()` branch below and would keep its reservation.
    c.query(
        "update service_requests set status = $2 where request_id = $1::uuid",
        &[Some(request_id), Some(state)],
    )
    .map_err(dave::pg)?;
    if downstream {
        // The lease holder loses its token, so none of its later writes lands. The lease expiry stays: until it
        // passes, a submission may still be on its way to the executor.
        c.query(
            "update service_request_dispatches set status = 'canceling', claim_token = null, updated_at = now()
             where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    } else if dispatch_status.is_some() {
        // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: a canceled pending dispatch never runs; its
        // admission reservation is released by the cancel-record marker above, not again here.
        c.query(
            "update service_request_dispatches
             set status = 'canceled', last_error = 'canceled', claim_token = null, claim_expires_at = null,
                 finished_at = now(), updated_at = now()
             where request_id = $1::uuid and status = 'pending'",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    }
    Ok(Recorded {
        new: true,
        state: state.to_string(),
    })
}

/// The request's cancellation as the public API shows it, or `None` when it has none.
pub fn doc(c: &mut Connection, request_id: &str) -> Result<Option<Value>, Answer> {
    let r = c
        .query(
            "select state, operation_id, requested_by::text, prior_status, dispatch_status, executor_status,
                    inventory::text, attempts::text, last_error, requested_at::text, updated_at::text,
                    finished_at::text
             from service_request_cancellations where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(None);
    };
    let text = |i: usize| row[i].clone().map(Value::from).unwrap_or(Value::Null);
    let state = row[0].clone().unwrap_or_default();
    Ok(Some(json!({
        "state": state,
        "final": !pending(&state),
        "incarnation": text(1),
        "requested_by": text(2),
        "prior_status": text(3),
        "dispatch_status_at_cancel": text(4),
        "executor_status": text(5),
        "inventory": row[6].as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(Value::Null),
        "attempts": row[7].as_deref().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0),
        "last_error": text(8),
        "requested_at": text(9),
        "updated_at": text(10),
        "finished_at": text(11),
    })))
}

/// What a step learned that leaves the cancel pending.
struct Still<'a> {
    state: &'a str,
    executor_status: Option<&'a str>,
    inventory: Option<Value>,
    error: Option<String>,
}

/// One reconciliation step for a pending cancel: ask the executor to stop the exact incarnation, look the same ID
/// up, and move the record by what the executor reports. Safe to run from any number of dispatchers at once.
pub fn reconcile(
    c: &mut Connection,
    executor: &dyn Executor,
    request_id: &str,
) -> Result<(), Answer> {
    let r = c
        .query(
            "select k.state, k.operation_id, k.dispatch_status, d.submit_outcome,
                    (d.claim_expires_at is not null and d.claim_expires_at > now())::text
             from service_request_cancellations k
             left join service_request_dispatches d on d.request_id = k.request_id
             where k.request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        // A dispatch record moved to canceling without its cancellation row. Nothing can confirm more than this.
        // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: if this ends the request, release its admission
        // reservation (usage identity) in this transaction.
        c.query(
            "update service_request_dispatches
             set status = 'canceled', last_error = 'cancel_record_missing', claim_token = null,
                 claim_expires_at = null, finished_at = now(), updated_at = now()
             where request_id = $1::uuid and status = 'canceling'",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
        return Ok(());
    };
    if !pending(row[0].as_deref().unwrap_or_default()) {
        return Ok(());
    }
    let Some(op) = row[1].clone() else {
        return finish(c, request_id, "canceled", None, None, None);
    };
    let accepted = row[2].as_deref() == Some("submitted") || row[3].as_deref() == Some("accepted");
    let lease_live = row[4].as_deref() == Some("true");

    // Ask again on every step until the executor confirms. A repeat is harmless, and a cancel lost to a crash or a
    // dropped connection is sent again by the next step.
    let sent = executor.cancel(&op).err();
    c.query(
        "update service_request_cancellations set attempts = attempts + 1, updated_at = now()
         where request_id = $1::uuid and finished_at is null",
        &[Some(request_id)],
    )
    .map_err(dave::pg)?;
    // The sweep visits the least recently touched records first, so an open cancel never starves the others.
    c.query(
        "update service_request_dispatches set updated_at = now()
         where request_id = $1::uuid and status = 'canceling'",
        &[Some(request_id)],
    )
    .map_err(dave::pg)?;

    let still = match executor.query(&op) {
        Err(e) => Still {
            state: "",
            executor_status: None,
            inventory: None,
            error: Some(format!("lookup_failed: {e}")),
        },
        Ok(Lookup::Absent) if lease_live => Still {
            state: "",
            executor_status: None,
            inventory: None,
            error: Some("awaiting_claim_expiry".into()),
        },
        // The executor accepted this incarnation and no longer knows it. Whether it stopped, and what it left
        // behind, cannot be learned.
        Ok(Lookup::Absent) if accepted => {
            return finish(
                c,
                request_id,
                "unknown",
                None,
                None,
                Some("executor_lost_operation"),
            )
        }
        // No submission is in flight and the executor never held it: nothing ran.
        Ok(Lookup::Absent) => return finish(c, request_id, "canceled", None, None, None),
        Ok(Lookup::Found(report)) if report.operation_id != op => Still {
            state: "",
            executor_status: None,
            inventory: None,
            error: Some("executor_named_another_operation".into()),
        },
        Ok(Lookup::Found(report)) => {
            let status = report.status.clone();
            match status.as_str() {
                "queued" | "running" | "canceling" => {
                    let error = sent.map(|e| requests::scrub_secrets_and_paths(&e));
                    return still_pending(
                        c,
                        request_id,
                        Still {
                            state: "cancel_pending",
                            executor_status: Some(&status),
                            inventory: summary(&report.inventory),
                            error,
                        },
                    );
                }
                "canceled" | "succeeded" | "failed" => {
                    let inventory = summary(&report.inventory);
                    let clean = report.inventory.as_ref().is_some_and(Inventory::is_clean);
                    // DEFEAT HOOK (test build only, `defeat.rs`): believe the stop and ignore what survives it.
                    if clean || defeat::on(Hook::AcceptCancelWithSurvivors) {
                        return finish(
                            c,
                            request_id,
                            "interrupted",
                            Some(&status),
                            inventory,
                            None,
                        );
                    }
                    let error = if report.inventory.is_none() {
                        "inventory_missing"
                    } else {
                        "survivors_remain"
                    };
                    return still_pending(
                        c,
                        request_id,
                        Still {
                            state: "cleanup_pending",
                            executor_status: Some(&status),
                            inventory,
                            error: Some(error.into()),
                        },
                    );
                }
                _ => Still {
                    state: "",
                    executor_status: None,
                    inventory: None,
                    error: Some("executor_status_unknown".into()),
                },
            }
        }
    };
    still_pending(c, request_id, still)
}

/// Record what a step learned while the cancel stays pending. An empty `state` keeps the current one.
fn still_pending(c: &mut Connection, request_id: &str, s: Still) -> Result<(), Answer> {
    let inventory = s.inventory.map(|v| v.to_string());
    let state = (!s.state.is_empty()).then_some(s.state);
    c.batch_execute("begin").map_err(dave::pg)?;
    let done = (|| -> Result<(), Answer> {
        c.query(
            "select 1 from service_requests where request_id = $1::uuid for update",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
        let moved = c
            .query(
                "update service_request_cancellations
                 set state = coalesce($2, state), executor_status = coalesce($3, executor_status),
                     inventory = coalesce($4::jsonb, inventory), last_error = $5, updated_at = now()
                 where request_id = $1::uuid and finished_at is null
                 returning state",
                &[
                    Some(request_id),
                    state,
                    s.executor_status,
                    inventory.as_deref(),
                    s.error.as_deref(),
                ],
            )
            .map_err(dave::pg)?;
        if let Some(st) = moved.rows.first().and_then(|r| r[0].clone()) {
            c.query(
                "update service_requests set status = $2
                 where request_id = $1::uuid and status in ('cancel_pending', 'cleanup_pending')",
                &[Some(request_id), Some(&st)],
            )
            .map_err(dave::pg)?;
        }
        Ok(())
    })();
    match done {
        Ok(()) => c.batch_execute("commit").map(|_| ()).map_err(dave::pg),
        Err(e) => {
            let _ = c.batch_execute("rollback");
            Err(e)
        }
    }
}

/// End a pending cancel with its final outcome: the cancellation row, the request, and the dispatch record, in one
/// transaction. A cancel that already ended keeps its outcome.
fn finish(
    c: &mut Connection,
    request_id: &str,
    state: &str,
    executor_status: Option<&str>,
    inventory: Option<Value>,
    error: Option<&str>,
) -> Result<(), Answer> {
    let inventory = inventory.map(|v| v.to_string());
    c.batch_execute("begin").map_err(dave::pg)?;
    let done = (|| -> Result<(), Answer> {
        c.query(
            "select 1 from service_requests where request_id = $1::uuid for update",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
        let moved = c
            .query(
                "update service_request_cancellations
                 set state = $2, executor_status = coalesce($3, executor_status),
                     inventory = coalesce($4::jsonb, inventory), last_error = $5, finished_at = now(),
                     updated_at = now()
                 where request_id = $1::uuid and finished_at is null
                 returning 1",
                &[
                    Some(request_id),
                    Some(state),
                    executor_status,
                    inventory.as_deref(),
                    error,
                ],
            )
            .map_err(dave::pg)?;
        if moved.rows.is_empty() {
            return Ok(());
        }
        // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: the cancel ends here (canceled, interrupted,
        // unknown): release the request's admission reservation (usage identity) in this transaction, exactly once.
        // SCOUT(platform-request-storage-released-and-bounded) EDIT: a cancel that ends (`canceled`, `interrupted`,
        // `unknown`) sets `expires_at` on the request and its snapshot in this same transaction, so cleanup releases them.
        c.query(
            "update service_requests set status = $2 where request_id = $1::uuid",
            &[Some(request_id), Some(state)],
        )
        .map_err(dave::pg)?;
        c.query(
            "update service_request_dispatches
             set status = 'canceled', last_error = $2, claim_token = null, claim_expires_at = null,
                 finished_at = now(), updated_at = now()
             where request_id = $1::uuid and status in ('pending', 'claimed', 'submitted', 'canceling')",
            &[Some(request_id), Some(error.unwrap_or(state))],
        )
        .map_err(dave::pg)?;
        Ok(())
    })();
    match done {
        Ok(()) => c.batch_execute("commit").map(|_| ()).map_err(dave::pg),
        Err(e) => {
            let _ = c.batch_execute("rollback");
            Err(e)
        }
    }
}

/// The most entries of one inventory list Platform keeps.
const MAX_LISTED: usize = 32;

/// What Platform keeps of an inventory: each list's count and the first entries' IDs, scrubbed and bounded.
fn summary(inventory: &Option<Inventory>) -> Option<Value> {
    let inv = inventory.as_ref()?;
    let list = |l: &Option<Vec<Value>>| match l {
        None => Value::Null,
        Some(items) => json!({
            "count": items.len(),
            "ids": items.iter().take(MAX_LISTED).map(|v| {
                let id = v.get("id").and_then(Value::as_str).map(str::to_string)
                    .or_else(|| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| v.to_string());
                let id = requests::scrub_secrets_and_paths(&id);
                Value::from(id.chars().take(128).collect::<String>())
            }).collect::<Vec<_>>(),
        }),
    };
    Some(json!({
        "children": list(&inv.children),
        "credential_grants": list(&inv.credential_grants),
    }))
}

/// Write the audit entry of a cancel this call recorded.
pub fn audit_requested(
    audit: Option<&AuditLog>,
    agent: &str,
    tenant: &str,
    request_id: &str,
    state: &str,
) {
    let Some(log) = audit else {
        return;
    };
    let entry = AuditEntry {
        action: "request.cancel".to_string(),
        actor_id: format!("agent:{agent}"),
        actor_kind: ActorKind::Agent,
        resource_type: "service_requests".to_string(),
        resource_id: request_id.to_string(),
        result: AuditResult::Allowed,
        justification: None,
        on_behalf_of: None,
    };
    let detail = json!({ "tenant_id": tenant, "request_id": request_id, "state": state });
    if let Err(e) = log.record_with_detail(&entry, Some(&detail)) {
        eprintln!("cancel: audit of request {request_id}: {e}");
    }
}

/// Write the audit entry of every final outcome not yet audited, then mark it audited. Each row stays locked from
/// the read to the mark, so two callers never audit one outcome twice. At least once: a crash between the audit
/// write and the commit repeats an entry, and never loses one.
pub fn audit_outcomes(c: &mut Connection, audit: Option<&AuditLog>) -> Result<(), Answer> {
    let Some(log) = audit else {
        return Ok(());
    };
    c.batch_execute("begin").map_err(dave::pg)?;
    match audit_locked(c, log) {
        Ok(()) => c.batch_execute("commit").map(|_| ()).map_err(dave::pg),
        Err(e) => {
            let _ = c.batch_execute("rollback");
            Err(e)
        }
    }
}

fn audit_locked(c: &mut Connection, log: &AuditLog) -> Result<(), Answer> {
    let r = c
        .query(
            "select request_id::text, tenant_id::text, requested_by::text, operation_id, state, prior_status,
                    executor_status, inventory::text, attempts::text, last_error, requested_at::text,
                    finished_at::text
             from service_request_cancellations
             where finished_at is not null and audited_at is null
             order by finished_at limit 64
             for update skip locked",
            &[],
        )
        .map_err(dave::pg)?;
    for row in &r.rows {
        let text = |i: usize| row[i].clone().map(Value::from).unwrap_or(Value::Null);
        let Some(request_id) = row[0].clone() else {
            continue;
        };
        let entry = AuditEntry {
            action: "request.cancel_outcome".to_string(),
            actor_id: "platform:dispatcher".to_string(),
            actor_kind: ActorKind::System,
            resource_type: "service_requests".to_string(),
            resource_id: request_id.clone(),
            result: AuditResult::Allowed,
            justification: None,
            on_behalf_of: row[2].as_deref().map(|a| format!("agent:{a}")),
        };
        let detail = json!({
            "tenant_id": text(1),
            "request_id": request_id,
            "incarnation": text(3),
            "state": text(4),
            "prior_status": text(5),
            "executor_status": text(6),
            "inventory": row[7].as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(Value::Null),
            "attempts": row[8].as_deref().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0),
            "last_error": text(9),
            "requested_at": text(10),
            "finished_at": text(11),
        });
        if let Err(e) = log.record_with_detail(&entry, Some(&detail)) {
            eprintln!("cancel: audit of outcome {request_id}: {e}");
            continue;
        }
        c.query(
            "update service_request_cancellations set audited_at = now() where request_id = $1::uuid",
            &[Some(&request_id)],
        )
        .map_err(dave::pg)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_present_empty_lists_are_clean() {
        assert!(Inventory::empty().is_clean());
        assert!(!Inventory::default().is_clean());
        let child = Inventory {
            children: Some(vec![json!({ "id": "vm-1" })]),
            credential_grants: Some(Vec::new()),
        };
        assert!(!child.is_clean());
        let grant = Inventory {
            children: Some(Vec::new()),
            credential_grants: Some(vec![json!("grant-1")]),
        };
        assert!(!grant.is_clean());
        let half = Inventory {
            children: Some(Vec::new()),
            credential_grants: None,
        };
        assert!(!half.is_clean());
    }

    #[test]
    fn a_summary_keeps_counts_and_bounded_scrubbed_ids() {
        let many: Vec<Value> = (0..40).map(|i| json!({ "id": format!("c{i}") })).collect();
        let inv = Inventory {
            children: Some(many),
            credential_grants: Some(vec![json!("Bearer abcdefghijklmnopqrstuvwxyz0123456789")]),
        };
        let s = summary(&Some(inv)).unwrap();
        assert_eq!(s["children"]["count"], 40);
        assert_eq!(s["children"]["ids"].as_array().unwrap().len(), MAX_LISTED);
        assert!(!s["credential_grants"]["ids"][0]
            .as_str()
            .unwrap()
            .contains("abcdefghijklmnopqrstuvwxyz0123456789"));
        assert_eq!(summary(&None), None);
    }

    #[test]
    fn the_states_split_into_pending_and_final() {
        let states = [
            "cancel_pending",
            "cleanup_pending",
            "canceled",
            "interrupted",
            "unknown",
        ];
        for s in states {
            assert_eq!(pending(s), s == "cancel_pending" || s == "cleanup_pending");
        }
        assert!(canceling_or_canceled("interrupted"));
        assert!(!canceling_or_canceled("unknown"));
        assert!(!canceling_or_canceled("running"));
    }
}
