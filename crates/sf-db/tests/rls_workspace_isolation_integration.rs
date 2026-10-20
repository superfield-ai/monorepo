//! Integration tests: the appliance boot migration runner applies the RLS
//! workspace-isolation policies, so cross-workspace reads/writes are denied by
//! Postgres (issue #710).
//!
//! These tests stand up a throwaway Postgres, then apply the master seed with
//! `run_migrations` exactly as the daemon boot sequence does. The seed creates the
//! pgvector extension, so a host cluster (`initdb` + `pg_ctl` via
//! [`LocalPostgresProvisioner`], the same harness as `provision_migrate_integration.rs`)
//! is used only when it has pgvector. Otherwise a pgvector Docker container is used. The
//! tests skip cleanly when neither is available so offline CI is not broken.
//!
//! The cluster is initialised with `--auth=trust`, so the test connects as a
//! purpose-made non-superuser app role to exercise the policies: a Postgres
//! SUPERUSER bypasses even FORCE ROW LEVEL SECURITY, so RLS can only be
//! observed from a non-superuser, non-BYPASSRLS role.
//!
//! Run with the Postgres binaries available:
//! ```bash
//! cargo test -p sf-db --test rls_workspace_isolation_integration -- --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

mod common;

use common::DockerPg;
use sf_db::{LocalPostgresProvisioner, PostgresProvisioner};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Executor, PgPool};

/// `SET LOCAL app.workspace_id = '<uuid>'` SQL for a test-controlled UUID.
///
/// PostgreSQL's `SET` command does not accept bind parameters, so the UUID
/// (always a fixed, test-controlled value) is interpolated as a literal. This
/// mirrors what `setWorkspaceContext` does in `packages/db/rls.ts`.
fn set_workspace_sql(workspace: &str) -> String {
    format!("SET LOCAL app.workspace_id = '{workspace}'")
}

/// Locate a Postgres bin dir with `initdb`, or `None` to skip the test.
fn pg_bin_dir_or_skip() -> Option<PathBuf> {
    let base = Path::new("/usr/lib/postgresql");
    let mut best: Option<(u32, PathBuf)> = None;
    if let Ok(entries) = std::fs::read_dir(base) {
        for e in entries.flatten() {
            let bin = e.path().join("bin");
            if bin.join("initdb").is_file() {
                let major = e
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                if best.as_ref().map(|(m, _)| major > *m).unwrap_or(true) {
                    best = Some((major, bin));
                }
            }
        }
    }
    if best.is_none() {
        eprintln!("skipping rls integration: no /usr/lib/postgresql/<major>/bin with initdb");
    }
    best.map(|(_, p)| p)
}

/// Pick a likely-free high port for the throwaway instance.
fn ephemeral_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

/// Whether the host cluster has pgvector, which the seed needs. The control file sits next to the
/// server's share dir: /usr/share/postgresql/<major>/extension/vector.control.
fn host_has_pgvector(bin_dir: &Path) -> bool {
    bin_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|major| {
            Path::new("/usr/share/postgresql")
                .join(major)
                .join("extension")
                .join("vector.control")
                .is_file()
        })
        .unwrap_or(false)
}

/// Where the throwaway Postgres runs.
enum Db {
    Host {
        provisioner: LocalPostgresProvisioner,
        data_dir: PathBuf,
    },
    Docker(DockerPg),
}

