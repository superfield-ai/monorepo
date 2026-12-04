//! The master seed: one idempotent program that converges the schema, and one declared version.
//!
//! An application gives melt a [`Seed`]: a version number in source and the statements for its own
//! tables. [`apply`] runs the framework tables (`schema::APP_DDL`) and then those statements, in one
//! transaction, under one advisory lock, and records the version in `schema_meta` before it commits.
//!
//! Rules (docs/engineering-strategy.md, "Database migration policy"):
//!
//! - **One seed, convergent.** It leaves an empty database, a seeded one, and one left at an earlier
//!   version in the same schema. A schema change is an edit to the seed and a bump of `version`. It is
//!   not a new numbered file.
//! - **Schema only.** The seed holds no data statements. [`validate`] refuses `INSERT`, `UPDATE`,
//!   `DELETE`, `TRUNCATE`, and `COPY`. Data moves belong to `moves`.
//! - **Idempotent by construction.** [`validate`] refuses a `CREATE TABLE` or `CREATE INDEX` without
//!   `IF NOT EXISTS`, an `ADD COLUMN` without `IF NOT EXISTS`, and `CREATE INDEX CONCURRENTLY`, which
//!   cannot run in the seed's transaction.
//! - **Drops only when empty.** A raw `DROP TABLE` or `DROP COLUMN` is refused. [`Stmt::DropTableIfEmpty`]
//!   and [`Stmt::DropColumnIfEmpty`] check first and abort the whole seed if the table has a row or the
//!   column has a value.
//! - **Version in source.** A database recorded at a newer version than the source is refused before any
//!   statement runs. [`check_version`] lets every versioned operation refuse a mismatch.
//! - **Not at startup.** The seed runs as the pre-rollout Job, with admin credentials. The app server never
//!   links it into a request path.
//! - **Run again after a lost lock race.** Services of the previous release may hold locks on the tables the seed
//!   alters. [`apply`] runs the whole program again after a deadlock or a serialization failure, up to a fixed bound.

use melt_pg::{Connection, PgError};
use std::fmt;
use std::time::Duration;

use crate::schema::APP_DDL;

/// One statement of an application's seed.
#[derive(Debug, Clone, Copy)]
pub enum Stmt {
    /// Idempotent DDL, such as `CREATE TABLE IF NOT EXISTS`.
    Sql(&'static str),
    /// Drop a table, but only when it has no rows. Aborts the seed otherwise. A missing table is fine.
    DropTableIfEmpty(&'static str),
    /// Drop a column, but only when every value in it is NULL. Aborts the seed otherwise.
    DropColumnIfEmpty {
        table: &'static str,
        column: &'static str,
    },
}

/// The application's seed: its declared version and its own statements.
#[derive(Debug, Clone, Copy)]
pub struct Seed {
    /// Bump on every schema change. Starts at 1.
    pub version: i32,
    pub statements: &'static [Stmt],
}

#[derive(Debug)]
pub enum SeedError {
    Pg(PgError),
    /// The seed itself is wrong. Nothing was run.
    Invalid(String),
    /// The database was seeded by a different version of the source.
    VersionMismatch {
        /// The version recorded in the database, or 0 when it was never seeded.
        database: i32,
        source_version: i32,
        hint: &'static str,
    },
    /// A statement failed. The transaction was rolled back, so nothing was recorded.
    Failed(String),
}

impl fmt::Display for SeedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeedError::Pg(e) => write!(f, "{e}"),
            SeedError::Invalid(m) => write!(f, "invalid seed: {m}"),
            SeedError::VersionMismatch {
                database,
                source_version,
                hint,
            } => write!(
                f,
                "database schema version {database} does not match source version {source_version}: {hint}"
            ),
            SeedError::Failed(m) => write!(f, "seed failed and was rolled back: {m}"),
        }
    }
}

impl std::error::Error for SeedError {}

impl From<PgError> for SeedError {
    fn from(e: PgError) -> Self {
        SeedError::Pg(e)
    }
}

/// Advisory lock key, so two seeds never run at once.
const LOCK_KEY: i64 = 0x6d65_6c74_7365_6564; // "meltseed"

