//! Layer three: versioned, expand-then-contract migrations (DATA-D-013, DATA-D-014, DEPLOY-D-009, DEPLOY-P-010).
//!
//! A migration has an id (`NNN_description`), a compatibility checklist with five boxes and a rollback note,
//! a pre-check, idempotent `up` statements, and a post-check. The runner refuses a list with an unchecked
//! box or a missing rollback note before it touches the database. It runs pending migrations in numeric order,
//! and a migration is recorded only after its post-check passes.
//!
//! By default each migration runs in one transaction with its post-check and its record, so a failed
//! post-check leaves nothing behind. Statements that cannot run in a transaction, such as
//! `CREATE INDEX CONCURRENTLY`, set `transactional: false`. Those rely on `up` being idempotent for retry.
//!
//! This code is meant for a standalone migrator program run as a Job, never linked into the app server.
//! Migrations are forward-only. There is no automated down-migration (DEPLOY-P-010).

use melt_pg::{Connection, PgError};
use std::collections::BTreeMap;
use std::fmt;

pub type Check = fn(&mut Connection) -> Result<(), String>;

/// The five boxes from DATA-D-014, plus a required rollback note.
#[derive(Debug, Clone, Copy)]
pub struct Compat {
    /// No column removed, renamed, or type-changed that the running version reads.
    pub no_breaking_column_change: bool,
    /// New columns are nullable or carry safe defaults.
    pub new_columns_safe: bool,
    /// No constraint or index rejects rows the old code writes.
    pub constraints_accept_old_writes: bool,
    /// Any data backfill does not take blocking locks.
    pub backfill_nonblocking: bool,
    /// How to get back if this goes wrong. Forward-only, so this describes the corrective migration or the step.
    pub rollback_note: &'static str,
}

impl Compat {
    fn all_checked(&self) -> bool {
        self.no_breaking_column_change
            && self.new_columns_safe
            && self.constraints_accept_old_writes
            && self.backfill_nonblocking
    }
}

pub struct Migration {
    /// `NNN_description`: three or more digits, an underscore, then lowercase letters, digits, and underscores.
    pub id: &'static str,
    pub compat: Compat,
    pub pre_check: Check,
    /// Idempotent statements, run in order.
    pub up: &'static [&'static str],
    pub post_check: Check,
    pub transactional: bool,
}

#[derive(Debug)]
pub enum MigrateError {
    Pg(PgError),
    /// The list itself is wrong. Nothing was run.
    Invalid(String),
    /// A migration's pre-check, up, or post-check failed. Names the migration and the step.
    Failed {
        id: &'static str,
        step: &'static str,
        reason: String,
    },
    /// The database records a migration this code does not know. Refused so an older migrator cannot run on a newer schema.
    UnknownApplied(String),
    /// Another migrator holds the lock.
    Locked,
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrateError::Pg(e) => write!(f, "{e}"),
            MigrateError::Invalid(m) => write!(f, "invalid migration list: {m}"),
            MigrateError::Failed { id, step, reason } => {
                write!(f, "migration {id} failed at {step}: {reason}")
            }
            MigrateError::UnknownApplied(id) => write!(
                f,
                "database has applied migration {id}, which this migrator does not know"
            ),
            MigrateError::Locked => write!(f, "another migrator is running"),
        }
    }
}

impl std::error::Error for MigrateError {}

impl From<PgError> for MigrateError {
    fn from(e: PgError) -> Self {
        MigrateError::Pg(e)
    }
}

/// The numeric prefix of a well-formed id, or None.
pub fn id_number(id: &str) -> Option<u64> {
    let (num, name) = id.split_once('_')?;
    let ok_num = num.len() >= 3 && num.bytes().all(|b| b.is_ascii_digit());
    let ok_name = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok_num && ok_name {
        num.parse().ok()
    } else {
        None
    }
}

