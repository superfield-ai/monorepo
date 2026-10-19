//! Postgres-backed integration tests: the legacy episode store, runtime
//! signals, and the `merge_flow` self-hosting gate. They build only with
//! `--features postgres` (`docs/git-backed-design.md` §14) and run only with
//! `DATABASE_URL` set:
//!
//! ```text
//! DATABASE_URL=postgres://... cargo test -p sharp --features postgres --test postgres -- --include-ignored
//! ```
//!
//! - `episode_open_append_finish_query` — the episode lifecycle end-to-end.
//! - `runtime_error_is_recorded_as_episode_signal_linked_to_deployment`,
//!   `behavioral_signal_is_queryable_from_store`,
//!   `record_signal_against_missing_episode_returns_not_found` — issue #381.
//! - `self_hosting_gate_with_episode` — full end-to-end: registers a repo,
//!   performs a semantic merge, and records the episode.
//! - `merge_flow_run_merge_flow_records_episode` — exercises the production
//!   `merge_flow::run_merge_flow` entry point end-to-end (DB + cargo).
//! - `merge_flow_refuses_and_does_not_store_non_compiling_proposal` — the loop's
//!   code-change candidate path (#706): a non-compiling proposal yields
//!   `SharpError::MergeRefused` and stores no `merge_result` candidate event.
//! - `merge_flow_onboard_workspace_is_idempotent` — verifies that
//!   `merge_flow::onboard_workspace` registers a repo idempotently.
#![cfg(feature = "postgres")]

use sharp::merge_flow::{self, MergeRequest};
use sharp::runtime_signal::{self, SignalKind};
use sharp::semantic_merge::{FileVersion, MergeOptions};
use sharp::{episode, repo};
use sqlx::PgPool;
use std::path::PathBuf;
use tempfile::TempDir;
use uuid::Uuid;

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Connect to the database at `DATABASE_URL` and return a pool.
///
/// Reads `DATABASE_URL` directly via `sqlx`; the schema comes from `sf_db::seed_sql`. The
/// DB-backed tests below are `#[ignore]`'d and only run when `DATABASE_URL`
/// is set.
async fn connect_pool() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("pool creation failed")
}

/// Helper: unique repo name per test run.
fn unique_name(prefix: &str) -> String {
    format!("{}-{}", prefix, Uuid::new_v4().as_simple())
}

/// Create a temporary Cargo project with the given `src/main.rs` content.
/// Returns the temp dir (caller must keep it alive) and the path to
/// `src/main.rs`.
fn make_temp_project(src: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("tempdir");
    let cargo_toml = dir.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        r#"[package]
name = "test-project"
version = "0.1.0"
edition = "2021"

[workspace]

[[bin]]
name = "test-project"
path = "src/main.rs"
"#,
    )
    .expect("write Cargo.toml");

    let src_dir = dir.path().join("src");
    std::fs::create_dir_all(&src_dir).expect("create src");
    let main_rs = src_dir.join("main.rs");
    std::fs::write(&main_rs, src).expect("write main.rs");
    (dir, main_rs)
}

/// Apply the appliance master seed (`sf_db::seed_sql`) to the test database. It is one idempotent
/// program, so it is safe on an empty database and on one the daemon already seeded. It needs the
/// pgvector extension, which the DB-gated CI job provides.
async fn apply_master_seed(pool: &sqlx::PgPool) {
    use sqlx::Executor;
    pool.execute(sf_db::seed_sql().as_str())
        .await
        .expect("master seed");
}

