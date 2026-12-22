//! The schema migration (`melt_data::converge`) against real Postgres: every starting point ends in the same
//! schema, a converged database gets no statement, data is never destroyed, a changed rule converges with no
//! statement that names the old one, and no run leaves its scratch schema behind.

use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_data::converge::{
    apply, check_version, inspect, recorded_version, Error, Report, Schema, SCRATCH,
};
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{start, TestPg, USER};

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

fn new_db(pg: &TestPg, name: &str) -> Connection {
    pg.psql(&format!("create database {name}")).unwrap();
    conn_to(pg, name)
}

fn lines(c: &mut Connection, sql: &str) -> Vec<String> {
    c.query(sql, &[])
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r[0].clone().unwrap_or_default())
        .collect()
}

fn count(c: &mut Connection, sql: &str) -> i64 {
    lines(c, sql)[0].parse().unwrap()
}

/// The schema-only dump of `public`, one line per object, sorted. Column order is not part of it: Postgres can
/// only append a column.
fn dump(c: &mut Connection) -> Vec<String> {
    let mut out = Vec::new();
    for q in [
        "select 'table '||relname||' '||relkind::text from pg_class where relnamespace = 'public'::regnamespace and relkind in ('r','v','S') ",
        "select 'column '||c.relname||'.'||a.attname||' '||format_type(a.atttypid, a.atttypmod)||' notnull='||a.attnotnull::text
                ||' default='||coalesce(pg_get_expr(d.adbin, d.adrelid), '')||' '||a.attidentity::text||a.attgenerated::text
         from pg_class c join pg_attribute a on a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped
         left join pg_attrdef d on d.adrelid = c.oid and d.adnum = a.attnum
         where c.relnamespace = 'public'::regnamespace and c.relkind in ('r','v')",
        "select 'constraint '||conrelid::regclass::text||' '||conname||' '||pg_get_constraintdef(oid) from pg_constraint where connamespace = 'public'::regnamespace",
        "select 'index '||indexdef from pg_indexes where schemaname = 'public'",
        "select 'trigger '||pg_get_triggerdef(t.oid) from pg_trigger t join pg_class c on c.oid = t.tgrelid where c.relnamespace = 'public'::regnamespace and not t.tgisinternal",
        "select 'function '||pg_get_functiondef(oid) from pg_proc where pronamespace = 'public'::regnamespace",
        "select 'view '||relname||' '||pg_get_viewdef(oid, true) from pg_class where relnamespace = 'public'::regnamespace and relkind = 'v'",
        "select 'grant '||c.relname||' '||coalesce(g.rolname::text, 'PUBLIC')||' '||a.privilege_type
         from pg_class c cross join lateral aclexplode(c.relacl) a left join pg_roles g on g.oid = a.grantee
         where c.relnamespace = 'public'::regnamespace and a.grantee <> c.relowner",
        "select 'column grant '||c.relname||'.'||t.attname||' '||g.rolname||' '||a.privilege_type
         from pg_class c join pg_attribute t on t.attrelid = c.oid cross join lateral aclexplode(t.attacl) a join pg_roles g on g.oid = a.grantee
         where c.relnamespace = 'public'::regnamespace",
        "select 'function grant '||p.proname||' '||coalesce(g.rolname::text, 'PUBLIC')||' '||a.privilege_type
         from pg_proc p cross join lateral aclexplode(coalesce(p.proacl, acldefault('f', p.proowner))) a left join pg_roles g on g.oid = a.grantee
         where p.pronamespace = 'public'::regnamespace and a.grantee <> p.proowner",
    ] {
        out.extend(lines(c, q));
    }
    out.sort();
    out
}

fn assert_same(want: &[String], got: &[String], what: &str) {
    let only_want: Vec<_> = want.iter().filter(|l| !got.contains(l)).collect();
    let only_got: Vec<_> = got.iter().filter(|l| !want.contains(l)).collect();
    assert!(
        only_want.is_empty() && only_got.is_empty(),
        "{what}\nmissing: {only_want:#?}\nextra: {only_got:#?}"
    );
}

