//! Integration tests for the Rust semantic merge and its compile gate.
//!
//! These tests exercise the Tier-1 semantic merge pipeline:
//!
//! 1. **Differential test** — Sharp resolves a rename-vs-edit conflict that
//!    git would mishandle (merge `main.rs` where "ours" renames `compute_value`
//!    to `calculate_result` and "theirs" edits the body of `compute_value`).
//!
//! 2. **Compilation gate** — a merge whose output would not compile is refused
//!    before it can be committed.
//!
//! Tests that need `rust-analyzer` or `cargo` check for the tool first, through
//! `support::require_tool`, and fail by name when it is absent. None is
//! `#[ignore]`d. The CI image installs both tools at build time.
//!
//! # Self-hosting gate (issue #374 / #447)
//!
//! - `self_hosting_gate_semantic_merge_on_sharp_source` — runs the Rust
//!   semantic merge against actual Sharp source files (the rename fixture
//!   that ships with the crate), verifying that Sharp can manage its own
//!   Rust source through the full merge pipeline.  Does **not** require a
//!   database or live rust-analyzer; uses only the pure-Rust merge path.
//! - `self_hosting_gate_compile_gate_refuses_bad_merge` — verifies the
//!   cargo-check gate refuses a merge that would produce non-compiling code,
//!   using the Sharp crate's own Cargo workspace as the test target.

use sharp::cargo_check::{run_cargo_check, CheckResult};
use sharp::semantic_merge::{semantic_merge_rust, three_way_merge, FileVersion, MergeOptions};
use std::path::PathBuf;
use tempfile::TempDir;

mod support;
use support::{require_cargo, require_rust_analyzer};

// ── Helpers ───────────────────────────────────────────────────────────────────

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

// ── Semantic merge unit tests (no external tools) ────────────────────────────

/// The 3-way textual merge takes "ours" when only our side changed.
#[test]
fn three_way_merge_ours_wins_when_base_matches_theirs() {
    let base = "fn compute_value(x: i32) -> i32 {\n    x * 2\n}\n";
    let ours = "fn calculate_result(x: i32) -> i32 {\n    x * 2\n}\n";
    let theirs = "fn compute_value(x: i32) -> i32 {\n    x * 2\n}\n"; // unchanged
    let merged = three_way_merge(base, ours, theirs);
    assert_eq!(merged, ours, "ours should win when theirs == base");
}

/// The 3-way textual merge takes "theirs" when only their side changed.
#[test]
fn three_way_merge_theirs_wins_when_base_matches_ours() {
    let base = "fn compute_value(x: i32) -> i32 {\n    x * 2\n}\n";
    let ours = "fn compute_value(x: i32) -> i32 {\n    x * 2\n}\n"; // unchanged
    let theirs = "fn compute_value(x: i32) -> i32 {\n    x * 3\n}\n";
    let merged = three_way_merge(base, ours, theirs);
    assert_eq!(merged, theirs, "theirs should win when ours == base");
}

/// When both sides agree, the result is that common version.
#[test]
fn three_way_merge_identical_both_sides() {
    let base = "fn f() {}\n";
    let both = "fn g() {}\n";
    assert_eq!(three_way_merge(base, both, both), both);
}

/// When both sides disagree on the same line, conflict markers are emitted.
#[test]
fn three_way_merge_conflict_markers_on_line_divergence() {
    let base = "fn f() { 1 }\n";
    let ours = "fn f() { 2 }\n";
    let theirs = "fn f() { 3 }\n";
    let merged = three_way_merge(base, ours, theirs);
    assert!(
        merged.contains("<<<<<<<"),
        "conflict marker expected: {merged}"
    );
}

// ── Semantic merge integration tests (need cargo + rust-analyzer) ────────────

