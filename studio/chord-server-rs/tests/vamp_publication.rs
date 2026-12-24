//! Vamp publication checks on passing and failing fixture surfaces.
//!
//! The passing surfaces are the markdown-editor example's own fixtures. Each
//! failing surface under `tests/fixtures/vamp/` is that baseline with one
//! defect, and each must fail its check and block publication with nothing
//! written. The `vamp-publish` binary is run on both kinds too.

use std::path::{Path, PathBuf};
use std::process::Command;

use chord_server_rs::vamp::{
    publish, read_json, run_checks, Contract, PublishError, Surface, VampReport,
};
use serde_json::Value;

const ALL_CHECKS: [&str; 6] = [
    "schema-valid",
    "bindings-resolved",
    "vocabulary-known",
    "console-clean",
    "journey-cross-actor",
    "journey-unprivileged-denied",
];

fn studio_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .expect("chord-server-rs lives directly under the studio root")
        .to_path_buf()
}

fn project_dir() -> PathBuf {
    studio_root().join("examples").join("markdown-editor")
}

fn contract() -> Contract {
    Contract::load(&studio_root().join("chord")).expect("the pinned contract loads")
}

fn example(name: &str) -> Value {
    read_json(
        &project_dir()
            .join("tests")
            .join("fixtures")
            .join(format!("{name}.json")),
    )
    .unwrap()
}

fn failing(name: &str) -> Value {
    read_json(
        &Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("tests")
            .join("fixtures")
            .join("vamp")
            .join(format!("{name}.json")),
    )
    .unwrap()
}

fn check(spec: &Value, role: &str) -> VampReport {
    let base = example("baseline");
    let seed = example("seed");
    run_checks(
        &contract(),
        &Surface {
            spec,
            base_spec: &base,
            doc_seed: &seed,
            author_role: role,
        },
    )
}

fn failed(report: &VampReport) -> Vec<&'static str> {
    report.failed_ids()
}

#[test]
fn passing_surfaces_pass_every_check() {
    for name in ["baseline", "nav-surface"] {
        let report = check(&example(name), "editor");
        let ids: Vec<&str> = report.checks.iter().map(|c| c.id).collect();
        assert_eq!(ids, ALL_CHECKS, "{name}: every check runs");
        assert!(report.pass, "{name} must pass: {report:#?}");
    }
}

#[test]
fn unbound_binding_fails_the_bindings_check_only() {
    let report = check(&failing("unbound-binding"), "editor");
    assert_eq!(failed(&report), ["bindings-resolved"], "{report:#?}");
    let detail = &report.check("bindings-resolved").unwrap().detail;
    assert!(detail[0].contains("Ghost.body"), "{detail:?}");
}

#[test]
fn unknown_component_fails_schema_and_vocabulary() {
    let report = check(&failing("unknown-component"), "editor");
    assert_eq!(
        failed(&report),
        ["schema-valid", "vocabulary-known"],
        "{report:#?}"
    );
    let detail = &report.check("vocabulary-known").unwrap().detail;
    assert!(detail.iter().any(|d| d.contains("spaceship")), "{detail:?}");
}

#[test]
fn missing_runtime_version_fails_the_schema_check_only() {
    let report = check(&failing("missing-version"), "editor");
    assert_eq!(failed(&report), ["schema-valid"], "{report:#?}");
}

#[test]
fn undeclared_action_fails_the_vocabulary_check_only() {
    let report = check(&failing("undeclared-action"), "editor");
    assert_eq!(failed(&report), ["vocabulary-known"], "{report:#?}");
    let detail = &report.check("vocabulary-known").unwrap().detail;
    assert!(
        detail[0].contains("\"delete\" is not a declared action"),
        "{detail:?}"
    );
}

#[test]
fn a_spec_the_session_rejects_fails_console_and_journey() {
    let report = check(&failing("not-an-object"), "editor");
    let failed = failed(&report);
    assert!(failed.contains(&"console-clean"), "{report:#?}");
    assert!(failed.contains(&"journey-cross-actor"), "{report:#?}");
    let detail = &report.check("console-clean").unwrap().detail;
    assert_eq!(detail, &["vamp-author received error: bad-spec"]);
}

#[test]
fn an_author_without_entity_save_fails_the_cross_actor_journey() {
    // `viewer` holds no action that carries entity.save in the baseline.
    let report = check(&example("baseline"), "viewer");
    assert_eq!(failed(&report), ["journey-cross-actor"], "{report:#?}");
    let detail = &report.check("journey-cross-actor").unwrap().detail;
    assert!(
        detail[0].contains("role 'viewer' lacks capability 'entity.save'"),
        "{detail:?}"
    );
}

