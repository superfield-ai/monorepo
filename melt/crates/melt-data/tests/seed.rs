//! The master seed against real Postgres: it converges every starting point to one schema, keeps rows, records
//! its version, drops only what is empty, and refuses what it must refuse.

use std::process::Command;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_data::seed::{apply, check_version, recorded_version, Applied, Seed, SeedError, Stmt};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, DATABASE, USER};

fn conn_to(pg: &TestPg, database: &str) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: database.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .unwrap()
}

/// A new empty database inside the container, and a connection to it.
fn new_db(pg: &TestPg, name: &str) -> Connection {
    pg.psql(&format!("create database {name}")).unwrap();
    conn_to(pg, name)
}

const V1: Seed = Seed {
    version: 1,
    statements: &[Stmt::Sql(
        "CREATE TABLE IF NOT EXISTS ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL)",
    )],
};

const V2: Seed = Seed {
    version: 2,
    statements: &[
        Stmt::Sql(
            "CREATE TABLE IF NOT EXISTS ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL)",
        ),
        Stmt::Sql("ALTER TABLE ledger ADD COLUMN IF NOT EXISTS note TEXT"),
        Stmt::Sql("CREATE INDEX IF NOT EXISTS ledger_note ON ledger (note)"),
    ],
};

/// V2 without the note column, which it drops only if the column is empty.
const V3: Seed = Seed {
    version: 3,
    statements: &[
        Stmt::Sql(
            "CREATE TABLE IF NOT EXISTS ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL)",
        ),
        Stmt::DropColumnIfEmpty {
            table: "ledger",
            column: "note",
        },
        Stmt::DropTableIfEmpty("scratch"),
    ],
};

/// Layer two as the earlier release shipped it, frozen. It has `schema_migrations` and no `schema_meta`
/// or `data_moves`.
const EARLIER_RELEASE: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS entity_types (
        type        TEXT PRIMARY KEY,
        schema      JSONB NOT NULL,
        sensitive   TEXT[] NOT NULL DEFAULT '{}',
        kms_key_id  TEXT,
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        CONSTRAINT sensitive_needs_key CHECK (cardinality(sensitive) = 0 OR kms_key_id IS NOT NULL)
    )",
    "CREATE TABLE IF NOT EXISTS entities (
        id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
        type        TEXT NOT NULL REFERENCES entity_types (type),
        properties  JSONB NOT NULL DEFAULT '{}',
        tenant_id   UUID,
        version     INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS entities_type_tenant ON entities (type, tenant_id)",
    "CREATE TABLE IF NOT EXISTS relations (
        id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
        source_id   UUID NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
        target_id   UUID NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
        type        TEXT NOT NULL,
        properties  JSONB NOT NULL DEFAULT '{}',
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS relations_source_type ON relations (source_id, type)",
    "CREATE INDEX IF NOT EXISTS relations_target_type ON relations (target_id, type)",
    "CREATE TABLE IF NOT EXISTS schema_migrations (
        id          TEXT PRIMARY KEY,
        applied_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
];

/// Everything about the public schema that a seed is meant to make equal. The legacy `schema_migrations`
/// table is left out: the seed does not touch it, and it exists only on databases from the earlier release.
fn dump(c: &mut Connection) -> Vec<String> {
    let queries = [
        "select 'col '||table_name||'.'||column_name||' '||data_type||' null='||is_nullable||' default='||coalesce(column_default,'')
         from information_schema.columns where table_schema = 'public' and table_name <> 'schema_migrations' order by 1",
        "select 'con '||conrelid::regclass::text||' '||conname||' '||pg_get_constraintdef(oid)
         from pg_constraint where connamespace = 'public'::regnamespace and conrelid::regclass::text <> 'schema_migrations' order by 1",
        "select 'idx '||indexname||' '||indexdef from pg_indexes where schemaname = 'public' and tablename <> 'schema_migrations' order by 1",
    ];
    let mut out = Vec::new();
    for q in queries {
        for row in c.query(q, &[]).unwrap().rows {
            out.push(row[0].clone().unwrap_or_default());
        }
    }
    out
}

fn diff(a: &[String], b: &[String]) -> String {
    let only_a: Vec<_> = a.iter().filter(|l| !b.contains(l)).collect();
    let only_b: Vec<_> = b.iter().filter(|l| !a.contains(l)).collect();
    format!("only in first: {only_a:#?}\nonly in second: {only_b:#?}")
}