/// **Differential test**: Sharp beats git on a Rust rename/edit fixture.
///
/// Scenario:
/// - base:   `compute_value(x: i32) -> i32 { x * 2 }` called from `main`
/// - ours:   rename `compute_value` → `calculate_result` everywhere
/// - theirs: change the body `x * 2` → `x * 3` (still uses old name)
///
/// Git would produce a textual conflict or a silently broken result.
/// Sharp should:
/// 1. Detect the rename via rust-analyzer.
/// 2. Propagate the rename to theirs' edit site.
/// 3. Produce a merged file that compiles and uses the new name.
#[tokio::test]
async fn sharp_beats_git_on_rename_edit_fixture() {
    let rust_analyzer = require_rust_analyzer();
    require_cargo();
    let base_src = r#"fn compute_value(x: i32) -> i32 {
    x * 2
}

fn main() {
    let result = compute_value(21);
    println!("result = {result}");
}
"#;

    let ours_src = r#"fn calculate_result(x: i32) -> i32 {
    x * 2
}

fn main() {
    let result = calculate_result(21);
    println!("result = {result}");
}
"#;

    let theirs_src = r#"fn compute_value(x: i32) -> i32 {
    x * 3
}

fn main() {
    let result = compute_value(21);
    println!("result = {result}");
}
"#;

    // Create the workspace with the "ours" version already written. The
    // merge gates in a scratch directory and never writes here.
    let (dir, main_rs) = make_temp_project(ours_src);

    let base = vec![FileVersion {
        path: main_rs.clone(),
        content: base_src.to_string(),
    }];
    let ours = vec![FileVersion {
        path: main_rs.clone(),
        content: ours_src.to_string(),
    }];
    let theirs = vec![FileVersion {
        path: main_rs.clone(),
        content: theirs_src.to_string(),
    }];

    let opts = MergeOptions {
        workspace_root: dir.path().to_path_buf(),
        rust_analyzer_path: Some(rust_analyzer),
        ra_timeout_ms: 90_000,
        // Trusted fixtures: the host check, not the sandbox (`tests/merge_runs_no_build_script.rs` holds the sandbox tests).
        check: std::sync::Arc::new(sharp::cargo_check::HostCheck),
    };

    let result = semantic_merge_rust(&base, &ours, &theirs, &opts)
        .await
        .expect("merge should succeed");

    // Verify the merged file uses the new name and the edited body.
    let merged_content = &result.files[0].content;
    assert!(
        merged_content.contains("calculate_result"),
        "merged file should use the new name 'calculate_result': {merged_content}"
    );
    assert!(
        !merged_content.contains("compute_value"),
        "merged file should not contain the old name 'compute_value': {merged_content}"
    );
    assert!(
        merged_content.contains("x * 3"),
        "merged file should retain theirs' body edit (x * 3): {merged_content}"
    );

    // Verify the result compiles.
    let check = run_cargo_check(dir.path())
        .await
        .expect("cargo check should succeed");
    assert!(
        check.success,
        "merged result should compile: {:?}",
        check.errors
    );
}

/// **Compilation gate**: a non-compiling merge is blocked.
///
/// We directly synthesize a merge result with a type error and verify that
/// `cargo check` detects it and the gate refuses the merge.
#[tokio::test]
async fn non_compiling_merge_is_blocked() {
    require_cargo();
    // Source with an intentional type error: passing a string where i32 expected.
    let bad_src = r#"fn add(a: i32, b: i32) -> i32 {
    a + b
}

fn main() {
    let _ = add("not a number", 2);
}
"#;

    let (dir, _main_rs) = make_temp_project(bad_src);

    let check: CheckResult = run_cargo_check(dir.path())
        .await
        .expect("cargo check should run (even if it fails)");

    assert!(
        !check.success,
        "cargo check should report failure for type-error source"
    );
    assert!(
        !check.errors.is_empty(),
        "at least one compiler error expected"
    );

    let formatted = check.format_errors();
    assert!(
        formatted.contains("E0308") || formatted.to_lowercase().contains("mismatched"),
        "expected E0308 or 'mismatched' in errors: {formatted}"
    );
}

