//! Recurring schedules: `cron_schedules` rows a person writes through the API, fired by a sweep inside the
//! API server (blueprint TQ-P-006, TQ-D-010, TQ-D-011, TQ-X-007).
//!
//! Plan: melt-queue-schedule-sweep. Contract: `docs/design/scheduler.md`, section "Recurring schedules".
//!
//! - A schedule is data. [`Queue::create_schedule`] writes it with the `created_by` of the authenticated user
//!   session that asked for it. An empty `created_by` is refused, and no code path here invents a platform,
//!   root or scheduler identity.
//! - [`Queue::sweep_schedules`] is one tick, one transaction. It locks every due, enabled row with
//!   `FOR UPDATE SKIP LOCKED`, inserts one task per row with the row's `created_by` and the key
//!   `cron:<schedule_id>:<due instant>` (TQ-D-011), and advances `next_fire_at` past `now`. Two API replicas
//!   ticking together fire each window once: the row lock hands it to one of them, and the unique
//!   `(agent_type, idempotency_key)` index rejects a second insert for the same window. A failed insert rolls
//!   the advance back, so the next tick retries the same window. A stopped API fires once on return, not once
//!   per missed window.
//! - A disabled person's schedule does not fire. [`Queue::sweep_schedules_skipping`] asks the app, through a
//!   [`DisabledCheck`], about each due row's `created_by`, and leaves a disabled person's row due and unadvanced.
//!   It fires once on the first tick after they are enabled again (feature melt-queue-sweep-skips-disabled-accounts).
//! - The clock is an argument (Unix seconds), so a test never sleeps. [`run_sweep_loop`] is the bounded-interval
//!   loop the API server hosts, reading the wall clock.
//! - The schedule grammar is the one the retired `melt-runtime` schedule source used, moved here as the only
//!   library for `next_fire_at`: `every <n>s` (aligned to the Unix epoch) or `daily HH:MM`, in UTC or a fixed
//!   offset. Real cron expressions and named zones are refused, never guessed.

use crate::{
    valid_agent_type, valid_created_by, valid_job_type, validate_payload, Queue, QueueError,
};
use melt_pg::{PgError, Rows, Transaction};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SCHEDULE_DDL: &str = "CREATE TABLE IF NOT EXISTS cron_schedules (
        id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
        agent_type       TEXT NOT NULL CHECK (agent_type ~ '^[a-z0-9_]{1,40}$'),
        job_type         TEXT NOT NULL CHECK (job_type ~ '^[a-z0-9_.-]{1,64}$'),
        payload_template JSONB NOT NULL DEFAULT '{}',
        cron_expr        TEXT NOT NULL CHECK (length(cron_expr) BETWEEN 1 AND 64),
        timezone         TEXT NOT NULL DEFAULT 'UTC' CHECK (length(timezone) BETWEEN 1 AND 8),
        created_by       TEXT NOT NULL CHECK (length(btrim(created_by)) BETWEEN 1 AND 256),
        enabled          BOOLEAN NOT NULL DEFAULT true,
        last_fired_at    TIMESTAMPTZ,
        next_fire_at     TIMESTAMPTZ NOT NULL,
        created_at       TIMESTAMPTZ NOT NULL DEFAULT now()
    )";
pub const SCHEDULE_INDEX_DDL: &str =
    "CREATE INDEX IF NOT EXISTS cron_schedules_due ON cron_schedules (next_fire_at) WHERE enabled";

/// The job type of Melt's scheduled database backup (`melt/docs/design/deploy.md`, "Scheduled backup"). A schedule
/// with this job type fires one backup task per window. The worker that serves the schedule's agent type runs it with
/// `melt-cli`'s backup handler, which names the same value.
pub const DB_BACKUP_JOB_TYPE: &str = "melt.db_backup";

/// Most due schedules one tick fires. The rest wait for the next tick.
pub const MAX_PER_TICK: usize = 500;
/// The longest interval [`run_sweep_loop`] accepts. A zero interval is refused too.
pub const MAX_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

// ---- grammar: timezone and spec --------------------------------------------------------------------