fn no_scratch(c: &mut Connection) {
    assert_eq!(
        count(
            c,
            &format!("select count(*) from pg_namespace where nspname = '{SCRATCH}'")
        ),
        0,
        "the scratch schema is left behind"
    );
}

fn migrate(c: &mut Connection, schema: &Schema) -> Report {
    let report = apply(c, schema).unwrap_or_else(|e| panic!("{e}"));
    no_scratch(c);
    report
}

/// Today's framework, auth and queue tables, as an application includes them, and one table of its own.
fn today() -> Schema {
    let statements = melt_auth::authenticator::AUTH_DDL
        .iter()
        .chain(melt_auth::password::PASSWORD_DDL)
        .chain(melt_auth::passkey::PASSKEY_DDL)
        .chain(melt_queue::QUEUE_DDL)
        .chain(&["CREATE TABLE ledger (id BIGSERIAL PRIMARY KEY, amount BIGINT NOT NULL)"])
        .copied();
    Schema::new(2, statements)
}

/// The schema each released `melt/v*` tag built, written from that tag's DDL constants.
fn released() -> Vec<(String, Vec<String>)> {
    let text = include_str!("fixtures/released_schemas.json");
    let doc: serde_json::Value = serde_json::from_str(text).unwrap();
    doc.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let strings = |v: &serde_json::Value| -> Vec<String> {
                v.as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap().to_string())
                    .collect()
            };
            (strings(&r["tags"]).join(" "), strings(&r["statements"]))
        })
        .collect()
}

#[test]
fn an_empty_a_released_and_a_converged_database_end_in_the_same_schema() {
    let pg = start();
    let schema = today();
    let mut empty = new_db(&pg, "empty");
    assert!(migrate(&mut empty, &schema).changed);
    let want = dump(&mut empty);
    assert!(want.iter().any(|l| l.contains("task_queue.failures")));

    // The converged database, again. It gets no statement.
    let again = migrate(&mut empty, &schema);
    assert_eq!(again.statements, Vec::<String>::new());
    assert_eq!(again.left, Vec::<String>::new());
    assert!(!again.changed);
    assert_same(&want, &dump(&mut empty), "a second run");

    let releases = released();
    assert!(releases.len() >= 4, "{}", releases.len());
    for (i, (tags, statements)) in releases.iter().enumerate() {
        let mut old = new_db(&pg, &format!("release{i}"));
        for sql in statements {
            old.batch_execute(sql)
                .unwrap_or_else(|e| panic!("{tags}: {e}: {sql}"));
        }
        old.batch_execute("INSERT INTO entity_types (type, schema) VALUES ('note', '{}')")
            .unwrap();
        let report = migrate(&mut old, &schema);
        assert_eq!(report.left, Vec::<String>::new(), "{tags}");
        assert_same(&want, &dump(&mut old), tags);
        assert_eq!(count(&mut old, "select count(*) from entity_types"), 1);
        let second = migrate(&mut old, &schema);
        assert_eq!(second.statements, Vec::<String>::new(), "{tags}");
        check_version(&mut old, 2).unwrap();
    }
}