/// Start a throwaway Postgres that can take the seed. Returns its superuser URL
/// (`postgres://superfield@127.0.0.1:PORT/superfield`) and a handle to stop it, or `None` to skip.
async fn start_db(tag: &str) -> Option<(String, Db)> {
    if let Some(bin) = pg_bin_dir_or_skip() {
        if host_has_pgvector(&bin) {
            let data_dir = std::env::temp_dir().join(format!("sf-{tag}-{}", uuid::Uuid::new_v4()));
            let port = ephemeral_port();
            let provisioner = LocalPostgresProvisioner::new(&data_dir)
                .with_port(port)
                .with_health_timeout(Duration::from_secs(60));
            provisioner.start().await.expect("provision postgres");
            let url = provisioner.database_url().expect("local url");
            return Some((
                url,
                Db::Host {
                    provisioner,
                    data_dir,
                },
            ));
        }
    }
    match DockerPg::start() {
        Some(pg) => Some((pg.url("superfield"), Db::Docker(pg))),
        None => {
            eprintln!("skipping rls integration: no host pgvector and no Docker pgvector image");
            None
        }
    }
}

async fn stop_db(db: Db) {
    match db {
        Db::Host {
            provisioner,
            data_dir,
        } => {
            provisioner.stop().await.expect("stop");
            let _ = Command::new("rm").arg("-rf").arg(&data_dir).status();
        }
        Db::Docker(pg) => drop(pg),
    }
}

/// Insert a row into `nexum.corpora` for a workspace. Runs as
/// the (BYPASSRLS-free but) superuser pool so seeding is unaffected by RLS.
async fn seed_repo(admin: &PgPool, workspace: &str, name: &str) {
    admin
        .execute(
            sqlx::query("INSERT INTO nexum.corpora (name, workspace_id) VALUES ($1, $2::uuid)")
                .bind(name)
                .bind(workspace),
        )
        .await
        .expect("seed repo");
}

/// Connect a fresh non-superuser app-role pool to the provisioned cluster.
///
/// `--auth=trust` lets us connect as any existing role without a password.
async fn app_pool(superuser_url: &str, app_role: &str) -> PgPool {
    // superuser_url is postgres://superfield@127.0.0.1:PORT/superfield
    let app_url = superuser_url.replacen("//superfield@", &format!("//{app_role}@"), 1);
    PgPoolOptions::new()
        .max_connections(2)
        .connect(&app_url)
        .await
        .expect("connect app-role pool")
}

/// Create a non-superuser app role and grant it CRUD on the protected table.
async fn create_app_role(admin: &PgPool, role: &str) {
    // Drop-and-recreate so the test is deterministic. NOSUPERUSER + no
    // BYPASSRLS so RLS is actually enforced for this role.
    let _ = admin
        .execute(sqlx::query(&format!("DROP ROLE IF EXISTS {role}")))
        .await;
    admin
        .execute(sqlx::query(&format!(
            "CREATE ROLE {role} LOGIN NOSUPERUSER NOBYPASSRLS"
        )))
        .await
        .expect("create app role");
    admin
        .execute(sqlx::query(&format!(
            "GRANT USAGE ON SCHEMA nexum TO {role}"
        )))
        .await
        .expect("grant schema");
    admin
        .execute(sqlx::query(&format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON nexum.corpora TO {role}"
        )))
        .await
        .expect("grant table");
}

/// Full boot-and-prove flow shared by the test bodies. Returns the running database, the
/// superuser pool, and its URL.
struct Harness {
    db: Db,
    admin: PgPool,
    url: String,
}

async fn boot_and_migrate() -> Option<Harness> {
    let (url, db) = start_db("rls-it").await?;
    let cfg = sf_db::DbConfig::from_url(&url).expect("cfg");
    let admin = sf_db::connect(&cfg).await.expect("connect superuser");

    // The boot sequence: apply the master seed against the live DB.
    let changed = sf_db::run_migrations(&admin).await.expect("apply the seed");
    assert!(changed, "a fresh database must be seeded on boot");

    Some(Harness { db, admin, url })
}

async fn teardown(h: Harness) {
    h.admin.close().await;
    stop_db(h.db).await;
}

