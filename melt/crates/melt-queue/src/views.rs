//! Per-type filtered views (blueprint TQ-D-004). The API server reads task status and pending counts for one agent
//! type through `task_queue_view_<type>`, which filters by type and leaves out every sensitive column. Adding an agent
//! type means creating its view. That is deliberate friction: a new type is an architectural decision.
//!
//! Columns in a view: id, agent_type, job_type, status, payload, priority, attempts, max_attempts, run_after, created_at.
//! Left out: claim_token, claimed_by, claimed_at, claim_expires_at, last_error, idempotency_key.

use crate::{require_uuid, valid_agent_type, Queue, QueueError};
use melt_pg::escape::{quote_ident, quote_literal};
use melt_pg::Connection;
use serde_json::Value;

pub const VIEW_COLUMNS: &[&str] = &[
    "id",
    "agent_type",
    "job_type",
    "status",
    "payload",
    "priority",
    "attempts",
    "max_attempts",
    "run_after",
    "created_at",
];

pub fn view_name(agent_type: &str) -> Result<String, QueueError> {
    if !valid_agent_type(agent_type) {
        return Err(QueueError::Invalid(
            "agent type must be 1 to 40 characters of a-z, 0-9, and _".into(),
        ));
    }
    Ok(format!("task_queue_view_{agent_type}"))
}

// SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: the view `task_queue_view_<type>` filters by agent_type alone and `view_name` names
// it by type alone; a tenant column needs a tenant filter or a per-tenant view here, or the pending_count tenant filter
// has nothing to read.
/// Create, or refresh, the view for `agent_type` and let `app_role` read it. Run as the admin in the app database.
pub fn create_type_view(
    admin: &mut Connection,
    agent_type: &str,
    app_role: &str,
) -> Result<(), QueueError> {
    let name = quote_ident(&view_name(agent_type)?).map_err(|_| bad())?;
    let role = quote_ident(app_role).map_err(|_| bad())?;
    let ty = quote_literal(agent_type).map_err(|_| bad())?;
    admin.batch_execute(&format!(
        "CREATE OR REPLACE VIEW {name} WITH (security_barrier = true) AS SELECT {} FROM task_queue WHERE agent_type = {ty}",
        VIEW_COLUMNS.join(", ")
    ))?;
    admin.batch_execute(&format!("GRANT SELECT ON {name} TO {role}"))?;
    Ok(())
}

fn bad() -> QueueError {
    QueueError::Invalid("bad identifier".into())
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskView {
    pub id: String,
    pub job_type: String,
    pub status: String,
    pub payload: Value,
    pub priority: i16,
    pub attempts: u32,
    pub max_attempts: u32,
}

impl Queue {
    fn require_view(&self, agent_type: &str) -> Result<String, QueueError> {
        let name = view_name(agent_type)?;
        let quoted = quote_ident(&name).map_err(|_| bad())?;
        let r = self
            .pool
            .get(self.wait)?
            .query("select to_regclass($1)::text", &[Some(&quoted)])?;
        if r.rows.first().and_then(|row| row[0].as_ref()).is_none() {
            return Err(QueueError::Invalid(format!(
                "agent type {agent_type:?} has no view, so it is not a registered type"
            )));
        }
        Ok(quoted)
    }

    /// One task as its agent type may see it. A task of another type is not found, whatever its id.
    pub fn task_view(&self, agent_type: &str, id: &str) -> Result<Option<TaskView>, QueueError> {
        require_uuid(id)?;
        let view = self.require_view(agent_type)?;
        let r = self.pool.get(self.wait)?.query(
            &format!("select id::text, job_type, status, payload::text, priority::text, attempts::text, max_attempts::text from {view} where id = $1::uuid"),
            &[Some(id)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let col = |i: usize| {
            row[i]
                .clone()
                .ok_or_else(|| QueueError::Invalid("null column".into()))
        };
        let num = |i: usize| -> Result<i64, QueueError> {
            col(i)?
                .parse()
                .map_err(|_| QueueError::Invalid("bad number".into()))
        };
        Ok(Some(TaskView {
            id: col(0)?,
            job_type: col(1)?,
            status: col(2)?,
            payload: serde_json::from_str(&col(3)?)
                .map_err(|_| QueueError::Invalid("stored payload is not JSON".into()))?,
            priority: num(4)? as i16,
            attempts: num(5)? as u32,
            max_attempts: num(6)? as u32,
        }))
    }

    // SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: controller read of task_queue by agent type view
    // only; add tenant filter if the decision is a tenant column.
    /// How many tasks of this type wait to be claimed now. What a heartbeat tells a worker of the type.
    pub fn pending_count(&self, agent_type: &str) -> Result<u64, QueueError> {
        let view = self.require_view(agent_type)?;
        let r = self.pool.get(self.wait)?.query(
            &format!(
                "select count(*)::text from {view} where status = 'pending' and run_after <= now()"
            ),
            &[],
        )?;
        r.rows[0][0]
            .as_deref()
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| QueueError::Invalid("bad count".into()))
    }
}