fn count(c: &mut Connection, sql: &str) -> i64 {
    c.query(sql, &[]).unwrap().rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn the_seed_converges_empty_seeded_and_earlier_release_databases_and_keeps_rows() {
    let pg = start();
    let mut fresh = new_db(&pg, "fresh");
    let mut twice = new_db(&pg, "twice");
    let mut earlier = new_db(&pg, "earlier");

    assert_eq!(
        apply(&mut fresh, &V1).unwrap(),
        Applied {
            changed: true,
            version: 1
        }
    );
    apply(&mut twice, &V1).unwrap();
    assert_eq!(
        apply(&mut twice, &V1).unwrap(),
        Applied {
            changed: false,
            version: 1
        },
        "nothing to do the second time"
    );

    // A database from the earlier release, with data and a numbered-migration record.
    for sql in EARLIER_RELEASE {
        earlier.batch_execute(sql).unwrap();
    }
    earlier
        .batch_execute(
            "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL);
             INSERT INTO ledger VALUES (1, 100), (2, 250);
             INSERT INTO entity_types (type, schema) VALUES ('note', '{}');
             INSERT INTO schema_migrations (id) VALUES ('001_add_ledger')",
        )
        .unwrap();
    assert!(apply(&mut earlier, &V1).unwrap().changed);

    let expected = dump(&mut fresh);
    assert!(
        expected.iter().any(|l| l.contains("data_moves.state")),
        "the journal is in the seed"
    );
    assert!(
        expected.iter().any(|l| l.contains("schema_meta.version")),
        "the version table is in the seed"
    );
    let twice_dump = dump(&mut twice);
    let earlier_dump = dump(&mut earlier);
    assert_eq!(expected, twice_dump, "{}", diff(&expected, &twice_dump));
    assert_eq!(expected, earlier_dump, "{}", diff(&expected, &earlier_dump));

    // No data lost, and the old tracking table is left alone.
    assert_eq!(count(&mut earlier, "select count(*) from ledger"), 2);
    assert_eq!(count(&mut earlier, "select count(*) from entity_types"), 1);
    assert_eq!(
        count(&mut earlier, "select count(*) from schema_migrations"),
        1
    );
    assert_eq!(recorded_version(&mut earlier).unwrap(), Some(1));
}

#[test]
fn a_database_at_an_older_version_converges_to_the_new_one_and_a_newer_one_is_refused() {
    let pg = start();
    let mut fresh = new_db(&pg, "fresh2");
    let mut old = new_db(&pg, "old2");
    apply(&mut fresh, &V2).unwrap();

    apply(&mut old, &V1).unwrap();
    old.batch_execute("INSERT INTO ledger VALUES (1, 100)")
        .unwrap();
    assert_eq!(
        apply(&mut old, &V2).unwrap(),
        Applied {
            changed: true,
            version: 2
        }
    );

    let expected = dump(&mut fresh);
    let got = dump(&mut old);
    assert_eq!(expected, got, "{}", diff(&expected, &got));
    assert_eq!(
        count(&mut old, "select count(*) from ledger"),
        1,
        "the row survived"
    );
    assert_eq!(recorded_version(&mut old).unwrap(), Some(2));

    // The older build must not run on the newer schema, and nothing changes.
    match apply(&mut old, &V1) {
        Err(SeedError::VersionMismatch {
            database: 2,
            source_version: 1,
            ..
        }) => {}
        other => panic!("expected a refusal, got {other:?}"),
    }
    match check_version(&mut old, 1) {
        Err(SeedError::VersionMismatch { database: 2, .. }) => {}
        other => panic!("expected a mismatch, got {other:?}"),
    }
    assert_eq!(dump(&mut old), expected);
    check_version(&mut old, 2).unwrap();
}

#[test]
fn an_unseeded_database_fails_the_version_check() {
    let pg = start();
    let mut blank = new_db(&pg, "blank");
    match check_version(&mut blank, 1) {
        Err(SeedError::VersionMismatch { database: 0, .. }) => {}
        other => panic!("expected a mismatch, got {other:?}"),
    }
    assert_eq!(recorded_version(&mut blank).unwrap(), None);
}

#[test]
fn a_drop_happens_only_when_the_column_and_table_are_empty() {
    let pg = start();

    // Empty column, empty table: both are dropped, and the result equals a fresh V3.
    let mut fresh = new_db(&pg, "fresh3");
    let mut empty = new_db(&pg, "empty3");
    apply(&mut fresh, &V3).unwrap();
    apply(&mut empty, &V2).unwrap();
    empty
        .batch_execute(
            "CREATE TABLE scratch (id INT); INSERT INTO ledger (id, amount) VALUES (1, 5)",
        )
        .unwrap();
    empty.batch_execute("DELETE FROM scratch").unwrap();
    apply(&mut empty, &V3).unwrap();
    let expected = dump(&mut fresh);
    let got = dump(&mut empty);
    assert_eq!(expected, got, "{}", diff(&expected, &got));
    assert!(!got.iter().any(|l| l.contains("ledger.note")));

    // A column holding a value: the whole seed aborts, and nothing changes, not even the version.
    let mut full_col = new_db(&pg, "fullcol");
    apply(&mut full_col, &V2).unwrap();
    full_col
        .batch_execute("INSERT INTO ledger (id, amount, note) VALUES (1, 5, 'keep me')")
        .unwrap();
    let before = dump(&mut full_col);
    match apply(&mut full_col, &V3) {
        Err(SeedError::Failed(m)) => assert!(m.contains("not empty"), "{m}"),
        other => panic!("expected a refusal to drop, got {other:?}"),
    }
    assert_eq!(dump(&mut full_col), before);
    assert_eq!(recorded_version(&mut full_col).unwrap(), Some(2));
    assert_eq!(
        count(
            &mut full_col,
            "select count(*) from ledger where note = 'keep me'"
        ),
        1
    );

    // A table holding a row: refused the same way.
    let mut full_table = new_db(&pg, "fulltable");
    apply(&mut full_table, &V2).unwrap();
    full_table
        .batch_execute("CREATE TABLE scratch (id INT); INSERT INTO scratch VALUES (1)")
        .unwrap();
    assert!(matches!(
        apply(&mut full_table, &V3),
        Err(SeedError::Failed(_))
    ));
    assert_eq!(count(&mut full_table, "select count(*) from scratch"), 1);
    assert_eq!(recorded_version(&mut full_table).unwrap(), Some(2));
}

#[test]
fn a_failing_statement_rolls_the_whole_seed_back() {
    let pg = start();
    let mut db = new_db(&pg, "broken");
    const BROKEN: Seed = Seed {
        version: 1,
        statements: &[
            Stmt::Sql("CREATE TABLE IF NOT EXISTS first_table (id INT)"),
            Stmt::Sql("CREATE INDEX IF NOT EXISTS bad ON first_table (no_such_column)"),
        ],
    };
    assert!(matches!(apply(&mut db, &BROKEN), Err(SeedError::Failed(_))));
    let left = db
        .query(
            "select (to_regclass('first_table') is not null)::text, (to_regclass('schema_meta') is not null)::text, (to_regclass('entity_types') is not null)::text",
            &[],
        )
        .unwrap();
    assert_eq!(
        left.rows[0],
        vec![
            Some("false".into()),
            Some("false".into()),
            Some("false".into())
        ],
        "nothing is left behind and no version is recorded"
    );
    // The connection is usable afterwards.
    assert_eq!(count(&mut db, "select 1"), 1);
    let _ = DATABASE;
}

#[test]
fn an_invalid_seed_is_refused_before_any_database_work() {
    let pg = start();
    let mut db = new_db(&pg, "invalid");
    const DATA: Seed = Seed {
        version: 1,
        statements: &[Stmt::Sql(
            "INSERT INTO entity_types (type, schema) VALUES ('x', '{}')",
        )],
    };
    assert!(matches!(apply(&mut db, &DATA), Err(SeedError::Invalid(_))));
    assert_eq!(recorded_version(&mut db).unwrap(), None);
    assert_eq!(
        count(&mut db, "select (to_regclass('entity_types') is null)::int"),
        1
    );
}

/// Run the test named `test` again in a process of its own, so what `apply` writes to stderr can be read.
/// Returns `None` in that process, which then runs the scenario. Returns the retry lines in the caller.
fn retry_lines_of(test: &str) -> Option<Vec<String>> {
    const CHILD: &str = "MELT_SEED_TEST_CHILD";
    if std::env::var(CHILD).is_ok_and(|v| v == test) {
        return None;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "the scenario of {test} failed:\n{stdout}\n{stderr}"
    );
    Some(
        stderr
            .lines()
            .filter(|l| l.starts_with("melt-data: seed "))
            .map(str::to_string)
            .collect(),
    )
}

/// The line `apply` writes before the retry that follows `attempt`. The whole line is pinned, so it can carry no
/// statement text and no data.
fn retry_line(attempt: u32, code: &str, pause_ms: u32) -> String {
    format!("melt-data: seed attempt {attempt} of 5 failed with SQLSTATE {code}, retrying in {pause_ms} ms")
}

/// The one `schema_meta` row: its version, and the transaction that last wrote it.
fn meta_row(c: &mut Connection) -> String {
    c.query(
        "select string_agg(version::text || ' by ' || xmin::text, ', ') from schema_meta",
        &[],
    )
    .unwrap()
    .rows[0][0]
        .clone()
        .unwrap()
}

/// The tables the live services use, as the previous release left them.
const LIVE_V1: Seed = Seed {
    version: 1,
    statements: &[
        Stmt::Sql("CREATE TABLE IF NOT EXISTS alpha (id BIGINT PRIMARY KEY)"),
        Stmt::Sql("CREATE TABLE IF NOT EXISTS beta (id BIGINT PRIMARY KEY)"),
    ],
};

/// The next release. Each `ALTER TABLE` takes an ACCESS EXCLUSIVE lock: `alpha` first, then `beta`.
const LIVE_V2: Seed = Seed {
    version: 2,
    statements: &[
        Stmt::Sql("CREATE TABLE IF NOT EXISTS alpha (id BIGINT PRIMARY KEY)"),
        Stmt::Sql("CREATE TABLE IF NOT EXISTS beta (id BIGINT PRIMARY KEY)"),
        Stmt::Sql("ALTER TABLE alpha ADD COLUMN IF NOT EXISTS note TEXT"),
        Stmt::Sql("ALTER TABLE beta ADD COLUMN IF NOT EXISTS note TEXT"),
    ],
};

/// Apply `LIVE_V2` while a second connection locks the two tables in the other order. That connection holds `beta`.
/// Each time the seed waits for `beta`, it asks for `alpha`, which closes the cycle, for the first `victims`
/// attempts. Then it releases both. Its deadlock check is far later than the seed's, so Postgres always ends the
/// seed. Returns what `apply` returned and how many attempts were ended this way.
fn apply_against_a_live_service(
    pg: &TestPg,
    name: &str,
    victims: u32,
) -> (Result<Applied, SeedError>, u32, String, Connection) {
    let mut admin = new_db(pg, name);
    apply(&mut admin, &LIVE_V1).unwrap();
    admin.batch_execute("SET deadlock_timeout = '3s'").unwrap();
    let recorded = meta_row(&mut admin);
    let pid = count(&mut admin, "select pg_backend_pid()");

    let mut service = conn_to(pg, name);
    service
        .batch_execute(
            "SET deadlock_timeout = '600s'; BEGIN; LOCK TABLE beta IN ACCESS EXCLUSIVE MODE",
        )
        .unwrap();
    let mut watcher = conn_to(pg, name);
    let seed_waits = format!(
        "select count(*) from pg_locks where pid = {pid} and relation = 'beta'::regclass and not granted"
    );

    let (result, ended) = std::thread::scope(|s| {
        let seed = s.spawn(|| apply(&mut admin, &LIVE_V2));
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut ended = 0;
        let mut holding = true;
        while !seed.is_finished() {
            assert!(
                Instant::now() < deadline,
                "the seed neither ended nor waited"
            );
            if holding && count(&mut watcher, &seed_waits) > 0 {
                // Granted only once Postgres has ended the seed's attempt and freed `alpha`. Rolling back to the
                // savepoint frees `alpha` again and keeps `beta`, so the next attempt meets the same cycle.
                service
                    .batch_execute("SAVEPOINT s; LOCK TABLE alpha IN ACCESS EXCLUSIVE MODE; ROLLBACK TO SAVEPOINT s")
                    .unwrap();
                ended += 1;
                if ended == victims {
                    service.batch_execute("COMMIT").unwrap();
                    holding = false;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if holding {
            service.batch_execute("ROLLBACK").unwrap();
        }
        (seed.join().unwrap(), ended)
    });
    (result, ended, recorded, admin)
}

#[test]
fn a_seed_that_loses_one_deadlock_is_run_again_and_succeeds() {
    if let Some(lines) = retry_lines_of("a_seed_that_loses_one_deadlock_is_run_again_and_succeeds")
    {
        assert_eq!(lines, [retry_line(1, "40P01", 200)]);
        return;
    }
    let pg = start();
    let (result, ended, _, mut db) = apply_against_a_live_service(&pg, "deadlock_once", 1);
    assert_eq!(
        result.unwrap(),
        Applied {
            changed: true,
            version: 2
        }
    );
    assert_eq!(ended, 1, "the first attempt was the victim");
    assert_eq!(recorded_version(&mut db).unwrap(), Some(2));
    assert_eq!(count(&mut db, "select count(*) from schema_meta"), 1);
}

#[test]
fn a_seed_that_loses_every_deadlock_fails_and_records_nothing() {
    if let Some(lines) =
        retry_lines_of("a_seed_that_loses_every_deadlock_fails_and_records_nothing")
    {
        assert_eq!(
            lines,
            [
                retry_line(1, "40P01", 200),
                retry_line(2, "40P01", 400),
                retry_line(3, "40P01", 800),
                retry_line(4, "40P01", 1600),
            ]
        );
        return;
    }
    let pg = start();
    let (result, ended, before, mut db) =
        apply_against_a_live_service(&pg, "deadlock_always", u32::MAX);
    match result {
        Err(SeedError::Failed(m)) => {
            assert!(m.contains("40P01"), "{m}");
            assert!(m.contains("after 5 attempts"), "{m}");
        }
        other => panic!("expected the seed to give up, got {other:?}"),
    }
    assert_eq!(ended, 5, "every attempt was the victim");
    // The row is the one the first release wrote: the same version, and never rewritten.
    assert_eq!(recorded_version(&mut db).unwrap(), Some(1));
    assert_eq!(meta_row(&mut db), before);
    assert_eq!(
        count(
            &mut db,
            "select count(*) from information_schema.columns where table_name in ('alpha', 'beta') and column_name = 'note'"
        ),
        0
    );
    // The connection is usable afterwards.
    assert_eq!(count(&mut db, "select 1"), 1);
}

/// A sequence is not rolled back, so it counts the attempts of a seed that fails.
fn attempts(db: &mut Connection) -> i64 {
    count(
        db,
        "select case when is_called then last_value else 0 end from seed_attempts",
    )
}

#[test]
fn a_seed_that_fails_with_another_sqlstate_is_attempted_once() {
    if let Some(lines) = retry_lines_of("a_seed_that_fails_with_another_sqlstate_is_attempted_once")
    {
        assert_eq!(lines, Vec::<String>::new());
        return;
    }
    const DIVIDES: Seed = Seed {
        version: 1,
        statements: &[Stmt::Sql(
            "DO $$ BEGIN PERFORM nextval('seed_attempts'); PERFORM 1 / 0; END $$",
        )],
    };
    let pg = start();
    let mut db = new_db(&pg, "other_sqlstate");
    db.batch_execute("CREATE SEQUENCE seed_attempts").unwrap();
    match apply(&mut db, &DIVIDES) {
        Err(SeedError::Failed(m)) => {
            assert!(m.contains("22012"), "{m}");
            assert!(!m.contains("attempts"), "{m}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    assert_eq!(attempts(&mut db), 1);
    assert_eq!(recorded_version(&mut db).unwrap(), None);
}

#[test]
fn a_serialization_failure_is_retried() {
    if let Some(lines) = retry_lines_of("a_serialization_failure_is_retried") {
        assert_eq!(lines, [retry_line(1, "40001", 200)]);
        return;
    }
    const ONCE: Seed = Seed {
        version: 1,
        statements: &[Stmt::Sql(
            "DO $$ BEGIN IF nextval('seed_attempts') = 1 THEN RAISE EXCEPTION USING ERRCODE = 'serialization_failure'; END IF; END $$",
        )],
    };
    let pg = start();
    let mut db = new_db(&pg, "serialization");
    db.batch_execute("CREATE SEQUENCE seed_attempts").unwrap();
    assert!(apply(&mut db, &ONCE).unwrap().changed);
    assert_eq!(attempts(&mut db), 2);
    assert_eq!(recorded_version(&mut db).unwrap(), Some(1));
}
