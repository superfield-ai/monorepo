//! Scout: can concurrent first runtime signals for one new deployment create duplicate deployment nodes?
//!
//! `project_runtime_signal` reads `nexum.entities` for a `deployment` node and inserts one when absent. The
//! transaction runs at READ COMMITTED and no unique index covers `(workspace_id, type, deployment_id)` on
//! `nexum.entities`, so two writers can both read "absent" and both insert. These tests measure that on real
//! PostgreSQL from melt testpg. Findings are recorded in docs/code-reviews/2026-11-02-monorepo-deep-review/
//! products-review.md, "Nexum runtime-signal concurrent insert scout".
//!
//! * `concurrent_first_signals_create_duplicate_deployment_nodes` pins the measured defect: with the shipped
//!   schema, concurrent first signals yield more than one deployment node for one deployment.
//! * `unique_index_is_the_only_thing_that_would_hold_the_count_at_one` is the defeat run in reverse: it adds the
//!   candidate unique index in the test database and shows the node count is one only because of that index.
//!
//! When a fix feature adds the constraint to `seed/schema.sql`, the first test is expected to fail and be
//! inverted by that feature.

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
async fn concurrent_first_signals_create_duplicate_deployment_nodes() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    let ws = insert_workspace(&pool).await;

    let (mut dup_rounds, mut max_nodes, mut split_rounds) = (0, 0, 0);
    for _ in 0..ROUNDS {
        let r = one_round(&pool, ws).await;
        assert_eq!(
            r.failed, 0,
            "no writer may fail: the schema has no constraint to reject one"
        );
        assert_eq!(r.ok, WRITERS);
        if r.deployment_nodes > 1 {
            dup_rounds += 1;
        }
        if r.distinct_relation_targets > 1 {
            split_rounds += 1;
        }
        max_nodes = max_nodes.max(r.deployment_nodes);
    }
    eprintln!(
        "MEASURED: {dup_rounds}/{ROUNDS} rounds created duplicate deployment nodes \
         (max {max_nodes} nodes for one deployment); {split_rounds}/{ROUNDS} rounds split observed_on relations \
         across more than one node ({WRITERS} concurrent writers per round)"
    );
    assert!(
        dup_rounds > 0,
        "expected duplicate deployment nodes under {WRITERS} concurrent first signals over {ROUNDS} rounds"
    );
    assert!(
        split_rounds > 0,
        "duplicate nodes must split the observed_on relations"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn unique_index_is_the_only_thing_that_would_hold_the_count_at_one() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    // The candidate constraint, added only in this test database.
    sqlx::query(
        "CREATE UNIQUE INDEX deployment_entity_unique_idx ON nexum.entities \
         (workspace_id, (properties ->> 'deployment_id')) WHERE type = 'deployment'",
    )
    .execute(&pool)
    .await
    .expect("add candidate index");
    let ws = insert_workspace(&pool).await;

    let mut losers = 0;
    for _ in 0..ROUNDS {
        let r = one_round(&pool, ws).await;
        assert_eq!(
            r.deployment_nodes, 1,
            "with the index the node count is one"
        );
        assert_eq!(r.distinct_relation_targets, 1.min(r.ok as i64));
        assert!(r.ok >= 1, "at least one writer wins");
        losers += r.failed;
    }
    eprintln!("MEASURED with index: node count always 1; {losers} losing writes rejected (unique violation)");
}
