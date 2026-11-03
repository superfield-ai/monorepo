//! The offline merge of duplicate deployment nodes (src/merge_deployment_nodes.rs) on real PostgreSQL.
//!
//! * `merge_is_idempotent_and_unblocks_the_seed` seeds duplicates with relations, runs the step twice, and shows
//!   one node per deployment, every relation on it, the second run a no-op, and the seed guard passing after.
//! * `killed_mid_batch_then_resumed_reaches_the_same_end_state` rolls back a batch mid-flight, then resumes.
//! * `scoped_role_can_run_the_move_and_nothing_else` runs the move as the short-lived migration role.
//! * `defeat_skipping_the_repoint_leaves_a_dangling_relation` shows the checker catches a merge without repoint.

use nexum::merge_deployment_nodes::{
    migration_role_sql, prepare_journal, progress, run_batch, run_batch_in, run_until_done, MOVE_ID,
};
use nexum::testdb;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

async fn workspace(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO public.workspaces (slug, display_name) VALUES ($1, 'merge test') RETURNING id",
    )
    .bind(format!("merge-{}", Uuid::new_v4().as_simple()))
    .fetch_one(pool)
    .await
    .expect("workspace")
}

/// Reproduce a pre-fix database: no unique index, `copies` nodes for each deployment id, one relation per node.
async fn seed_duplicates(pool: &PgPool, ws: Uuid, deployments: &[&str], copies: usize) {
    sqlx::query("DROP INDEX IF EXISTS nexum.deployment_entity_unique_idx")
        .execute(pool)
        .await
        .expect("drop index");
    for dep in deployments {
        for i in 0..copies {
            let node: Uuid = sqlx::query_scalar(
                "INSERT INTO nexum.entities (workspace_id, type, properties, created_at) \
                 VALUES ($1, 'deployment', jsonb_build_object('deployment_id', $2::text), \
                         now() - ($3::int * interval '1 minute')) RETURNING id",
            )
            .bind(ws)
            .bind(dep)
            .bind((copies - i) as i32)
            .fetch_one(pool)
            .await
            .expect("node");
            let sig: Uuid = sqlx::query_scalar(
                "INSERT INTO nexum.entities (workspace_id, type, properties) \
                 VALUES ($1, 'runtime_signal', '{}') RETURNING id",
            )
            .bind(ws)
            .fetch_one(pool)
            .await
            .expect("signal");
            sqlx::query(
                "INSERT INTO nexum.relations (workspace_id, source_id, target_id, type) \
                 VALUES ($1, $2, $3, 'observed_on')",
            )
            .bind(ws)
            .bind(sig)
            .bind(node)
            .execute(pool)
            .await
            .expect("relation");
        }
    }
}

/// Deployment nodes beyond the first of each (workspace, deployment): what the seed guard counts.
async fn duplicates(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(n - 1), 0)::bigint FROM (SELECT count(*) n FROM nexum.entities \
         WHERE type = 'deployment' AND workspace_id IS NOT NULL \
         GROUP BY workspace_id, properties ->> 'deployment_id' HAVING count(*) > 1) d",
    )
    .fetch_one(pool)
    .await
    .expect("duplicates")
}

/// Relations whose source or target is not an entity. The test database keeps its foreign keys, so a real
/// dangling relation cannot exist there. The defeat run drops the key to prove this checker sees one.
async fn dangling(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM nexum.relations r WHERE \
         NOT EXISTS (SELECT 1 FROM nexum.entities e WHERE e.id = r.source_id) OR \
         NOT EXISTS (SELECT 1 FROM nexum.entities e WHERE e.id = r.target_id)",
    )
    .fetch_one(pool)
    .await
    .expect("dangling")
}

/// (deployment id, node count, distinct observed_on targets, relation count) per deployment.
async fn shape(pool: &PgPool) -> Vec<(String, i64, i64, i64)> {
    sqlx::query_as(
        "SELECT d.dep, d.nodes, \
                (SELECT count(DISTINCT r.target_id) FROM nexum.relations r \
                  WHERE r.type = 'observed_on' AND r.target_id IN \
                    (SELECT id FROM nexum.entities WHERE type='deployment' AND properties ->> 'deployment_id' = d.dep)), \
                (SELECT count(*) FROM nexum.relations r WHERE r.type = 'observed_on' AND r.target_id IN \
                    (SELECT id FROM nexum.entities WHERE type='deployment' AND properties ->> 'deployment_id' = d.dep)) \
         FROM (SELECT properties ->> 'deployment_id' AS dep, count(*) AS nodes FROM nexum.entities \
               WHERE type = 'deployment' GROUP BY 1) d ORDER BY d.dep",
    )
    .fetch_all(pool)
    .await
    .expect("shape")
}