#[test]
fn a_baseline_granting_every_role_fails_the_unprivileged_journey() {
    // Authority comes from the baseline. A baseline whose roles map grants
    // the save action to the role the intruder uses lets the hijack through.
    let mut base = example("baseline");
    base["roles"]["vamp-unprivileged"] = serde_json::json!(["save"]);
    let seed = example("seed");
    let spec = example("baseline");
    let report = run_checks(
        &contract(),
        &Surface {
            spec: &spec,
            base_spec: &base,
            doc_seed: &seed,
            author_role: "editor",
        },
    );
    assert_eq!(
        failed(&report),
        ["journey-unprivileged-denied"],
        "{report:#?}"
    );
}

#[test]
fn publish_writes_a_passing_surface() {
    let dir = tempfile::tempdir().unwrap();
    let base = example("baseline");
    let seed = example("seed");
    let spec = example("nav-surface");
    let surface = Surface {
        spec: &spec,
        base_spec: &base,
        doc_seed: &seed,
        author_role: "editor",
    };
    let (path, report) = publish(&contract(), &surface, dir.path(), "checkpoint-1").unwrap();
    assert!(report.pass);
    assert_eq!(
        path,
        dir.path().canonicalize().unwrap().join("checkpoint-1.json")
    );
    assert_eq!(read_json(&path).unwrap(), spec);
}

#[test]
fn every_failing_fixture_blocks_publication_and_writes_nothing() {
    let base = example("baseline");
    let seed = example("seed");
    for name in [
        "unbound-binding",
        "unknown-component",
        "missing-version",
        "undeclared-action",
        "not-an-object",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let spec = failing(name);
        let surface = Surface {
            spec: &spec,
            base_spec: &base,
            doc_seed: &seed,
            author_role: "editor",
        };
        match publish(&contract(), &surface, dir.path(), "checkpoint-1") {
            Err(PublishError::Blocked(report)) => assert!(!report.pass, "{name}"),
            other => panic!("{name}: expected Blocked, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "{name} wrote a file"
        );
    }
}

#[test]
fn publish_refuses_a_name_that_is_not_plain() {
    let dir = tempfile::tempdir().unwrap();
    let base = example("baseline");
    let seed = example("seed");
    let surface = Surface {
        spec: &base,
        base_spec: &base,
        doc_seed: &seed,
        author_role: "editor",
    };
    for name in ["../escape", "a/b", "", "/abs"] {
        assert!(
            matches!(
                publish(&contract(), &surface, dir.path(), name),
                Err(PublishError::BadName(_))
            ),
            "{name:?}"
        );
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// A temporary project with the example's baseline and seed.
fn temp_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = dir.path().join("tests").join("fixtures");
    std::fs::create_dir_all(&fixtures).unwrap();
    for name in ["baseline", "seed"] {
        let from = project_dir()
            .join("tests")
            .join("fixtures")
            .join(format!("{name}.json"));
        std::fs::copy(from, fixtures.join(format!("{name}.json"))).unwrap();
    }
    dir
}

fn run_bin(project: &Path, surface: &Path, role: &str) -> (i32, Value) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_vamp-publish").unwrap().leak())
        .args(["--project".as_ref(), project.as_os_str()])
        .args(["--surface".as_ref(), surface.as_os_str()])
        .args(["--name", "checkpoint-1", "--role", role])
        .output()
        .expect("vamp-publish runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line: Value = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
    (out.status.code().unwrap_or(-1), line)
}

#[test]
fn vamp_publish_binary_publishes_a_passing_surface() {
    let project = temp_project();
    let surface = project_dir()
        .join("tests")
        .join("fixtures")
        .join("nav-surface.json");
    let (code, line) = run_bin(project.path(), &surface, "editor");
    assert_eq!(code, 0, "{line}");
    assert_eq!(line["report"]["pass"], true);
    let written = project
        .path()
        .join("tests")
        .join("fixtures")
        .join("checkpoint-1.json");
    assert_eq!(read_json(&written).unwrap(), read_json(&surface).unwrap());
}

#[test]
fn vamp_publish_binary_blocks_a_failing_surface() {
    let project = temp_project();
    let surface = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("tests")
        .join("fixtures")
        .join("vamp")
        .join("unbound-binding.json");
    let (code, line) = run_bin(project.path(), &surface, "editor");
    assert_eq!(code, 1, "{line}");
    assert_eq!(line["published"], Value::Null);
    assert_eq!(line["report"]["pass"], false);
    let written = project
        .path()
        .join("tests")
        .join("fixtures")
        .join("checkpoint-1.json");
    assert!(!written.exists(), "a blocked surface was written");
}
