//! `set-criteria` keeps the materialized `legacy-acceptance-criteria`
//! checklist group in step with the criteria it is a copy of: rebuilt when
//! every legacy item is pending, refused when one is complete, and never a
//! concern for a feature with a checklist group of its own.

use crate::support;
use forge_core::LEGACY_CHECKLIST_GROUP_ID;
use support::lib_helpers::*;

fn add_feature(db: &mut Database, id: &str, criteria: &[&str]) {
    let outcome = execute_command(
        db,
        Commands::AddFeature {
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: format!("feature/{id}"),
            status: FeatureStatus::Proposed,
            acceptance_criteria: criteria.iter().map(|c| c.to_string()).collect(),
            test_plan: vec!["t".to_string()],
            agent_handoff: String::new(),
            kind: FeatureKind::Feature,
            risk: 5,
            touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            removed_safety_flag: None,
        },
        None,
        0,
    );
    assert!(outcome.is_dirty(), "add-feature must succeed");
}

fn set_criteria(db: &mut Database, id: &str, criteria: &[&str]) -> CommandOutcome {
    execute_command(
        db,
        Commands::SetCriteria {
            id: id.to_string(),
            criteria: criteria.iter().map(|c| c.to_string()).collect(),
        },
        None,
        0,
    )
}

fn legacy_texts(f: &Feature) -> Vec<String> {
    f.checklist_group(LEGACY_CHECKLIST_GROUP_ID)
        .expect("legacy group present")
        .items
        .iter()
        .map(|i| i.text.clone())
        .collect()
}

#[test]
fn set_criteria_rebuilds_the_legacy_checklist_from_the_new_criteria() {
    let mut db = Database::new();
    add_feature(&mut db, "a", &["one", "two"]);
    // add-feature materializes the legacy group at creation.
    assert_eq!(legacy_texts(&db.features["a"]), vec!["one", "two"]);

    let outcome = set_criteria(&mut db, "a", &["x", "y", "z"]);
    assert!(outcome.is_dirty());
    assert_eq!(outcome.exit_code(), 0);

    let f = &db.features["a"];
    assert_eq!(f.acceptance_criteria, vec!["x", "y", "z"]);
    assert_eq!(f.checklist.len(), 1);
    assert_eq!(legacy_texts(f), vec!["x", "y", "z"]);
    let legacy = f.checklist_group(LEGACY_CHECKLIST_GROUP_ID).unwrap();
    assert!(legacy.items.iter().all(|i| !i.is_complete()));
    // What show-feature renders is what is stored: no disagreement possible.
    assert_eq!(f.effective_checklist(), f.checklist);
}

#[test]
fn set_criteria_refuses_when_a_legacy_item_is_complete_and_changes_neither_field() {
    let mut db = Database::new();
    add_feature(&mut db, "a", &["one", "two"]);
    let done = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: LEGACY_CHECKLIST_GROUP_ID.to_string(),
            item_id: "legacy-1".to_string(),
            evidence: None,
        },
        Some("me"),
        42,
    );
    assert!(done.is_dirty());
    let before = db.features["a"].clone();

    let outcome = set_criteria(&mut db, "a", &["x"]);
    assert!(!outcome.is_dirty());
    assert_eq!(outcome.exit_code(), EXIT_REFUSED);

    let f = &db.features["a"];
    assert_eq!(f.acceptance_criteria, before.acceptance_criteria);
    assert_eq!(f.checklist, before.checklist);
    assert!(f
        .checklist_group(LEGACY_CHECKLIST_GROUP_ID)
        .unwrap()
        .find_item("legacy-1")
        .unwrap()
        .is_complete());
}

#[test]
fn set_criteria_leaves_a_features_own_checklist_group_unchanged() {
    let mut db = Database::new();
    let mut f = make_feature("a");
    f.acceptance_criteria = vec!["one".to_string()];
    f.add_checklist_group("ship", "Ship", ChecklistOrdering::Unordered)
        .unwrap();
    f.add_checklist_item("ship", "1", "write the tests")
        .unwrap();
    db.add_feature(f);
    let checklist_before = db.features["a"].checklist.clone();

    let outcome = set_criteria(&mut db, "a", &["x", "y"]);
    assert!(outcome.is_dirty());

    let f = &db.features["a"];
    assert_eq!(f.acceptance_criteria, vec!["x", "y"]);
    assert_eq!(f.checklist, checklist_before);
    assert!(f.checklist_group(LEGACY_CHECKLIST_GROUP_ID).is_none());
}