/// Supported timezones: `UTC`, `Z`, and fixed offsets `+HH:MM` / `-HH:MM` (to 14 hours). A named zone has
/// daylight saving rules and needs a timezone database, which is not a dependency: it is refused, never
/// guessed. Returns the offset from UTC in seconds.
pub fn parse_timezone(tz: &str) -> Result<i64, QueueError> {
    if tz == "UTC" || tz == "Z" {
        return Ok(0);
    }
    let b = tz.as_bytes();
    if b.len() == 6 && (b[0] == b'+' || b[0] == b'-') && b[3] == b':' {
        if let (Ok(h), Ok(m)) = (tz[1..3].parse::<i64>(), tz[4..6].parse::<i64>()) {
            if tz[1..3].bytes().all(|c| c.is_ascii_digit())
                && tz[4..6].bytes().all(|c| c.is_ascii_digit())
                && h <= 14
                && m < 60
                && (h < 14 || m == 0)
            {
                let s = h * 3600 + m * 60;
                return Ok(if b[0] == b'-' { -s } else { s });
            }
        }
        return Err(QueueError::Invalid(format!(
            "timezone offset out of range: {tz}"
        )));
    }
    Err(QueueError::Invalid(format!(
        "timezone {tz:?} unsupported: only UTC and fixed offsets (no daylight saving rules)"
    )))
}

/// `every <n>s` (aligned to the Unix epoch) or `daily HH:MM` (local time in the schedule's fixed offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleSpec {
    Every { secs: u64 },
    DailyAt { hour: u8, minute: u8 },
}

pub fn parse_spec(s: &str) -> Result<ScheduleSpec, QueueError> {
    if let Some(n) = s.strip_prefix("every ").and_then(|r| r.strip_suffix('s')) {
        return match n.parse::<u64>() {
            Ok(secs)
                if n.bytes().all(|c| c.is_ascii_digit()) && (1..=31_536_000).contains(&secs) =>
            {
                Ok(ScheduleSpec::Every { secs })
            }
            _ => Err(QueueError::Invalid(
                "interval must be 1 to 31536000 seconds".into(),
            )),
        };
    }
    if let Some(t) = s.strip_prefix("daily ") {
        if t.len() == 5 && t.as_bytes()[2] == b':' {
            if let (Ok(hour), Ok(minute)) = (t[..2].parse::<u8>(), t[3..].parse::<u8>()) {
                if hour < 24 && minute < 60 {
                    return Ok(ScheduleSpec::DailyAt { hour, minute });
                }
            }
        }
        return Err(QueueError::Invalid(
            "daily time must be HH:MM, 00:00 to 23:59".into(),
        ));
    }
    Err(QueueError::Invalid(format!(
        "schedule {s:?} unsupported: use `every <n>s` or `daily HH:MM` (no cron expressions)"
    )))
}

/// The first instant of `spec` in the fixed offset `offset` strictly after `now` (Unix seconds).
pub fn next_after(spec: ScheduleSpec, offset: i64, now: i64) -> i64 {
    let (period, phase) = match spec {
        ScheduleSpec::Every { secs } => (secs as i128, 0i128),
        ScheduleSpec::DailyAt { hour, minute } => {
            (86_400, hour as i128 * 3600 + minute as i128 * 60)
        }
    };
    // Instants are t = k * period + phase - offset. The first k with t > now.
    let shift = phase - offset as i128;
    let k = (now as i128 - shift).div_euclid(period) + 1;
    (k * period + shift) as i64
}

/// RFC 3339 in UTC at one-second precision, as TQ-D-011 keys need: `2026-11-04T03:00:00Z`.
pub fn rfc3339_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The idempotency key of the task a schedule fires for the window due at `due` (TQ-D-011).
pub fn fire_key(schedule_id: &str, due: i64) -> String {
    format!("cron:{schedule_id}:{}", rfc3339_utc(due))
}

fn require_uuid(s: &str) -> Result<(), QueueError> {
    let ok = s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    if ok {
        Ok(())
    } else {
        Err(QueueError::Invalid("schedule id must be a UUID".into()))
    }
}

// ---- schedule rows ---------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NewSchedule<'a> {
    /// The user id from the caller's authenticated user session. Every task the schedule fires carries it as
    /// `created_by` (TQ-P-006). Never a platform, root or scheduler identity.
    pub created_by: &'a str,
    pub agent_type: &'a str,
    pub job_type: &'a str,
    /// Copied as the payload of every task. Opaque ids only (TQ-P-002).
    pub payload_template: &'a Value,
    /// `every <n>s` or `daily HH:MM`.
    pub cron_expr: &'a str,
    /// `UTC` or a fixed offset such as `+02:00`.
    pub timezone: &'a str,
}