// ---------------------------------------------------------------------------
// AC1: cross-workspace SELECT is denied after run_migrations.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread")]
async fn cross_workspace_select_is_denied_after_migration() {
    use sqlx::Acquire;

    let Some(h) = boot_and_migrate().await else {
        return;
    };

    let ws_a = "00000000-0000-0000-0000-00000000000a";
    let ws_b = "00000000-0000-0000-0000-00000000000b";
    seed_repo(&h.admin, ws_a, "alpha-repo").await;
    seed_repo(&h.admin, ws_b, "beta-repo").await;

    create_app_role(&h.admin, "sf_app_select").await;
    let app = app_pool(&h.url, "sf_app_select").await;

    // Under workspace A, only A's rows are visible; B's are denied.
    let mut conn = app.acquire().await.expect("acquire");
    let mut tx = conn.begin().await.expect("begin");
    tx.execute(sqlx::query(&set_workspace_sql(ws_a)))
        .await
        .expect("set workspace A");

    let visible: Vec<(String,)> = sqlx::query_as("SELECT name FROM nexum.corpora ORDER BY name")
        .fetch_all(&mut *tx)
        .await
        .expect("select under A");
    assert_eq!(
        visible,
        vec![("alpha-repo".to_string(),)],
        "workspace A must see only its own rows, not workspace B's"
    );
    tx.rollback().await.expect("rollback");

    // With NO workspace context, the policy is fail-closed: zero rows.
    let mut conn2 = app.acquire().await.expect("acquire 2");
    let mut tx2 = conn2.begin().await.expect("begin 2");
    let unscoped: (i64,) = sqlx::query_as("SELECT count(*) FROM nexum.corpora")
        .fetch_one(&mut *tx2)
        .await
        .expect("unscoped count");
    assert_eq!(
        unscoped.0, 0,
        "an unscoped connection must see no workspace-keyed rows (fail-closed)"
    );
    tx2.rollback().await.expect("rollback 2");

    // Release both checked-out connections back to the pool BEFORE closing it.
    // `PgPool::close()` waits for every checked-out connection to be returned;
    // `conn`/`conn2` are still live locals here, so closing without dropping
    // them first would deadlock.
    drop(conn);
    drop(conn2);
    app.close().await;
    teardown(h).await;
}

// ---------------------------------------------------------------------------
// AC1 (write side): a cross-workspace INSERT/UPDATE is denied.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread")]
async fn cross_workspace_write_is_denied_after_migration() {
    use sqlx::Acquire;

    let Some(h) = boot_and_migrate().await else {
        return;
    };

    let ws_a = "00000000-0000-0000-0000-0000000000aa";
    let ws_b = "00000000-0000-0000-0000-0000000000bb";
    seed_repo(&h.admin, ws_a, "owned-by-a").await;

    create_app_role(&h.admin, "sf_app_write").await;
    let app = app_pool(&h.url, "sf_app_write").await;

    let mut conn = app.acquire().await.expect("acquire");
    let mut tx = conn.begin().await.expect("begin");
    tx.execute(sqlx::query(&set_workspace_sql(ws_a)))
        .await
        .expect("set workspace A");

    // INSERT stamped for a DIFFERENT workspace must fail the WITH CHECK.
    let bad_insert =
        sqlx::query("INSERT INTO nexum.corpora (name, workspace_id) VALUES ($1, $2::uuid)")
            .bind("smuggled")
            .bind(ws_b)
            .execute(&mut *tx)
            .await;
    assert!(
        bad_insert.is_err(),
        "inserting a row stamped for another workspace must be denied by RLS"
    );
    tx.rollback().await.expect("rollback");

    // A correctly-stamped INSERT under the active workspace succeeds.
    let mut conn2 = app.acquire().await.expect("acquire 2");
    let mut tx2 = conn2.begin().await.expect("begin 2");
    tx2.execute(sqlx::query(&set_workspace_sql(ws_a)))
        .await
        .expect("set workspace A again");
    sqlx::query("INSERT INTO nexum.corpora (name, workspace_id) VALUES ($1, $2::uuid)")
        .bind("legit")
        .bind(ws_a)
        .execute(&mut *tx2)
        .await
        .expect("in-workspace insert must succeed");
    tx2.commit().await.expect("commit");

    // Release the checked-out connections before closing the pool (see the
    // select test for why closing with live `PoolConnection`s deadlocks).
    drop(conn);
    drop(conn2);
    app.close().await;
    teardown(h).await;
}