/// How many times [`apply`] runs the program before it gives up on a deadlock or a serialization failure.
const ATTEMPTS: u32 = 5;
/// The pause before the second attempt. It doubles before each later one.
const FIRST_PAUSE: Duration = Duration::from_millis(200);

/// SQLSTATEs after which the same program may succeed: `serialization_failure` and `deadlock_detected`.
fn is_transient(code: &str) -> bool {
    matches!(code, "40001" | "40P01")
}

/// Names a seed may drop from: lowercase letters, digits, underscores, and one optional `schema.` prefix.
fn plain_name(s: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.len() <= 63
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && !p.as_bytes()[0].is_ascii_digit()
    };
    let mut it = s.split('.');
    match (it.next(), it.next(), it.next()) {
        (Some(a), None, _) => part(a),
        (Some(a), Some(b), None) => part(a) && part(b),
        _ => false,
    }
}

fn check_sql(sql: &str) -> Result<(), String> {
    let t = sql.trim_start().to_ascii_uppercase();
    let words: Vec<&str> = t.split_whitespace().collect();
    let first = words.first().copied().unwrap_or("");
    if matches!(first, "INSERT" | "UPDATE" | "DELETE" | "TRUNCATE" | "COPY") {
        return Err(format!(
            "{first} is a data statement. The seed is schema only. Use a data move: {sql}"
        ));
    }
    if matches!(first, "BEGIN" | "COMMIT" | "ROLLBACK" | "START" | "END") {
        return Err(format!("the seed owns its transaction: {sql}"));
    }
    if t.starts_with("DROP TABLE") || t.starts_with("DROP SCHEMA") || t.contains("DROP COLUMN") {
        return Err(format!(
            "a drop must use Stmt::DropTableIfEmpty or Stmt::DropColumnIfEmpty: {sql}"
        ));
    }
    let create_without_guard = (t.starts_with("CREATE TABLE")
        || t.starts_with("CREATE INDEX")
        || t.starts_with("CREATE UNIQUE INDEX")
        || t.starts_with("CREATE SCHEMA"))
        && !t.contains("IF NOT EXISTS");
    if create_without_guard {
        return Err(format!("not idempotent, add IF NOT EXISTS: {sql}"));
    }
    if t.contains("ADD COLUMN") && !t.contains("ADD COLUMN IF NOT EXISTS") {
        return Err(format!("not idempotent, add IF NOT EXISTS: {sql}"));
    }
    if t.contains("CONCURRENTLY") {
        return Err(format!(
            "CONCURRENTLY cannot run in the seed's transaction: {sql}"
        ));
    }
    Ok(())
}

/// Read a seed from JSON, for a program that has no compiled-in seed, such as `melt migrate`:
///
/// ```json
/// {"version": 2, "statements": [
///   "CREATE TABLE IF NOT EXISTS ledger (id BIGINT PRIMARY KEY)",
///   {"drop_column_if_empty": {"table": "ledger", "column": "note"}},
///   {"drop_table_if_empty": "scratch"}
/// ]}
/// ```
///
/// The strings are leaked so the seed can be `'static`. Call it once, from a program that exits when it is done.
/// The result is validated. A file with `include` is refused here: only [`parse_seed_with`] resolves names.
pub fn parse_seed(text: &str) -> Result<Seed, SeedError> {
    parse_seed_with(text, &|_| None)
}

/// A crate's layer-two DDL, by the name a seed file's `include` gives it, such as `melt-auth/password`.
pub type Includes<'a> = &'a dyn Fn(&str) -> Option<&'static [&'static str]>;