/// One task a tick fired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fired {
    pub schedule_id: String,
    /// None when the key already existed: another tick fired this window first.
    pub task_id: Option<String>,
    pub idempotency_key: String,
    pub created_by: String,
    /// The window that was due (Unix seconds).
    pub due: i64,
    /// The new `next_fire_at` (Unix seconds).
    pub next: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleTick {
    pub fired: Vec<Fired>,
    /// Ids of due schedules left due because the app reported their `created_by` disabled.
    pub skipped: Vec<String>,
    /// The W3C `traceparent` of this tick's sweep span: a new trace per tick. Every task the tick fired carries it,
    /// so each worker's task span is a child of the sweep span. An `on_tick` that records spans records this one.
    pub traceparent: Option<String>,
}

/// Test hooks for the sweep. Off in every real caller.
#[derive(Debug, Default)]
pub(crate) struct SweepHooks {
    /// Defeat run: a nonce in the key and no transaction or row lock around the tick.
    defeat_exactly_once: bool,
    /// Every tick waits here after it reads the due rows.
    pause_after_select: Option<Arc<Barrier>>,
    /// Defeat run: `create_schedule_in` and `set_schedule_enabled_in` ignore the caller's transaction and write on
    /// a pooled connection of their own.
    defeat_caller_tx: bool,
    /// Defeat run: the sweep ignores the app's disabled-account check.
    defeat_disabled_check: bool,
}

impl Queue {
    /// Write a schedule on behalf of the person in `s.created_by`, on a pooled connection of its own, committed
    /// alone. Its first window is the first instant after `now` (Unix seconds). Everything is checked before the
    /// row is written. Returns the schedule id. An app that writes its audit row with the schedule uses
    /// [`Queue::create_schedule_in`] instead.
    pub fn create_schedule(&self, s: &NewSchedule<'_>, now: i64) -> Result<String, QueueError> {
        let mut c = self.pool.get(self.wait)?;
        create_schedule_with(s, now, |sql, params| c.query(sql, params))
    }

    /// [`Queue::create_schedule`] on the caller's open transaction, with the same validation: both run one
    /// implementation. The row commits or rolls back with `tx`, so an app's audit row and the schedule it records
    /// land together or not at all.
    pub fn create_schedule_in(
        &self,
        tx: &mut Transaction<'_>,
        s: &NewSchedule<'_>,
        now: i64,
    ) -> Result<String, QueueError> {
        if self.sweep_hooks.defeat_caller_tx {
            return self.create_schedule(s, now);
        }
        create_schedule_with(s, now, |sql, params| tx.query(sql, params))
    }

    /// Enable or disable a schedule, in a transaction of its own. A disabled schedule does not fire. Enabling sets
    /// `next_fire_at` to the first instant after `now`, so windows that passed while it was off are not fired. An
    /// app that writes its audit row with the change uses [`Queue::set_schedule_enabled_in`] instead.
    pub fn set_schedule_enabled(
        &self,
        id: &str,
        enabled: bool,
        now: i64,
    ) -> Result<(), QueueError> {
        require_uuid(id)?;
        let mut c = self.pool.get(self.wait)?;
        c.transaction(|tx| {
            set_schedule_enabled_with(id, enabled, now, |sql, params| tx.query(sql, params))
        })
    }

    /// [`Queue::set_schedule_enabled`] on the caller's open transaction, with the same validation: both run one
    /// implementation. The row lock is held until `tx` ends, and the change commits or rolls back with it.
    pub fn set_schedule_enabled_in(
        &self,
        tx: &mut Transaction<'_>,
        id: &str,
        enabled: bool,
        now: i64,
    ) -> Result<(), QueueError> {
        if self.sweep_hooks.defeat_caller_tx {
            return self.set_schedule_enabled(id, enabled, now);
        }
        set_schedule_enabled_with(id, enabled, now, |sql, params| tx.query(sql, params))
    }

    /// One sweep tick at `now` (Unix seconds), in one transaction: fire every due enabled schedule once and
    /// advance it past `now`. On any error nothing is fired and nothing advances. It fires for every person; an
    /// app that disables accounts uses [`Queue::sweep_schedules_skipping`].
    pub fn sweep_schedules(&self, now: i64) -> Result<ScheduleTick, QueueError> {
        self.sweep_schedules_skipping(now, &|_: &str| false)
    }