// ---------------------------------------------------------------------------
// AC2: the seed records its version once, and re-running changes nothing.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread")]
async fn seed_records_its_version_once_and_rerunning_leaves_the_policies_alone() {
    let Some(h) = boot_and_migrate().await else {
        return;
    };

    let rows: (i64, i32) = sqlx::query_as("SELECT count(*), max(version) FROM schema_meta")
        .fetch_one(&h.admin)
        .await
        .expect("query schema_meta");
    assert_eq!(
        rows,
        (1, sf_db::SCHEMA_VERSION),
        "one version row, at the source version"
    );

    let policies_before: (i64,) = sqlx::query_as("SELECT count(*) FROM pg_policies")
        .fetch_one(&h.admin)
        .await
        .expect("count policies");
    assert!(
        policies_before.0 > 0,
        "the seed must carry the RLS policies"
    );

    // Re-running has nothing to do and does not duplicate a policy or the version row.
    let changed = sf_db::run_migrations(&h.admin)
        .await
        .expect("re-run the seed");
    assert!(!changed, "second run must have nothing to do");
    let policies_after: (i64,) = sqlx::query_as("SELECT count(*) FROM pg_policies")
        .fetch_one(&h.admin)
        .await
        .expect("count policies after re-run");
    assert_eq!(policies_before.0, policies_after.0);
    let rows_after: (i64,) = sqlx::query_as("SELECT count(*) FROM schema_meta")
        .fetch_one(&h.admin)
        .await
        .expect("query schema_meta after re-run");
    assert_eq!(rows_after.0, 1);

    teardown(h).await;
}

// ---------------------------------------------------------------------------
// AC3: no-RLS regression — if row-level security is not enforced, cross-workspace isolation is
// NOT enforced. This proves the positive test's denial comes from the seed's policies and would
// catch a regression that dropped them.
// ---------------------------------------------------------------------------
#[tokio::test(flavor = "multi_thread")]
async fn without_rls_enforced_isolation_is_not_enforced() {
    use sqlx::Acquire;

    let Some(h) = boot_and_migrate().await else {
        return;
    };
    let admin = &h.admin;

    // Emulate a seed that no longer ships the policies: switch row-level security off.
    admin
        .execute(sqlx::query(
            "ALTER TABLE nexum.corpora NO FORCE ROW LEVEL SECURITY",
        ))
        .await
        .expect("no force rls");
    admin
        .execute(sqlx::query(
            "ALTER TABLE nexum.corpora DISABLE ROW LEVEL SECURITY",
        ))
        .await
        .expect("disable rls");

    let ws_a = "00000000-0000-0000-0000-0000000000a1";
    let ws_b = "00000000-0000-0000-0000-0000000000b1";
    seed_repo(admin, ws_a, "neg-alpha").await;
    seed_repo(admin, ws_b, "neg-beta").await;

    create_app_role(admin, "sf_app_neg").await;
    let app = app_pool(&h.url, "sf_app_neg").await;

    // Without RLS, workspace A sees BOTH rows — isolation is not enforced.
    let mut conn = app.acquire().await.expect("acquire");
    let mut tx = conn.begin().await.expect("begin");
    tx.execute(sqlx::query(&set_workspace_sql(ws_a)))
        .await
        .expect("set workspace A");
    let count: (i64,) = sqlx::query_as("SELECT count(*) FROM nexum.corpora")
        .fetch_one(&mut *tx)
        .await
        .expect("count under A");
    assert_eq!(
        count.0, 2,
        "without RLS, workspace A must see ALL rows — proving the positive test's denial is \
         caused by the seed's policies, not the schema"
    );
    tx.rollback().await.expect("rollback");

    // Release the checked-out connection before closing the pool (a live
    // `PoolConnection` would otherwise make `close()` wait forever).
    drop(conn);
    app.close().await;
    teardown(h).await;
}