/// As [`parse_seed`], and the file may name the Melt crates whose layer-two DDL it includes, so no app copies DDL
/// text into its seed:
///
/// ```json
/// {"version": 3, "include": ["melt-auth/authenticator", "melt-auth/password"], "statements": [...]}
/// ```
///
/// `resolve` maps a name to that crate's statements. `melt_seed_includes::layer_two` is the table of Melt's names,
/// which `melt migrate` and an app both link. The included statements run first, in the order named, then the file's
/// own. A name `resolve` does not know, or a name given
/// twice, is refused, and every included statement passes [`validate`] like the file's own. An included crate's DDL
/// changing is a schema change: bump `version`.
pub fn parse_seed_with(text: &str, resolve: Includes<'_>) -> Result<Seed, SeedError> {
    use serde_json::Value;
    let bad = |m: &str| Err(SeedError::Invalid(m.to_string()));
    let Ok(doc) = serde_json::from_str::<Value>(text) else {
        return bad("the seed file is not JSON");
    };
    let Some(obj) = doc.as_object() else {
        return bad("the seed file must be an object");
    };
    if obj
        .keys()
        .any(|k| k != "version" && k != "statements" && k != "include")
    {
        return bad("the seed file may only hold `version`, `include`, and `statements`");
    }
    let Some(version) = obj
        .get("version")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
    else {
        return bad("`version` must be an integer");
    };
    let Some(list) = obj.get("statements").and_then(Value::as_array) else {
        return bad("`statements` must be a list");
    };
    let leak = |s: &str| -> &'static str { Box::leak(s.to_string().into_boxed_str()) };
    let mut statements = Vec::new();
    if let Some(include) = obj.get("include") {
        let Some(names) = include.as_array() else {
            return bad("`include` must be a list of names");
        };
        let mut seen: Vec<&str> = Vec::new();
        for name in names {
            let Some(name) = name.as_str() else {
                return bad("`include` must be a list of names");
            };
            if seen.contains(&name) {
                return Err(SeedError::Invalid(format!("{name:?} is included twice")));
            }
            seen.push(name);
            let Some(ddl) = resolve(name) else {
                return Err(SeedError::Invalid(format!(
                    "unknown include {name:?}: this program cannot resolve it"
                )));
            };
            statements.extend(ddl.iter().map(|sql| Stmt::Sql(sql)));
        }
    }
    for item in list {
        let stmt = match item {
            Value::String(sql) => Stmt::Sql(leak(sql)),
            Value::Object(o) if o.len() == 1 => {
                if let Some(t) = o.get("drop_table_if_empty").and_then(Value::as_str) {
                    Stmt::DropTableIfEmpty(leak(t))
                } else if let Some(c) = o
                    .get("drop_column_if_empty")
                    .and_then(Value::as_object)
                    .filter(|c| c.len() == 2)
                {
                    match (
                        c.get("table").and_then(Value::as_str),
                        c.get("column").and_then(Value::as_str),
                    ) {
                        (Some(table), Some(column)) => Stmt::DropColumnIfEmpty {
                            table: leak(table),
                            column: leak(column),
                        },
                        _ => return bad("drop_column_if_empty needs a table and a column"),
                    }
                } else {
                    return bad(
                        "a statement object must be drop_table_if_empty or drop_column_if_empty",
                    );
                }
            }
            _ => return bad("a statement is a string or a drop object"),
        };
        statements.push(stmt);
    }
    let seed = Seed {
        version,
        statements: Box::leak(statements.into_boxed_slice()),
    };
    validate(&seed)?;
    Ok(seed)
}

/// Check the seed before any database work.
pub fn validate(seed: &Seed) -> Result<(), SeedError> {
    let bad = |m: String| Err(SeedError::Invalid(m));
    if seed.version < 1 {
        return bad("the version starts at 1".into());
    }
    for stmt in seed.statements {
        let problem = match stmt {
            Stmt::Sql(sql) => check_sql(sql).err(),
            Stmt::DropTableIfEmpty(t) => (!plain_name(t)).then(|| format!("bad table name {t:?}")),
            Stmt::DropColumnIfEmpty { table, column } => {
                (!plain_name(table) || !plain_name(column) || column.contains('.'))
                    .then(|| format!("bad table or column name {table:?}.{column:?}"))
            }
        };
        if let Some(p) = problem {
            return bad(p);
        }
    }
    Ok(())
}