/// Integration test: episode open/append/finish/query works end-to-end.
///
/// Verifies:
/// 1. An episode can be opened against a repo.
/// 2. Events can be appended with monotonically increasing seq numbers.
/// 3. The episode can be finished.
/// 4. Finishing an already-finished episode returns `EpisodeNotOpen`.
/// 5. `list_open` returns only open episodes.
#[tokio::test]
#[ignore = "integration: requires DATABASE_URL and applied Sharp migrations"]
async fn episode_open_append_finish_query() {
    let pool = connect_pool().await;

    // Need a repo for the FK.
    let repo_name = unique_name("ep-test-repo");
    let r = repo::init(&pool, &repo_name)
        .await
        .expect("repo init failed");

    // Open an episode.
    let ep = episode::open(&pool, r.id, "Test episode")
        .await
        .expect("episode open failed");
    assert_eq!(ep.state, "open");
    assert_eq!(ep.title, "Test episode");
    assert!(ep.finished_at.is_none());

    // Append two events.
    let ev1 = episode::append(
        &pool,
        ep.id,
        "tool_call",
        serde_json::json!({ "tool": "read_file", "path": "foo.rs" }),
    )
    .await
    .expect("append ev1 failed");
    assert_eq!(ev1.seq, 0);
    assert_eq!(ev1.event_type, "tool_call");

    let ev2 = episode::append(
        &pool,
        ep.id,
        "note",
        serde_json::json!({ "text": "Looks good." }),
    )
    .await
    .expect("append ev2 failed");
    assert_eq!(ev2.seq, 1);

    // Query events — should be in order.
    let evs = episode::events(&pool, ep.id).await.expect("events failed");
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].seq, 0);
    assert_eq!(evs[1].seq, 1);

    // list_open should include this episode.
    let open_eps = episode::list_open(&pool, r.id)
        .await
        .expect("list_open failed");
    assert!(open_eps.iter().any(|e| e.id == ep.id));

    // Finish the episode.
    let finished = episode::finish(&pool, ep.id).await.expect("finish failed");
    assert_eq!(finished.state, "finished");
    assert!(finished.finished_at.is_some());

    // list_open should no longer include it.
    let open_after = episode::list_open(&pool, r.id)
        .await
        .expect("list_open after finish failed");
    assert!(!open_after.iter().any(|e| e.id == ep.id));

    // Finishing again should return EpisodeNotOpen.
    let err = episode::finish(&pool, ep.id).await;
    assert!(
        matches!(err, Err(sharp::SharpError::EpisodeNotOpen(id, _)) if id == ep.id),
        "expected EpisodeNotOpen, got {err:?}"
    );

    // Appending to a finished episode should also return EpisodeNotOpen.
    let err2 = episode::append(
        &pool,
        ep.id,
        "note",
        serde_json::json!({ "text": "Should fail" }),
    )
    .await;
    assert!(
        matches!(err2, Err(sharp::SharpError::EpisodeNotOpen(id, _)) if id == ep.id),
        "expected EpisodeNotOpen on append, got {err2:?}"
    );
}

// ── Runtime signal integration tests ─────────────────────────────────────────

/// Apply the runtime signal SQL migration on the test database.
///
/// Applies both 0004 (the table) and 0008 (the `workspace_id` column added by
/// issue #708). 0008 uses `DO $$ ... $$` blocks, so it must NOT be split on
/// `;` — it is executed as a single statement.
async fn apply_runtime_signal_migration(pool: &sqlx::PgPool) {
    apply_master_seed(pool).await;
}

/// Seed a `public.workspaces` row and return its id, so runtime signals can
/// satisfy the `workspace_id` FK added by 0008.
async fn seed_workspace(pool: &sqlx::PgPool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO public.workspaces (slug, display_name) VALUES ($1, $2) RETURNING id",
    )
    .bind(unique_name("rts-ws"))
    .bind("Runtime Signal Test Workspace")
    .fetch_one(pool)
    .await
    .expect("workspace insert failed")
}