/// Check the list before any database work. This is where an unchecked box aborts the deploy (DATA-C-036).
pub fn validate(migrations: &[Migration]) -> Result<(), MigrateError> {
    let bad = |m: String| Err(MigrateError::Invalid(m));
    let mut last: Option<u64> = None;
    for m in migrations {
        let Some(n) = id_number(m.id) else {
            return bad(format!("{:?} is not NNN_description", m.id));
        };
        if last.is_some_and(|l| n <= l) {
            return bad(format!(
                "{} is not after the previous migration number",
                m.id
            ));
        }
        last = Some(n);
        if !m.compat.all_checked() {
            return bad(format!("{} has an unchecked compatibility box", m.id));
        }
        if m.compat.rollback_note.trim().is_empty() {
            return bad(format!("{} has no rollback note", m.id));
        }
        if m.up.is_empty() {
            return bad(format!("{} has no up statements", m.id));
        }
    }
    Ok(())
}

const LOCK_KEY: i64 = 0x6d65_6c74_6d69_6772; // "meltmigr"

#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    pub applied: Vec<&'static str>,
    pub already_applied: usize,
}

fn applied_ids(c: &mut Connection) -> Result<Vec<String>, PgError> {
    Ok(
        c.query("select id from schema_migrations order by id", &[])?
            .rows
            .into_iter()
            .filter_map(|r| r[0].clone())
            .collect(),
    )
}

/// Migrations not yet applied, in order. The deploy agent reads this before it runs the Job (DEPLOY-C-046).
pub fn pending<'a>(
    c: &mut Connection,
    migrations: &'a [Migration],
) -> Result<Vec<&'a Migration>, MigrateError> {
    validate(migrations)?;
    ensure_table(c)?;
    let done = applied_ids(c)?;
    check_known(&done, migrations)?;
    check_pending_order(&done, migrations)?;
    Ok(migrations
        .iter()
        .filter(|m| !done.iter().any(|d| d == m.id))
        .collect())
}

fn ensure_table(c: &mut Connection) -> Result<(), PgError> {
    c.batch_execute("create table if not exists schema_migrations (id text primary key, applied_at timestamptz not null default now())")?;
    Ok(())
}

fn check_known(done: &[String], migrations: &[Migration]) -> Result<(), MigrateError> {
    match done
        .iter()
        .find(|d| !migrations.iter().any(|m| m.id == d.as_str()))
    {
        Some(unknown) => Err(MigrateError::UnknownApplied(unknown.clone())),
        None => Ok(()),
    }
}

fn check_pending_order(done: &[String], migrations: &[Migration]) -> Result<(), MigrateError> {
    let highest = done.iter().filter_map(|id| id_number(id)).max();
    if let Some(highest) = highest {
        for migration in migrations {
            if !done.iter().any(|id| id == migration.id)
                && id_number(migration.id).is_some_and(|number| number <= highest)
            {
                return Err(MigrateError::Invalid(format!(
                    "{} is not after the highest applied migration number {highest}",
                    migration.id
                )));
            }
        }
    }
    Ok(())
}

fn step_failed(m: &Migration, step: &'static str, reason: String) -> MigrateError {
    MigrateError::Failed {
        id: m.id,
        step,
        reason,
    }
}

fn apply_one(c: &mut Connection, m: &Migration) -> Result<(), MigrateError> {
    (m.pre_check)(c).map_err(|r| step_failed(m, "pre-check", r))?;
    if m.transactional {
        c.batch_execute("begin")?;
    }
    let body = (|| -> Result<(), MigrateError> {
        for sql in m.up {
            c.batch_execute(sql)
                .map_err(|e| step_failed(m, "up", e.to_string()))?;
        }
        (m.post_check)(c).map_err(|r| step_failed(m, "post-check", r))?;
        c.query(
            "insert into schema_migrations (id) values ($1)",
            &[Some(m.id)],
        )?;
        Ok(())
    })();
    match (&body, m.transactional) {
        (Ok(()), true) => {
            c.batch_execute("commit")?;
        }
        (Err(_), true) => {
            let _ = c.batch_execute("rollback");
        }
        _ => {}
    }
    body
}

