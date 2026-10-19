//! Data moves against real Postgres: versioned, journaled, resumable, batched, throttled, and idempotent per batch.

use melt_core::Redacted;
use melt_data::moves::{
    migration_role_sql, run_batch, run_until_done, status, Batch, DataMove, MoveError, State,
};
use melt_data::seed::{apply, Seed, Stmt};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn conn_as(
    pg: &TestPg,
    user: &str,
    password: &str,
    database: &str,
) -> Result<Connection, melt_pg::PgError> {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(password.to_string()),
        database: database.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
}

fn admin(pg: &TestPg) -> Connection {
    conn_as(pg, USER, &pg.password, DATABASE).unwrap()
}

const SEED_V1: Seed = Seed {
    version: 1,
    statements: &[Stmt::Sql(
        "CREATE TABLE IF NOT EXISTS accounts (id BIGINT PRIMARY KEY, email TEXT NOT NULL, email_norm TEXT)",
    )],
};

fn seeded_with_accounts(pg: &TestPg, rows: i64) -> Connection {
    let mut c = admin(pg);
    apply(&mut c, &SEED_V1).unwrap();
    c.batch_execute(&format!(
        "INSERT INTO accounts (id, email) SELECT g, 'User' || g || '@Example.COM' FROM generate_series(1, {rows}) g"
    ))
    .unwrap();
    c
}

/// Normalise the next `limit` emails after the cursor, found by keyset on `id`. A batch is idempotent:
/// it touches only rows whose `email_norm` is still null.
fn normalise(c: &mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String> {
    let after = cursor.unwrap_or("0");
    let ids: Vec<String> = c
        .query(
            "select id::text as k from accounts where id > $1::bigint and email_norm is null order by id limit $2::int",
            &[Some(after), Some(&limit.to_string())],
        )
        .map_err(|e| e.to_string())?
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    let (Some(first), Some(last)) = (ids.first(), ids.last()) else {
        return Ok(Batch {
            rows: 0,
            next_cursor: None,
        });
    };
    c.query(
        "update accounts set email_norm = lower(email) where id between $1::bigint and $2::bigint and email_norm is null",
        &[Some(first), Some(last)],
    )
    .map_err(|e| e.to_string())?;
    Ok(Batch {
        rows: ids.len() as u64,
        next_cursor: (ids.len() == limit).then(|| last.clone()),
    })
}

const NORMALISE: DataMove = DataMove {
    id: "001_normalise_email",
    schema_version: 1,
    batch_size: 10,
    step: normalise,
};

#[test]
fn a_move_runs_in_bounded_batches_and_the_journal_matches_the_data() {
    let pg = start();
    let mut c = seeded_with_accounts(&pg, 25);

    let first = run_batch(&mut c, &NORMALISE).unwrap();
    assert_eq!(
        (first.state, first.rows_done, first.batches),
        (State::Running, 10, 1)
    );
    assert_eq!(first.cursor.as_deref(), Some("10"));
    let done = run_until_done(&mut c, &NORMALISE, Duration::ZERO, None).unwrap();
    assert_eq!(
        (done.state.clone(), done.rows_done, done.batches),
        (State::Done, 25, 3)
    );

    let left = c
        .query(
            "select count(*) from accounts where email_norm is distinct from lower(email)",
            &[],
        )
        .unwrap();
    assert_eq!(left.rows[0][0].as_deref(), Some("0"));

    // A finished move does nothing when it is run again.
    let again = run_batch(&mut c, &NORMALISE).unwrap();
    assert_eq!(
        (again.state, again.rows_done, again.batches),
        (State::Done, 25, 3)
    );
    let journal = status(&mut c).unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].id, "001_normalise_email");
}

#[test]
fn a_stopped_move_resumes_from_its_journal_on_a_new_connection() {
    let pg = start();
    let mut c = seeded_with_accounts(&pg, 25);
    let p = run_until_done(&mut c, &NORMALISE, Duration::ZERO, Some(2)).unwrap();
    assert_eq!(
        (p.state, p.rows_done, p.cursor.as_deref()),
        (State::Running, 20, Some("20"))
    );
    drop(c);

    // A different process picks it up where it stopped.
    let mut next = admin(&pg);
    let p = run_until_done(&mut next, &NORMALISE, Duration::ZERO, None).unwrap();
    assert_eq!((p.state, p.rows_done, p.batches), (State::Done, 25, 3));
}

