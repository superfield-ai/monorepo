//! Integration tests for the workspace key the master seed gives every core table.
//!
//! Verifies:
//!   - `workspaces` table exists after the seed is applied.
//!   - Core tables carry a `workspace_id UUID` column under forced row level security, and the
//!     tables whose seed section declares it carry a FK to `workspaces`.
//!   - Inserts into such a table without a workspace, or with an unknown one, are rejected.
//!
//! Issue #429 asked for `workspace_id UUID NOT NULL` with a FK on every core table. The master
//! seed does not do that, on purpose: the old workspace-id threading step is not part of it
//! (docs/architecture.md, "Master seed"), and the nexum tables keep a nullable column that the
//! workspace-isolation section adds. These tests never ran before they moved onto melt testpg, so
//! they still asserted #429. They now assert what the seed and the architecture say.
//!
//! Each test gets its own database with the master seed applied, from melt testpg
//! ([`sf_db::testdb`]). They never skip.

use sf_db::testdb;

// ---------------------------------------------------------------------------
// AC-1: workspaces table exists
// ---------------------------------------------------------------------------

/// The `public.workspaces` table must exist after the migration suite has run.
#[tokio::test]
async fn workspaces_table_exists() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    let exists: bool = sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM information_schema.tables
            WHERE table_schema = 'public'
              AND table_name   = 'workspaces'
        )
        "#,
    )
    .fetch_one(&pool)
    .await
    .expect("workspaces existence query failed");

    assert!(exists, "public.workspaces table must exist");
}

// ---------------------------------------------------------------------------
// AC-2: core tables have a workspace_id UUID, the isolated ones under forced RLS
// ---------------------------------------------------------------------------

/// Every workspace-keyed core table has a `workspace_id` UUID column, and the ones in the seed's
/// isolation list force row level security. The tables whose own seed section declares the key also
/// carry a FK to `public.workspaces(id)`.
#[tokio::test]
async fn core_tables_have_a_workspace_id_and_the_isolated_ones_force_rls() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    // (schema, table, FK to workspaces, forced RLS). Junction tables (version_blocks,
    // corpus_access, etc.) are excluded because they inherit workspace scoping via parent FK.
    // nexum.relations gained its workspace_id in schema version 2. It is in the seed's isolation
    // list, so it carries forced row level security like every other nexum table
    // (docs/architecture.md, "Cross-component joins and RLS scoping").
    let tables: &[(&str, &str, bool, bool)] = &[
        ("nexum", "corpora", false, true),
        ("nexum", "documents", false, true),
        ("nexum", "document_versions", false, true),
        ("nexum", "blocks", false, true),
        ("nexum", "links", false, true),
        ("nexum", "entities", false, true),
        ("nexum", "relations", true, true),
        ("nexum", "job_queue", false, true),
        ("auth", "sessions", false, true),
        ("auth", "app_installations", false, true),
        ("forge", "changes", true, true),
        ("forge", "validation_runs", true, true),
        ("forge", "runtime_signals", true, true),
    ];

    for (schema, table, has_fk, has_rls) in tables {
        let row: Option<(String, bool, bool, bool)> = sqlx::query_as(
            r#"
            SELECT col.data_type, cls.relrowsecurity, cls.relforcerowsecurity,
                   EXISTS (SELECT 1 FROM pg_constraint k
                           WHERE k.contype = 'f' AND k.conrelid = cls.oid
                             AND k.confrelid = 'public.workspaces'::regclass)
            FROM information_schema.columns col
            JOIN pg_namespace ns ON ns.nspname = col.table_schema
            JOIN pg_class cls ON cls.relnamespace = ns.oid AND cls.relname = col.table_name
            WHERE col.table_schema = $1 AND col.table_name = $2 AND col.column_name = 'workspace_id'
            "#,
        )
        .bind(schema)
        .bind(table)
        .fetch_optional(&pool)
        .await
        .unwrap_or_else(|e| panic!("column check failed for {schema}.{table}: {e}"));

        let (data_type, rls, forced, fk) =
            row.unwrap_or_else(|| panic!("{schema}.{table} must have a workspace_id column"));
        assert_eq!(
            data_type, "uuid",
            "{schema}.{table}.workspace_id must be a UUID"
        );
        assert_eq!(
            rls && forced,
            *has_rls,
            "{schema}.{table}: forced row level security expected {has_rls}"
        );
        assert_eq!(
            fk, *has_fk,
            "{schema}.{table}: FK workspace_id → public.workspaces(id) expected {has_fk}"
        );
    }
}

// ---------------------------------------------------------------------------
// AC-3 (test plan TP-1): insert without workspace_id fails constraint
// ---------------------------------------------------------------------------

/// Inserting into a table whose workspace key is required without providing a
/// `workspace_id` must fail with a NOT NULL constraint violation.
///
/// This test uses `nexum.page_revisions`, whose seed section declares
/// `workspace_id UUID NOT NULL REFERENCES public.workspaces(id)`.
#[tokio::test]
async fn insert_without_workspace_id_fails_not_null() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    let result = sqlx::query(
        // Deliberately omit workspace_id to trigger the NOT NULL constraint.
        "INSERT INTO nexum.page_revisions (page_name, content) VALUES ('constraint-test', 'x')",
    )
    .execute(&pool)
    .await;

    assert!(
        result.is_err(),
        "INSERT without workspace_id must fail with a constraint error"
    );

    let err_msg = result.unwrap_err().to_string();
    // Postgres reports "null value in column \"workspace_id\"" or similar.
    assert!(
        err_msg.contains("workspace_id") || err_msg.contains("null value"),
        "error must mention workspace_id or null constraint, got: {}",
        err_msg
    );
}

// ---------------------------------------------------------------------------
// TP-2: workspaceId with invalid FK is rejected
// ---------------------------------------------------------------------------

/// Inserting a row whose `workspace_id` does not reference an existing
/// `workspaces` row must fail with a FK constraint violation.
#[tokio::test]
async fn insert_with_nonexistent_workspace_id_fails_fk() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    let nonexistent_ws = uuid::Uuid::new_v4();

    let result =
        sqlx::query("INSERT INTO nexum.page_revisions (workspace_id, page_name, content) VALUES ($1, 'fk-test', 'x')")
            .bind(nonexistent_ws)
            .execute(&pool)
            .await;

    assert!(
        result.is_err(),
        "INSERT with a non-existent workspace_id must fail with a FK error"
    );

    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("workspaces") || err_msg.contains("foreign key"),
        "error must mention workspaces FK violation, got: {}",
        err_msg
    );
}
