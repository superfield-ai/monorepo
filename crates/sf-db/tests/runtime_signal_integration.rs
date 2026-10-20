//! `sf_db::runtime_signal` against a real Postgres: signals are written and read by commit id in
//! `forge.runtime_signals`, a bad commit id or an unknown workspace writes nothing, and an unseeded
//! database reads as no signals.

mod common;

use common::DockerPg;
use serde_json::json;
use sf_db::runtime_signal::{self, NewRuntimeSignal, RuntimeSignalError, SignalKind};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Executor, PgPool};
use uuid::Uuid;

const COMMIT_A: &str = "0123456789abcdef0123456789abcdef01234567";
const COMMIT_B: &str = "89abcdef0123456789abcdef0123456789abcdef";

async fn pool(pg: &DockerPg, db: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(2)
        .connect(&pg.url(db))
        .await
        .expect("connect")
}

async fn new_db(admin: &PgPool, pg: &DockerPg, name: &str) -> PgPool {
    admin
        .execute(format!("CREATE DATABASE \"{name}\"").as_str())
        .await
        .expect("create database");
    pool(pg, name).await
}

fn start_or_skip() -> Option<DockerPg> {
    let pg = DockerPg::start();
    if pg.is_none() {
        eprintln!("skipping: no Docker or no {} image", common::IMAGE);
    }
    pg
}

fn signal<'a>(
    workspace_id: Uuid,
    commit_id: &'a str,
    kind: SignalKind,
    message: &'a str,
) -> NewRuntimeSignal<'a> {
    NewRuntimeSignal {
        workspace_id,
        commit_id,
        deployment_id: Some("deploy-1"),
        kind,
        source: "pod/api-server",
        message,
        payload: json!({ "namespace": "prod" }),
    }
}

async fn count(db: &PgPool) -> i64 {
    sqlx::query_as::<_, (i64,)>("SELECT count(*) FROM forge.runtime_signals")
        .fetch_one(db)
        .await
        .unwrap()
        .0
}

#[tokio::test(flavor = "multi_thread")]
async fn signals_are_recorded_and_read_by_commit_id() {
    let Some(pg) = start_or_skip() else { return };
    let admin = pool(&pg, "superfield").await;
    let db = new_db(&admin, &pg, "signals").await;
    sf_db::run_migrations(&db).await.expect("seed");

    let no_sharp: (i64,) =
        sqlx::query_as("SELECT count(*) FROM pg_namespace WHERE nspname = 'sharp'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(no_sharp.0, 0, "the seed creates no sharp schema");

    let (ws,): (Uuid,) = sqlx::query_as(
        "INSERT INTO workspaces (slug, display_name) VALUES ('acme', 'Acme') RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    // The commit id is stored lowercase, whatever case the caller used.
    let crash = runtime_signal::record(
        &db,
        signal(ws, &COMMIT_A.to_uppercase(), SignalKind::Crash, "OOMKilled"),
    )
    .await
    .expect("record crash");
    assert_eq!(crash.commit_id.as_deref(), Some(COMMIT_A));
    assert_eq!(crash.episode_id, None);
    assert_eq!(crash.signal_kind, "crash");
    assert_eq!(crash.workspace_id, ws);

    let slow = runtime_signal::record(
        &db,
        signal(ws, COMMIT_A, SignalKind::Behavior, "p99 latency 4s"),
    )
    .await
    .expect("record behavior");
    let other = runtime_signal::record(
        &db,
        signal(ws, COMMIT_B, SignalKind::Error, "HTTP 500 spike"),
    )
    .await
    .expect("record error");

    assert_eq!(
        runtime_signal::find(&db, crash.id).await.unwrap(),
        Some(crash.clone())
    );
    assert_eq!(
        runtime_signal::find(&db, Uuid::new_v4()).await.unwrap(),
        None
    );

    let by_commit = runtime_signal::query_by_commit(&db, &COMMIT_A.to_uppercase())
        .await
        .unwrap();
    let ids: Vec<Uuid> = by_commit.iter().map(|s| s.id).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&crash.id) && ids.contains(&slow.id));
    assert!(!ids.contains(&other.id));

    let by_deploy = runtime_signal::query_by_deployment(&db, "deploy-1")
        .await
        .unwrap();
    assert_eq!(by_deploy.len(), 3);
    assert!(runtime_signal::query_by_deployment(&db, "deploy-none")
        .await
        .unwrap()
        .is_empty());

    // Newest first, and the limit holds.
    db.execute(
        format!(
            "UPDATE forge.runtime_signals SET recorded_at = now() - interval '1 hour' WHERE id = '{}'",
            crash.id
        )
        .as_str(),
    )
    .await
    .unwrap();
    let recent = sf_db::fetch_recent_runtime_signals(&db, 10).await.unwrap();
    assert_eq!(recent.len(), 3);
    assert_eq!(recent.last().unwrap().id, crash.id, "the oldest comes last");
    assert_eq!(
        sf_db::fetch_recent_runtime_signals(&db, 1)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_commit_id_or_an_unknown_workspace_writes_nothing() {
    let Some(pg) = start_or_skip() else { return };
    let admin = pool(&pg, "superfield").await;
    let db = new_db(&admin, &pg, "refusals").await;
    sf_db::run_migrations(&db).await.expect("seed");
    let (ws,): (Uuid,) = sqlx::query_as(
        "INSERT INTO workspaces (slug, display_name) VALUES ('acme', 'Acme') RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    for bad in ["HEAD", "main", "0123abc", &"g".repeat(40), ""] {
        match runtime_signal::record(&db, signal(ws, bad, SignalKind::Error, "x")).await {
            Err(RuntimeSignalError::InvalidCommitId(id)) => assert_eq!(id, bad),
            other => panic!("expected InvalidCommitId for {bad:?}, got {other:?}"),
        }
        match runtime_signal::query_by_commit(&db, bad).await {
            Err(RuntimeSignalError::InvalidCommitId(_)) => {}
            other => panic!("expected InvalidCommitId for {bad:?}, got {other:?}"),
        }
    }
    assert_eq!(count(&db).await, 0, "a refused commit id writes nothing");

    match runtime_signal::record(
        &db,
        signal(Uuid::new_v4(), COMMIT_A, SignalKind::Error, "x"),
    )
    .await
    {
        Err(RuntimeSignalError::Database(e)) => assert!(
            e.to_string().contains("fk_runtime_signals_workspace_id"),
            "the refusal names the workspace key: {e}"
        ),
        other => panic!("expected a foreign-key refusal, got {other:?}"),
    }
    assert_eq!(count(&db).await, 0, "an unknown workspace writes nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unseeded_database_reads_as_no_signals() {
    let Some(pg) = start_or_skip() else { return };
    let admin = pool(&pg, "superfield").await;
    let db = new_db(&admin, &pg, "unseeded").await;
    assert!(sf_db::fetch_recent_runtime_signals(&db, 10)
        .await
        .unwrap()
        .is_empty());
    // A write has nowhere to go, and says so.
    match runtime_signal::record(
        &db,
        signal(Uuid::new_v4(), COMMIT_A, SignalKind::Error, "x"),
    )
    .await
    {
        Err(RuntimeSignalError::Database(_)) => {}
        other => panic!("expected a database error, got {other:?}"),
    }
}
