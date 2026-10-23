//! The appliance schema: one master seed and one declared schema version.
//!
//! The schema is a single idempotent, convergent SQL program, `seed/schema.sql`. It leaves an
//! empty database, an already seeded database, and a database built by the old numbered
//! per-component chain in the same schema. A schema change is an edit to that file and a bump of
//! [`SCHEMA_VERSION`], not a new numbered file.
//!
//! # Rules (docs/engineering-strategy.md, "Database migration policy")
//!
//! - **Schema only.** The seed never reads or rewrites row data. It does not touch the legacy
//!   `schema_migrations` table that older databases carry.
//! - **Before rollout, not at request time.** `superfield migrate` and the daemon boot run
//!   [`run_migrations`] before the HTTP server binds.
//! - **Version in source.** [`SCHEMA_VERSION`] is recorded in `schema_meta` inside the same
//!   transaction as the schema. A database recorded at a newer version than this source is refused
//!   before any statement runs, and [`check_schema_version`] lets every versioned operation refuse
//!   a mismatch.
//! - **Drops only when empty.** A drop must first check that the column or table is empty and abort
//!   the seed if it is not. The one drop today is the plaintext `auth.sessions.token` column.
//!
//! The old numbered files live on as a test fixture in `tests/legacy_chain`. A test builds a
//! database from them, then proves the seed converges it and keeps its rows.

use sqlx::{Executor, PgPool};
use thiserror::Error;

/// Bump on every schema change.
///
/// - 1: the master seed replaces the numbered chain.
/// - 2: `nexum.relations` carries its `workspace_id`.
/// - 3: `auth.sessions` stores a SHA-256 `token_hash`, never the plaintext token.
/// - 4: the seed creates no `sharp` schema. `runtime_signals` moves to `forge`, keyed by commit id.
/// - 5: `nexum.relations` joins the workspace-isolation list, so it carries forced row level security.
pub const SCHEMA_VERSION: i32 = 5;

/// The master seed, embedded so the binary needs no files beside it.
const SEED_SCHEMA: &str = include_str!("../seed/schema.sql");

/// Advisory lock key, so two seeds never run at once.
const LOCK_KEY: i64 = 7_101_002;

/// Error raised while applying the seed or checking the schema version.
///
/// Distinct from [`crate::provisioner::ProvisionerError`] so the daemon can surface a schema
/// failure as an actionable error that is unambiguously *not* a provisioning failure.
#[derive(Debug, Error)]
pub enum MigrationError {
    /// The version table could not be created or queried.
    #[error("schema version tracking error: {0}")]
    Tracking(String),

    /// The seed's SQL failed. The transaction was rolled back, so nothing was recorded.
    #[error("master seed failed: {0}")]
    Seed(sqlx::Error),

    /// The database was seeded by a different version of the source.
    #[error(
        "database schema version {database} does not match source version {source_version}: \
         {hint}"
    )]
    VersionMismatch {
        /// The version recorded in the database, or 0 when it was never seeded.
        database: i32,
        /// This source's version.
        source_version: i32,
        /// What to do about it.
        hint: &'static str,
    },
}

/// The full program `superfield migrate` runs: lock, version guard, schema, version record.
///
/// The guard runs before any schema statement, so a database from a newer release is refused
/// without a single change.
pub fn seed_sql() -> String {
    let v = SCHEMA_VERSION;
    format!(
        r#"
BEGIN;
SELECT pg_advisory_xact_lock({LOCK_KEY});
CREATE TABLE IF NOT EXISTS schema_meta (
    id      BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    version INTEGER NOT NULL
);
DO $guard$
BEGIN
    IF EXISTS (SELECT 1 FROM schema_meta WHERE version > {v}) THEN
        RAISE EXCEPTION 'database schema is newer than this seed (source version {v})';
    END IF;
END
$guard$;
{SEED_SCHEMA}
INSERT INTO schema_meta (id, version) VALUES (TRUE, {v})
    ON CONFLICT (id) DO UPDATE SET version = EXCLUDED.version;
COMMIT;
"#
    )
}