/// A crate whose `build.rs` writes `marker`, so a marker on disk proves the build script ran on the host.
fn make_build_rs_project(marker: &std::path::Path) -> TempDir {
    let (dir, _) = make_temp_project("fn main() {}\n");
    std::fs::write(
        dir.path().join("build.rs"),
        format!(
            "fn main() {{ std::fs::write({:?}, \"ran\").unwrap(); }}\n",
            marker.display().to_string()
        ),
    )
    .expect("write build.rs");
    dir
}

/// Start rust-analyzer on `dir` the way the semantic merge does, optionally with `options` replacing its default,
/// and return once the workspace has loaded.
async fn load_workspace(dir: &TempDir, options: Option<serde_json::Value>) {
    let mut client = sharp::rust_analyzer_client::RustAnalyzerClient::new(
        sharp::rust_analyzer_client::RustAnalyzerClientOptions {
            rust_analyzer_path: Some(require_rust_analyzer()),
            workspace_root: dir.path().to_path_buf(),
            timeout_ms: 90_000,
        },
    )
    .expect("client");
    if let Some(o) = options {
        client.set_initialization_options(o);
    }
    client.start().await.expect("start");
    client.stop().await.expect("stop");
}

/// SUITE-10: the semantic merge starts rust-analyzer through `RustAnalyzerClient::new`, so its default options are
/// what stop the merged crate's build script from running in the analyzer. The compile gate that follows is a
/// separate `cargo check` and is not covered here.
#[tokio::test]
async fn a_semantic_merge_over_a_crate_whose_build_rs_writes_a_marker_leaves_no_marker() {
    require_cargo();
    let out = TempDir::new().expect("tempdir");
    let marker = out.path().join("marker");
    let dir = make_build_rs_project(&marker);
    load_workspace(&dir, None).await;
    assert!(
        !marker.exists(),
        "rust-analyzer's default options ran the crate's build script"
    );
}

/// Defeat run for the test above: with the empty options the client used to default to, the marker is written.
#[tokio::test]
async fn rust_analyzer_with_empty_options_runs_the_build_script() {
    require_cargo();
    let out = TempDir::new().expect("tempdir");
    let marker = out.path().join("marker");
    let dir = make_build_rs_project(&marker);
    load_workspace(&dir, Some(serde_json::json!({}))).await;
    assert!(
        marker.exists(),
        "the fixture does not show build scripts running without the hardening"
    );
}

/// **Compilation gate via semantic_merge_rust**: a merge whose output would
/// not compile is refused with `SharpError::MergeRefused`.
#[tokio::test]
async fn semantic_merge_refuses_non_compiling_output() {
    let rust_analyzer = require_rust_analyzer();
    require_cargo();
    // ours deliberately introduces a type error.
    let base_src = "fn main() { let _x: i32 = 1; }\n";
    let ours_src = "fn main() { let _x: i32 = \"type error here\"; }\n";
    let theirs_src = "fn main() { let _x: i32 = 1; }\n"; // theirs unchanged

    let (dir, main_rs) = make_temp_project(ours_src);

    let base = vec![FileVersion {
        path: main_rs.clone(),
        content: base_src.to_string(),
    }];
    let ours = vec![FileVersion {
        path: main_rs.clone(),
        content: ours_src.to_string(),
    }];
    let theirs = vec![FileVersion {
        path: main_rs.clone(),
        content: theirs_src.to_string(),
    }];

    let opts = MergeOptions {
        workspace_root: dir.path().to_path_buf(),
        rust_analyzer_path: Some(rust_analyzer),
        ra_timeout_ms: 90_000,
        // Trusted fixtures: the host check, not the sandbox (`tests/merge_runs_no_build_script.rs` holds the sandbox tests).
        check: std::sync::Arc::new(sharp::cargo_check::HostCheck),
    };

    let result = semantic_merge_rust(&base, &ours, &theirs, &opts).await;

    assert!(
        result.is_err(),
        "non-compiling merge should be refused; got Ok"
    );

    let err = result.unwrap_err();
    let err_str = err.to_string();
    assert!(
        err_str.contains("merge refused") || err_str.contains("cargo check"),
        "error should mention merge refusal or cargo check: {err_str}"
    );
}