#[test]
fn an_unnamed_table_and_column_with_data_are_left_and_named_then_removed_when_emptied() {
    let pg = start();
    let mut db = new_db(&pg, "unnamed");
    let old = Schema::new(
        1,
        [
            "CREATE TABLE ledger (id BIGINT PRIMARY KEY, note TEXT, spare TEXT)",
            "CREATE TABLE scratch (id INT PRIMARY KEY)",
            "CREATE TABLE unused (id INT)",
        ],
    );
    let new = Schema::new(2, ["CREATE TABLE ledger (id BIGINT PRIMARY KEY)"]);
    migrate(&mut db, &old);
    db.batch_execute(
        "INSERT INTO ledger (id, note) VALUES (1, 'keep me'); INSERT INTO scratch VALUES (7)",
    )
    .unwrap();

    let report = migrate(&mut db, &new);
    assert_eq!(
        report.left,
        [
            "column ledger.note: not in the file and holds data: left in place",
            "table scratch: not in the file and holds data: left in place",
        ]
    );
    assert_eq!(
        count(
            &mut db,
            "select count(*) from ledger where note = 'keep me'"
        ),
        1
    );
    assert_eq!(count(&mut db, "select count(*) from scratch"), 1);
    // The empty ones went.
    assert_eq!(
        count(&mut db, "select (to_regclass('unused') is null)::int"),
        1
    );
    assert!(!dump(&mut db).iter().any(|l| l.contains("ledger.spare")));
    assert_eq!(recorded_version(&mut db).unwrap(), Some(2));
    // `inspect` reports the same, and changes nothing.
    let seen = inspect(&mut db, &new).unwrap();
    assert_eq!(seen.left, report.left);
    assert_eq!(seen.statements, Vec::<String>::new());
    no_scratch(&mut db);

    // A data move empties them, and the next run removes them.
    db.batch_execute("UPDATE ledger SET note = NULL; DELETE FROM scratch")
        .unwrap();
    let report = migrate(&mut db, &new);
    assert_eq!(report.left, Vec::<String>::new());
    assert_eq!(report.statements.len(), 2, "{:?}", report.statements);
    let mut fresh = new_db(&pg, "unnamed_fresh");
    migrate(&mut fresh, &new);
    assert_same(&dump(&mut fresh), &dump(&mut db), "after the move");
}

#[test]
fn a_changed_type_and_a_not_null_the_rows_do_not_meet_are_left_and_reported() {
    let pg = start();
    let mut db = new_db(&pg, "unmet");
    migrate(
        &mut db,
        &Schema::new(
            1,
            ["CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount TEXT, note TEXT, qty INT)"],
        ),
    );
    db.batch_execute("INSERT INTO ledger VALUES (1, 'ten', NULL, -1), (2, 'ten', NULL, -1)")
        .unwrap();
    let new = Schema::new(
        2,
        [
            "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount BIGINT CHECK (amount > 0), note TEXT NOT NULL,
              qty INT CONSTRAINT qty_positive CHECK (qty > 0), owner TEXT NOT NULL)",
            "CREATE UNIQUE INDEX ledger_qty ON ledger (qty)",
        ],
    );
    let report = migrate(&mut db, &new);
    for want in [
        "column ledger.amount: its type is text and the file says bigint",
        "NOT NULL on ledger.note: the rows do not meet it",
        "NOT NULL on ledger.owner: the rows do not meet it",
        "constraint qty_positive on ledger: the rows do not meet it",
        "index ledger_qty on ledger: the rows do not meet it",
        "constraint ledger_amount_check on ledger: it does not fit a column whose type was left",
    ] {
        assert!(
            report.left.iter().any(|l| l.starts_with(want)),
            "{want}: {:#?}",
            report.left
        );
    }
    // The apply succeeded: the new column is there, nullable, and the version moved.
    assert_eq!(recorded_version(&mut db).unwrap(), Some(2));
    assert!(dump(&mut db)
        .iter()
        .any(|l| l.starts_with("column ledger.owner text notnull=false")));
    assert_eq!(
        count(&mut db, "select count(*) from ledger where amount = 'ten'"),
        2
    );
    let seen = inspect(&mut db, &new).unwrap();
    assert!(
        seen.left
            .iter()
            .any(|l| l == "NOT NULL on ledger.note: the rows do not meet it"),
        "{seen:?}"
    );
    assert!(
        seen.statements.iter().any(|s| s.contains("qty_positive")),
        "{seen:?}"
    );

    // The rows meet the rules: the next run adds them.
    db.batch_execute("UPDATE ledger SET note = 'n', owner = 'o', qty = id")
        .unwrap();
    let report = migrate(&mut db, &new);
    assert_eq!(
        report.left.len(),
        2,
        "only the type remains: {:#?}",
        report.left
    );
    assert!(dump(&mut db).iter().any(|l| l.contains("qty_positive")));
}