/// The version recorded in the database, or `None` when it was never seeded.
pub async fn recorded_version(pool: &PgPool) -> Result<Option<i32>, MigrationError> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('schema_meta') IS NOT NULL")
        .fetch_one(pool)
        .await
        .map_err(|e| MigrationError::Tracking(e.to_string()))?;
    if !exists {
        return Ok(None);
    }
    sqlx::query_scalar("SELECT version FROM schema_meta WHERE id")
        .fetch_optional(pool)
        .await
        .map_err(|e| MigrationError::Tracking(e.to_string()))
}

/// Refuse to run against a database that was not seeded by this version of the source.
pub async fn check_schema_version(pool: &PgPool) -> Result<(), MigrationError> {
    match recorded_version(pool).await? {
        Some(v) if v == SCHEMA_VERSION => Ok(()),
        Some(v) if v > SCHEMA_VERSION => Err(MigrationError::VersionMismatch {
            database: v,
            source_version: SCHEMA_VERSION,
            hint: "the database is newer than this build. Upgrade the build",
        }),
        Some(v) => Err(MigrationError::VersionMismatch {
            database: v,
            source_version: SCHEMA_VERSION,
            hint: "run `superfield migrate` before starting",
        }),
        None => Err(MigrationError::VersionMismatch {
            database: 0,
            source_version: SCHEMA_VERSION,
            hint: "run `superfield migrate` before starting",
        }),
    }
}

/// Apply the master seed. Returns the version now recorded (always [`SCHEMA_VERSION`]) and whether
/// anything was out of date: `false` when the database already carried this version.
///
/// A database recorded at a newer version is refused before any change. Any other failure rolls
/// the whole transaction back.
pub async fn apply_seed(pool: &PgPool) -> Result<bool, MigrationError> {
    let before = recorded_version(pool).await?;
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| MigrationError::Tracking(e.to_string()))?;
    if let Err(source) = conn.execute(seed_sql().as_str()).await {
        // A failed simple-query batch leaves the transaction aborted. Close it before the
        // connection returns to the pool.
        let _ = conn.execute("ROLLBACK").await;
        if let Some(v) = before.filter(|v| *v > SCHEMA_VERSION) {
            return Err(MigrationError::VersionMismatch {
                database: v,
                source_version: SCHEMA_VERSION,
                hint: "the database is newer than this build. Upgrade the build",
            });
        }
        return Err(MigrationError::Seed(source));
    }
    Ok(before != Some(SCHEMA_VERSION))
}

/// Apply the master seed, then check the recorded version. The daemon boot and `superfield
/// migrate` call this.
pub async fn run_migrations(pool: &PgPool) -> Result<bool, MigrationError> {
    let changed = apply_seed(pool).await?;
    check_schema_version(pool).await?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_seed_is_one_transaction_that_records_its_version_last() {
        let sql = seed_sql();
        let begin = sql.find("BEGIN;").expect("begin");
        let guard = sql.find("RAISE EXCEPTION").expect("guard");
        let schema = sql
            .find("CREATE SCHEMA IF NOT EXISTS")
            .expect("a schema statement");
        let record = sql.find("INSERT INTO schema_meta").expect("version record");
        let commit = sql.rfind("COMMIT;").expect("commit");
        assert!(begin < guard && guard < schema && schema < record && record < commit);
        assert_eq!(
            sql.matches("BEGIN;").count(),
            1,
            "the seed must not nest transactions"
        );
    }

    #[test]
    fn the_seed_never_reads_or_rewrites_rows() {
        // Schema only: no data statements outside object definitions. Triggers, policies, and
        // function bodies are allowed to mention rows. Top-level data statements are not.
        for (n, line) in SEED_SCHEMA.lines().enumerate() {
            // Statements start at column 0. Indented lines are bodies of functions and triggers.
            let t = line.to_ascii_uppercase();
            assert!(
                !(t.starts_with("INSERT INTO")
                    || t.starts_with("UPDATE ")
                    || t.starts_with("DELETE FROM")
                    || t.starts_with("TRUNCATE")),
                "seed/schema.sql line {} is a data statement: {line}",
                n + 1
            );
        }
    }

    #[test]
    fn the_orchestrator_cursor_is_in_the_seed() {
        assert!(SEED_SCHEMA.contains("gardening_cursor"));
    }
}