// ---------------------------------------------------------------------------
// core-rls-context-lost: `acquire_with_workspace_id` scopes the caller's queries.
//
// The tests above set the context by hand with `SET LOCAL` inside a
// transaction. They never call the helper, so they cannot catch a helper that
// loses the context. The tests below go through the helper itself.
// ---------------------------------------------------------------------------

/// A one-connection app-role pool. Every borrower gets the same physical
/// connection, so a context left behind by one borrower is visible to the next.
async fn single_connection_app_pool(superuser_url: &str, app_role: &str) -> PgPool {
    let app_url = superuser_url.replacen("//superfield@", &format!("//{app_role}@"), 1);
    PgPoolOptions::new()
        .max_connections(1)
        .connect(&app_url)
        .await
        .expect("connect single-connection app-role pool")
}

/// A caller scoped to workspace A sees A's rows and none of B's.
///
/// Defeat run: put back the old body, which ran
/// `set_config('app.workspace_id', $1, true)` on a bare pooled connection.
/// Postgres drops the setting when that statement ends. The caller then sees
/// no rows at all, and this test fails.
#[tokio::test(flavor = "multi_thread")]
async fn acquire_with_workspace_id_scopes_the_callers_queries() {
    let Some(h) = boot_and_migrate().await else {
        return;
    };

    let ws_a = uuid::Uuid::parse_str("00000000-0000-0000-0000-0000000000c1").unwrap();
    let ws_b = uuid::Uuid::parse_str("00000000-0000-0000-0000-0000000000c2").unwrap();
    seed_repo(&h.admin, &ws_a.to_string(), "ctx-alpha").await;
    seed_repo(&h.admin, &ws_b.to_string(), "ctx-beta").await;

    create_app_role(&h.admin, "sf_app_ctx").await;
    let app = single_connection_app_pool(&h.url, "sf_app_ctx").await;

    let mut scoped = sf_db::acquire_with_workspace_id(&app, ws_a)
        .await
        .expect("acquire scoped to workspace A");

    // The context is still set for a later statement on the same handle.
    let setting: (Option<String>,) =
        sqlx::query_as("SELECT current_setting('app.workspace_id', true)")
            .fetch_one(&mut *scoped)
            .await
            .expect("read workspace setting");
    assert_eq!(
        setting.0.as_deref(),
        Some(ws_a.to_string().as_str()),
        "app.workspace_id must still hold workspace A for the caller's next query"
    );

    let visible: Vec<(String,)> = sqlx::query_as("SELECT name FROM nexum.corpora ORDER BY name")
        .fetch_all(&mut *scoped)
        .await
        .expect("select under A");
    assert_eq!(
        visible,
        vec![("ctx-alpha".to_string(),)],
        "a caller scoped to workspace A must see A's row and only A's row"
    );

    // An explicit query for B's rows returns none.
    let b_rows: (i64,) =
        sqlx::query_as("SELECT count(*) FROM nexum.corpora WHERE workspace_id = $1")
            .bind(ws_b)
            .fetch_one(&mut *scoped)
            .await
            .expect("count B's rows under A");
    assert_eq!(
        b_rows.0, 0,
        "workspace A must not see any of workspace B's rows"
    );

    drop(scoped);
    app.close().await;
    teardown(h).await;
}

