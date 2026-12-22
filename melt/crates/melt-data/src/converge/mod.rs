//! The schema migration: one operation that makes the live database match the wanted schema.
//!
//! An application gives melt a [`Schema`]: a version and the `CREATE` and `GRANT` statements of the schema it
//! wants, one definition per object. [`apply`] takes an advisory lock, builds the wanted schema in a scratch
//! schema of the same database, reads the Postgres catalog of the scratch and of the live schema, applies the
//! difference to the live schema, drops the scratch schema and records the version, all in one transaction.
//! Postgres parses the file, so melt needs no SQL parser and no outside tool.
//!
//! - **It assumes no prior state.** An empty database, one an earlier release built and a converged one end in
//!   the same schema. A converged database gets no statement.
//! - **It never destroys data.** A table or column the file does not name is removed only when it holds no data.
//!   A column whose type differs, and a rule the rows do not meet, such as `NOT NULL`, are left as they are.
//!   All of these are listed in [`Report::left`], and none of them fails the migration.
//! - **It removes** an index, constraint, trigger, function, view or grant the file does not name. A grant is
//!   removed only from a role the file grants to, or granted to before (`schema_grantees`), and never below what
//!   the database's default privileges give that role. Grants made outside the file to other roles stay.
//! - **It compares only what the connected admin role owns** in its current schema, and nothing an extension owns.
//! - **A killed or failed run leaves nothing**, the scratch schema included: it is one transaction.

mod catalog;
mod file;
mod plan;

pub use file::{parse, parse_with, validate, Includes};

use std::fmt;
use std::time::Duration;

use melt_pg::{Connection, PgError};

use crate::schema::APP_DDL;

/// The wanted schema of an application: its declared version and its own statements. The framework tables
/// (`schema::APP_DDL`) are always part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
    /// Bump on every schema change. Starts at 1.
    pub version: i32,
    pub statements: Vec<String>,
}