static FAIL_ONCE: AtomicBool = AtomicBool::new(true);

/// Works on its batch, then fails the second one after it has already updated rows.
fn flaky(c: &mut Connection, cursor: Option<&str>, limit: usize) -> Result<Batch, String> {
    let batch = normalise(c, cursor, limit)?;
    if cursor.is_some() && FAIL_ONCE.swap(false, Ordering::SeqCst) {
        return Err("disk hiccup".into());
    }
    Ok(batch)
}

#[test]
fn a_failed_batch_rolls_back_with_its_journal_and_the_retry_completes() {
    let pg = start();
    let mut c = seeded_with_accounts(&pg, 25);
    let flaky_move = DataMove {
        step: flaky,
        ..NORMALISE
    };

    let err = run_until_done(&mut c, &flaky_move, Duration::ZERO, None).unwrap_err();
    assert!(
        matches!(
            err,
            MoveError::StepFailed {
                id: "001_normalise_email",
                ..
            }
        ),
        "{err}"
    );

    // Batch one stayed. Batch two changed rows and then failed, so its updates were undone with it.
    let moved = c
        .query(
            "select count(*) from accounts where email_norm is not null",
            &[],
        )
        .unwrap();
    assert_eq!(moved.rows[0][0].as_deref(), Some("10"));
    let j = &status(&mut c).unwrap()[0];
    assert_eq!(
        (j.state.clone(), j.rows_done, j.batches, j.cursor.as_deref()),
        (State::Failed, 10, 1, Some("10"))
    );
    assert_eq!(j.error.as_deref(), Some("disk hiccup"));

    let done = run_until_done(&mut c, &flaky_move, Duration::ZERO, None).unwrap();
    assert_eq!(
        (done.state, done.rows_done, done.error),
        (State::Done, 25, None)
    );
}

#[test]
fn a_move_refuses_a_database_seeded_at_an_older_version() {
    let pg = start();
    let mut c = seeded_with_accounts(&pg, 5);
    let needs_v2 = DataMove {
        id: "002_needs_v2",
        schema_version: 2,
        ..NORMALISE
    };
    match run_batch(&mut c, &needs_v2) {
        Err(MoveError::SchemaTooOld {
            needs: 2,
            database: 1,
        }) => {}
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(
        status(&mut c).unwrap().is_empty(),
        "a refused move leaves no journal row"
    );
    let touched = c
        .query(
            "select count(*) from accounts where email_norm is not null",
            &[],
        )
        .unwrap();
    assert_eq!(touched.rows[0][0].as_deref(), Some("0"));
}

#[test]
fn batches_are_throttled() {
    let pg = start();
    let mut c = seeded_with_accounts(&pg, 25);
    let started = Instant::now();
    run_until_done(&mut c, &NORMALISE, Duration::from_millis(150), None).unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "two sleeps between three batches"
    );
}

#[test]
fn the_migration_role_is_narrow_and_expires() {
    let pg = start();
    let mut c = seeded_with_accounts(&pg, 3);

    for sql in migration_role_sql(
        "mig_worker",
        &Redacted::new("pw-mig".into()),
        "2099-01-01 00:00:00+00",
        &["accounts"],
    )
    .unwrap()
    {
        c.batch_execute(&sql).unwrap();
    }
    let mut worker = conn_as(&pg, "mig_worker", "pw-mig", DATABASE).unwrap();
    // It can run a move.
    let p = run_until_done(&mut worker, &NORMALISE, Duration::ZERO, None).unwrap();
    assert_eq!(p.state, State::Done);
    // It cannot delete rows, create tables, or change the schema.
    assert!(worker.batch_execute("DELETE FROM accounts").is_err());
    assert!(worker
        .batch_execute("CREATE TABLE sneaky (id INT)")
        .is_err());
    assert!(worker
        .batch_execute("ALTER TABLE accounts ADD COLUMN x INT")
        .is_err());
    assert!(worker.batch_execute("DROP TABLE accounts").is_err());

    // A role whose time has passed cannot log in.
    for sql in migration_role_sql(
        "mig_expired",
        &Redacted::new("pw-old".into()),
        "2000-01-01 00:00:00+00",
        &["accounts"],
    )
    .unwrap()
    {
        c.batch_execute(&sql).unwrap();
    }
    assert!(conn_as(&pg, "mig_expired", "pw-old", DATABASE).is_err());
}
