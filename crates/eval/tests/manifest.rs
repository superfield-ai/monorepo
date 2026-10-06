mod common;
use forge_eval::{Manifest, ManifestIssue};

fn refused(mutate: impl FnOnce(&mut Manifest)) -> Vec<ManifestIssue> {
    let mut m = common::manifest();
    mutate(&mut m);
    let issues = m.validate();
    assert!(!issues.is_empty(), "the mutated manifest must be refused");
    issues
}

fn text(issues: &[ManifestIssue]) -> String {
    issues
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_valid_matched_manifest_loads() {
    let m = common::manifest();
    assert_eq!(m.arms.len(), 2);
    assert_eq!(m.plan().len(), 2 * 2 * 5);
}

#[test]
fn fewer_than_five_runs_per_arm_is_refused() {
    let issues = refused(|m| m.runs_per_arm = 4);
    assert!(issues.iter().any(|i| matches!(
        i,
        ManifestIssue::TooFewRuns {
            found: 4,
            minimum: 5
        }
    )));
    assert!(text(&issues).contains("at least 5 runs per arm"));
    assert!(
        Manifest::load(&common::FIXTURE.replace("\"runs_per_arm\": 5", "\"runs_per_arm\": 1"))
            .is_err()
    );
}

#[test]
fn a_model_mismatch_is_refused_and_named() {
    let issues = refused(|m| m.arms[1].model = "model-y".into());
    let t = text(&issues);
    assert!(
        t.contains("model mismatch") && t.contains("model-y") && t.contains("baseline"),
        "{t}"
    );
}

#[test]
fn a_budget_mismatch_is_refused_and_named() {
    let issues = refused(|m| m.arms[1].budget.tokens += 1);
    assert!(text(&issues).contains("budget mismatch"));
}

#[test]
fn a_snapshot_mismatch_is_refused_and_named() {
    let issues = refused(|m| m.arms[1].tasks[0].snapshot = "3".repeat(40));
    let t = text(&issues);
    assert!(
        t.contains("snapshot mismatch") && t.contains("task-a"),
        "{t}"
    );
}

#[test]
fn a_hardware_mismatch_is_refused_and_named() {
    let issues = refused(|m| m.arms[1].hardware_label = "box-2".into());
    let t = text(&issues);
    assert!(
        t.contains("hardware mismatch") && t.contains("box-2"),
        "{t}"
    );
}

#[test]
fn a_task_set_mismatch_is_refused_and_named() {
    let issues = refused(|m| {
        m.arms[1].tasks.pop();
    });
    let t = text(&issues);
    assert!(t.contains("task mismatch") && t.contains("task-b"), "{t}");
}

#[test]
fn every_refusal_is_listed_not_just_the_first() {
    let issues = refused(|m| {
        m.runs_per_arm = 2;
        m.arms[1].model = "other".into();
        m.arms[1].hardware_label = "other".into();
    });
    assert!(issues.len() >= 3);
}

#[test]
fn a_short_or_non_hex_snapshot_is_refused() {
    let issues = refused(|m| m.tasks[0].snapshot = "main".into());
    assert!(text(&issues).contains("not a full hex commit id"));
}

#[test]
fn an_unknown_schema_version_and_unknown_fields_are_refused() {
    let issues = refused(|m| m.schema_version = 2);
    assert!(text(&issues).contains("unsupported schema_version"));
    let bad = common::FIXTURE.replace("\"name\"", "\"surprise\": 1, \"name\"");
    assert!(Manifest::parse(&bad).is_err());
}