/// A connection given back to the pool does not carry its workspace context
/// to the next borrower. This holds after a rollback and after a commit.
///
/// Defeat run: make the helper call `set_config(..., false)`. The setting then
/// lives on the session. The next borrower inherits workspace A, and this test
/// fails.
#[tokio::test(flavor = "multi_thread")]
async fn returned_connection_does_not_leak_workspace_context() {
    let Some(h) = boot_and_migrate().await else {
        return;
    };

    let ws_a = uuid::Uuid::parse_str("00000000-0000-0000-0000-0000000000d1").unwrap();
    seed_repo(&h.admin, &ws_a.to_string(), "leak-alpha").await;

    create_app_role(&h.admin, "sf_app_leak").await;
    let app = single_connection_app_pool(&h.url, "sf_app_leak").await;

    let mut scoped = sf_db::acquire_with_workspace_id(&app, ws_a)
        .await
        .expect("acquire scoped to workspace A");
    let (scoped_pid,): (i32,) = sqlx::query_as("SELECT pg_backend_pid()")
        .fetch_one(&mut *scoped)
        .await
        .expect("scoped backend pid");
    let (scoped_count,): (i64,) = sqlx::query_as("SELECT count(*) FROM nexum.corpora")
        .fetch_one(&mut *scoped)
        .await
        .expect("count under A");
    assert_eq!(
        scoped_count, 1,
        "the scoped borrower sees workspace A's row"
    );
    drop(scoped);

    // The pool has one connection, so the next borrower gets the same backend.
    let mut next = app.acquire().await.expect("acquire next borrower");
    let (next_pid,): (i32,) = sqlx::query_as("SELECT pg_backend_pid()")
        .fetch_one(&mut *next)
        .await
        .expect("next backend pid");
    assert_eq!(
        next_pid, scoped_pid,
        "the next borrower must reuse the same backend, or this test proves nothing"
    );

    let (ws, principal): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT current_setting('app.workspace_id', true), \
                current_setting('app.current_principal_id', true)",
    )
    .fetch_one(&mut *next)
    .await
    .expect("read settings as next borrower");
    assert!(
        ws.as_deref().unwrap_or("").is_empty(),
        "app.workspace_id leaked to the next borrower: {ws:?}"
    );
    assert!(
        principal.as_deref().unwrap_or("").is_empty(),
        "app.current_principal_id leaked to the next borrower: {principal:?}"
    );

    let (unscoped_count,): (i64,) = sqlx::query_as("SELECT count(*) FROM nexum.corpora")
        .fetch_one(&mut *next)
        .await
        .expect("count as next borrower");
    assert_eq!(
        unscoped_count, 0,
        "an unscoped next borrower must see no workspace-keyed rows"
    );
    drop(next);

    // A committed scoped write also leaves no context behind.
    let mut writer = sf_db::acquire_with_workspace_id(&app, ws_a)
        .await
        .expect("acquire writer scoped to workspace A");
    sqlx::query("INSERT INTO nexum.corpora (name, workspace_id) VALUES ($1, $2)")
        .bind("leak-alpha-2")
        .bind(ws_a)
        .execute(&mut *writer)
        .await
        .expect("in-workspace insert through the helper must succeed");
    writer.commit().await.expect("commit scoped write");

    let mut after_commit = app.acquire().await.expect("acquire after commit");
    let (ws, principal): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT current_setting('app.workspace_id', true), \
                current_setting('app.current_principal_id', true)",
    )
    .fetch_one(&mut *after_commit)
    .await
    .expect("read settings after commit");
    assert!(
        ws.as_deref().unwrap_or("").is_empty() && principal.as_deref().unwrap_or("").is_empty(),
        "a committed scoped transaction leaked its context: {ws:?} {principal:?}"
    );
    let (after_commit_count,): (i64,) = sqlx::query_as("SELECT count(*) FROM nexum.corpora")
        .fetch_one(&mut *after_commit)
        .await
        .expect("count after commit");
    assert_eq!(
        after_commit_count, 0,
        "no rows are visible after the commit"
    );
    drop(after_commit);

    let (committed,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM nexum.corpora WHERE name = 'leak-alpha-2'")
            .fetch_one(&h.admin)
            .await
            .expect("admin sees the committed row");
    assert_eq!(committed, 1, "the scoped write was committed");

    app.close().await;
    teardown(h).await;
}