    /// [`Queue::sweep_schedules`] that asks the app, through `is_disabled`, whether each due row's `created_by`
    /// is disabled (TQ-P-006). A row whose person is disabled makes no task and is not advanced: it stays due and
    /// is listed in [`ScheduleTick::skipped`]. The first tick after the person is enabled again fires it once,
    /// for the window it was due at, and advances it past `now`, so no window that passed while they were
    /// disabled fires on its own. `is_disabled` runs inside the tick's transaction while the row is locked, so it
    /// must be quick. An app that cannot tell should report the person disabled: the row then waits for a later
    /// tick and fires nothing in their name. Skipped rows do not count against [`MAX_PER_TICK`].
    pub fn sweep_schedules_skipping(
        &self,
        now: i64,
        is_disabled: &dyn Fn(&str) -> bool,
    ) -> Result<ScheduleTick, QueueError> {
        let defeat = self.sweep_hooks.defeat_exactly_once;
        let mut c = self.pool.get(self.wait)?;
        if !defeat {
            c.batch_execute("begin")?;
        }
        let now_s = now.to_string();
        let result = (|| {
            let lock = if defeat {
                ""
            } else {
                " for update skip locked"
            };
            let mut tick = ScheduleTick {
                traceparent: Some(melt_quic::TraceContext::new_root().traceparent()),
                ..ScheduleTick::default()
            };
            let traceparent = tick
                .traceparent
                .clone()
                .filter(|_| !self.defeat_traceparent());
            let mut first = true;
            loop {
                let room = MAX_PER_TICK - tick.fired.len();
                let limit = room.to_string();
                let skipped_json = Value::from(tick.skipped.clone()).to_string();
                let due = c.query(
                    &format!(
                        "select id::text, agent_type, job_type, payload_template::text, cron_expr, timezone, created_by,
                                extract(epoch from next_fire_at)::bigint::text
                         from cron_schedules where enabled and next_fire_at <= to_timestamp($1::bigint)
                           and id::text not in (select jsonb_array_elements_text($3::jsonb))
                         order by next_fire_at limit $2::int{lock}"
                    ),
                    &[Some(&now_s), Some(&limit), Some(&skipped_json)],
                )?;
                if first {
                    if let Some(b) = &self.sweep_hooks.pause_after_select {
                        b.wait();
                    }
                    first = false;
                }
                let mut skipped_now = false;
                for row in &due.rows {
                    let col = |i: usize| {
                        row[i]
                            .clone()
                            .ok_or_else(|| QueueError::Invalid("null schedule column".into()))
                    };
                    let id = col(0)?;
                    let created_by = col(6)?;
                    if !valid_created_by(&created_by) {
                        return Err(QueueError::Invalid(format!(
                            "schedule {id} has no created_by; it is not fired"
                        )));
                    }
                    if !self.sweep_hooks.defeat_disabled_check && is_disabled(&created_by) {
                        tick.skipped.push(id);
                        skipped_now = true;
                        continue;
                    }
                    tick.fired.push(self.fire_row(
                        &mut c,
                        defeat,
                        &now_s,
                        now,
                        row,
                        traceparent.as_deref(),
                    )?);
                }
                // A full batch with skipped rows in it may have hidden due rows behind them: read again past the
                // skipped ones. A short batch saw every due row.
                if !skipped_now || due.rows.len() < room || tick.fired.len() >= MAX_PER_TICK {
                    break;
                }
            }
            Ok(tick)
        })();
        match result {
            Ok(tick) => {
                if !defeat {
                    c.batch_execute("commit")?;
                }
                Ok(tick)
            }
            Err(e) => {
                if !defeat {
                    let _ = c.batch_execute("rollback");
                }
                Err(e)
            }
        }
    }