fn render(stmt: &Stmt) -> String {
    match stmt {
        Stmt::Sql(sql) => sql.to_string(),
        Stmt::DropTableIfEmpty(t) => format!(
            "DO $drop$
BEGIN
    IF to_regclass('{t}') IS NOT NULL THEN
        IF EXISTS (SELECT 1 FROM {t} LIMIT 1) THEN
            RAISE EXCEPTION 'refusing to drop table {t}: it is not empty';
        END IF;
        DROP TABLE {t};
    END IF;
END
$drop$"
        ),
        Stmt::DropColumnIfEmpty { table, column } => format!(
            "DO $drop$
BEGIN
    IF to_regclass('{table}') IS NOT NULL AND EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = to_regclass('{table}') AND attname = '{column}'
          AND NOT attisdropped AND attnum > 0
    ) THEN
        IF EXISTS (SELECT 1 FROM {table} WHERE {column} IS NOT NULL LIMIT 1) THEN
            RAISE EXCEPTION 'refusing to drop column {table}.{column}: it is not empty';
        END IF;
        ALTER TABLE {table} DROP COLUMN {column};
    END IF;
END
$drop$"
        ),
    }
}

/// The whole program: lock, version guard, framework tables, the application's statements, the version record.
/// The guard comes before any schema statement, so a newer database is refused without a change.
pub fn program(seed: &Seed) -> String {
    let v = seed.version;
    let mut out = String::new();
    out.push_str("BEGIN;\n");
    out.push_str(&format!("SELECT pg_advisory_xact_lock({LOCK_KEY});\n"));
    // schema_meta comes first because the guard reads it. It is also in APP_DDL, where it is a no-op.
    out.push_str(
        "CREATE TABLE IF NOT EXISTS schema_meta (id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id), version INTEGER NOT NULL);\n",
    );
    out.push_str(&format!(
        "DO $guard$ BEGIN IF EXISTS (SELECT 1 FROM schema_meta WHERE version > {v}) THEN RAISE EXCEPTION 'database schema is newer than this seed (source version {v})'; END IF; END $guard$;\n"
    ));
    for sql in APP_DDL {
        out.push_str(sql);
        out.push_str(";\n");
    }
    for stmt in seed.statements {
        out.push_str(&render(stmt));
        out.push_str(";\n");
    }
    out.push_str(&format!(
        "INSERT INTO schema_meta (id, version) VALUES (TRUE, {v}) ON CONFLICT (id) DO UPDATE SET version = EXCLUDED.version;\nCOMMIT;\n"
    ));
    out
}

/// The version recorded in the database, or `None` when it was never seeded.
pub fn recorded_version(c: &mut Connection) -> Result<Option<i32>, PgError> {
    let exists = c.query("select (to_regclass('schema_meta') is not null)::text", &[])?;
    if exists.rows[0][0].as_deref() != Some("true") {
        return Ok(None);
    }
    let r = c.query("select version::text from schema_meta where id", &[])?;
    Ok(r.rows
        .first()
        .and_then(|row| row[0].as_deref())
        .and_then(|v| v.parse().ok()))
}

fn newer_hint() -> &'static str {
    "the database is newer than this build. Upgrade the build"
}

/// Refuse to run against a database that was not seeded at this source version.
pub fn check_version(c: &mut Connection, source_version: i32) -> Result<(), SeedError> {
    let mismatch = |database, hint| SeedError::VersionMismatch {
        database,
        source_version,
        hint,
    };
    match recorded_version(c)? {
        Some(v) if v == source_version => Ok(()),
        Some(v) if v > source_version => Err(mismatch(v, newer_hint())),
        Some(v) => Err(mismatch(v, "run the seed before starting")),
        None => Err(mismatch(0, "run the seed before starting")),
    }
}

/// What a run of [`apply`] found.
#[derive(Debug, PartialEq, Eq)]
pub struct Applied {
    /// False when the database already carried this version.
    pub changed: bool,
    pub version: i32,
}

/// Apply the seed. `admin` must be connected to the app database as the admin role.
///
/// A database recorded at a newer version is refused before any change. A failure rolls the whole
/// transaction back and records nothing. After SQLSTATE `40P01` or `40001` the whole program runs again,
/// with a growing pause, up to [`ATTEMPTS`] times in all. Each retry writes one line to stderr.
pub fn apply(admin: &mut Connection, seed: &Seed) -> Result<Applied, SeedError> {
    validate(seed)?;
    let before = recorded_version(admin)?;
    if let Some(v) = before.filter(|v| *v > seed.version) {
        return Err(SeedError::VersionMismatch {
            database: v,
            source_version: seed.version,
            hint: newer_hint(),
        });
    }
    run_program(admin, &program(seed))?;
    check_version(admin, seed.version)?;
    Ok(Applied {
        changed: before != Some(seed.version),
        version: seed.version,
    })
}