async fn snapshot(pool: &PgPool) -> (Vec<Uuid>, Vec<(Uuid, Uuid)>) {
    let e: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM nexum.entities ORDER BY id")
        .fetch_all(pool)
        .await
        .expect("entities");
    let r: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT source_id, target_id FROM nexum.relations ORDER BY source_id, target_id",
    )
    .fetch_all(pool)
    .await
    .expect("relations");
    (e, r)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merge_is_idempotent_and_unblocks_the_seed() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    let ws = workspace(&pool).await;
    seed_duplicates(&pool, ws, &["dep-a", "dep-b", "dep-c"], 3).await;
    assert_eq!(duplicates(&pool).await, 6);
    // The guard blocks the seed while duplicates exist.
    assert!(sqlx::raw_sql(testdb::seed_sql())
        .execute(&pool)
        .await
        .is_err());

    prepare_journal(&pool).await.expect("journal");
    let p = run_until_done(&pool, 2, Duration::from_millis(1))
        .await
        .expect("move");
    assert_eq!(p.state, "done");
    assert_eq!(p.nodes_removed, 6);
    assert_eq!(p.relations_repointed, 6);

    assert_eq!(duplicates(&pool).await, 0);
    assert_eq!(dangling(&pool).await, 0);
    // One node per deployment, and all three relations of each deployment point at it.
    assert_eq!(
        shape(&pool).await,
        vec![
            ("dep-a".to_string(), 1, 1, 3),
            ("dep-b".to_string(), 1, 1, 3),
            ("dep-c".to_string(), 1, 1, 3)
        ]
    );
    // The survivor is the oldest node.
    let oldest_kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nexum.entities WHERE type='deployment' AND created_at < now() - interval '2 minutes 30 seconds'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(oldest_kept, 3);

    // Second run changes nothing.
    let before = snapshot(&pool).await;
    let again = run_batch(&pool, 2).await.expect("second run");
    assert_eq!(again, p);
    let fresh_run = run_until_done(&pool, 2, Duration::from_millis(1))
        .await
        .expect("third");
    assert_eq!(fresh_run, p);
    assert_eq!(snapshot(&pool).await, before);

    // Criterion 2: the seed guard counts zero and the rollout proceeds.
    sqlx::raw_sql(testdb::seed_sql())
        .execute(&pool)
        .await
        .expect("the seed passes after the merge");
    let idx: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('nexum.deployment_entity_unique_idx')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(idx.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_mid_batch_then_resumed_reaches_the_same_end_state() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    let ws = workspace(&pool).await;
    seed_duplicates(&pool, ws, &["k-1", "k-2", "k-3", "k-4"], 2).await;
    prepare_journal(&pool).await.unwrap();

    let first = run_batch(&pool, 1).await.unwrap();
    assert_eq!(
        (first.state.as_str(), first.groups_done, first.batches),
        ("running", 1, 1)
    );
    let after_first = snapshot(&pool).await;

    // Kill the step mid-batch: the work runs, then the transaction is dropped before commit.
    {
        let mut tx = pool.begin().await.unwrap();
        let inside = run_batch_in(&mut tx, 1).await.unwrap();
        assert_eq!(inside.groups_done, 2);
    }
    assert_eq!(
        snapshot(&pool).await,
        after_first,
        "rolled-back batch left data unchanged"
    );
    assert_eq!(
        progress(&pool).await.unwrap().unwrap(),
        first,
        "journal rolled back with it"
    );

    // Resume to the end, and compare with an uninterrupted run on a copy of the same data.
    let resumed = run_until_done(&pool, 1, Duration::from_millis(1))
        .await
        .unwrap();
    assert_eq!(resumed.state, "done");
    assert_eq!(resumed.groups_done, 4);
    assert_eq!(resumed.nodes_removed, 4);
    assert_eq!(duplicates(&pool).await, 0);
    assert_eq!(dangling(&pool).await, 0);

    let db2 = testdb::seeded();
    let pool2 = db2.pool().await;
    let ws2 = workspace(&pool2).await;
    seed_duplicates(&pool2, ws2, &["k-1", "k-2", "k-3", "k-4"], 2).await;
    prepare_journal(&pool2).await.unwrap();
    let straight = run_until_done(&pool2, 1, Duration::from_millis(1))
        .await
        .unwrap();
    assert_eq!(
        (
            straight.state,
            straight.groups_done,
            straight.nodes_removed,
            straight.relations_repointed
        ),
        (
            resumed.state,
            resumed.groups_done,
            resumed.nodes_removed,
            resumed.relations_repointed
        )
    );
    assert_eq!(shape(&pool).await, shape(&pool2).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scoped_role_can_run_the_move_and_nothing_else() {
    let db = testdb::seeded();
    let admin = db.pool().await;
    let ws = workspace(&admin).await;
    seed_duplicates(&admin, ws, &["r-1", "r-2"], 2).await;
    prepare_journal(&admin).await.unwrap();

    let role = format!("nexum_move_{}", Uuid::new_v4().as_simple());
    sqlx::raw_sql(&migration_role_sql(&role, "pw'with-quote", 30).unwrap())
        .execute(&admin)
        .await
        .expect("create role");
    assert!(migration_role_sql("Bad;Role", "x", 5).is_err());
    assert!(migration_role_sql(&role, "x", 0).is_err());
    let expires: bool = sqlx::query_scalar(
        "SELECT rolvaliduntil > now() AND rolvaliduntil < now() + interval '31 minutes' \
         FROM pg_roles WHERE rolname = $1",
    )
    .bind(&role)
    .fetch_one(&admin)
    .await
    .unwrap();
    assert!(expires, "the role is short-lived");

    // Connect as the role: swap the userinfo of the admin URL.
    let url = db.url();
    let rest = url.split_once('@').unwrap().1;
    let role_url = format!("postgres://{role}:pw%27with-quote@{rest}");
    let rp = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&role_url)
        .await
        .expect("role connects");
    let p = run_until_done(&rp, 1, Duration::from_millis(1))
        .await
        .expect("role runs the move");
    assert_eq!(p.nodes_removed, 2);
    assert_eq!(duplicates(&admin).await, 0);
    // Nothing else: no DDL, no unrelated writes.
    assert!(sqlx::query("CREATE TABLE nexum.nope (x int)")
        .execute(&rp)
        .await
        .is_err());
    assert!(sqlx::query("DELETE FROM nexum.relations")
        .execute(&rp)
        .await
        .is_err());
    assert!(sqlx::query("UPDATE nexum.entities SET type = 'x'")
        .execute(&rp)
        .await
        .is_err());
    assert!(sqlx::query("SELECT 1 FROM nexum.documents")
        .fetch_all(&rp)
        .await
        .is_err());
    rp.close().await;

    sqlx::raw_sql(&format!("DROP OWNED BY {role}; DROP ROLE {role};"))
        .execute(&admin)
        .await
        .expect("drop role");
}

/// Defeat run: a merge that deletes the extras without repointing leaves relations at deleted nodes. The
/// checker used by the tests above reports them. The foreign key is dropped so the broken merge can finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn defeat_skipping_the_repoint_leaves_a_dangling_relation() {
    let db = testdb::seeded();
    let pool = db.pool().await;
    let ws = workspace(&pool).await;
    seed_duplicates(&pool, ws, &["bad-1"], 2).await;
    assert_eq!(dangling(&pool).await, 0);
    // With the key in place the broken merge is refused outright.
    let refused = sqlx::query(
        "DELETE FROM nexum.entities WHERE type='deployment' AND id <> \
         (SELECT id FROM nexum.entities WHERE type='deployment' ORDER BY created_at LIMIT 1)",
    )
    .execute(&pool)
    .await;
    assert!(refused.is_err(), "deleting a referenced node must fail");

    sqlx::raw_sql(
        "ALTER TABLE nexum.relations DROP CONSTRAINT relations_target_id_fkey; \
         DELETE FROM nexum.entities WHERE type='deployment' AND id <> \
           (SELECT id FROM nexum.entities WHERE type='deployment' ORDER BY created_at LIMIT 1);",
    )
    .execute(&pool)
    .await
    .expect("broken merge without repoint");
    assert_eq!(
        dangling(&pool).await,
        1,
        "the checker sees the relation left on a deleted node"
    );
    assert_eq!(MOVE_ID, "001_merge_duplicate_deployment_nodes");
}