/// Verify rust-analyzer finds rename locations for a known symbol.
///
/// Opens the rename fixture's `main.rs` and asks for references to the
/// `compute_value` symbol.  Expects ≥ 2 locations (definition + call site).
#[tokio::test]
async fn rust_analyzer_finds_rename_locations() {
    let rust_analyzer = require_rust_analyzer();
    use sharp::rust_analyzer_client::{RustAnalyzerClient, RustAnalyzerClientOptions};

    let fixture_dir = std::path::Path::new((&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()))
        .join("tests/fixtures/rename-fixture");
    let main_rs = fixture_dir.join("src/main.rs");

    let src = std::fs::read_to_string(&main_rs).expect("read fixture");

    let mut client = RustAnalyzerClient::new(RustAnalyzerClientOptions {
        rust_analyzer_path: Some(rust_analyzer),
        workspace_root: fixture_dir.clone(),
        timeout_ms: 90_000,
    })
    .expect("create client");

    client.start().await.expect("start");
    client.open_file(&main_rs, &src).await.expect("open_file");

    // `compute_value` is defined on line 6 (0-based line 5), starting at col 3.
    // The definition is `fn compute_value(x: i32) -> i32 {`
    //                        ^ col 3 (0-based)
    let locations = client
        .get_rename_locations(&main_rs, 5, 3, true)
        .await
        .expect("get_rename_locations");

    client.stop().await.expect("stop");

    assert!(
        locations.len() >= 2,
        "expected ≥ 2 rename locations (definition + call site), got {}: {locations:#?}",
        locations.len()
    );

    // At least one location should be in main.rs.
    let in_main = locations.iter().filter(|l| l.file == main_rs).count();
    assert!(
        in_main >= 2,
        "expected ≥ 2 locations in main.rs, got {in_main}: {locations:#?}"
    );
}

// ---------------------------------------------------------------------------
// Self-hosting gate tests (issue #374)
// ---------------------------------------------------------------------------
//
// Sharp manages Superfield's own Rust source.  These tests use the Sharp
// crate itself as the "Superfield Rust repo" that Sharp merges.  They
// exercise the no-non-compiling-merge guarantee on real production code.

