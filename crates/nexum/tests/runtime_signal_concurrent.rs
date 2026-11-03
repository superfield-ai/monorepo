//! Concurrent first runtime signals for one new deployment converge on one deployment node.
//!
//! `project_runtime_signal` inserts the deployment node with `ON CONFLICT DO NOTHING` against the partial unique
//! index `deployment_entity_unique_idx` (seed/schema.sql) and re-selects. These tests run on real PostgreSQL from
//! melt testpg. The scout that measured the earlier defect (40 of 40 rounds with duplicate nodes, up to 5 nodes)
//! is recorded in docs/code-reviews/2026-11-02-monorepo-deep-review/products-review.md.
//!
//! * `concurrent_first_signals_leave_one_deployment_node` is the inverted scout: eight writers over forty rounds
//!   leave one node, zero failed writers, and one relation target per deployment.
//! * `seed_aborts_naming_duplicates_and_leaves_rows_unchanged` pins the seed guard: existing duplicates abort the
//!   seed with a named count and no row is touched (Database migration policy: the seed never rewrites row data).
//! * `clean_seed_rerun_is_a_noop` pins that a second seed run on a clean database succeeds.

use nexum::runtime_signal_projection::project_runtime_signal;
use nexum::testdb;
use sqlx::PgPool;
use uuid::Uuid;

const WRITERS: usize = 8;
const ROUNDS: usize = 40;

async fn insert_workspace(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO public.workspaces (slug, display_name) VALUES ($1, $2) RETURNING id",
    )
    .bind(format!("rts-conc-{}", Uuid::new_v4().as_simple()))
    .bind("Runtime Signal Concurrency Scout")
    .fetch_one(pool)
    .await
    .expect("workspace insert")
}

async fn insert_signal(pool: &PgPool, ws: Uuid, deployment_id: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO forge.runtime_signals \
             (workspace_id, commit_id, deployment_id, signal_kind, source, message, payload) \
         VALUES ($1, $2, $3, 'crash', 'pod/api-server', 'OOMKilled', '{}'::jsonb) RETURNING id",
    )
    .bind(ws)
    .bind("0123456789abcdef0123456789abcdef01234567")
    .bind(deployment_id)
    .fetch_one(pool)
    .await
    .expect("signal insert")
}

/// What one round of concurrent first signals left behind.
struct Round {
    deployment_nodes: i64,
    distinct_relation_targets: i64,
    ok: usize,
    failed: usize,
}

/// Fire `WRITERS` projections of distinct signals for one new deployment at once, then count.
async fn one_round(pool: &PgPool, ws: Uuid) -> Round {
    let deployment_id = format!("deploy-{}", Uuid::new_v4().as_simple());
    let mut signals = Vec::new();
    for _ in 0..WRITERS {
        signals.push(insert_signal(pool, ws, &deployment_id).await);
    }
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut handles = Vec::new();
    for s in signals {
        let pool = pool.clone();
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            project_runtime_signal(&pool, s).await
        }));
    }
    let (mut ok, mut failed) = (0, 0);
    for h in handles {
        match h.await.expect("join") {
            Ok(_) => ok += 1,
            Err(_) => failed += 1,
        }
    }
    let deployment_nodes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nexum.entities \
         WHERE workspace_id = $1 AND type = 'deployment' AND properties ->> 'deployment_id' = $2",
    )
    .bind(ws)
    .bind(&deployment_id)
    .fetch_one(pool)
    .await
    .expect("count nodes");
    let distinct_relation_targets: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT r.target_id) FROM nexum.relations r \
         JOIN nexum.entities d ON d.id = r.target_id \
         WHERE r.workspace_id = $1 AND r.type = 'observed_on' AND d.type = 'deployment' \
           AND d.properties ->> 'deployment_id' = $2",
    )
    .bind(ws)
    .bind(&deployment_id)
    .fetch_one(pool)
    .await
    .expect("count relation targets");
    Round {
        deployment_nodes,
        distinct_relation_targets,
        ok,
        failed,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_first_signals_leave_one_deployment_node() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    let ws = insert_workspace(&pool).await;

    for round in 0..ROUNDS {
        let r = one_round(&pool, ws).await;
        assert_eq!(r.failed, 0, "round {round}: no writer may fail");
        assert_eq!(r.ok, WRITERS, "round {round}: every writer succeeds");
        assert_eq!(
            r.deployment_nodes, 1,
            "round {round}: exactly one deployment node"
        );
        assert_eq!(
            r.distinct_relation_targets, 1,
            "round {round}: one observed_on target per deployment"
        );
    }
}

/// Guard test: duplicates present when the seed runs abort it by name and nothing is rewritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seed_aborts_naming_duplicates_and_leaves_rows_unchanged() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    let ws = insert_workspace(&pool).await;
    // Reproduce a pre-fix database: no unique index, duplicate nodes, relations split across them.
    sqlx::query("DROP INDEX nexum.deployment_entity_unique_idx")
        .execute(&pool)
        .await
        .expect("drop index");
    let mut nodes = Vec::new();
    for _ in 0..3 {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO nexum.entities (workspace_id, type, properties) \
             VALUES ($1, 'deployment', '{\"deployment_id\": \"dup-1\"}') RETURNING id",
        )
        .bind(ws)
        .fetch_one(&pool)
        .await
        .expect("dup node");
        nodes.push(id);
    }
    for n in &nodes {
        let sig: Uuid = sqlx::query_scalar(
            "INSERT INTO nexum.entities (workspace_id, type, properties) \
             VALUES ($1, 'runtime_signal', '{}') RETURNING id",
        )
        .bind(ws)
        .fetch_one(&pool)
        .await
        .expect("signal node");
        sqlx::query(
            "INSERT INTO nexum.relations (workspace_id, source_id, target_id, type) \
             VALUES ($1, $2, $3, 'observed_on')",
        )
        .bind(ws)
        .bind(sig)
        .bind(n)
        .execute(&pool)
        .await
        .expect("relation");
    }
    let snapshot = |pool: PgPool| async move {
        let e: Vec<(Uuid,)> = sqlx::query_as("SELECT id FROM nexum.entities ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("entities");
        let r: Vec<(Uuid, Uuid)> =
            sqlx::query_as("SELECT source_id, target_id FROM nexum.relations ORDER BY source_id")
                .fetch_all(&pool)
                .await
                .expect("relations");
        (e, r)
    };
    let before = snapshot(pool.clone()).await;

    let err = sqlx::raw_sql(testdb::seed_sql())
        .execute(&pool)
        .await
        .expect_err("the seed must abort on duplicates");
    let msg = err.to_string();
    assert!(
        msg.contains("2 duplicate deployment node(s)"),
        "named count missing: {msg}"
    );
    assert!(
        msg.contains("nexum-merge-duplicate-deployment-nodes"),
        "must name the merge feature: {msg}"
    );
    assert_eq!(
        snapshot(pool.clone()).await,
        before,
        "rows and relations unchanged"
    );
    let idx: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('nexum.deployment_entity_unique_idx')::text")
            .fetch_one(&pool)
            .await
            .expect("regclass");
    assert!(idx.is_none(), "no index is created over duplicates");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clean_seed_rerun_is_a_noop() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    for _ in 0..2 {
        sqlx::raw_sql(testdb::seed_sql())
            .execute(&pool)
            .await
            .expect("seed reruns on a clean database");
    }
    let idx: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('nexum.deployment_entity_unique_idx')::text")
            .fetch_one(&pool)
            .await
            .expect("regclass");
    assert!(idx.is_some(), "the unique index exists");
}
