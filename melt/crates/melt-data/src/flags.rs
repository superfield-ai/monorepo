//! Feature flags as database rows, and the four-stage pruning pipeline they drive (blueprint PRUNE-P-003, PRUNE-P-004,
//! PRUNE-P-005, PRUNE-P-007, PRUNE-D-003, PRUNE-C-002, PRUNE-C-004, PRUNE-C-005, PRUNE-C-006).
//!
//! Stage two creates a flag that is enabled, with a notice date and a scheduled disable date at least 30 days later.
//! Stage three is the scheduler flipping it to disabled on that date, unless a complaint made since the notice is still
//! unresolved. Stage four is code removal, allowed only after the silence period with no unresolved complaint, and the
//! flag is then archived, never deleted. A person resolves a complaint with `resolve_escalation`, or sets a new schedule
//! with `reschedule`, which also moves the notice date so older complaints no longer count. Every change writes an append-only
//! event in the same transaction as the change, so a state without its history cannot exist.
//!
//! Times are unix seconds. Only a human with the `flags:write` scope changes a flag. The scheduler is the one exception,
//! and it can only do what the schedule already says.

use melt_pg::{Connection, PgError, Pool};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub const SCOPE_WRITE: &str = "flags:write";
pub const MIN_NOTICE_DAYS: u64 = 30;
pub const MIN_SILENCE_DAYS: u64 = 30;
const DAY: u64 = 86_400;

/// True when a complaint made at or after `notice_at` has no `escalation_resolved` event after it. `{name}` and
/// `{notice}` are SQL expressions for the flag's name and notice time.
fn unresolved_escalation(name: &str, notice: &str) -> String {
    format!(
        "exists (select 1 from feature_flag_events e where e.name = {name} and e.action = 'escalation' and e.at >= {notice}
           and not exists (select 1 from feature_flag_events r where r.name = e.name and r.action = 'escalation_resolved' and r.id > e.id))"
    )
}

pub const FLAGS_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS feature_flags (
        name                TEXT PRIMARY KEY CHECK (name ~ '^[a-z][a-z0-9_.-]{0,63}$'),
        state               TEXT NOT NULL CHECK (state IN ('enabled', 'disabled', 'archived')),
        owner               TEXT NOT NULL CHECK (length(owner) BETWEEN 1 AND 128),
        created_at          BIGINT NOT NULL,
        notice_at           BIGINT NOT NULL,
        scheduled_disable_at BIGINT,
        disabled_at         BIGINT,
        removal_eligible_at BIGINT,
        silence_days        INTEGER NOT NULL CHECK (silence_days >= 30),
        CHECK (scheduled_disable_at IS NULL OR scheduled_disable_at >= notice_at + 30 * 86400),
        CHECK (state <> 'disabled' OR (disabled_at IS NOT NULL AND removal_eligible_at IS NOT NULL))
    )",
    "CREATE TABLE IF NOT EXISTS feature_flag_events (
        id      BIGSERIAL PRIMARY KEY,
        name    TEXT NOT NULL,
        action  TEXT NOT NULL CHECK (action IN ('created', 'disabled', 'reenabled', 'escalation', 'escalation_resolved', 'rescheduled', 'archived')),
        actor   TEXT NOT NULL,
        at      BIGINT NOT NULL,
        detail  TEXT
    )",
    // A table made before `escalation_resolved` and `rescheduled` existed carries the narrower check. Widen it, so
    // the same program converges every starting point. No row changes.
    "DO $widen$ BEGIN
        IF EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'feature_flag_events_action_check'
                   AND pg_get_constraintdef(oid) NOT LIKE '%escalation_resolved%') THEN
            ALTER TABLE feature_flag_events DROP CONSTRAINT feature_flag_events_action_check;
            ALTER TABLE feature_flag_events ADD CONSTRAINT feature_flag_events_action_check
                CHECK (action IN ('created', 'disabled', 'reenabled', 'escalation', 'escalation_resolved', 'rescheduled', 'archived'));
        END IF;
    END $widen$",
    "CREATE INDEX IF NOT EXISTS feature_flag_events_name ON feature_flag_events (name, id)",
    "CREATE OR REPLACE FUNCTION flags_immutable() RETURNS trigger AS $$
     BEGIN RAISE EXCEPTION 'feature flag rows are never deleted and history is append-only'; END $$ LANGUAGE plpgsql",
    "CREATE OR REPLACE TRIGGER feature_flags_no_delete BEFORE DELETE ON feature_flags FOR EACH ROW EXECUTE FUNCTION flags_immutable()",
    "CREATE OR REPLACE TRIGGER feature_flag_events_append_only BEFORE UPDATE OR DELETE ON feature_flag_events FOR EACH ROW EXECUTE FUNCTION flags_immutable()",
];

