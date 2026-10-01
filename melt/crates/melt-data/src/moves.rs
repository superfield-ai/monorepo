//! Data moves: changes to row data that run as a background job, never inside the seed.
//!
//! A move rewrites or backfills rows after the seed has added the schema it needs. It is:
//!
//! - **Versioned.** It declares the schema version it needs. [`run_batch`] refuses to run on a database
//!   seeded at an older version, so a move never meets a table that is not there yet.
//! - **Journaled.** One row in `data_moves` holds its state, its keyset cursor, and its counts. The journal is
//!   advanced in the same transaction as the batch, so a crash leaves the journal and the data in agreement.
//! - **Resumable.** The next run reads the cursor and continues. A `done` move does nothing.
//! - **Batched and bounded.** Each batch handles at most `batch_size` rows, found by keyset, never by offset,
//!   so no batch holds a long lock or scans the table again.
//! - **Throttled.** [`run_until_done`] sleeps between batches.
//! - **Idempotent per batch.** The step must produce the same result if its batch is run twice, for example
//!   by selecting only rows not yet moved. A batch that fails rolls back with its journal update, then the
//!   failure is recorded.
//!
//! The job connects with a short-lived migration role ([`migration_role_sql`]) that holds only the rights the
//! move needs. It is not an AI task worker, which gets no database credentials.

use melt_core::Redacted;
use melt_pg::escape::{quote_ident, quote_literal};
use melt_pg::{Connection, PgError};
use std::fmt;
use std::time::Duration;

use crate::seed;

/// What one batch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Rows this batch changed.
    pub rows: u64,
    /// Where the next batch starts, or `None` when the move has reached the end.
    pub next_cursor: Option<String>,
}

/// One batch of a move. It runs inside a transaction the runner owns. `cursor` is the last key already handled.
pub type Step = fn(&mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String>;

pub struct DataMove {
    /// `<number>_<name>`: digits, an underscore, then lowercase letters, digits, and underscores.
    pub id: &'static str,
    /// The schema version this move needs. Refused on a database seeded at an older version.
    pub schema_version: i32,
    /// Most rows per batch, from 1 to [`MAX_BATCH`].
    pub batch_size: usize,
    pub step: Step,
}

pub const MAX_BATCH: usize = 10_000;

#[derive(Debug)]
pub enum MoveError {
    Pg(PgError),
    /// The list is wrong. Nothing was run.
    Invalid(String),
    /// The database has not been seeded to the version this move needs.
    SchemaTooOld {
        needs: i32,
        database: i32,
    },
    /// The step failed. The batch was rolled back and the failure recorded.
    StepFailed {
        id: &'static str,
        reason: String,
    },
}

impl fmt::Display for MoveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MoveError::Pg(e) => write!(f, "{e}"),
            MoveError::Invalid(m) => write!(f, "invalid data move: {m}"),
            MoveError::SchemaTooOld { needs, database } => write!(
                f,
                "this move needs schema version {needs}, and the database is at {database}. Run the seed first"
            ),
            MoveError::StepFailed { id, reason } => write!(f, "data move {id} failed: {reason}"),
        }
    }
}

impl std::error::Error for MoveError {}

impl From<PgError> for MoveError {
    fn from(e: PgError) -> Self {
        MoveError::Pg(e)
    }
}