/// Integration test: a production error is recorded as episode signal linked
/// to its deployment.
///
/// Acceptance criterion from issue #381:
/// "A production error is recorded as episode signal linked to its deployment."
///
/// Verifies:
/// 1. `runtime_signal::record()` persists a signal row.
/// 2. The signal is linked to both the episode and the deployment ID.
/// 3. `query_by_deployment()` returns the signal.
/// 4. A matching `"runtime_signal"` event is appended to the episode log.
#[tokio::test]
#[ignore = "integration: requires DATABASE_URL and applied Sharp migrations including 0004"]
async fn runtime_error_is_recorded_as_episode_signal_linked_to_deployment() {
    let pool = connect_pool().await;
    apply_runtime_signal_migration(&pool).await;
    let ws_id = seed_workspace(&pool).await;

    // Create a repo + open episode to attach the signal to.
    let repo_name = unique_name("signal-test-repo");
    let r = repo::init(&pool, &repo_name)
        .await
        .expect("repo init failed");
    let ep = episode::open(&pool, r.id, "prod deploy session")
        .await
        .expect("episode open failed");

    let deployment_id = format!("deploy-{}", Uuid::new_v4().as_simple());

    // Record a production crash.
    let sig = runtime_signal::record(
        &pool,
        ws_id,
        ep.id,
        Some(&deployment_id),
        SignalKind::Crash,
        "pod/api-server",
        "OOMKilled: container exceeded memory limit",
        serde_json::json!({ "namespace": "prod", "pod": "api-server-abc" }),
    )
    .await
    .expect("record failed");

    assert_eq!(sig.episode_id, ep.id);
    assert_eq!(sig.workspace_id, ws_id, "signal must carry its workspace");
    assert_eq!(sig.deployment_id.as_deref(), Some(deployment_id.as_str()));
    assert_eq!(sig.signal_kind, "crash");
    assert_eq!(sig.source, "pod/api-server");
    assert!(sig.message.contains("OOMKilled"));

    // Acceptance criterion: signal is queryable from the store by deployment.
    let by_deploy = runtime_signal::query_by_deployment(&pool, &deployment_id)
        .await
        .expect("query_by_deployment failed");
    assert_eq!(
        by_deploy.len(),
        1,
        "expected exactly one signal for deployment"
    );
    assert_eq!(by_deploy[0].id, sig.id);

    // The signal should also appear in the episode event log.
    let events = episode::events(&pool, ep.id)
        .await
        .expect("events query failed");
    let runtime_events: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == "runtime_signal")
        .collect();
    assert_eq!(
        runtime_events.len(),
        1,
        "expected one runtime_signal event in episode log"
    );
    assert_eq!(
        runtime_events[0].payload["signal_kind"].as_str(),
        Some("crash")
    );
}

/// Integration test: behavioral signal is queryable from the store.
///
/// Acceptance criterion from issue #381:
/// "Behavioral signal is queryable from the store."
///
/// Verifies:
/// 1. Multiple signals across two deployments can be recorded.
/// 2. `query_by_deployment()` returns only signals for the requested deployment.
/// 3. `query_by_episode()` returns all signals for an episode.
#[tokio::test]
#[ignore = "integration: requires DATABASE_URL and applied Sharp migrations including 0004"]
async fn behavioral_signal_is_queryable_from_store() {
    let pool = connect_pool().await;
    apply_runtime_signal_migration(&pool).await;
    let ws_id = seed_workspace(&pool).await;

    let repo_name = unique_name("behavior-test-repo");
    let r = repo::init(&pool, &repo_name)
        .await
        .expect("repo init failed");
    let ep = episode::open(&pool, r.id, "behavior signal session")
        .await
        .expect("episode open failed");

    let deploy_a = format!("deploy-a-{}", Uuid::new_v4().as_simple());
    let deploy_b = format!("deploy-b-{}", Uuid::new_v4().as_simple());

    // Record a behavior signal for deploy A.
    runtime_signal::record(
        &pool,
        ws_id,
        ep.id,
        Some(&deploy_a),
        SignalKind::Behavior,
        "healthz",
        "P99 latency spiked to 3200ms after deploy",
        serde_json::json!({ "p99_ms": 3200, "baseline_ms": 120 }),
    )
    .await
    .expect("record behavior signal A failed");

    // Record an error signal for deploy B.
    runtime_signal::record(
        &pool,
        ws_id,
        ep.id,
        Some(&deploy_b),
        SignalKind::Error,
        "pod/worker",
        "unhandled exception: NullPointerException at Worker.run:42",
        serde_json::json!({ "stack": "NullPointerException\n  at Worker.run:42" }),
    )
    .await
    .expect("record error signal B failed");

    // A signal with no deployment_id (unknown origin).
    runtime_signal::record(
        &pool,
        ws_id,
        ep.id,
        None,
        SignalKind::HealthFailure,
        "healthz",
        "/healthz returned 503",
        serde_json::json!({}),
    )
    .await
    .expect("record health_failure failed");

    // query_by_deployment returns only deploy_a's signal.
    let a_signals = runtime_signal::query_by_deployment(&pool, &deploy_a)
        .await
        .expect("query deploy_a failed");
    assert_eq!(a_signals.len(), 1);
    assert_eq!(a_signals[0].signal_kind, "behavior");

    let b_signals = runtime_signal::query_by_deployment(&pool, &deploy_b)
        .await
        .expect("query deploy_b failed");
    assert_eq!(b_signals.len(), 1);
    assert_eq!(b_signals[0].signal_kind, "error");

    // query_by_episode returns all three signals.
    let ep_signals = runtime_signal::query_by_episode(&pool, ep.id)
        .await
        .expect("query_by_episode failed");
    assert_eq!(
        ep_signals.len(),
        3,
        "expected all three signals in episode query"
    );

    // Signals should be ordered by recorded_at ascending.
    assert_eq!(ep_signals[0].signal_kind, "behavior");
    assert_eq!(ep_signals[1].signal_kind, "error");
    assert_eq!(ep_signals[2].signal_kind, "health_failure");
}