    /// Fire one due row read by the sweep: insert its task with the row's `created_by` and advance the row past
    /// `now`.
    fn fire_row(
        &self,
        c: &mut melt_pg::Connection,
        defeat: bool,
        now_s: &str,
        now: i64,
        row: &[Option<String>],
        traceparent: Option<&str>,
    ) -> Result<Fired, QueueError> {
        let col = |i: usize| {
            row[i]
                .clone()
                .ok_or_else(|| QueueError::Invalid("null schedule column".into()))
        };
        let (id, agent_type, job_type, payload) = (col(0)?, col(1)?, col(2)?, col(3)?);
        let created_by = col(6)?;
        let spec = parse_spec(&col(4)?)?;
        let offset = parse_timezone(&col(5)?)?;
        let due_at: i64 = col(7)?
            .parse()
            .map_err(|_| QueueError::Invalid("bad next_fire_at".into()))?;
        let next = next_after(spec, offset, now);
        let key = fire_key(&id, due_at);
        let key_sql = if defeat {
            "$4 || ':' || gen_random_uuid()::text"
        } else {
            "$4"
        };
        // Without a traceparent the insert names no traceparent column, like `enqueue_with`.
        let (trace_col, trace_val, params) = match traceparent {
            Some(_) => (", traceparent", ", $6", 6),
            None => ("", "", 5),
        };
        let inserted = c.query(
            &format!(
                "insert into task_queue (agent_type, job_type, payload, idempotency_key, created_by{trace_col})
                 values ($1, $2, $3::jsonb, {key_sql}, $5{trace_val})
                 on conflict (agent_type, idempotency_key) do nothing returning id::text"
            ),
            &[
                Some(agent_type.as_str()),
                Some(&job_type),
                Some(&payload),
                Some(&key),
                Some(&created_by),
                traceparent,
            ][..params],
        )?;
        let task_id = inserted.rows.first().and_then(|r| r[0].clone());
        let (next_s, due_s) = (next.to_string(), due_at.to_string());
        let guard = if defeat {
            ""
        } else {
            " and next_fire_at = to_timestamp($4::bigint)"
        };
        let advanced = c.query(
            &format!(
                "update cron_schedules set last_fired_at = to_timestamp($2::bigint),
                        next_fire_at = to_timestamp($3::bigint)
                 where id = $1::uuid and ($4::bigint is not null){guard}"
            ),
            &[Some(&id), Some(now_s), Some(&next_s), Some(&due_s)],
        )?;
        if !defeat && advanced.affected() != Some(1) {
            return Err(QueueError::InvalidTransition(
                "schedule changed under its row lock",
            ));
        }
        Ok(Fired {
            schedule_id: id,
            task_id,
            idempotency_key: key,
            created_by,
            due: due_at,
            next,
        })
    }

    /// Defeat-run hook: the sweep ignores the app's disabled-account check and fires every due row. Used only by
    /// the test that shows the disabled-account assertions fail without the check.
    #[doc(hidden)]
    pub fn defeat_schedule_disabled_check_for_test(&mut self) {
        self.sweep_hooks.defeat_disabled_check = true;
    }
    /// Defeat-run hook: put a random nonce in each fire key and drop the transaction and row lock around a
    /// tick. Used only by the test that shows the exactly-once assertions fail without them.
    #[doc(hidden)]
    pub fn defeat_schedule_exactly_once_for_test(&mut self) {
        self.sweep_hooks.defeat_exactly_once = true;
    }

    /// Defeat-run hook: the `_in` schedule writes take a pooled connection of their own instead of the caller's
    /// transaction. Used only by the test that shows the rollback assertion fails without the caller's transaction.
    #[doc(hidden)]
    pub fn defeat_schedule_writes_in_caller_tx_for_test(&mut self) {
        self.sweep_hooks.defeat_caller_tx = true;
    }

    /// Test hook: every tick waits on `barrier` after it reads the due rows, so two sweepers can be made to
    /// overlap.
    #[doc(hidden)]
    pub fn pause_sweep_after_select_for_test(&mut self, barrier: Arc<Barrier>) {
        self.sweep_hooks.pause_after_select = Some(barrier);
    }
}