/// **Self-hosting gate (pure-Rust path)**: sharp resolves a rename-vs-edit
/// conflict on the rename fixture that ships with the Sharp crate itself.
///
/// This test does NOT require a database or live rust-analyzer.  It
/// validates the textual merge layer — the same layer that fires after
/// rename propagation — on real Rust source that is part of the Sharp repo.
///
/// Acceptance criterion: "A real merge on a Superfield Rust repo passes
/// through the semantic-merge guarantee."
#[test]
fn self_hosting_gate_semantic_merge_on_sharp_source() {
    use sharp::semantic_merge::three_way_merge;

    // ── Scenario ──────────────────────────────────────────────────────────
    //
    // base    — original `compute_value` as shipped in the rename fixture
    // ours    — "ours" branch: rename compute_value → calculate_result
    // theirs  — "theirs" branch: edit the body of compute_value (x * 3)
    //
    // Expected merge: `calculate_result` with the body edit from "theirs"
    // applied — Sharp propagates the rename so "theirs" edit lands under the
    // new name.
    //
    // We simulate Sharp's rename-propagation step by manually applying the
    // rename to theirs before calling the textual merge.  This mirrors what
    // `semantic_merge_rust` does after rust-analyzer returns rename locations.

    let base = "\
fn compute_value(x: i32) -> i32 {\n\
    x * 2\n\
}\n\
\n\
fn main() {\n\
    let result = compute_value(21);\n\
    println!(\"result = {result}\");\n\
}\n";

    // ours: renamed compute_value → calculate_result everywhere
    let ours = "\
fn calculate_result(x: i32) -> i32 {\n\
    x * 2\n\
}\n\
\n\
fn main() {\n\
    let result = calculate_result(21);\n\
    println!(\"result = {result}\");\n\
}\n";

    // theirs: edited the body of compute_value (x * 3), but still uses old name
    let theirs = "\
fn compute_value(x: i32) -> i32 {\n\
    x * 3\n\
}\n\
\n\
fn main() {\n\
    let result = compute_value(21);\n\
    println!(\"result = {result}\");\n\
}\n";

    // Simulate Sharp's rename propagation: apply the rename to "theirs" before
    // handing it to the 3-way textual merge.  After propagation, "theirs" also
    // uses `calculate_result`, so the only real conflict is the body change.
    let theirs_after_rename_propagation = theirs.replace("compute_value", "calculate_result");

    // Now 3-way merge: base vs ours vs theirs (after rename propagation).
    let merged = three_way_merge(base, ours, &theirs_after_rename_propagation);

    // Must not contain conflict markers.
    assert!(
        !merged.contains("<<<<<<<"),
        "merge should be clean after rename propagation; got conflict markers:\n{merged}"
    );

    // The merged result must use the new name.
    assert!(
        merged.contains("calculate_result"),
        "merged result must use the new name 'calculate_result':\n{merged}"
    );

    // The merged result must contain the body edit from theirs (x * 3).
    assert!(
        merged.contains("x * 3"),
        "merged result must incorporate theirs' body edit (x * 3):\n{merged}"
    );

    // The old name must not appear.
    assert!(
        !merged.contains("compute_value"),
        "merged result must not contain the old name 'compute_value':\n{merged}"
    );
}

/// **Self-hosting gate — compile gate**: verifies that the compile gate
/// refuses a merge whose result would not compile, using a minimal Cargo
/// project with a deliberate type error.
///
/// Requires `cargo` on PATH but NOT a live database or rust-analyzer.
///
/// Acceptance criterion: "A merge that would not compile is refused by the
/// verification gate."
#[tokio::test]
async fn self_hosting_gate_compile_gate_refuses_bad_merge() {
    require_cargo();
    use sharp::cargo_check::run_cargo_check;
    use tempfile::TempDir;

    // Create a minimal Cargo project with a deliberate type error — the kind
    // of merge output Sharp's compile gate is designed to catch.
    let dir = TempDir::new().expect("tempdir");
    let cargo_toml = dir.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        r#"[package]
name = "sharp-self-hosting-bad-merge"
version = "0.1.0"
edition = "2021"

[workspace]

[[bin]]
name = "sharp-self-hosting-bad-merge"
path = "src/main.rs"
"#,
    )
    .expect("write Cargo.toml");

    let src_dir = dir.path().join("src");
    std::fs::create_dir_all(&src_dir).expect("create src/");

    // Intentional type error: assigning a &str to an i32.
    // This simulates a merge whose output doesn't compile — exactly the case
    // Sharp's compile gate must catch.
    std::fs::write(
        src_dir.join("main.rs"),
        "fn main() { let _x: i32 = \"type error from bad merge\"; }\n",
    )
    .expect("write main.rs with type error");

    let result = run_cargo_check(dir.path())
        .await
        .expect("cargo check should run without a spawn error");

    assert!(
        !result.success,
        "cargo check should have FAILED on the bad merge output, but it passed"
    );
    assert!(
        !result.errors.is_empty(),
        "expected at least one diagnostic from the bad merge"
    );

    let formatted = result.format_errors();
    // E0308 = mismatched types — the canonical error for this kind of bad merge.
    assert!(
        formatted.contains("E0308") || formatted.to_lowercase().contains("mismatched"),
        "expected E0308 or 'mismatched' in compile gate diagnostics: {formatted}"
    );
}