fn id_ok(id: &str) -> bool {
    let Some((num, name)) = id.split_once('_') else {
        return false;
    };
    num.len() >= 3
        && num.bytes().all(|b| b.is_ascii_digit())
        && !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub fn validate(moves: &[DataMove]) -> Result<(), MoveError> {
    let bad = |m: String| Err(MoveError::Invalid(m));
    for (i, m) in moves.iter().enumerate() {
        if !id_ok(m.id) {
            return bad(format!("{:?} is not NNN_description", m.id));
        }
        if moves[..i].iter().any(|o| o.id == m.id) {
            return bad(format!("{} appears twice", m.id));
        }
        if m.schema_version < 1 {
            return bad(format!("{} must name a schema version from 1", m.id));
        }
        if m.batch_size == 0 || m.batch_size > MAX_BATCH {
            return bad(format!("{} batch size must be from 1 to {MAX_BATCH}", m.id));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Pending,
    Running,
    Done,
    Failed,
}

impl State {
    fn parse(s: &str) -> State {
        match s {
            "done" => State::Done,
            "running" => State::Running,
            "failed" => State::Failed,
            _ => State::Pending,
        }
    }
}

/// A journal row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub id: String,
    pub state: State,
    pub cursor: Option<String>,
    pub rows_done: i64,
    pub batches: i32,
    pub error: Option<String>,
}

fn read_progress(c: &mut Connection, id: &str) -> Result<Option<Progress>, PgError> {
    let r = c.query(
        "select id, state, cursor, rows_done::text, batches::text, error from data_moves where id = $1",
        &[Some(id)],
    )?;
    Ok(r.rows.into_iter().next().map(|row| Progress {
        id: row[0].clone().unwrap_or_default(),
        state: State::parse(row[1].as_deref().unwrap_or("")),
        cursor: row[2].clone(),
        rows_done: row[3].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0),
        batches: row[4].as_deref().and_then(|v| v.parse().ok()).unwrap_or(0),
        error: row[5].clone(),
    }))
}

/// Every move in the journal, by id.
pub fn status(c: &mut Connection) -> Result<Vec<Progress>, PgError> {
    let ids: Vec<String> = c
        .query("select id from data_moves order by id", &[])?
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    let mut out = Vec::new();
    for id in ids {
        if let Some(p) = read_progress(c, &id)? {
            out.push(p);
        }
    }
    Ok(out)
}

/// Run one bounded batch of `mv`, and advance its journal in the same transaction.
pub fn run_batch(c: &mut Connection, mv: &DataMove) -> Result<Progress, MoveError> {
    validate(std::slice::from_ref(mv))?;
    let database = seed::recorded_version(c)?.unwrap_or(0);
    if database < mv.schema_version {
        return Err(MoveError::SchemaTooOld {
            needs: mv.schema_version,
            database,
        });
    }
    c.batch_execute("begin")?;
    let outcome = batch_in_txn(c, mv);
    match outcome {
        Ok(p) => {
            c.batch_execute("commit")?;
            Ok(p)
        }
        Err(e) => {
            let _ = c.batch_execute("rollback");
            if let MoveError::StepFailed { reason, .. } = &e {
                // The batch and its journal update rolled back together. Record why, on its own.
                c.query(
                    "insert into data_moves (id, schema_version, state, error) values ($1, $2::int, 'failed', $3)
                     on conflict (id) do update set state = 'failed', error = excluded.error, updated_at = now()",
                    &[Some(mv.id), Some(&mv.schema_version.to_string()), Some(reason)],
                )?;
            }
            Err(e)
        }
    }
}

fn batch_in_txn(c: &mut Connection, mv: &DataMove) -> Result<Progress, MoveError> {
    c.query(
        "insert into data_moves (id, schema_version, state, started_at) values ($1, $2::int, 'pending', now())
         on conflict (id) do nothing",
        &[Some(mv.id), Some(&mv.schema_version.to_string())],
    )?;
    // Lock the journal row, so two runners never work the same move.
    c.query(
        "select id from data_moves where id = $1 for update",
        &[Some(mv.id)],
    )?;
    let before = read_progress(c, mv.id)?.expect("the journal row was just written");
    if before.state == State::Done {
        return Ok(before);
    }
    let batch = (mv.step)(c, before.cursor.as_deref(), mv.batch_size)
        .map_err(|reason| MoveError::StepFailed { id: mv.id, reason })?;
    let state = if batch.next_cursor.is_none() {
        "done"
    } else {
        "running"
    };
    c.query(
        "update data_moves set state = $2, cursor = $3, rows_done = rows_done + $4::bigint, batches = batches + 1,
                error = null, updated_at = now() where id = $1",
        &[
            Some(mv.id),
            Some(state),
            batch.next_cursor.as_deref(),
            Some(&batch.rows.to_string()),
        ],
    )?;
    Ok(read_progress(c, mv.id)?.expect("the journal row exists"))
}

/// Run batches until the move is done, sleeping `throttle` between them. `max_batches` bounds one run, so a
/// job can stop and resume. Returns the journal row as it stands.
pub fn run_until_done(
    c: &mut Connection,
    mv: &DataMove,
    throttle: Duration,
    max_batches: Option<u32>,
) -> Result<Progress, MoveError> {
    let mut ran = 0u32;
    loop {
        let p = run_batch(c, mv)?;
        if p.state == State::Done {
            return Ok(p);
        }
        ran += 1;
        if max_batches.is_some_and(|m| ran >= m) {
            return Ok(p);
        }
        if !throttle.is_zero() {
            std::thread::sleep(throttle);
        }
    }
}

/// SQL for the short-lived role a move runs as. Run it as the admin. The role can log in until `valid_until`
/// (a timestamp such as `2026-10-02 12:00:00+00`), and it holds only `select, update` on the named tables
/// plus the journal. It cannot create, drop, or alter anything.
pub fn migration_role_sql(
    role: &str,
    password: &Redacted<String>,
    valid_until: &str,
    tables: &[&str],
) -> Result<Vec<String>, String> {
    let q = |s: &str| quote_ident(s).map_err(|_| "a name contains a NUL byte".to_string());
    let valid_ok = !valid_until.is_empty()
        && valid_until
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b' ' | b'+' | b'.' | b'T'));
    if !valid_ok {
        return Err("valid_until must be a timestamp like 2026-10-02 12:00:00+00".into());
    }
    let role_q = q(role)?;
    let pw = quote_literal(password.expose()).map_err(|_| "the password contains a NUL byte")?;
    let until = quote_literal(valid_until).map_err(|_| "bad timestamp")?;
    let mut out = vec![
        format!("DROP ROLE IF EXISTS {role_q}"),
        format!(
            "CREATE ROLE {role_q} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOBYPASSRLS PASSWORD {pw} VALID UNTIL {until}"
        ),
        format!("GRANT USAGE ON SCHEMA public TO {role_q}"),
        format!("GRANT SELECT, INSERT, UPDATE ON data_moves TO {role_q}"),
        format!("GRANT SELECT ON schema_meta TO {role_q}"),
    ];
    for t in tables {
        out.push(format!("GRANT SELECT, UPDATE ON {} TO {role_q}", q(t)?));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(_: &mut Connection, _: Option<&str>, _: usize) -> Result<Batch, String> {
        Ok(Batch {
            rows: 0,
            next_cursor: None,
        })
    }

    fn mv(id: &'static str, v: i32, batch: usize) -> DataMove {
        DataMove {
            id,
            schema_version: v,
            batch_size: batch,
            step,
        }
    }

    #[test]
    fn a_good_list_validates() {
        assert!(validate(&[mv("001_a", 1, 100), mv("002_b", 2, MAX_BATCH)]).is_ok());
    }

    #[test]
    fn bad_ids_versions_and_batch_sizes_are_refused() {
        for list in [
            vec![mv("1_a", 1, 10)],
            vec![mv("001_Bad", 1, 10)],
            vec![mv("001_a", 1, 10), mv("001_a", 1, 10)],
            vec![mv("001_a", 0, 10)],
            vec![mv("001_a", 1, 0)],
            vec![mv("001_a", 1, MAX_BATCH + 1)],
        ] {
            assert!(matches!(validate(&list), Err(MoveError::Invalid(_))));
        }
    }

    #[test]
    fn the_migration_role_is_short_lived_and_narrow() {
        let sql = migration_role_sql(
            "mig",
            &Redacted::new("pw".into()),
            "2026-10-02 12:00:00+00",
            &["entities"],
        )
        .unwrap()
        .join("\n");
        assert!(sql.contains("VALID UNTIL '2026-10-02 12:00:00+00'"));
        assert!(sql.contains("NOSUPERUSER") && sql.contains("NOBYPASSRLS"));
        assert!(sql.contains("GRANT SELECT, UPDATE ON \"entities\""));
        assert!(!sql.contains("DELETE") && !sql.contains("CREATE TABLE"));
        for bad in ["", "tomorrow", "2026'; drop table x; --"] {
            assert!(migration_role_sql("m", &Redacted::new("p".into()), bad, &[]).is_err());
        }
    }
}