/// Apply every pending migration in numeric order. Stops at the first failure and records nothing for it.
pub fn run(c: &mut Connection, migrations: &[Migration]) -> Result<Report, MigrateError> {
    validate(migrations)?;
    ensure_table(c)?;
    let got = c.query(
        "select pg_try_advisory_lock($1::bigint)::text",
        &[Some(&LOCK_KEY.to_string())],
    )?;
    if got.rows[0][0].as_deref() != Some("true") {
        return Err(MigrateError::Locked);
    }
    let result = (|| {
        let done = applied_ids(c)?;
        check_known(&done, migrations)?;
        check_pending_order(&done, migrations)?;
        let mut applied = Vec::new();
        for m in migrations
            .iter()
            .filter(|m| !done.iter().any(|d| d == m.id))
        {
            apply_one(c, m)?;
            applied.push(m.id);
        }
        Ok(Report {
            applied,
            already_applied: done.len(),
        })
    })();
    let _ = c.query(
        "select pg_advisory_unlock($1::bigint)",
        &[Some(&LOCK_KEY.to_string())],
    );
    result
}

/// Ids the database has applied, with their numbers, for status output.
pub fn status(c: &mut Connection) -> Result<BTreeMap<String, Option<u64>>, PgError> {
    ensure_table(c)?;
    Ok(applied_ids(c)?
        .into_iter()
        .map(|id| {
            let n = id_number(&id);
            (id, n)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_check(_: &mut Connection) -> Result<(), String> {
        Ok(())
    }

    const GOOD: Compat = Compat {
        no_breaking_column_change: true,
        new_columns_safe: true,
        constraints_accept_old_writes: true,
        backfill_nonblocking: true,
        rollback_note: "drop the new column in a follow-up migration",
    };

    fn m(id: &'static str) -> Migration {
        Migration {
            id,
            compat: GOOD,
            pre_check: ok_check,
            up: &["select 1"],
            post_check: ok_check,
            transactional: true,
        }
    }

    #[test]
    fn id_format() {
        assert_eq!(id_number("001_add_index"), Some(1));
        assert_eq!(id_number("0123_x"), Some(123));
        for bad in [
            "1_x", "001", "001_", "001_Bad", "abc_def", "001-x", "001_a b", "",
        ] {
            assert_eq!(id_number(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_good_list_validates() {
        assert!(validate(&[m("001_a"), m("002_b"), m("010_c")]).is_ok());
        assert!(validate(&[]).is_ok());
    }

    #[test]
    fn order_and_duplicates_are_enforced() {
        for list in [
            vec![m("002_b"), m("001_a")],
            vec![m("001_a"), m("001_b")],
            vec![m("001_a"), m("001_a")],
        ] {
            assert!(matches!(validate(&list), Err(MigrateError::Invalid(_))));
        }
    }

    #[test]
    fn each_unchecked_box_aborts() {
        let cases: [fn(&mut Compat); 4] = [
            |c| c.no_breaking_column_change = false,
            |c| c.new_columns_safe = false,
            |c| c.constraints_accept_old_writes = false,
            |c| c.backfill_nonblocking = false,
        ];
        for tweak in cases {
            let mut bad = m("001_a");
            tweak(&mut bad.compat);
            let e = validate(&[bad]).unwrap_err();
            assert!(e.to_string().contains("unchecked compatibility box"), "{e}");
        }
    }

    #[test]
    fn missing_rollback_note_and_empty_up_abort() {
        let mut a = m("001_a");
        a.compat.rollback_note = "   ";
        assert!(validate(&[a])
            .unwrap_err()
            .to_string()
            .contains("rollback note"));
        let mut b = m("001_b");
        b.up = &[];
        assert!(validate(&[b])
            .unwrap_err()
            .to_string()
            .contains("no up statements"));
    }
}