/// Run the program, and run it again while it fails with a transient SQLSTATE and attempts remain.
fn run_program(admin: &mut Connection, program: &str) -> Result<(), SeedError> {
    let mut attempt = 1;
    let mut pause = FIRST_PAUSE;
    loop {
        let Err(e) = admin.batch_execute(program) else {
            return Ok(());
        };
        // A failed batch leaves the transaction aborted. Close it before the connection is reused.
        let _ = admin.batch_execute("ROLLBACK");
        let Some(code) = e.sqlstate().filter(|c| is_transient(c)) else {
            return Err(SeedError::Failed(e.to_string()));
        };
        if attempt >= ATTEMPTS {
            return Err(SeedError::Failed(format!(
                "{e} (gave up after {attempt} attempts)"
            )));
        }
        // The SQLSTATE and the attempt only: the server's message can quote a statement or a value.
        eprintln!(
            "melt-data: seed attempt {attempt} of {ATTEMPTS} failed with SQLSTATE {code}, retrying in {} ms",
            pause.as_millis()
        );
        std::thread::sleep(pause);
        attempt += 1;
        pause *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn seed(statements: &'static [Stmt]) -> Seed {
        Seed {
            version: 1,
            statements,
        }
    }

    fn refused(sql: &'static str) -> String {
        let stmts: &'static [Stmt] = Box::leak(vec![Stmt::Sql(sql)].into_boxed_slice());
        validate(&seed(stmts)).unwrap_err().to_string()
    }

    #[test]
    fn a_convergent_seed_validates() {
        const GOOD: &[Stmt] = &[
            Stmt::Sql("CREATE TABLE IF NOT EXISTS ledger (id UUID PRIMARY KEY)"),
            Stmt::Sql("ALTER TABLE ledger ADD COLUMN IF NOT EXISTS note TEXT"),
            Stmt::Sql("CREATE INDEX IF NOT EXISTS ledger_note ON ledger (note)"),
            Stmt::DropColumnIfEmpty {
                table: "ledger",
                column: "old_note",
            },
            Stmt::DropTableIfEmpty("old_ledger"),
        ];
        assert!(validate(&seed(GOOD)).is_ok());
        assert!(validate(&seed(&[])).is_ok());
    }

    #[test]
    fn data_statements_are_not_schema() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "  update t set a = 1",
            "DELETE FROM t",
            "TRUNCATE t",
            "COPY t FROM stdin",
        ] {
            assert!(refused(sql).contains("data statement"), "{sql}");
        }
    }

    #[test]
    fn drops_must_go_through_the_emptiness_check() {
        for sql in [
            "DROP TABLE t",
            "DROP SCHEMA s",
            "ALTER TABLE t DROP COLUMN c",
        ] {
            assert!(refused(sql).contains("DropTableIfEmpty"), "{sql}");
        }
    }

    #[test]
    fn non_idempotent_and_transaction_statements_are_refused() {
        assert!(refused("CREATE TABLE t (id INT)").contains("IF NOT EXISTS"));
        assert!(refused("CREATE INDEX i ON t (a)").contains("IF NOT EXISTS"));
        assert!(refused("ALTER TABLE t ADD COLUMN c INT").contains("IF NOT EXISTS"));
        assert!(
            refused("CREATE INDEX CONCURRENTLY IF NOT EXISTS i ON t (a)").contains("CONCURRENTLY")
        );
        assert!(refused("COMMIT").contains("transaction"));
    }

    #[test]
    fn names_given_to_the_drop_helpers_are_plain() {
        for name in ["t; drop table x", "T", "", "a.b.c", "1t", "a-b"] {
            let stmts: &'static [Stmt] =
                Box::leak(vec![Stmt::DropTableIfEmpty(name)].into_boxed_slice());
            assert!(validate(&seed(stmts)).is_err(), "{name:?}");
        }
        assert!(validate(&Seed {
            version: 0,
            statements: &[]
        })
        .is_err());
    }

    #[test]
    fn the_program_is_one_transaction_with_the_guard_first_and_the_version_last() {
        let p = program(&seed(&[Stmt::Sql("CREATE TABLE IF NOT EXISTS t (id INT)")]));
        let at = |needle: &str| p.find(needle).unwrap_or_else(|| panic!("missing {needle}"));
        assert_eq!(p.matches("BEGIN;").count(), 1);
        assert!(at("BEGIN;") < at("RAISE EXCEPTION 'database schema is newer"));
        assert!(at("RAISE EXCEPTION 'database schema is newer") < at("entity_types"));
        assert!(at("entity_types") < at("CREATE TABLE IF NOT EXISTS t "));
        assert!(at("CREATE TABLE IF NOT EXISTS t ") < at("INSERT INTO schema_meta"));
        assert!(at("INSERT INTO schema_meta") < at("COMMIT;"));
    }

    #[test]
    fn an_include_resolves_first_in_order_and_an_unknown_or_repeated_name_is_refused() {
        const A: &[&str] = &["CREATE TABLE IF NOT EXISTS a (id INT)"];
        const B: &[&str] = &["CREATE TABLE IF NOT EXISTS b (id INT)"];
        const BAD: &[&str] = &["CREATE TABLE c (id INT)"];
        let resolve = |name: &str| match name {
            "x/a" => Some(A),
            "x/b" => Some(B),
            "x/bad" => Some(BAD),
            _ => None,
        };
        let seed = parse_seed_with(
            r#"{"version": 1, "include": ["x/b", "x/a"], "statements": ["CREATE TABLE IF NOT EXISTS mine (id INT)"]}"#,
            &resolve,
        )
        .unwrap();
        let sql: Vec<&str> = seed
            .statements
            .iter()
            .map(|s| match s {
                Stmt::Sql(q) => *q,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            sql,
            vec![B[0], A[0], "CREATE TABLE IF NOT EXISTS mine (id INT)"]
        );
        for (text, want) in [
            (
                r#"{"version": 1, "include": ["x/zzz"], "statements": []}"#,
                "unknown include",
            ),
            (
                r#"{"version": 1, "include": ["x/a", "x/a"], "statements": []}"#,
                "included twice",
            ),
            (
                r#"{"version": 1, "include": "x/a", "statements": []}"#,
                "list of names",
            ),
            (
                r#"{"version": 1, "include": ["x/bad"], "statements": []}"#,
                "IF NOT EXISTS",
            ),
        ] {
            match parse_seed_with(text, &resolve) {
                Err(SeedError::Invalid(m)) => assert!(m.contains(want), "{text}: {m}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        // The plain parser resolves nothing, so a file that includes is refused, never applied without its tables.
        assert!(matches!(
            parse_seed(r#"{"version": 1, "include": ["x/a"], "statements": []}"#),
            Err(SeedError::Invalid(m)) if m.contains("unknown include")
        ));
    }

    #[test]
    fn a_seed_file_parses_and_is_validated() {
        let ok = parse_seed(
            r#"{"version": 2, "statements": [
                "CREATE TABLE IF NOT EXISTS ledger (id BIGINT PRIMARY KEY)",
                {"drop_column_if_empty": {"table": "ledger", "column": "note"}},
                {"drop_table_if_empty": "scratch"}
            ]}"#,
        )
        .unwrap();
        assert_eq!((ok.version, ok.statements.len()), (2, 3));
        for bad in [
            "not json",
            "[]",
            r#"{"version": "1", "statements": []}"#,
            r#"{"version": 1}"#,
            r#"{"version": 1, "statements": [], "extra": 1}"#,
            r#"{"version": 1, "statements": [5]}"#,
            r#"{"version": 1, "statements": [{"drop_table_if_empty": "x", "y": 1}]}"#,
            r#"{"version": 1, "statements": [{"drop_column_if_empty": {"table": "t"}}]}"#,
            r#"{"version": 0, "statements": []}"#,
            r#"{"version": 1, "statements": ["DROP TABLE t"]}"#,
            r#"{"version": 1, "statements": ["INSERT INTO t VALUES (1)"]}"#,
        ] {
            assert!(
                matches!(parse_seed(bad), Err(SeedError::Invalid(_))),
                "{bad}"
            );
        }
    }
}
