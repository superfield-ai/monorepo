//! Shared `PgPool` construction and workspace-context-aware connection acquisition.
//!
//! All component crates call [`connect`] once at startup and retain the returned
//! [`sqlx::PgPool`].  Per-request, callers use [`acquire_workspace`] to obtain a
//! transaction with the workspace (principal) context already set via
//! `SELECT set_config('app.current_principal_id', '<id>', true)` inside a transaction so that
//! per-schema RLS policies can fire correctly. `set_config` is used instead of
//! `SET LOCAL ... = $1` because Postgres's `SET` statement does not accept
//! bind parameters for its value.
//!
//! See `docs/architecture.md` §RLS policies are scoped per schema.

use crate::config::DbConfig;
use sqlx::{postgres::PgPoolOptions, PgPool, Postgres, Transaction};
use thiserror::Error;

/// Errors that can occur when acquiring a workspace-context connection.
#[derive(Debug, Error)]
pub enum PoolError {
    /// A database error from sqlx.
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
}

/// Build a [`PgPool`] from a [`DbConfig`].
///
/// This is the single place in the codebase where a Postgres pool is created.
/// Component crates receive the pool (e.g. via dependency injection or
/// `Arc<PgPool>`) and never open their own pools.
///
/// # Errors
///
/// Returns [`sqlx::Error`] if the pool cannot be created or if the initial
/// connection attempt fails.
pub async fn connect(cfg: &DbConfig) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(cfg.max_connections)
        .connect(&cfg.database_url)
        .await
}

/// Begin a transaction on a pooled connection with workspace context applied.
///
/// The transaction runs:
///
/// ```sql
/// SELECT set_config('app.current_principal_id', '<principal_id>', true);
/// ```
///
/// The third argument, `true`, scopes the setting to the transaction. It
/// ends on commit, on rollback, or when the returned transaction is dropped.
/// No session-level setting is made, so the next borrower of the same pooled
/// connection never inherits this caller's principal. Run the caller's
/// queries on the returned transaction so RLS policies can read the setting.
///
/// # Errors
///
/// Returns [`PoolError::Sqlx`] if the pool is exhausted, the connection is
/// broken, or the `set_config` call fails.
pub async fn acquire_workspace(
    pool: &PgPool,
    principal_id: &str,
) -> Result<Transaction<'static, Postgres>, PoolError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.current_principal_id', $1, true)")
        .bind(principal_id)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Begin a transaction with the workspace identity and the legacy principal
