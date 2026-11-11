//! Worker registration, activity reports and the atomic drain gate (docs/design/scheduler.md, "Capacity, idle, and drain").
//!
//! The API server owns this table, as it owns the queue. A worker registers once per incarnation. The scheduler
//! reads its authenticated activity to decide idleness, and drains a worker through [`Queue::begin_drain`].
//!
//! The gate is one row lock. [`Queue::claim_as`] takes `FOR SHARE` on the worker's row inside the transaction
//! that claims. [`Queue::begin_drain`] updates that row, so it waits for every claim in flight and every later
//! claim sees `draining` and is refused. The acknowledgment is read after the update commits, so it names a claim
//! that raced the drain request.
//!
//! Missing or stale activity means unknown, never idle. Neither a report nor a drain proves that an effect did or
//! did not happen. Forced drain makes owned claims eligible for the sweep and says nothing about their effects.

use crate::{channel_for, require_uuid, valid_agent_type, Queue, QueueError};

// SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: `worker_registry` has no tenant column either, so
// `list_workers` and `idle_workers` answer by agent type alone. Same decision as `QUEUE_DDL` in lib.rs.
/// Idempotent DDL for the registry. Appended to `QUEUE_DDL`.
pub const REGISTRY_DDL: &str = "CREATE TABLE IF NOT EXISTS worker_registry (
        worker_id        TEXT PRIMARY KEY CHECK (length(worker_id) BETWEEN 1 AND 128),
        agent_type       TEXT NOT NULL CHECK (agent_type ~ '^[a-z0-9_]{1,40}$'),
        incarnation      TEXT NOT NULL CHECK (length(incarnation) BETWEEN 1 AND 128),
        state            TEXT NOT NULL DEFAULT 'starting'
                         CHECK (state IN ('starting', 'accepting', 'draining', 'stopped')),
        slots            INTEGER NOT NULL CHECK (slots BETWEEN 1 AND 64),
        free_slots       INTEGER NOT NULL DEFAULT 0 CHECK (free_slots >= 0),
        activity_seq     BIGINT NOT NULL DEFAULT 0,
        reported_claims  TEXT NOT NULL DEFAULT '',
        registered_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
        reported_at      TIMESTAMPTZ,
        idle_since       TIMESTAMPTZ,
        drain_started_at TIMESTAMPTZ
    )";
pub const REGISTRY_INDEX_DDL: &str =
    "CREATE INDEX IF NOT EXISTS worker_registry_type ON worker_registry (agent_type, state)";

const IN_FLIGHT: &str = "('claimed', 'running', 'submitting')";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Starting,
    Accepting,
    Draining,
    Stopped,
}