/// The one implementation of [`Queue::create_schedule`] and [`Queue::create_schedule_in`]. `run` sends a statement
/// on whichever connection or transaction the caller chose.
fn create_schedule_with(
    s: &NewSchedule<'_>,
    now: i64,
    mut run: impl FnMut(&str, &[Option<&str>]) -> Result<Rows, PgError>,
) -> Result<String, QueueError> {
    if !valid_created_by(s.created_by) {
        return Err(QueueError::Invalid(
            "a schedule needs the created_by of the person who configured it (1 to 256 characters)"
                .into(),
        ));
    }
    if !valid_agent_type(s.agent_type) {
        return Err(QueueError::Invalid(
            "agent type must be 1 to 40 characters of a-z, 0-9, and _".into(),
        ));
    }
    if !valid_job_type(s.job_type) {
        return Err(QueueError::Invalid(
            "job type must be 1 to 64 characters of a-z, 0-9, _, ., and -".into(),
        ));
    }
    validate_payload(s.payload_template)?;
    let spec = parse_spec(s.cron_expr)?;
    let offset = parse_timezone(s.timezone)?;
    let next = next_after(spec, offset, now).to_string();
    let payload = s.payload_template.to_string();
    let r = run(
        "insert into cron_schedules (agent_type, job_type, payload_template, cron_expr, timezone, created_by, next_fire_at)
         values ($1, $2, $3::jsonb, $4, $5, $6, to_timestamp($7::bigint)) returning id::text",
        &[
            Some(s.agent_type),
            Some(s.job_type),
            Some(&payload),
            Some(s.cron_expr),
            Some(s.timezone),
            Some(s.created_by),
            Some(&next),
        ],
    )?;
    r.rows
        .first()
        .and_then(|row| row[0].clone())
        .ok_or_else(|| QueueError::Invalid("insert returned no id".into()))
}

/// The one implementation of [`Queue::set_schedule_enabled`] and [`Queue::set_schedule_enabled_in`]. `run` must be
/// inside a transaction, because the row lock taken here has to last until the update.
fn set_schedule_enabled_with(
    id: &str,
    enabled: bool,
    now: i64,
    mut run: impl FnMut(&str, &[Option<&str>]) -> Result<Rows, PgError>,
) -> Result<(), QueueError> {
    require_uuid(id)?;
    let r = run(
        "select cron_expr, timezone from cron_schedules where id = $1::uuid for update",
        &[Some(id)],
    )?;
    let Some(row) = r.rows.first() else {
        return Err(QueueError::Invalid("no such schedule".into()));
    };
    let spec = parse_spec(row[0].as_deref().unwrap_or_default())?;
    let offset = parse_timezone(row[1].as_deref().unwrap_or_default())?;
    let next = next_after(spec, offset, now).to_string();
    let flag = enabled.to_string();
    run(
        "update cron_schedules set enabled = $2::boolean,
                next_fire_at = case when $2::boolean and not enabled then to_timestamp($3::bigint) else next_fire_at end
         where id = $1::uuid",
        &[Some(id), Some(&flag), Some(&next)],
    )?;
    Ok(())
}

/// The API server's schedule sweep: one [`Queue::sweep_schedules`] tick every `interval` on the wall clock,
/// until `stop` is set. Each result goes to `on_tick`; a failed tick is retried on the next one. A zero
/// interval, or one longer than [`MAX_SWEEP_INTERVAL`], is refused before the first tick.
pub fn run_sweep_loop(
    queue: &Queue,
    interval: Duration,
    stop: &AtomicBool,
    on_tick: impl FnMut(Result<ScheduleTick, QueueError>),
) -> Result<(), QueueError> {
    run_sweep_loop_with_clock(queue, interval, stop, &wall_clock, on_tick)
}

/// The clock a sweep reads, in Unix seconds. [`wall_clock`] in every real caller. A test hands a fixed clock it
/// advances, so a window comes due without a wait (feature melt-scheduled-backup-hosting-and-native).
pub type SweepClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The wall clock in Unix seconds.
pub fn wall_clock() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// [`run_sweep_loop`] with the clock as an argument: each tick sweeps at `clock()`. The interval still paces the
/// ticks on the wall clock.
pub fn run_sweep_loop_with_clock(
    queue: &Queue,
    interval: Duration,
    stop: &AtomicBool,
    clock: &dyn Fn() -> i64,
    on_tick: impl FnMut(Result<ScheduleTick, QueueError>),
) -> Result<(), QueueError> {
    run_sweep_loop_skipping_with_clock(queue, interval, stop, clock, &|_: &str| false, on_tick)
}