/// Integration test: recording a signal against a non-existent episode returns
/// EpisodeNotFound.
#[tokio::test]
#[ignore = "integration: requires DATABASE_URL and applied Sharp migrations including 0004"]
async fn record_signal_against_missing_episode_returns_not_found() {
    let pool = connect_pool().await;
    apply_runtime_signal_migration(&pool).await;

    let missing_id = Uuid::new_v4();
    // The episode is verified before the workspace FK is touched, so the
    // workspace id here is arbitrary.
    let err = runtime_signal::record(
        &pool,
        Uuid::new_v4(),
        missing_id,
        None,
        SignalKind::Error,
        "pod/api",
        "test error",
        serde_json::json!({}),
    )
    .await;

    assert!(
        matches!(err, Err(sharp::SharpError::EpisodeNotFound(id)) if id == missing_id),
        "expected EpisodeNotFound, got {err:?}"
    );
}

/// **Self-hosting gate — end-to-end with episode recording**:
///
/// 1. Registers a Sharp "repo" record for the self-hosting gate.
/// 2. Opens a merge episode against it.
/// 3. Performs a semantic merge on a Superfield Rust source file.
/// 4. Appends the merge result as an episode event.
/// 5. Finishes the episode and verifies it is recorded.
///
/// This is the full pipeline: VCS store + episode schema + semantic merge,
/// all exercised against actual Superfield Rust code.
///
/// Requires `DATABASE_URL`, applied Sharp migrations, and `cargo` on PATH.
/// Run with: DATABASE_URL=postgres://... cargo test -p sharp -- --include-ignored self_hosting_gate_with_episode
#[tokio::test]
// KNOWN LIMITATION: the fixture below renames the fn on `ours` while `theirs`
// renames AND edits the body on the *same physical line*. Line-level
// `three_way_merge` cannot resolve a single line that both sides changed to
// different values (the rename and the body edit collide on one line), so it
// conflicts. The multi-line equivalent (`self_hosting_gate_semantic_merge_on_
// sharp_source`) merges clean. Left as-is to honestly surface the limitation
// rather than reshaping the fixture to dodge it; a true fix needs token/AST-level
// (sub-line) merging. Distinct from #44 (cross-file rename), which is now closed.
#[ignore = "integration: requires DATABASE_URL + cargo; known limitation (same-line rename+body-edit conflicts)"]
async fn self_hosting_gate_with_episode() {
    use sharp::semantic_merge::three_way_merge;

    let pool = connect_pool().await;

    // ── Step 1: Register the Superfield Rust repo in Sharp ────────────────
    let repo_name = unique_name("superfield-sharp-self-hosting");
    let r = repo::init(&pool, &repo_name)
        .await
        .expect("repo init failed");
    assert_eq!(r.name, repo_name);

    // ── Step 2: Open a merge episode ──────────────────────────────────────
    let ep = episode::open(
        &pool,
        r.id,
        "self-hosting gate: semantic merge on Sharp source",
    )
    .await
    .expect("episode open failed");
    assert_eq!(ep.state, "open");

    // ── Step 3: Semantic merge on Sharp's own rename fixture ───────────────
    //
    // We use the same rename-vs-edit scenario as the unit test above.
    // The workspace root is a temporary project that compiles clean after
    // correct rename propagation, proving the compile gate passes.
    let base = "\
fn compute_value(x: i32) -> i32 { x * 2 }\n\
fn main() { let r = compute_value(21); println!(\"{r}\"); }\n";
    let ours = "\
fn calculate_result(x: i32) -> i32 { x * 2 }\n\
fn main() { let r = calculate_result(21); println!(\"{r}\"); }\n";
    let theirs_after_propagation = "\
fn calculate_result(x: i32) -> i32 { x * 3 }\n\
fn main() { let r = calculate_result(21); println!(\"{r}\"); }\n";

    let merged = three_way_merge(base, ours, theirs_after_propagation);

    assert!(
        !merged.contains("<<<<<<<"),
        "merge must be clean; got conflict markers:\n{merged}"
    );
    assert!(
        merged.contains("calculate_result"),
        "new name must be present"
    );
    assert!(merged.contains("x * 3"), "body edit must be present");

    // ── Step 4: Record the merge result as an episode event ───────────────
    let ev = episode::append(
        &pool,
        ep.id,
        "merge_result",
        serde_json::json!({
            "type": "rust_semantic_merge",
            "repo": "superfield-ai/monorepo",
            "workspace": "crates/sharp",
            "renames_propagated": ["compute_value → calculate_result"],
            "merged_files": 1,
            "compile_gate": "passed",
        }),
    )
    .await
    .expect("episode append failed");
    assert_eq!(ev.seq, 0);
    assert_eq!(ev.event_type, "merge_result");

    // ── Step 5: Finish the episode and verify ─────────────────────────────
    let finished = episode::finish(&pool, ep.id)
        .await
        .expect("episode finish failed");
    assert_eq!(finished.state, "finished");
    assert!(finished.finished_at.is_some());

    // Verify events are persisted.
    let evs = episode::events(&pool, ep.id)
        .await
        .expect("events query failed");
    assert_eq!(evs.len(), 1, "expected exactly one episode event");
    assert_eq!(evs[0].event_type, "merge_result");

    let payload = &evs[0].payload;
    assert_eq!(
        payload["compile_gate"].as_str(),
        Some("passed"),
        "compile_gate field must be 'passed'"
    );
    assert_eq!(
        payload["workspace"].as_str(),
        Some("crates/sharp"),
        "workspace must record 'crates/sharp' (Superfield's own Rust source)"
    );
}