impl WorkerState {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkerState::Starting => "starting",
            WorkerState::Accepting => "accepting",
            WorkerState::Draining => "draining",
            WorkerState::Stopped => "stopped",
        }
    }

    fn parse(s: &str) -> Result<WorkerState, QueueError> {
        match s {
            "starting" => Ok(WorkerState::Starting),
            "accepting" => Ok(WorkerState::Accepting),
            "draining" => Ok(WorkerState::Draining),
            "stopped" => Ok(WorkerState::Stopped),
            _ => Err(QueueError::Invalid("unknown worker state".into())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration<'a> {
    pub agent_type: &'a str,
    /// The replica ID the scheduler allocated. Unique per replica.
    pub worker_id: &'a str,
    /// Immutable ID of this start of the replica. A second incarnation under the same worker ID is refused.
    pub incarnation: &'a str,
    pub slots: u32,
}

/// What a worker may say about itself. A worker cannot report `stopped`, and a report never reopens a drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportedState {
    Starting,
    Accepting,
    Draining,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityReport<'a> {
    pub worker_id: &'a str,
    pub incarnation: &'a str,
    /// Strictly increasing per incarnation. A replayed or reordered report is refused.
    pub seq: u64,
    pub state: ReportedState,
    pub claim_ids: &'a [String],
    pub free_slots: u32,
}

/// The API's answer to a report: its own state for the worker, and where the two views of the claims differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityAck {
    pub state: WorkerState,
    /// Claims the worker reported that the queue does not show as live for it.
    pub unknown_to_queue: Vec<String>,
    /// Live claims the queue shows for the worker that it did not report.
    pub missing_from_report: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainAck {
    pub state: WorkerState,
    /// Every live claim the worker holds once the gate is closed, including one that raced the request.
    pub owned_claims: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainOutcome {
    /// Claims that were still live. They are eligible for the sweep now. Their effects are not known undone.
    pub abandoned: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRecord {
    pub worker_id: String,
    pub agent_type: String,
    pub incarnation: String,
    pub state: WorkerState,
    pub slots: u32,
    pub free_slots: u32,
    pub activity_seq: u64,
    pub reported_claims: Vec<String>,
    /// None until the first report. Beyond the scheduler's stale limit this means unknown.
    pub report_age_secs: Option<u64>,
}

fn check_ids(worker_id: &str, incarnation: &str) -> Result<(), QueueError> {
    let ok = |s: &str| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control);
    if ok(worker_id) && ok(incarnation) {
        Ok(())
    } else {
        Err(QueueError::Invalid(
            "worker id and incarnation must be 1 to 128 printable characters".into(),
        ))
    }
}

fn split_claims(s: &str) -> Vec<String> {
    s.split(',')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_num<T: std::str::FromStr>(s: Option<&str>) -> Result<T, QueueError> {
    s.and_then(|v| v.parse().ok())
        .ok_or_else(|| QueueError::Invalid("bad number in registry row".into()))
}

impl Queue {
    /// Register a worker incarnation. Repeating the same registration is a no-op. A different incarnation under
    /// a registered worker ID is refused: the scheduler allocates a new ID for a new replica.
    pub fn register_worker(&self, r: &Registration<'_>) -> Result<(), QueueError> {
        if !valid_agent_type(r.agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        check_ids(r.worker_id, r.incarnation)?;
        if r.slots == 0 || r.slots > 64 {
            return Err(QueueError::Invalid("slots must be 1 to 64".into()));
        }
        // SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: if the decision is a tenant column, the worker_registry insert below writes it,
        // and the repeat-registration check (`select agent_type, incarnation, state ... where worker_id = $1`) compares it.
        // `Registration<'a>` gains the field.
        let slots = r.slots.to_string();
        let mut c = self.pool.get(self.wait)?;
        let inserted = c.query(
            "insert into worker_registry (worker_id, agent_type, incarnation, slots) values ($1, $2, $3, $4::int) on conflict (worker_id) do nothing returning worker_id",
            &[Some(r.worker_id), Some(r.agent_type), Some(r.incarnation), Some(&slots)],
        )?;
        if !inserted.rows.is_empty() {
            return Ok(());
        }
        let existing = c.query(
            "select agent_type, incarnation, state from worker_registry where worker_id = $1",
            &[Some(r.worker_id)],
        )?;
        match existing.rows.first() {
            Some(row)
                if row[0].as_deref() == Some(r.agent_type)
                    && row[1].as_deref() == Some(r.incarnation)
                    && row[2].as_deref() != Some("stopped") =>
            {
                Ok(())
            }
            _ => Err(QueueError::NotAccepting(
                "worker id is registered to another incarnation or is stopped",
            )),
        }
    }

    /// Record an authenticated activity report. The caller (the API layer) has authenticated the worker.
    pub fn report_activity(&self, r: &ActivityReport<'_>) -> Result<ActivityAck, QueueError> {
        check_ids(r.worker_id, r.incarnation)?;
        for id in r.claim_ids {
            require_uuid(id)?;
        }
        let seq = i64::try_from(r.seq)
            .map_err(|_| QueueError::Invalid("sequence out of range".into()))?
            .to_string();
        let claims = r.claim_ids.join(",");
        let free = r.free_slots.to_string();
        let reported = match r.state {
            ReportedState::Starting => "starting",
            ReportedState::Accepting => "accepting",
            ReportedState::Draining => "draining",
        };
        let mut c = self.pool.get(self.wait)?;
        let updated = c.query(
            "update worker_registry set
                 state = case when state = 'draining' then 'draining'
                              when $4 = 'draining' then 'draining'
                              when $4 = 'accepting' then 'accepting'
                              else state end,
                 drain_started_at = case when state <> 'draining' and $4 = 'draining' then now() else drain_started_at end,
                 activity_seq = $3::bigint, reported_claims = $5, free_slots = least($6::int, slots),
                 reported_at = now(),
                 idle_since = case when $5 = '' then coalesce(idle_since, now()) else null end
             where worker_id = $1 and incarnation = $2 and state <> 'stopped' and activity_seq < $3::bigint
             returning state",
            &[Some(r.worker_id), Some(r.incarnation), Some(&seq), Some(reported), Some(&claims), Some(&free)],
        )?;
        let Some(state) = updated.rows.first().and_then(|row| row[0].as_deref()) else {
            return Err(QueueError::NotAccepting(
                "unknown worker, wrong incarnation, stopped worker, or stale sequence",
            ));
        };
        let state = WorkerState::parse(state)?;
        let owned = self.live_claims(r.worker_id)?;
        let unknown_to_queue = r
            .claim_ids
            .iter()
            .filter(|id| !owned.contains(id))
            .cloned()
            .collect();
        let missing_from_report = owned
            .into_iter()
            .filter(|id| !r.claim_ids.contains(id))
            .collect();
        Ok(ActivityAck {
            state,
            unknown_to_queue,
            missing_from_report,
        })
    }

    fn live_claims(&self, worker_id: &str) -> Result<Vec<String>, QueueError> {
        let rows = self.pool.get(self.wait)?.query(
            &format!("select id::text from task_queue where claimed_by = $1 and status in {IN_FLIGHT} and claim_expires_at > now() order by id"),
            &[Some(worker_id)],
        )?;
        Ok(rows.rows.into_iter().filter_map(|r| r[0].clone()).collect())
    }

    /// Close the worker's claim gate. After this returns, [`Queue::claim_as`] refuses the worker, and the
    /// acknowledgment lists every claim it holds, including one that won a race with this call. Repeating it is safe.
    pub fn begin_drain(&self, worker_id: &str, incarnation: &str) -> Result<DrainAck, QueueError> {
        check_ids(worker_id, incarnation)?;
        let updated = self.pool.get(self.wait)?.query(
            "update worker_registry set state = 'draining', drain_started_at = coalesce(drain_started_at, now())
             where worker_id = $1 and incarnation = $2 and state in ('starting', 'accepting', 'draining')
             returning state",
            &[Some(worker_id), Some(incarnation)],
        )?;
        let Some(row) = updated.rows.first() else {
            return Err(QueueError::NotAccepting(
                "unknown worker, wrong incarnation, or stopped worker",
            ));
        };
        let state = WorkerState::parse(row[0].as_deref().unwrap_or(""))?;
        Ok(DrainAck {
            state,
            owned_claims: self.live_claims(worker_id)?,
        })
    }

    /// End a drain. Without `forced` it refuses while the worker still holds a live claim. With `forced`, the
    /// grace has expired: live claims are made eligible for the sweep and returned. The sweep and the claim
    /// token decide what happens to them. This call does not say their effects were undone.
    pub fn finish_drain(
        &self,
        worker_id: &str,
        incarnation: &str,
        forced: bool,
    ) -> Result<DrainOutcome, QueueError> {
        check_ids(worker_id, incarnation)?;
        let mut c = self.pool.get(self.wait)?;
        c.batch_execute("begin")?;
        let result = (|| {
            let row = c.query(
                "select state from worker_registry where worker_id = $1 and incarnation = $2 for update",
                &[Some(worker_id), Some(incarnation)],
            )?;
            if row.rows.first().and_then(|r| r[0].as_deref()) != Some("draining") {
                return Err(QueueError::NotAccepting(
                    "worker is not draining under this incarnation",
                ));
            }
            let live = c.query(
                &format!("select id::text from task_queue where claimed_by = $1 and status in {IN_FLIGHT} and claim_expires_at > now() order by id for update"),
                &[Some(worker_id)],
            )?;
            let ids: Vec<String> = live.rows.into_iter().filter_map(|r| r[0].clone()).collect();
            if !ids.is_empty() && !forced {
                return Err(QueueError::NotAccepting("worker still holds live claims"));
            }
            if !ids.is_empty() {
                c.query(
                    &format!("update task_queue set claim_expires_at = now() - interval '1 second', updated_at = now() where claimed_by = $1 and status in {IN_FLIGHT} and claim_expires_at > now()"),
                    &[Some(worker_id)],
                )?;
            }
            c.query(
                "update worker_registry set state = 'stopped', reported_claims = '', free_slots = 0 where worker_id = $1",
                &[Some(worker_id)],
            )?;
            Ok(DrainOutcome { abandoned: ids })
        })();
        match &result {
            Ok(_) => {
                c.batch_execute("commit")?;
            }
            Err(_) => {
                let _ = c.batch_execute("rollback");
            }
        }
        result
    }

    // SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: query filters by agent_type alone; add tenant if
    // the decision is a tenant column.
    /// Workers of a type that are provably idle: accepting, reporting recently, no claim in their last report,
    /// no live claim in the queue, and idle for at least `idle_after_secs`. A silent worker is never listed.
    pub fn idle_workers(
        &self,
        agent_type: &str,
        idle_after_secs: u32,
        stale_after_secs: u32,
    ) -> Result<Vec<String>, QueueError> {
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        let (idle, stale) = (idle_after_secs.to_string(), stale_after_secs.to_string());
        let rows = self.pool.get(self.wait)?.query(
            &format!("select w.worker_id from worker_registry w
             where w.agent_type = $1 and w.state = 'accepting' and w.reported_claims = ''
               and w.reported_at > now() - make_interval(secs => $3::int)
               and w.idle_since <= now() - make_interval(secs => $2::int)
               and not exists (select 1 from task_queue t where t.claimed_by = w.worker_id and t.status in {IN_FLIGHT} and t.claim_expires_at > now())
             order by w.worker_id"),
            &[Some(agent_type), Some(&idle), Some(&stale)],
        )?;
        Ok(rows.rows.into_iter().filter_map(|r| r[0].clone()).collect())
    }

    // SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: query filters by agent_type alone; add tenant if
    // the decision is a tenant column.
    pub fn list_workers(&self, agent_type: &str) -> Result<Vec<WorkerRecord>, QueueError> {
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        let rows = self.pool.get(self.wait)?.query(
            "select worker_id, agent_type, incarnation, state, slots::text, free_slots::text, activity_seq::text, reported_claims,
                    (extract(epoch from now() - reported_at))::bigint::text
             from worker_registry where agent_type = $1 order by worker_id",
            &[Some(agent_type)],
        )?;
        rows.rows
            .iter()
            .map(|r| {
                Ok(WorkerRecord {
                    worker_id: r[0].clone().unwrap_or_default(),
                    agent_type: r[1].clone().unwrap_or_default(),
                    incarnation: r[2].clone().unwrap_or_default(),
                    state: WorkerState::parse(r[3].as_deref().unwrap_or(""))?,
                    slots: parse_num(r[4].as_deref())?,
                    free_slots: parse_num(r[5].as_deref())?,
                    activity_seq: parse_num(r[6].as_deref())?,
                    reported_claims: split_claims(r[7].as_deref().unwrap_or("")),
                    report_age_secs: r[8].as_deref().and_then(|v| v.parse().ok()),
                })
            })
            .collect()
    }

    // SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: the wake channel is `task_queue_<agent_type>` (channel_for) and the worker_registry
    // check below is by agent type alone, so a worker hears another tenant's wakes on a shared queue. Scope both if the
    // decision is a tenant column.
    /// The LISTEN channel a registered worker may hear. A draining, stopped, unknown or foreign worker gets none.
    /// A wake is a hint to claim, never authority to execute.
    pub fn authorize_wake(
        &self,
        agent_type: &str,
        worker_id: &str,
        incarnation: &str,
    ) -> Result<String, QueueError> {
        let channel = channel_for(agent_type)?;
        check_ids(worker_id, incarnation)?;
        let rows = self.pool.get(self.wait)?.query(
            "select 1 from worker_registry where worker_id = $1 and incarnation = $2 and agent_type = $3 and state in ('starting', 'accepting')",
            &[Some(worker_id), Some(incarnation), Some(agent_type)],
        )?;
        if rows.rows.is_empty() {
            return Err(QueueError::NotAccepting(
                "worker is not registered for this type or is not accepting",
            ));
        }
        Ok(channel)
    }

    // SCOUT(melt-queue-tenant-scope-scout) EDIT: decision pending: the runnable check below reads task_queue by agent_type alone; add the tenant if
    // the decision is a tenant column. api.rs handle_wake calls it.
    /// True when at least one pending task for `agent_type` is runnable now (`run_after <= now()`).
    /// Queried by the authenticated wake transport after `LISTEN` is established on connect or reconnect
    /// so notifications fired before `LISTEN` never strand runnable work at `min=0` or across outages.
    pub fn has_runnable(&self, agent_type: &str) -> Result<bool, QueueError> {
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        let rows = self.pool.get(self.wait)?.query(
            "select 1 from task_queue where status = 'pending' and agent_type = $1 and run_after <= now() limit 1",
            &[Some(agent_type)],
        )?;
        Ok(!rows.rows.is_empty())
    }

    /// Verify that a task transition call comes from the registered incarnation and worker that owns the claim.
    /// If the claim already expired or was released by a forced drain (`claimed_by` is null), this returns `Ok(())`
    /// so the subsequent token-guarded update returns `QueueError::InvalidTransition` and triggers handler cancellation.
    pub fn verify_claim_owner(
        &self,
        task_id: &str,
        agent_type: &str,
        worker_id: &str,
        incarnation: &str,
    ) -> Result<(), QueueError> {
        require_uuid(task_id)?;
        if !valid_agent_type(agent_type) {
            return Err(QueueError::Invalid("bad agent type".into()));
        }
        if worker_id.is_empty() || worker_id.len() > 128 {
            return Err(QueueError::Invalid("bad worker id".into()));
        }
        let mut c = self.pool.get(self.wait)?;
        if !incarnation.is_empty() {
            check_ids(worker_id, incarnation)?;
            let reg = c.query(
                "select agent_type, incarnation from worker_registry where worker_id = $1",
                &[Some(worker_id)],
            )?;
            let Some(row) = reg.rows.first() else {
                return Err(QueueError::NotAccepting("worker is not registered"));
            };
            if row[0].as_deref() != Some(agent_type) || row[1].as_deref() != Some(incarnation) {
                return Err(QueueError::NotAccepting(
                    "wrong incarnation or agent type for this worker",
                ));
            }
        }
        let task = c.query(
            "select agent_type, claimed_by from task_queue where id = $1::uuid",
            &[Some(task_id)],
        )?;
        if let Some(row) = task.rows.first() {
            if row[0].as_deref() != Some(agent_type) {
                return Err(QueueError::NotAccepting(
                    "task belongs to another agent type",
                ));
            }
            if let Some(owner) = row[1].as_deref() {
                if owner != worker_id {
                    return Err(QueueError::NotAccepting(
                        "task is claimed by another worker",
                    ));
                }
            }
        }
        Ok(())
    }
}
