//! The master seed against a real Postgres: it converges every starting point to one schema, keeps
//! existing rows, records its version, and refuses what it must refuse.
//!
//! The old numbered chain lives in `legacy_chain/` as a fixture. A database built from it is the
//! "existing database" the seed has to converge without data loss. Each test gets a pgvector cluster
//! of its own from melt testpg ([`sf_db::testdb::Cluster`]), because the seed creates or alters a
//! cluster role. No test skips.

use std::path::Path;

use sf_db::testdb::Cluster;
use sf_db::{MigrationError, SCHEMA_VERSION};
use sqlx::{Executor, PgPool};

const COMPONENTS: [&str; 5] = ["sf-db", "sf-auth", "nexum", "sharp", "orchestrator"];

/// What the seed adds beyond the frozen old chain, one entry per schema version after 1. The old
/// chain matched schema version 1 exactly. Each later seed change lists its schema-dump lines here.
/// Version 3 replaces the sessions plaintext token with a hash; the convergence test asserts that
/// change directly, so it is not an addition here.
const ADDED_AFTER_THE_CHAIN: &[&str] = &[
    // Version 2: nexum.relations carries its workspace.
    "col nexum.relations.workspace_id uuid null=YES default= gen=",
    "con nexum.relations fk_relations_workspace_id FOREIGN KEY (workspace_id) REFERENCES workspaces(id)",
    "idx nexum.relations_workspace_id_idx CREATE INDEX relations_workspace_id_idx ON nexum.relations USING btree (workspace_id)",
    // Version 4: runtime signals are keyed by commit id (see `chain_as_seeded` for the move).
    "col forge.runtime_signals.commit_id text null=YES default= gen=",
    "idx forge.runtime_signals_commit_id_idx CREATE INDEX runtime_signals_commit_id_idx ON forge.runtime_signals USING btree (commit_id) WHERE (commit_id IS NOT NULL)",
    // Version 5: nexum.relations joins the workspace-isolation list (forced row level security).
    "pol nexum.relations rls_workspace_delete DELETE ((workspace_id)::text = current_setting('app.workspace_id'::text, true)) ",
    "pol nexum.relations rls_workspace_insert INSERT  ((workspace_id)::text = current_setting('app.workspace_id'::text, true))",
    "pol nexum.relations rls_workspace_select SELECT ((workspace_id)::text = current_setting('app.workspace_id'::text, true)) ",
    "pol nexum.relations rls_workspace_update UPDATE ((workspace_id)::text = current_setting('app.workspace_id'::text, true)) ((workspace_id)::text = current_setting('app.workspace_id'::text, true))",
    "rls nexum.relations on=true force=true",
];

/// The old runner: each file in dependency order, tracked in `schema_migrations`. `stop_after`
/// ends the chain early, for a database cut at an older point.
async fn apply_legacy_chain(pool: &PgPool, stop_after: Option<&str>) {
    pool.execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (id TEXT PRIMARY KEY, applied_at TIMESTAMPTZ NOT NULL DEFAULT now())",
    )
    .await
    .expect("tracking table");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/legacy_chain");
    for component in COMPONENTS {
        let mut files: Vec<_> = std::fs::read_dir(root.join(component))
            .expect("component dir")
            .flatten()
            .map(|e| e.path())
            .collect();
        files.sort();
        for path in files {
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let id = format!("{component}/{stem}");
            let sql = std::fs::read_to_string(&path).unwrap();
            pool.execute(sql.as_str())
                .await
                .unwrap_or_else(|e| panic!("legacy {id}: {e}"));
            sqlx::query("INSERT INTO schema_migrations (id) VALUES ($1)")
                .bind(&id)
                .execute(pool)
                .await
                .unwrap();
            if stop_after == Some(id.as_str()) {
                return;
            }
        }
    }
}