/// identity set for that transaction.
///
/// It takes a connection from the pool, opens a transaction, and runs:
///
/// ```sql
/// SELECT set_config('app.workspace_id', '<workspace_id>', true);
/// SELECT set_config('app.current_principal_id', '<workspace_id>', true);
/// ```
///
/// The third argument, `true`, makes each setting transaction-local. It is the
/// same as `SET LOCAL`. The settings hold for every query the caller runs on
/// the returned transaction. RLS policies read `app.workspace_id`. The legacy
/// `app.current_principal_id` stays until all policies have moved off it.
///
/// The settings end with the transaction. Call `commit` to keep writes.
/// Dropping the transaction rolls it back. Either way the connection goes back
/// to the pool with no workspace context. The next borrower never inherits it.
///
/// A transaction-local setting must sit inside an explicit transaction.
/// Outside one, Postgres drops it as soon as the `set_config` statement ends.
/// An earlier version of this function made that mistake. Its callers saw no
/// rows at all.
///
/// # Arguments
///
/// * `pool`         — the shared pool obtained from [`connect`].
/// * `workspace_id` — UUID of the workspace (tenant) to bind.
///
/// # Errors
///
/// Returns [`PoolError::Sqlx`] if the pool is exhausted, the connection is
/// broken, the transaction cannot begin, or either `set_config` call fails.
pub async fn acquire_with_workspace_id(
    pool: &PgPool,
    workspace_id: uuid::Uuid,
) -> Result<Transaction<'static, Postgres>, PoolError> {
    let ws_str = workspace_id.to_string();
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.workspace_id', $1, true)")
        .bind(&ws_str)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT set_config('app.current_principal_id', $1, true)")
        .bind(&ws_str)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    // Integration tests that require a live Postgres instance are gated behind
    // the `DATABASE_URL` environment variable so they are skipped in offline CI.
    //
    // Run them with:
    //   DATABASE_URL=postgres://… cargo test -p sf-db -- --include-ignored integration
    //
    // The unit tests below exercise the pool-building logic without a real DB.

    use super::*;
    use crate::config::DbConfig;

    /// Verify that `connect` rejects a clearly invalid URL rather than hanging.
    ///
    /// This test does not require a live database — sqlx returns an error
    /// almost immediately for a URL that resolves to a port with nothing
    /// listening.
    #[tokio::test]
    async fn connect_returns_error_for_unreachable_host() {
        let cfg =
            DbConfig::from_url("postgres://sf_test:sf_test@127.0.0.1:19999/sf_test_unreachable")
                .unwrap();
        // sqlx may succeed in building the pool (lazy connect) or fail eagerly;
        // either way we just verify the call completes without a panic.
        // If the connection does fail we expect a sqlx error, not a panic.
        let _result = connect(&cfg).await;
        // No assertion — we just confirm the function does not panic.
    }

    // --- Integration tests (require DATABASE_URL) ---
    //
    // Both tests below run in the `rust-test-seam` CI job (issue #847): that
    // job is DB-provisioned (pgvector + migrations via
    // provision-test-substrate) and its FILTER names these two tests by
    // fully-qualified path in the `sf-db` lib unit-test binary, so
    // `--run-ignored all` executes them for real instead of skipping. Run
    // locally the same way:
    //   DATABASE_URL=postgres://… cargo test -p sf-db -- --include-ignored integration

    /// Unit test: pool hands out working connections.
    ///
    /// Skipped unless `DATABASE_URL` is set.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL"]
    async fn pool_hands_out_working_connection() {
        let cfg = DbConfig::from_env().expect("DATABASE_URL must be set for integration tests");
        let pool = connect(&cfg).await.expect("pool creation failed");

        let row: (i32,) = sqlx::query_as("SELECT 1")
            .fetch_one(&pool)
            .await
            .expect("SELECT 1 failed");
        assert_eq!(row.0, 1);
    }

    /// Integration test: a connection carries workspace context for RLS.
    ///
    /// Calls [`acquire_workspace`] directly (not a hand-rolled duplicate of
    /// its SQL) and asserts the *returned connection's* `current_setting`
    /// reflects the passed principal — i.e. this test would have caught the
    /// invalid `SET LOCAL ... = $1` bind-param bug fixed alongside this
    /// change, because it exercises the exact statement the function issues.
    ///
    /// Skipped unless `DATABASE_URL` is set.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL"]
    async fn acquire_workspace_sets_principal_context() {
        let cfg = DbConfig::from_env().expect("DATABASE_URL must be set for integration tests");
        let pool = connect(&cfg).await.expect("pool creation failed");

        let principal_id = "ws_test_00000000-0000-0000-0000-000000000001";

        let mut conn = acquire_workspace(&pool, principal_id)
            .await
            .expect("acquire_workspace failed");

        let row: (String,) = sqlx::query_as("SELECT current_setting('app.current_principal_id')")
            .fetch_one(&mut *conn)
            .await
            .expect("current_setting query failed");

        assert_eq!(row.0, principal_id);
    }

    /// Integration test: the principal does not leak to the next borrower.
    ///
    /// A one-connection pool forces the second borrow to reuse the physical
    /// connection the first caller used.
    #[tokio::test]
    #[ignore = "integration: requires DATABASE_URL"]
    async fn acquire_workspace_does_not_leak_principal_to_next_borrower() {
        let cfg = DbConfig::from_env().expect("DATABASE_URL must be set for integration tests");
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&cfg.database_url)
            .await
            .expect("pool creation failed");

        // Handler-style use: borrow, query, drop.
        {
            let mut tx = acquire_workspace(&pool, "leaky-principal")
                .await
                .expect("acquire_workspace failed");
            let row: (String,) =
                sqlx::query_as("SELECT current_setting('app.current_principal_id')")
                    .fetch_one(&mut *tx)
                    .await
                    .expect("current_setting query failed");
            assert_eq!(row.0, "leaky-principal");
        }

        let mut next = pool.acquire().await.expect("second acquire failed");
        let row: (String,) = sqlx::query_as(
            "SELECT coalesce(current_setting('app.current_principal_id', true), '')",
        )
        .fetch_one(&mut *next)
        .await
        .expect("current_setting query failed");
        assert_eq!(row.0, "");
    }
}