/// Migrate `old`, then `new`, and compare with `new` on an empty database. No statement of `new` names what
/// `old` held. The second run of `new` changes nothing.
fn converges(pg: &TestPg, name: &str, old: &[&str], new: &[&str]) -> (Connection, Report) {
    let new = Schema::new(2, new.iter().copied());
    let mut fresh = new_db(pg, &format!("{name}_fresh"));
    migrate(&mut fresh, &new);
    let mut db = new_db(pg, name);
    migrate(&mut db, &Schema::new(1, old.iter().copied()));
    let report = migrate(&mut db, &new);
    assert_eq!(report.left, Vec::<String>::new(), "{name}");
    assert!(!report.statements.is_empty(), "{name}");
    assert_same(&dump(&mut fresh), &dump(&mut db), name);
    let second = migrate(&mut db, &new);
    assert_eq!(second.statements, Vec::<String>::new(), "{name}");
    (db, report)
}

const T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, a INT, b INT)";

#[test]
fn a_changed_check_constraint_converges() {
    let pg = start();
    converges(
        &pg,
        "check_rule",
        &["CREATE TABLE t (id BIGINT PRIMARY KEY, a INT CONSTRAINT a_range CHECK (a > 0))"],
        &["CREATE TABLE t (id BIGINT PRIMARY KEY, a INT CONSTRAINT a_range CHECK (a > 10))"],
    );
}

#[test]
fn a_changed_index_definition_converges() {
    let pg = start();
    converges(
        &pg,
        "index_def",
        &[T, "CREATE INDEX t_a ON t (a)"],
        &[T, "CREATE INDEX t_a ON t (b DESC) WHERE a IS NOT NULL"],
    );
}

#[test]
fn a_changed_trigger_converges() {
    let pg = start();
    let f =
        "CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";
    converges(
        &pg,
        "trigger_def",
        &[
            T,
            f,
            "CREATE TRIGGER t_touch BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION touch()",
        ],
        &[
            T,
            f,
            "CREATE TRIGGER t_touch BEFORE UPDATE OF a ON t FOR EACH ROW EXECUTE FUNCTION touch()",
        ],
    );
}

#[test]
fn a_changed_function_body_converges() {
    let pg = start();
    let (mut db, _) = converges(
        &pg,
        "function_body",
        &["CREATE FUNCTION answer(x INT) RETURNS INT LANGUAGE sql AS 'select x + 1'"],
        &["CREATE FUNCTION answer(x INT) RETURNS INT LANGUAGE sql AS 'select x + 2'"],
    );
    assert_eq!(count(&mut db, "select answer(1)"), 3);
    // A new return type cannot be replaced in place, and converges too.
    migrate(
        &mut db,
        &Schema::new(
            3,
            ["CREATE FUNCTION answer(x INT) RETURNS TEXT LANGUAGE sql AS 'select x::text'"],
        ),
    );
    assert_eq!(
        lines(&mut db, "select pg_typeof(answer(1))::text"),
        ["text"]
    );
}

#[test]
fn a_function_with_a_renamed_parameter_converges() {
    let pg = start();
    pg.psql("create role caller").unwrap();
    let grant = "GRANT EXECUTE ON FUNCTION answer(int) TO caller";
    let (mut db, _) = converges(
        &pg,
        "renamed_parameter",
        &[
            "CREATE FUNCTION answer(x INT) RETURNS INT LANGUAGE sql AS 'select x + 1'",
            grant,
        ],
        &[
            "CREATE FUNCTION answer(y INT) RETURNS INT LANGUAGE sql AS 'select y + 1'",
            grant,
        ],
    );
    assert_eq!(count(&mut db, "select answer(y => 1)"), 2);
    // A result that is a row of a new table waits for the table.
    converges(
        &pg,
        "new_row_result",
        &[],
        &[
            "CREATE TABLE acct (id INT)",
            "CREATE FUNCTION pick(OUT r acct) LANGUAGE sql AS 'select null::acct'",
        ],
    );
}