/// Layer-two DDL. Run as the admin in the app database.
pub fn apply(admin: &mut Connection) -> Result<(), PgError> {
    for sql in FLAGS_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

/// Who is asking. Only a human with the write scope may change a flag.
#[derive(Debug, Clone)]
pub struct Approver {
    pub id: String,
    pub human: bool,
    pub scopes: Vec<String>,
}

#[derive(Debug)]
pub enum FlagError {
    Forbidden(&'static str),
    Invalid(&'static str),
    NotFound,
    /// The move is not allowed from the flag's current state.
    WrongState(&'static str),
    /// Code removal is not allowed yet, and why.
    RemovalBlocked(RemovalBlock),
    Pg(PgError),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum RemovalBlock {
    /// The flag is not disabled, so no silence period has started.
    NotDisabled,
    /// The silence period has not passed.
    SilenceRunning,
    /// A complaint made since the notice is still unresolved.
    Escalated,
}

impl fmt::Display for FlagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlagError::Forbidden(m) | FlagError::Invalid(m) | FlagError::WrongState(m) => {
                f.write_str(m)
            }
            FlagError::NotFound => f.write_str("no such flag"),
            FlagError::RemovalBlocked(b) => write!(f, "code removal is blocked: {b:?}"),
            FlagError::Pg(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FlagError {}

impl From<PgError> for FlagError {
    fn from(e: PgError) -> Self {
        FlagError::Pg(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flag {
    pub name: String,
    pub state: String,
    pub owner: String,
    pub notice_at: u64,
    pub scheduled_disable_at: Option<u64>,
    pub disabled_at: Option<u64>,
    pub removal_eligible_at: Option<u64>,
    pub silence_days: u32,
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct Flags {
    pool: Pool,
    clock: Clock,
    wait: Duration,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn require(who: &Approver) -> Result<(), FlagError> {
    if !who.human {
        return Err(FlagError::Forbidden("only a person changes a feature flag"));
    }
    if !who.scopes.iter().any(|s| s == SCOPE_WRITE) {
        return Err(FlagError::Forbidden("missing flags:write scope"));
    }
    if who.id.is_empty() {
        return Err(FlagError::Forbidden("an approver needs an id"));
    }
    Ok(())
}

impl Flags {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> Flags {
        Flags {
            pool,
            clock: Arc::new(now_secs),
            wait: Duration::from_secs(5),
        }
    }

    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Flags {
        self.clock = Arc::new(clock);
        self
    }

    /// Run `body` in a transaction on one connection. It commits on success and rolls back on any error.
    fn tx<T>(
        &self,
        body: impl FnOnce(&mut Connection) -> Result<T, FlagError>,
    ) -> Result<T, FlagError> {
        let mut c = self.pool.get(self.wait)?;
        c.batch_execute("begin")?;
        let out = body(&mut c);
        match &out {
            Ok(_) => {
                if let Err(e) = c.batch_execute("commit") {
                    let _ = c.batch_execute("rollback");
                    return Err(e.into());
                }
            }
            Err(_) => {
                let _ = c.batch_execute("rollback");
            }
        }
        out
    }

    fn event(
        c: &mut Connection,
        name: &str,
        action: &str,
        actor: &str,
        at: u64,
        detail: Option<&str>,
    ) -> Result<(), FlagError> {
        c.query(
            "insert into feature_flag_events (name, action, actor, at, detail) values ($1, $2, $3, $4::bigint, $5)",
            &[Some(name), Some(action), Some(actor), Some(&at.to_string()), detail],
        )?;
        Ok(())
    }

    /// Stage two: put a feature behind an enabled flag with its notice date and its scheduled disable date.
    pub fn create_deprecation(
        &self,
        who: &Approver,
        name: &str,
        owner: &str,
        notice_at: u64,
        scheduled_disable_at: u64,
        silence_days: u32,
    ) -> Result<(), FlagError> {
        require(who)?;
        if scheduled_disable_at < notice_at.saturating_add(MIN_NOTICE_DAYS * DAY) {
            return Err(FlagError::Invalid(
                "the disable date must be at least 30 days after the notice",
            ));
        }
        if u64::from(silence_days) < MIN_SILENCE_DAYS {
            return Err(FlagError::Invalid("the silence period is at least 30 days"));
        }
        let now = (self.clock)();
        if notice_at < now {
            return Err(FlagError::Invalid("notice date cannot be in the past"));
        }
        self.tx(|c| {
            let r = c.query(
                "insert into feature_flags (name, state, owner, created_at, notice_at, scheduled_disable_at, silence_days) values ($1, 'enabled', $2, $3::bigint, $4::bigint, $5::bigint, $6::int) on conflict (name) do nothing",
                &[Some(name), Some(owner), Some(&now.to_string()), Some(&notice_at.to_string()), Some(&scheduled_disable_at.to_string()), Some(&silence_days.to_string())],
            )
            .map_err(|_| FlagError::Invalid("bad flag name or owner"))?;
            if r.affected() != Some(1) {
                return Err(FlagError::WrongState("a flag with this name already exists"));
            }
            Self::event(c, name, "created", &who.id, now, Some(&format!("disable at {scheduled_disable_at}")))
        })
    }

    /// The gate every feature-gated route asks. An unknown flag is an error, so a typo never opens a feature.
    pub fn is_enabled(&self, name: &str) -> Result<bool, FlagError> {
        match self.get(name)? {
            Some(f) => Ok(f.state == "enabled"),
            None => Err(FlagError::NotFound),
        }
    }

    pub fn get(&self, name: &str) -> Result<Option<Flag>, FlagError> {
        let r = self.pool.get(self.wait)?.query(
            "select name, state, owner, notice_at::text, scheduled_disable_at::text, disabled_at::text, removal_eligible_at::text, silence_days::text from feature_flags where name = $1",
            &[Some(name)],
        )?;
        let Some(row) = r.rows.first() else {
            return Ok(None);
        };
        let text = |i: usize| row[i].clone().unwrap_or_default();
        let num = |i: usize| row[i].as_deref().and_then(|v| v.parse::<u64>().ok());
        Ok(Some(Flag {
            name: text(0),
            state: text(1),
            owner: text(2),
            notice_at: num(3).unwrap_or(0),
            scheduled_disable_at: num(4),
            disabled_at: num(5),
            removal_eligible_at: num(6),
            silence_days: num(7).unwrap_or(0) as u32,
        }))
    }

    /// Stage three. Disable every enabled flag whose date has come, and start its silence period. A flag with an
    /// unresolved complaint made since its notice stays enabled until a person resolves the complaint or reschedules it.
    /// Safe to run at any time and from many processes. Returns the flags it flipped.
    pub fn run_scheduled(&self) -> Result<Vec<String>, FlagError> {
        let now = (self.clock)();
        self.tx(|c| {
            let blocked = unresolved_escalation("feature_flags.name", "feature_flags.notice_at");
            let r = c.query(
                &format!("update feature_flags set state = 'disabled', disabled_at = $1::bigint, removal_eligible_at = $1::bigint + silence_days::bigint * 86400
                 where state = 'enabled' and scheduled_disable_at is not null and scheduled_disable_at <= $1::bigint and not {blocked} returning name"),
                &[Some(&now.to_string())],
            )?;
            let names: Vec<String> = r.rows.into_iter().filter_map(|row| row[0].clone()).collect();
            for n in &names {
                Self::event(c, n, "disabled", "scheduler", now, None)?;
            }
            Ok(names)
        })
    }

    /// Undo a disable during the silence period, as one update and no deployment. The old schedule is cleared.
    pub fn reenable(&self, who: &Approver, name: &str) -> Result<(), FlagError> {
        require(who)?;
        let now = (self.clock)();
        self.tx(|c| {
            let r = c.query(
                "update feature_flags set state = 'enabled', disabled_at = null, removal_eligible_at = null, scheduled_disable_at = null where name = $1 and state = 'disabled'",
                &[Some(name)],
            )?;
            if r.affected() != Some(1) {
                return Err(FlagError::WrongState("only a disabled flag can be re-enabled"));
            }
            Self::event(c, name, "reenabled", &who.id, now, None)
        })
    }

    /// Set a new schedule for an enabled flag, for example after `reenable` cleared the old one. The notice date moves
    /// too, so a complaint made before the new notice no longer counts. The same 30 day rules as `create_deprecation` apply.
    pub fn reschedule(
        &self,
        who: &Approver,
        name: &str,
        notice_at: u64,
        scheduled_disable_at: u64,
    ) -> Result<(), FlagError> {
        require(who)?;
        if scheduled_disable_at < notice_at.saturating_add(MIN_NOTICE_DAYS * DAY) {
            return Err(FlagError::Invalid(
                "the disable date must be at least 30 days after the notice",
            ));
        }
        let now = (self.clock)();
        if notice_at < now {
            return Err(FlagError::Invalid("notice date cannot be in the past"));
        }
        self.tx(|c| {
            let r = c.query(
                "update feature_flags set notice_at = $2::bigint, scheduled_disable_at = $3::bigint where name = $1 and state = 'enabled'",
                &[Some(name), Some(&notice_at.to_string()), Some(&scheduled_disable_at.to_string())],
            )?;
            if r.affected() != Some(1) {
                return Err(FlagError::WrongState("only an enabled flag can be rescheduled"));
            }
            Self::event(c, name, "rescheduled", &who.id, now, Some(&format!("notice {notice_at}, disable at {scheduled_disable_at}")))
        })
    }

    /// Resolve every complaint recorded so far on a flag. A complaint blocks disabling and code removal until a person
    /// resolves it, with a note saying why it is settled.
    pub fn resolve_escalation(
        &self,
        who: &Approver,
        name: &str,
        note: &str,
    ) -> Result<(), FlagError> {
        require(who)?;
        if note.trim().is_empty() || note.len() > 2000 {
            return Err(FlagError::Invalid(
                "resolving a complaint needs a note of up to 2000 characters",
            ));
        }
        let now = (self.clock)();
        self.tx(|c| {
            let row = c.query(
                "select notice_at::text from feature_flags where name = $1 for update",
                &[Some(name)],
            )?;
            let notice = row.rows.first().ok_or(FlagError::NotFound)?[0]
                .clone()
                .unwrap_or_default();
            let open = c.query(
                &format!(
                    "select 1 where {}",
                    unresolved_escalation("$1", "$2::bigint")
                ),
                &[Some(name), Some(&notice)],
            )?;
            if open.rows.is_empty() {
                return Err(FlagError::WrongState("there is no unresolved complaint"));
            }
            Self::event(c, name, "escalation_resolved", &who.id, now, Some(note))
        })
    }

    /// Record a complaint. While one stands unresolved since the notice, the flag is not disabled and code removal is blocked.
    pub fn escalate(&self, who: &Approver, name: &str, detail: &str) -> Result<(), FlagError> {
        require(who)?;
        if detail.trim().is_empty() || detail.len() > 2000 {
            return Err(FlagError::Invalid(
                "an escalation needs a description of up to 2000 characters",
            ));
        }
        let now = (self.clock)();
        self.tx(|c| {
            let row = c.query(
                "select name from feature_flags where name = $1 for update",
                &[Some(name)],
            )?;
            if row.rows.is_empty() {
                return Err(FlagError::NotFound);
            }
            Self::event(c, name, "escalation", &who.id, now, Some(detail))
        })
    }

    /// Stage four gate: may the code behind this flag be removed now?
    pub fn removal_check(&self, name: &str) -> Result<(), FlagError> {
        let flag = self.get(name)?.ok_or(FlagError::NotFound)?;
        self.removal_verdict(&flag)
    }

    fn removal_verdict(&self, flag: &Flag) -> Result<(), FlagError> {
        let (Some(_disabled_at), Some(eligible)) = (flag.disabled_at, flag.removal_eligible_at)
        else {
            return Err(FlagError::RemovalBlocked(RemovalBlock::NotDisabled));
        };
        if flag.state != "disabled" {
            return Err(FlagError::RemovalBlocked(RemovalBlock::NotDisabled));
        }
        if (self.clock)() < eligible {
            return Err(FlagError::RemovalBlocked(RemovalBlock::SilenceRunning));
        }
        let r = self.pool.get(self.wait)?.query(
            &format!(
                "select 1 where {}",
                unresolved_escalation("$1", "$2::bigint")
            ),
            &[Some(&flag.name), Some(&flag.notice_at.to_string())],
        )?;
        if !r.rows.is_empty() {
            return Err(FlagError::RemovalBlocked(RemovalBlock::Escalated));
        }
        Ok(())
    }

    /// Stage four, done: the removal PR merged. The row stays as `archived` so the history keeps its subject.
    pub fn archive(&self, who: &Approver, name: &str) -> Result<(), FlagError> {
        require(who)?;
        let now = (self.clock)();
        self.tx(|c| {
            let current = c.query(
                "select state, notice_at::text, removal_eligible_at::text from feature_flags where name = $1 for update",
                &[Some(name)],
            )?;
            let row = current.rows.first().ok_or(FlagError::NotFound)?;
            if row[0].as_deref() != Some("disabled") {
                return Err(FlagError::RemovalBlocked(RemovalBlock::NotDisabled));
            }
            let notice_at = row[1].as_deref().and_then(|n| n.parse::<u64>().ok())
                .ok_or(FlagError::RemovalBlocked(RemovalBlock::NotDisabled))?;
            let eligible = row[2].as_deref().and_then(|n| n.parse::<u64>().ok())
                .ok_or(FlagError::RemovalBlocked(RemovalBlock::NotDisabled))?;
            if now < eligible {
                return Err(FlagError::RemovalBlocked(RemovalBlock::SilenceRunning));
            }
            let complaints = c.query(
                &format!("select 1 where {}", unresolved_escalation("$1", "$2::bigint")),
                &[Some(name), Some(&notice_at.to_string())],
            )?;
            if !complaints.rows.is_empty() {
                return Err(FlagError::RemovalBlocked(RemovalBlock::Escalated));
            }
            let r = c.query(
                "update feature_flags set state = 'archived' where name = $1 and state = 'disabled'",
                &[Some(name)],
            )?;
            if r.affected() != Some(1) {
                return Err(FlagError::WrongState("the flag changed while archiving"));
            }
            Self::event(c, name, "archived", &who.id, now, None)
        })
    }

    /// The history of one flag, oldest first, as `action:actor`.
    pub fn history(&self, name: &str) -> Result<Vec<String>, FlagError> {
        let r = self.pool.get(self.wait)?.query(
            "select action || ':' || actor from feature_flag_events where name = $1 order by id",
            &[Some(name)],
        )?;
        Ok(r.rows
            .into_iter()
            .filter_map(|row| row[0].clone())
            .collect())
    }
}