/// Everything about the user schemas that a seed is meant to make equal.
async fn schema_dump(pool: &PgPool) -> Vec<String> {
    let queries = [
        // Columns, with type, nullability, default, and generation.
        "SELECT 'col '||table_schema||'.'||table_name||'.'||column_name||' '||data_type||' null='||is_nullable||' default='||coalesce(column_default,'')||' gen='||coalesce(generation_expression,'')
         FROM information_schema.columns WHERE table_schema NOT IN ('pg_catalog','information_schema')
           AND table_name NOT IN ('schema_migrations','schema_meta') ORDER BY 1",
        "SELECT 'con '||conrelid::regclass::text||' '||conname||' '||pg_get_constraintdef(oid)
         FROM pg_constraint WHERE connamespace NOT IN ('pg_catalog'::regnamespace,'information_schema'::regnamespace)
           AND conrelid::regclass::text NOT IN ('schema_migrations','schema_meta') ORDER BY 1",
        "SELECT 'idx '||schemaname||'.'||indexname||' '||indexdef FROM pg_indexes
         WHERE schemaname NOT IN ('pg_catalog','information_schema')
           AND tablename NOT IN ('schema_migrations','schema_meta') ORDER BY 1",
        "SELECT 'pol '||schemaname||'.'||tablename||' '||policyname||' '||cmd||' '||coalesce(qual,'')||' '||coalesce(with_check,'')
         FROM pg_policies ORDER BY 1",
        "SELECT 'rls '||n.nspname||'.'||c.relname||' on='||c.relrowsecurity||' force='||c.relforcerowsecurity
         FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
         WHERE c.relkind='r' AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast')
           AND c.relname NOT IN ('schema_migrations','schema_meta') ORDER BY 1",
        "SELECT 'trg '||tgrelid::regclass::text||' '||tgname||' '||pg_get_triggerdef(oid)
         FROM pg_trigger WHERE NOT tgisinternal ORDER BY 1",
        "SELECT 'fn '||n.nspname||'.'||p.proname||' '||md5(p.prosrc)
         FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace
         WHERE n.nspname NOT IN ('pg_catalog','information_schema') AND p.prokind='f'
           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid=p.oid AND d.deptype='e') ORDER BY 1",
        "SELECT 'ext '||extname FROM pg_extension ORDER BY 1",
    ];
    let mut out = Vec::new();
    for q in queries {
        let rows: Vec<(String,)> = sqlx::query_as(q).fetch_all(pool).await.expect("dump");
        out.extend(rows.into_iter().map(|r| r.0));
    }
    out
}

fn diff(a: &[String], b: &[String]) -> String {
    let only_a: Vec<_> = a.iter().filter(|l| !b.contains(l)).collect();
    let only_b: Vec<_> = b.iter().filter(|l| !a.contains(l)).collect();
    format!("only in first: {only_a:#?}\nonly in second: {only_b:#?}")
}

/// Is this dump line about an object in the retired `sharp` schema? Since schema version 4 the seed
/// neither creates nor drops those, so an older database keeps them and the comparisons leave them
/// out.
fn retired(line: &str) -> bool {
    line.split(' ')
        .nth(1)
        .is_some_and(|name| name.starts_with("sharp."))
}

fn without_retired(dump: &[String]) -> Vec<String> {
    dump.iter().filter(|l| !retired(l)).cloned().collect()
}

/// The old chain's dump as the seed shapes it since version 4: `sharp.runtime_signals` is sf-db's
/// `forge.runtime_signals`, its episode link is a plain nullable column with no index or foreign
/// key, and the rest of `sharp` is retired.
fn chain_as_seeded(dump: &[String]) -> Vec<String> {
    dump.iter()
        .map(|l| l.replace("sharp.runtime_signals", "forge.runtime_signals"))
        .filter(|l| !retired(l) && !l.contains("runtime_signals_episode_id"))
        // The chain never enabled row level security on nexum.relations. Version 5 adds it, and
        // ADDED_AFTER_THE_CHAIN lists the policies.
        .filter(|l| l != "rls nexum.relations on=false force=false")
        .map(|l| {
            l.replace(
                "col forge.runtime_signals.episode_id uuid null=NO",
                "col forge.runtime_signals.episode_id uuid null=YES",
            )
        })
        .collect()
}

/// A Sharp episode and a runtime signal linked to it, the shape the retired Sharp store wrote.
const LEGACY_SIGNAL: &str =
    "INSERT INTO sharp.episodes (repo_id, title) SELECT id, 'deploy' FROM sharp.repos WHERE name = 'alpha';
     INSERT INTO sharp.runtime_signals (workspace_id, episode_id, signal_kind, source, message)
         SELECT w.id, e.id, 'crash', 'pod/api', 'OOMKilled' FROM workspaces w, sharp.episodes e;";