impl Schema {
    pub fn new<S: Into<String>>(version: i32, statements: impl IntoIterator<Item = S>) -> Self {
        Schema {
            version,
            statements: statements.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Pg(PgError),
    /// The schema file is wrong. Nothing was run.
    Invalid(String),
    /// The database was migrated by a different version of the source.
    VersionMismatch {
        /// The version recorded in the database, or 0 when it was never migrated.
        database: i32,
        source_version: i32,
        hint: &'static str,
    },
    /// The wanted schema holds something the comparison does not cover, or writes outside its own schema.
    /// Nothing was changed.
    Uncovered(String),
    /// A statement failed. The transaction was rolled back, so nothing changed.
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Pg(e) => write!(f, "{e}"),
            Error::Invalid(m) => write!(f, "invalid schema file: {m}"),
            Error::VersionMismatch {
                database,
                source_version,
                hint,
            } => write!(
                f,
                "database schema version {database} does not match source version {source_version}: {hint}"
            ),
            Error::Uncovered(m) => write!(f, "the schema migration refuses this schema: {m}"),
            Error::Failed(m) => write!(f, "schema migration failed and was rolled back: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<PgError> for Error {
    fn from(e: PgError) -> Self {
        Error::Pg(e)
    }
}

/// What a run found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub version: i32,
    /// The statements run against the live schema, or, from [`inspect`], the ones a run would try. Empty on a
    /// converged database.
    pub statements: Vec<String>,
    /// What was left as it is, one line each, with the reason.
    pub left: Vec<String>,
    /// True when a statement ran or the recorded version moved.
    pub changed: bool,
}

/// Advisory lock key, shared with `seed::apply`, so two schema programs never run at once.
const LOCK_KEY: i64 = 0x6d65_6c74_7365_6564;
/// The scratch schema. It exists only inside the migration's transaction.
pub const SCRATCH: &str = "melt_wanted_schema";
const ATTEMPTS: u32 = 5;
const FIRST_PAUSE: Duration = Duration::from_millis(200);

fn newer_hint() -> &'static str {
    "the database is newer than this build. Upgrade the build"
}

/// The version recorded in the database, or `None` when it was never migrated.
pub fn recorded_version(c: &mut Connection) -> Result<Option<i32>, PgError> {
    crate::seed::recorded_version(c)
}

/// Refuse to run against a database that was not migrated at this source version.
pub fn check_version(c: &mut Connection, source_version: i32) -> Result<(), Error> {
    let mismatch = |database, hint| Error::VersionMismatch {
        database,
        source_version,
        hint,
    };
    match recorded_version(c)? {
        Some(v) if v == source_version => Ok(()),
        Some(v) if v > source_version => Err(mismatch(v, newer_hint())),
        Some(v) => Err(mismatch(v, "run the schema migration before starting")),
        None => Err(mismatch(0, "run the schema migration before starting")),
    }
}

/// Make the live schema match `schema`. `admin` must be connected to the app database as the admin role.
///
/// A database recorded at a newer version is refused before any change. A failure rolls the whole transaction
/// back. After SQLSTATE `40P01` or `40001` the whole run starts again, with a growing pause.
pub fn apply(admin: &mut Connection, schema: &Schema) -> Result<Report, Error> {
    validate(schema)?;
    let mut attempt = 1;
    let mut pause = FIRST_PAUSE;
    loop {
        let e = match run(admin, schema, Mode::Apply) {
            Ok(report) => return Ok(report),
            Err(e) => e,
        };
        let code = match &e {
            Error::Pg(pg) => pg.sqlstate().filter(|c| matches!(*c, "40001" | "40P01")),
            _ => None,
        };
        let Some(code) = code else {
            return Err(match e {
                Error::Pg(pg) => Error::Failed(pg.to_string()),
                other => other,
            });
        };
        if attempt >= ATTEMPTS {
            return Err(Error::Failed(format!(
                "{e} (gave up after {attempt} attempts)"
            )));
        }
        eprintln!(
            "melt-data: schema attempt {attempt} of {ATTEMPTS} failed with SQLSTATE {code}, retrying in {} ms",
            pause.as_millis()
        );
        std::thread::sleep(pause);
        attempt += 1;
        pause *= 2;
    }
}

/// Compare without changing anything: what a run would try, and what it would leave.
pub fn inspect(admin: &mut Connection, schema: &Schema) -> Result<Report, Error> {
    validate(schema)?;
    run(admin, schema, Mode::Inspect)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Apply,
    Inspect,
}

/// One transaction. It ends in `COMMIT` for a successful apply and in `ROLLBACK` for everything else.
fn run(c: &mut Connection, schema: &Schema, mode: Mode) -> Result<Report, Error> {
    // Read committed, whatever the session's default: a table found empty is asked again after its lock
    // (`holds_nothing`), and only a new snapshot sees a row committed while the lock was waited for.
    c.batch_execute("BEGIN ISOLATION LEVEL READ COMMITTED")?;
    let result = converge(c, schema, mode).and_then(|report| {
        if mode == Mode::Apply {
            c.batch_execute("COMMIT")?;
        }
        Ok(report)
    });
    if result.is_err() || mode == Mode::Inspect {
        let _ = c.batch_execute("ROLLBACK");
    }
    result
}

fn converge(c: &mut Connection, schema: &Schema, mode: Mode) -> Result<Report, Error> {
    c.batch_execute(&format!("SELECT pg_advisory_xact_lock({LOCK_KEY})"))?;
    let before = recorded_version(c)?;
    if let Some(v) = before.filter(|v| *v > schema.version) {
        return Err(Error::VersionMismatch {
            database: v,
            source_version: schema.version,
            hint: newer_hint(),
        });
    }
    let target = c.query("SELECT current_schema()::text", &[])?.rows[0][0]
        .clone()
        .ok_or_else(|| Error::Uncovered("the connection has no current schema".into()))?;
    // An extension's types and functions live in the app schema, and the file may name them.
    let extensions = c
        .query(
            "SELECT count(*)::text FROM pg_extension WHERE extnamespace = $1::text::regnamespace",
            &[Some(&target)],
        )?
        .rows[0][0]
        .as_deref()
        != Some("0");
    let scratch_path = if extensions {
        format!("{}, {}", plan::ident(SCRATCH), plan::ident(&target))
    } else {
        plan::ident(SCRATCH)
    };
    let live_path = plan::ident(&target);

    let search_path = |c: &mut Connection, path: &str| {
        c.batch_execute(&format!("SET LOCAL search_path TO {path}"))
    };
    search_path(c, &live_path)?;
    let live = catalog::read(c, &target)?;

    c.batch_execute(&format!("CREATE SCHEMA {}", plan::ident(SCRATCH)))?;
    search_path(c, &scratch_path)?;
    let wanted_statements: Vec<String> = APP_DDL
        .iter()
        .map(|s| s.to_string())
        .chain(schema.statements.iter().cloned())
        .collect();
    for sql in &wanted_statements {
        c.batch_execute(sql)
            .map_err(|e| Error::Failed(format!("{e} in the statement: {sql}")))?;
    }
    let wanted = catalog::read(c, SCRATCH)?;
    let uncovered = wanted.uncovered();
    if !uncovered.is_empty() {
        return Err(Error::Uncovered(format!(
            "it holds what the comparison does not cover: {}",
            uncovered.join(", ")
        )));
    }
    search_path(c, &live_path)?;
    if catalog::read(c, &target)? != live {
        return Err(Error::Uncovered(format!(
            "a statement changes the schema {target} by name. Leave every name in the file unqualified"
        )));
    }

    let managed = plan::managed_roles(c, &live, file::grantees(&wanted_statements))?;
    let mut report = Report {
        version: schema.version,
        ..Report::default()
    };
    plan::Run {
        c,
        target: &target,
        wanted: &wanted,
        managed: &managed,
        execute: mode == Mode::Apply,
        report: &mut report,
    }
    .converge(&live)?;

    c.batch_execute(&format!("DROP SCHEMA {} CASCADE", plan::ident(SCRATCH)))?;
    if mode == Mode::Apply {
        let roles = file::grantees(&wanted_statements);
        for role in &roles {
            c.query(
                "INSERT INTO schema_grantees (role) VALUES ($1) ON CONFLICT DO NOTHING",
                &[Some(role)],
            )?;
        }
        if before != Some(schema.version) {
            c.query(
                "INSERT INTO schema_meta (id, version) VALUES (TRUE, $1::text::int) ON CONFLICT (id) DO UPDATE SET version = EXCLUDED.version",
                &[Some(&schema.version.to_string())],
            )?;
        }
    }
    report.changed = !report.statements.is_empty() || before != Some(schema.version);
    Ok(report)
}