#[test]
fn recovery_tables_from_before_the_recipient_key_gain_it() {
    let pg = start();
    let new: Vec<&str> = melt_auth::recovery_flow::RECOVERY_DDL
        .iter()
        .chain(melt_auth::support_recovery::SUPPORT_DDL)
        .copied()
        .collect();
    let old: Vec<String> = new
        .iter()
        .map(|sql| {
            sql.lines()
                .filter(|l| !l.trim_start().starts_with("recipient_key "))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    let old: Vec<&str> = old.iter().map(String::as_str).collect();
    assert_ne!(old, new);
    converges(&pg, "recipient_key", &old, &new);
}

#[test]
fn a_changed_view_converges() {
    let pg = start();
    converges(
        &pg,
        "view_def",
        &[
            T,
            "CREATE VIEW v AS SELECT id, a FROM t",
            "CREATE VIEW w AS SELECT id FROM v",
        ],
        &[
            T,
            "CREATE VIEW v AS SELECT id, b FROM t",
            "CREATE VIEW w AS SELECT id FROM v",
        ],
    );
}

#[test]
fn a_changed_grant_converges_and_grants_made_outside_the_file_stay() {
    let pg = start();
    pg.psql("create role reader; create role old_reader; create role app_rw; create role outsider")
        .unwrap();
    let f = "CREATE FUNCTION one() RETURNS INT LANGUAGE sql AS 'select 1'";
    let (mut db, _) = converges(
        &pg,
        "grants",
        &[
            T,
            f,
            "GRANT SELECT, UPDATE ON t TO reader",
            "GRANT SELECT ON t TO old_reader",
            "GRANT UPDATE (a) ON t TO old_reader",
        ],
        &[
            T,
            f,
            "GRANT SELECT ON t TO reader",
            "GRANT UPDATE (b) ON t TO reader",
        ],
    );

    // What init grants, outside the file: default privileges and per-table grants to other roles.
    let mut db2 = new_db(&pg, "grants_outside");
    db2.batch_execute(
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO app_rw",
    )
    .unwrap();
    let with_grant = Schema::new(1, [T, "GRANT SELECT ON t TO app_rw"]);
    migrate(&mut db2, &with_grant);
    db2.batch_execute("GRANT SELECT ON t TO outsider").unwrap();
    let report = migrate(&mut db2, &with_grant);
    assert_eq!(report.statements, Vec::<String>::new());
    migrate(&mut db2, &Schema::new(2, [T]));
    for (role, privilege) in [
        ("app_rw", "DELETE"),
        ("app_rw", "SELECT"),
        ("outsider", "SELECT"),
    ] {
        assert_eq!(
            lines(
                &mut db2,
                &format!("select has_table_privilege('{role}', 't', '{privilege}')::text")
            ),
            ["true"],
            "{role} lost {privilege}"
        );
    }
    // The old reader lost what the file stopped naming.
    assert_eq!(
        lines(
            &mut db,
            "select has_table_privilege('old_reader', 't', 'SELECT')::text"
        ),
        ["false"]
    );
}

#[test]
fn keys_sequences_and_dropped_objects_converge() {
    let pg = start();
    let (mut db, _) = converges(
        &pg,
        "mixed",
        &[
            "CREATE TABLE p (id BIGSERIAL, code TEXT, CONSTRAINT p_key PRIMARY KEY (id))",
            "CREATE TABLE c (old INT, p BIGINT REFERENCES p)",
            "CREATE SEQUENCE s INCREMENT BY 1",
            "CREATE VIEW gone AS SELECT id FROM p",
            "CREATE FUNCTION gone_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
            "CREATE TRIGGER gone_trg BEFORE INSERT ON c FOR EACH ROW EXECUTE FUNCTION gone_fn()",
            "CREATE INDEX c_p ON c (p)",
        ],
        &[
            "CREATE TABLE p (id BIGSERIAL, code TEXT NOT NULL DEFAULT 'x', CONSTRAINT p_key PRIMARY KEY (id, code), UNIQUE (id))",
            "CREATE TABLE c (id INT GENERATED BY DEFAULT AS IDENTITY, p BIGINT, n SERIAL, FOREIGN KEY (p) REFERENCES p (id))",
            "CREATE SEQUENCE s INCREMENT BY 5",
        ],
    );
    // The added identity and serial columns number new rows.
    db.batch_execute("INSERT INTO p (code) VALUES ('a'); INSERT INTO c (p) VALUES (1)")
        .unwrap();
    assert_eq!(count(&mut db, "select id + n from c"), 2);
}

#[test]
fn a_statement_that_names_the_live_schema_or_an_uncovered_kind_changes_nothing() {
    let pg = start();
    let mut db = new_db(&pg, "refused");
    for (sql, want) in [
        ("CREATE TABLE public.sneaky (id INT)", "unqualified"),
        (
            "CREATE TABLE parted (id INT) PARTITION BY RANGE (id)",
            "a partitioned table",
        ),
        (
            "CREATE TABLE loose (id INT) WITH (fillfactor = 70)",
            "storage parameters",
        ),
    ] {
        match apply(&mut db, &Schema::new(1, [sql])) {
            Err(Error::Uncovered(m)) => assert!(m.contains(want), "{sql}: {m}"),
            other => panic!("{sql}: {other:?}"),
        }
        no_scratch(&mut db);
        assert_eq!(
            count(
                &mut db,
                "select count(*) from pg_class where relnamespace = 'public'::regnamespace"
            ),
            0,
            "{sql}"
        );
    }
}

#[test]
fn a_newer_database_is_refused() {
    let pg = start();
    let mut db = new_db(&pg, "newer");
    migrate(&mut db, &Schema::new(3, [T]));
    let before = dump(&mut db);
    match apply(&mut db, &Schema::new(2, ["CREATE TABLE other (id INT)"])) {
        Err(Error::VersionMismatch {
            database: 3,
            source_version: 2,
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(dump(&mut db), before);
    no_scratch(&mut db);
}

#[test]
fn a_failed_statement_leaves_no_scratch_schema_and_no_change() {
    let pg = start();
    let mut db = new_db(&pg, "failed");
    let bad = Schema::new(1, [T, "CREATE INDEX bad ON t (no_such_column)"]);
    assert!(matches!(apply(&mut db, &bad), Err(Error::Failed(_))));
    no_scratch(&mut db);
    assert_eq!(count(&mut db, "select (to_regclass('t') is null)::int"), 1);
    assert_eq!(recorded_version(&mut db).unwrap(), None);
}

/// Wait until the backend `pid` waits for a lock on the table `on`, holding an exclusive lock on `holding` when
/// one is named.
fn waits(watcher: &mut Connection, pid: i64, on: &str, holding: Option<&str>) -> bool {
    let held = holding.map_or(String::new(), |t| {
        format!(
            "and exists (select 1 from pg_locks h where h.pid = {pid} and h.relation = '{t}'::regclass and h.granted and h.mode = 'AccessExclusiveLock')"
        )
    });
    count(
        watcher,
        &format!("select count(*) from pg_locks where pid = {pid} and relation = '{on}'::regclass and not granted {held}"),
    ) > 0
}

#[test]
fn a_killed_run_leaves_no_scratch_schema_and_no_change() {
    let pg = start();
    let mut db = new_db(&pg, "killed");
    migrate(&mut db, &Schema::new(1, [T]));
    let before = dump(&mut db);
    let pid = count(&mut db, "select pg_backend_pid()");
    let mut service = conn_to(&pg, "killed");
    service
        .batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let mut watcher = conn_to(&pg, "killed");
    let new = Schema::new(
        2,
        ["CREATE TABLE t (id BIGINT PRIMARY KEY, a INT, b INT, c INT)"],
    );
    std::thread::scope(|s| {
        let run = s.spawn(|| apply(&mut db, &new));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !waits(&mut watcher, pid, "t", None) {
            assert!(
                Instant::now() < deadline && !run.is_finished(),
                "the run never waited"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // The scratch schema exists only inside the run's transaction.
        no_scratch(&mut watcher);
        watcher
            .batch_execute(&format!("select pg_terminate_backend({pid})"))
            .unwrap();
        assert!(run.join().unwrap().is_err());
    });
    service.batch_execute("ROLLBACK").unwrap();
    no_scratch(&mut watcher);
    assert_eq!(dump(&mut watcher), before);
    assert_eq!(recorded_version(&mut watcher).unwrap(), Some(1));
}

/// A row committed while the run waits for the lock on a table it found empty keeps the table, whatever the
/// session's default isolation.
#[test]
fn a_row_that_arrives_while_the_drop_waits_is_kept() {
    let pg = start();
    let mut db = new_db(&pg, "late_row");
    migrate(&mut db, &Schema::new(1, [T, "CREATE TABLE inbox (id INT)"]));
    db.batch_execute("SET default_transaction_isolation = 'repeatable read'")
        .unwrap();
    let pid = count(&mut db, "select pg_backend_pid()");
    let mut service = conn_to(&pg, "late_row");
    service
        .batch_execute("BEGIN; INSERT INTO inbox VALUES (7)")
        .unwrap();
    let mut watcher = conn_to(&pg, "late_row");
    let new = Schema::new(2, [T]);
    let report = std::thread::scope(|s| {
        let run = s.spawn(|| apply(&mut db, &new));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !waits(&mut watcher, pid, "inbox", None) {
            assert!(
                Instant::now() < deadline && !run.is_finished(),
                "the run never waited"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        service.batch_execute("COMMIT").unwrap();
        run.join().unwrap()
    })
    .unwrap();
    assert_eq!(
        report.left,
        ["table inbox: not in the file and holds data: left in place"]
    );
    assert_eq!(count(&mut db, "select count(*) from inbox"), 1);
}

#[test]
fn a_run_that_loses_a_deadlock_is_run_again() {
    let pg = start();
    let mut db = new_db(&pg, "deadlock");
    let tables = [
        "CREATE TABLE alpha (id BIGINT PRIMARY KEY)",
        "CREATE TABLE beta (id BIGINT PRIMARY KEY)",
    ];
    migrate(&mut db, &Schema::new(1, tables));
    db.batch_execute("SET deadlock_timeout = '3s'").unwrap();
    let pid = count(&mut db, "select pg_backend_pid()");
    let mut service = conn_to(&pg, "deadlock");
    service
        .batch_execute(
            "SET deadlock_timeout = '600s'; BEGIN; LOCK TABLE beta IN ROW EXCLUSIVE MODE",
        )
        .unwrap();
    let mut watcher = conn_to(&pg, "deadlock");
    let new = Schema::new(
        2,
        [
            "CREATE TABLE alpha (id BIGINT PRIMARY KEY, note TEXT)",
            "CREATE TABLE beta (id BIGINT PRIMARY KEY, note TEXT)",
        ],
    );
    let report = std::thread::scope(|s| {
        let run = s.spawn(|| apply(&mut db, &new));
        let deadline = Instant::now() + Duration::from_secs(120);
        while !waits(&mut watcher, pid, "beta", Some("alpha")) {
            assert!(
                Instant::now() < deadline && !run.is_finished(),
                "the run never waited"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Closes the cycle. Postgres ends the migration's attempt, and the lock is granted.
        service
            .batch_execute("LOCK TABLE alpha IN ACCESS SHARE MODE; COMMIT")
            .unwrap();
        run.join().unwrap()
    })
    .unwrap();
    assert_eq!(report.statements.len(), 2, "{:?}", report.statements);
    assert_eq!(recorded_version(&mut db).unwrap(), Some(2));
    no_scratch(&mut db);
}