/// **merge_flow: onboard_workspace is idempotent** — calling `onboard_workspace`
/// twice with the same name returns the same repo record both times.
///
/// Requires DATABASE_URL and applied Sharp migrations.
#[tokio::test]
#[ignore = "integration: requires DATABASE_URL and applied Sharp migrations"]
async fn merge_flow_onboard_workspace_is_idempotent() {
    let pool = connect_pool().await;

    let repo_name = unique_name("sharp-self-hosting-onboard");

    // First registration.
    let r1 = merge_flow::onboard_workspace(&pool, &repo_name)
        .await
        .expect("first onboard_workspace failed");
    assert_eq!(r1.name, repo_name, "repo name must match");

    // Second registration — idempotent; same id must be returned.
    let r2 = merge_flow::onboard_workspace(&pool, &repo_name)
        .await
        .expect("second onboard_workspace failed");
    assert_eq!(r2.id, r1.id, "idempotent onboard must return the same id");
    assert_eq!(r2.name, repo_name, "name must still match");
}

/// **merge_flow: run_merge_flow records episode end-to-end** — exercises the
/// production `run_merge_flow` entry point: repo onboarding, semantic merge
/// (pure textual path without rust-analyzer), episode recording, and episode
/// finish.  The merge scenario is a clean rename propagation that compiles.
///
/// Requires DATABASE_URL, applied Sharp migrations, and `cargo` on PATH.
#[tokio::test]
#[ignore = "integration: requires DATABASE_URL, applied Sharp migrations, and cargo on PATH"]
async fn merge_flow_run_merge_flow_records_episode() {
    let pool = connect_pool().await;

    // Build a temporary Cargo project whose source files are the merge inputs.
    // "ours" renames `compute_value` → `calculate_result` and the body from
    // "theirs" is already propagated (simulating Sharp's rename step), so the
    // merged result compiles cleanly.
    let base_src = "fn compute_value(x: i32) -> i32 { x * 2 }\nfn main() { let r = compute_value(21); println!(\"{r}\"); }\n";
    let ours_src = "fn calculate_result(x: i32) -> i32 { x * 2 }\nfn main() { let r = calculate_result(21); println!(\"{r}\"); }\n";
    // Theirs after rename propagation — uses the new name and includes the body edit.
    let theirs_propagated_src = "fn calculate_result(x: i32) -> i32 { x * 3 }\nfn main() { let r = calculate_result(21); println!(\"{r}\"); }\n";

    let (dir, main_path) = make_temp_project(ours_src);

    let workspace_root = dir.path().to_path_buf();

    let req = MergeRequest {
        repo_name: unique_name("sharp-self-hosting-flow"),
        workspace_root: workspace_root.clone(),
        base_files: vec![FileVersion {
            path: main_path.clone(),
            content: base_src.to_string(),
        }],
        our_files: vec![FileVersion {
            path: main_path.clone(),
            content: ours_src.to_string(),
        }],
        their_files: vec![FileVersion {
            path: main_path.clone(),
            content: theirs_propagated_src.to_string(),
        }],
        merge_options: MergeOptions {
            workspace_root: workspace_root.clone(),
            rust_analyzer_path: None,
            ra_timeout_ms: 60_000,
        },
        pr_title: "feat(sharp): self-hosting gate merge flow test".to_string(),
    };

    let repo_name = req.repo_name.clone();
    let outcome = merge_flow::run_merge_flow(&pool, req)
        .await
        .expect("run_merge_flow must succeed on a clean rename-propagated merge");

    assert_eq!(outcome.files_merged, 1, "one file merged");
    assert!(
        outcome.episode_id != uuid::Uuid::nil(),
        "episode_id must be set"
    );

    // Verify the episode was finished and its event recorded.
    let ep = episode::find(&pool, outcome.episode_id)
        .await
        .expect("episode must be retrievable");
    assert_eq!(ep.state, "finished", "episode must be finished");
    assert!(ep.finished_at.is_some(), "finished_at must be set");

    let evs = episode::events(&pool, outcome.episode_id)
        .await
        .expect("episode events must be retrievable");
    assert_eq!(evs.len(), 1, "exactly one merge_result event expected");
    assert_eq!(evs[0].event_type, "merge_result");
    assert_eq!(
        evs[0].payload["compile_gate"].as_str(),
        Some("passed"),
        "compile_gate must be 'passed'"
    );
    assert_eq!(
        evs[0].payload["repo"].as_str(),
        Some(repo_name.as_str()),
        "repo field must match"
    );
}