/// The legacy signal now sits in `forge.runtime_signals`, unchanged, with no commit id, and the
/// rest of the retired `sharp` store is where it was.
async fn assert_the_signal_moved_and_sharp_stayed(db: &PgPool) {
    let moved: (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('sharp.runtime_signals') IS NULL, to_regclass('forge.runtime_signals') IS NOT NULL",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(moved, (true, true), "the signals table moved to forge");
    let row: (String, String, Option<String>, bool) = sqlx::query_as(
        "SELECT s.signal_kind, s.message, s.commit_id, s.episode_id = e.id
         FROM forge.runtime_signals s, sharp.episodes e",
    )
    .fetch_one(db)
    .await
    .expect("the moved signal");
    assert_eq!(
        row,
        ("crash".into(), "OOMKilled".into(), None, true),
        "the signal row keeps its data and its episode id"
    );
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM sharp.repos), (SELECT count(*) FROM sharp.objects),
                (SELECT count(*) FROM sharp.refs), (SELECT count(*) FROM sharp.episodes)",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(
        counts,
        (1, 1, 1, 1),
        "the retired sharp rows are left alone"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_seed_converges_empty_seeded_and_legacy_databases_and_keeps_their_rows() {
    let cluster = Cluster::start();
    let fresh = cluster.new_database("fresh").await;
    let twice = cluster.new_database("twice").await;
    let legacy = cluster.new_database("legacy").await;
    let chain_only = cluster.new_database("chain_only").await;

    // The seed from an empty database is the schema the old chain produced, plus the listed
    // additions made since.
    apply_legacy_chain(&chain_only, None).await;
    assert!(sf_db::run_migrations(&fresh).await.expect("seed fresh"));
    assert!(sf_db::run_migrations(&twice).await.expect("seed twice"));
    assert!(
        !sf_db::run_migrations(&twice).await.expect("second run"),
        "nothing to do the second time"
    );

    // A database built by the numbered chain, holding data.
    apply_legacy_chain(&legacy, None).await;
    legacy
        .execute(
            "INSERT INTO workspaces (slug, display_name) VALUES ('acme', 'Acme');
             INSERT INTO sharp.repos (name, workspace_id) VALUES ('alpha', gen_random_uuid());
             INSERT INTO sharp.objects (sha256, repo_id, object_type, size_bytes, data)
                 SELECT 'abc123', id, 'blob', 1, '\\x00' FROM sharp.repos WHERE name = 'alpha';
             INSERT INTO sharp.refs (repo_id, ref_name, target_sha, target_kind)
                 SELECT id, 'refs/heads/main', 'abc123', 'hash' FROM sharp.repos WHERE name = 'alpha';",
        )
        .await
        .expect("legacy rows");
    legacy.execute(LEGACY_SIGNAL).await.expect("legacy signal");
    let tracked: (i64,) = sqlx::query_as("SELECT count(*) FROM schema_migrations")
        .fetch_one(&legacy)
        .await
        .unwrap();
    assert!(sf_db::run_migrations(&legacy).await.expect("seed legacy"));

    let expected = schema_dump(&fresh).await;
    assert!(
        !expected.iter().any(|l| retired(l)),
        "the seed creates nothing in the sharp schema"
    );
    let chain_dump = schema_dump(&chain_only).await;
    let mut chain_plus_additions = chain_as_seeded(&chain_dump);
    chain_plus_additions.extend(ADDED_AFTER_THE_CHAIN.iter().map(|l| l.to_string()));
    chain_plus_additions.sort();
    let mut expected_sorted = expected.clone();
    expected_sorted.sort();
    // The seed has also moved past the old chain at sessions: they are keyed on a token hash, not
    // the plaintext token. Compare everything else, then assert the sessions change directly.
    let past_chain = |l: &&String| l.contains("auth.sessions") && l.contains("token");
    let seed_rest: Vec<String> = expected_sorted
        .iter()
        .filter(|l| !past_chain(l))
        .cloned()
        .collect();
    let chain_rest: Vec<String> = chain_plus_additions
        .iter()
        .filter(|l| !past_chain(l))
        .cloned()
        .collect();
    assert_eq!(
        seed_rest,
        chain_rest,
        "seed vs old chain plus additions: {}",
        diff(&seed_rest, &chain_rest)
    );
    assert!(
        expected
            .iter()
            .any(|l| l.contains("col auth.sessions.token_hash bytea")),
        "the seed keys sessions on a token hash"
    );
    assert!(
        !expected
            .iter()
            .any(|l| l.starts_with("col auth.sessions.token ")),
        "the seed has no plaintext token column"
    );
    assert!(
        expected
            .iter()
            .any(|l| l.contains("orchestrator.gardening_cursor")),
        "the cursor table is in the seed"
    );
    assert!(
        expected.iter().any(|l| l.starts_with("pol ")),
        "the RLS policies are in the seed"
    );
    let twice_dump = schema_dump(&twice).await;
    let legacy_dump = without_retired(&schema_dump(&legacy).await);
    assert_eq!(expected, twice_dump, "{}", diff(&expected, &twice_dump));
    assert_eq!(expected, legacy_dump, "{}", diff(&expected, &legacy_dump));

    // No data lost, and the legacy tracking table is left alone.
    let workspaces: (i64,) = sqlx::query_as("SELECT count(*) FROM workspaces")
        .fetch_one(&legacy)
        .await
        .unwrap();
    assert_eq!(workspaces.0, 1);
    assert_the_signal_moved_and_sharp_stayed(&legacy).await;
    let tracked_after: (i64,) = sqlx::query_as("SELECT count(*) FROM schema_migrations")
        .fetch_one(&legacy)
        .await
        .unwrap();
    assert_eq!(
        tracked.0, tracked_after.0,
        "the seed does not touch schema_migrations"
    );
    let version: (i32,) = sqlx::query_as("SELECT version FROM schema_meta")
        .fetch_one(&legacy)
        .await
        .unwrap();
    assert_eq!(version.0, SCHEMA_VERSION);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_cut_mid_chain_converges_and_leaves_the_retired_sharp_tables_alone() {
    let cluster = Cluster::start();
    let fresh = cluster.new_database("fresh").await;
    let old = cluster.new_database("old").await;
    sf_db::run_migrations(&fresh).await.expect("seed fresh");

    // Stop before the RLS policies (0009) and before sharp gains `objects.algo` (0010).
    apply_legacy_chain(&old, Some("sharp/0008_sharp_runtime_signal_workspace")).await;
    old.execute(
        "INSERT INTO workspaces (slug, display_name) VALUES ('acme', 'Acme');
         INSERT INTO sharp.repos (name) VALUES ('alpha');
         INSERT INTO sharp.objects (sha256, repo_id, object_type, size_bytes, data)
             SELECT 'abc123', id, 'blob', 1, '\\x00' FROM sharp.repos;
         INSERT INTO sharp.refs (repo_id, ref_name, target_sha, target_kind)
             SELECT id, 'refs/heads/main', 'abc123', 'hash' FROM sharp.repos;",
    )
    .await
    .expect("old rows");
    old.execute(LEGACY_SIGNAL).await.expect("old signal");

    sf_db::run_migrations(&old)
        .await
        .expect("seed the old database");

    let expected = schema_dump(&fresh).await;
    let got = without_retired(&schema_dump(&old).await);
    assert_eq!(expected, got, "{}", diff(&expected, &got));
    assert!(
        got.iter()
            .any(|l| l.starts_with("pol forge.runtime_signals rls_workspace_select")),
        "the moved signals table gets the workspace policies"
    );

    // The seed no longer evolves sharp: the column 0010 would have added is still absent.
    let algo: (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns
                        WHERE table_schema = 'sharp' AND table_name = 'objects' AND column_name = 'algo')",
    )
    .fetch_one(&old)
    .await
    .unwrap();
    assert!(!algo.0, "the retired sharp tables are not altered");
    assert_the_signal_moved_and_sharp_stayed(&old).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_seed_refuses_a_version_mismatch_and_rolls_back_a_failure() {
    // Never seeded: the versioned check refuses, and says to migrate.
    let cluster = Cluster::start();
    let blank = cluster.new_database("blank").await;
    match sf_db::check_schema_version(&blank).await {
        Err(MigrationError::VersionMismatch { database: 0, .. }) => {}
        other => panic!("expected a version mismatch for an unseeded database, got {other:?}"),
    }
    sf_db::run_migrations(&blank).await.expect("seed");
    sf_db::check_schema_version(&blank)
        .await
        .expect("seeded database passes the check");

    // A database from a newer release: refused before any statement runs.
    blank
        .execute("UPDATE schema_meta SET version = 99")
        .await
        .unwrap();
    blank
        .execute("ALTER TABLE workspaces ADD COLUMN from_the_future TEXT")
        .await
        .unwrap();
    match sf_db::run_migrations(&blank).await {
        Err(MigrationError::VersionMismatch { database: 99, .. }) => {}
        other => panic!("expected a refusal for a newer database, got {other:?}"),
    }
    let version: (i32,) = sqlx::query_as("SELECT version FROM schema_meta")
        .fetch_one(&blank)
        .await
        .unwrap();
    assert_eq!(version.0, 99, "a refused seed changes nothing");

    // A seed that fails late rolls everything back, and records nothing. The orchestrator cursor is
    // the last part of the seed, so a wrong-shaped table there fails it after almost every other
    // statement ran.
    let broken = cluster.new_database("broken").await;
    broken
        .execute("CREATE SCHEMA orchestrator; CREATE TABLE orchestrator.gardening_cursor (not_the_cursor INT)")
        .await
        .unwrap();
    match sf_db::apply_seed(&broken).await {
        Err(MigrationError::Seed(_)) => {}
        other => panic!("expected a seed failure, got {other:?}"),
    }
    let left: (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('workspaces') IS NOT NULL, to_regclass('schema_meta') IS NOT NULL",
    )
    .fetch_one(&broken)
    .await
    .unwrap();
    assert_eq!(
        left,
        (false, false),
        "the failed seed must leave no schema and no version behind"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_seed_creates_the_orchestrator_gardening_cursor() {
    let cluster = Cluster::start();
    let db = cluster.new_database("db").await;
    sf_db::run_migrations(&db).await.expect("seed");
    let found: (bool,) =
        sqlx::query_as("SELECT to_regclass('orchestrator.gardening_cursor') IS NOT NULL")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(found.0);
}

/// An old database keyed sessions on the plaintext token. The seed drops that column only when the
/// table is empty. While a plaintext row remains it aborts, and it changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_seed_drops_the_plaintext_session_token_only_when_no_session_remains() {
    let cluster = Cluster::start();
    let fresh = cluster.new_database("fresh").await;
    let old = cluster.new_database("old").await;
    sf_db::run_migrations(&fresh).await.expect("seed fresh");

    apply_legacy_chain(&old, None).await;
    old.execute(
        "INSERT INTO auth.sessions (token, workspace_id, user_id, role, expires_at)
             VALUES (gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), 'owner', now())",
    )
    .await
    .expect("a plaintext session row");

    match sf_db::apply_seed(&old).await {
        Err(MigrationError::Seed(e)) => assert!(
            e.to_string().contains("plaintext session tokens"),
            "the refusal names the cause: {e}"
        ),
        other => panic!("expected the seed to abort on a plaintext session row, got {other:?}"),
    }
    let left: (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM auth.sessions),
                EXISTS (SELECT 1 FROM information_schema.columns
                        WHERE table_schema = 'auth' AND table_name = 'sessions'
                          AND column_name = 'token')",
    )
    .fetch_one(&old)
    .await
    .unwrap();
    assert_eq!(
        left,
        (1, true),
        "the aborted seed keeps the row and the column"
    );

    // Once the plaintext rows are gone, the seed converges the table to the hashed shape.
    old.execute("DELETE FROM auth.sessions").await.unwrap();
    assert!(sf_db::run_migrations(&old)
        .await
        .expect("seed the emptied database"));
    let expected = schema_dump(&fresh).await;
    let got = without_retired(&schema_dump(&old).await);
    assert_eq!(expected, got, "{}", diff(&expected, &got));
}