/// The app's answer to "is this person disabled?", asked of each due schedule's `created_by` by
/// [`Queue::sweep_schedules_skipping`]. `true` means the person is disabled and the row waits (TQ-P-006).
pub type DisabledCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// [`run_sweep_loop_with_clock`] whose every tick is [`Queue::sweep_schedules_skipping`] with `is_disabled`.
pub fn run_sweep_loop_skipping_with_clock(
    queue: &Queue,
    interval: Duration,
    stop: &AtomicBool,
    clock: &dyn Fn() -> i64,
    is_disabled: &dyn Fn(&str) -> bool,
    mut on_tick: impl FnMut(Result<ScheduleTick, QueueError>),
) -> Result<(), QueueError> {
    check_interval(interval)?;
    let slice = interval.min(Duration::from_millis(200));
    while !stop.load(Ordering::SeqCst) {
        on_tick(queue.sweep_schedules_skipping(clock(), is_disabled));
        let mut waited = Duration::ZERO;
        while waited < interval && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(slice);
            waited += slice;
        }
    }
    Ok(())
}

/// A sweep interval must be bounded and nonzero.
pub fn check_interval(interval: Duration) -> Result<(), QueueError> {
    if interval.is_zero() || interval > MAX_SWEEP_INTERVAL {
        return Err(QueueError::Invalid(format!(
            "sweep interval must be more than zero and at most {} seconds",
            MAX_SWEEP_INTERVAL.as_secs()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timezones_are_utc_or_fixed_offsets() {
        assert_eq!(parse_timezone("UTC").unwrap(), 0);
        assert_eq!(parse_timezone("Z").unwrap(), 0);
        assert_eq!(parse_timezone("+05:30").unwrap(), 19_800);
        assert_eq!(parse_timezone("-08:00").unwrap(), -28_800);
        for tz in [
            "America/New_York",
            "EST",
            "+15:00",
            "+14:30",
            "+5:30",
            "+05:60",
            "+-1:00",
            "",
        ] {
            assert!(parse_timezone(tz).is_err(), "{tz}");
        }
    }

    #[test]
    fn specs_are_every_or_daily_and_never_cron() {
        assert_eq!(
            parse_spec("every 300s").unwrap(),
            ScheduleSpec::Every { secs: 300 }
        );
        assert_eq!(
            parse_spec("daily 03:30").unwrap(),
            ScheduleSpec::DailyAt {
                hour: 3,
                minute: 30
            }
        );
        for s in [
            "*/5 * * * *",
            "0 * * * *",
            "every 0s",
            "every +5s",
            "every 5m",
            "daily 24:00",
            "daily 3:30",
            "weekly",
        ] {
            assert!(parse_spec(s).is_err(), "{s}");
        }
    }

    #[test]
    fn next_instant_is_strictly_after_now() {
        let every = ScheduleSpec::Every { secs: 300 };
        assert_eq!(next_after(every, 0, 0), 300);
        assert_eq!(next_after(every, 0, 299), 300);
        assert_eq!(
            next_after(every, 0, 300),
            600,
            "the boundary second itself is not after it"
        );
        assert_eq!(next_after(every, 0, -1), 0);
        // daily 03:30 at +02:00 is 01:30 UTC.
        let daily = ScheduleSpec::DailyAt {
            hour: 3,
            minute: 30,
        };
        assert_eq!(next_after(daily, 7200, 0), 5400);
        assert_eq!(next_after(daily, 7200, 5400), 86_400 + 5400);
        // daily 00:00 at -08:00 is 08:00 UTC.
        let midnight = ScheduleSpec::DailyAt { hour: 0, minute: 0 };
        assert_eq!(next_after(midnight, -28_800, 0), 28_800);
    }

    #[test]
    fn keys_use_rfc3339_utc_seconds() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(1_793_761_200), "2026-11-04T03:00:00Z");
        assert_eq!(rfc3339_utc(-1), "1969-12-31T23:59:59Z");
        assert_eq!(
            fire_key("550e8400-e29b-41d4-a716-446655440000", 0),
            "cron:550e8400-e29b-41d4-a716-446655440000:1970-01-01T00:00:00Z"
        );
    }

    #[test]
    fn created_by_must_name_a_person() {
        assert!(valid_created_by("user-a"));
        for bad in ["", "   ", "a\nb", &"x".repeat(257)] {
            assert!(!valid_created_by(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_backup_job_type_is_a_valid_job_type() {
        assert!(valid_job_type(DB_BACKUP_JOB_TYPE));
    }

    #[test]
    fn a_zero_or_unbounded_sweep_interval_is_refused() {
        assert!(check_interval(Duration::ZERO).is_err());
        assert!(check_interval(MAX_SWEEP_INTERVAL + Duration::from_secs(1)).is_err());
        assert!(check_interval(Duration::from_secs(30)).is_ok());
    }
}