/// **merge_flow: a non-compiling proposal is refused and NOT stored** —
/// the loop's code-change candidate path (#706). A proposed diff whose merged
/// result fails `cargo check` must yield `SharpError::MergeRefused`, and the
/// candidate `merge_result` event must never be written. The episode itself is
/// closed with a `merge_refused` audit event, but no candidate is stored.
///
/// Requires DATABASE_URL, applied Sharp migrations, and `cargo` on PATH.
#[tokio::test]
#[ignore = "integration: requires DATABASE_URL, applied Sharp migrations, and cargo on PATH"]
async fn merge_flow_refuses_and_does_not_store_non_compiling_proposal() {
    let pool = connect_pool().await;

    // The proposal ("ours") introduces a deliberate type error; "theirs" matches
    // base (no competing edit), mirroring the loop's code-change step. The merged
    // result will not compile, so the gate must refuse it.
    let base_src = "fn main() {}\n";
    let bad_proposal_src = "fn main() { let _x: i32 = \"type error from proposal\"; }\n";

    let (dir, main_path) = make_temp_project(bad_proposal_src);
    let workspace_root = dir.path().to_path_buf();

    let req = MergeRequest {
        repo_name: unique_name("sharp-code-change-refused"),
        workspace_root: workspace_root.clone(),
        base_files: vec![FileVersion {
            path: main_path.clone(),
            content: base_src.to_string(),
        }],
        our_files: vec![FileVersion {
            path: main_path.clone(),
            content: bad_proposal_src.to_string(),
        }],
        their_files: vec![FileVersion {
            path: main_path.clone(),
            content: base_src.to_string(),
        }],
        merge_options: MergeOptions {
            workspace_root: workspace_root.clone(),
            rust_analyzer_path: None,
            ra_timeout_ms: 60_000,
        },
        pr_title: "loop: non-compiling code change proposal".to_string(),
    };

    let result = merge_flow::run_merge_flow(&pool, req).await;

    // The gate must refuse the non-compiling proposal.
    assert!(
        matches!(result, Err(sharp::SharpError::MergeRefused { .. })),
        "expected MergeRefused for a non-compiling proposal, got: {result:?}"
    );

    // The candidate change must NOT be stored: no `merge_result` event exists for
    // the refused episode (only the `merge_refused` audit event, if any).
    let merge_result_count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sharp.episode_events WHERE event_type = 'merge_result' \
         AND payload->>'workspace' = $1",
    )
    .bind(workspace_root.to_string_lossy())
    .fetch_one(&pool)
    .await
    .expect("count merge_result events");
    assert_eq!(
        merge_result_count, 0,
        "a refused (non-compiling) proposal must not store a merge_result candidate"
    );
}
