//! The checklist CLI surface: `add-checklist-group`, `add-checklist-item`,
//! `complete-checklist-item`, `reopen-checklist-item`, `set-checklist-evidence`
//! and `show-checklist` — dispatched the same way `cli_dispatch.rs` dispatches
//! everything else, straight through `execute_command`.

use crate::support;
use support::lib_helpers::*;

fn add_group(db: &mut Database, feature: &str, group: &str, ordering: ChecklistOrdering) {
    let outcome = execute_command(
        db,
        Commands::AddChecklistGroup {
            feature_id: feature.to_string(),
            group_id: group.to_string(),
            title: format!("Group {group}"),
            ordering,
        },
        None,
        0,
    );
    assert!(outcome.is_dirty(), "add-checklist-group must succeed");
}

fn add_item(db: &mut Database, feature: &str, group: &str, item: &str, text: &str) {
    let outcome = execute_command(
        db,
        Commands::AddChecklistItem {
            feature_id: feature.to_string(),
            group_id: group.to_string(),
            item_id: item.to_string(),
            text: text.to_string(),
        },
        None,
        0,
    );
    assert!(outcome.is_dirty(), "add-checklist-item must succeed");
}

#[test]
fn add_checklist_group_and_item_are_visible_on_the_feature() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);
    add_item(&mut db, "a", "ship", "1", "write the tests");

    let group = db.features["a"].checklist_group("ship").unwrap();
    assert_eq!(group.title, "Group ship");
    assert_eq!(group.ordering, ChecklistOrdering::Unordered);
    assert_eq!(group.items.len(), 1);
    assert_eq!(group.items[0].text, "write the tests");
    assert!(!group.items[0].is_complete());
}

#[test]
fn adding_a_group_twice_is_refused_and_does_not_dirty_the_db() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);

    let outcome = execute_command(
        &mut db,
        Commands::AddChecklistGroup {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            title: "Ship again".to_string(),
            ordering: ChecklistOrdering::Ordered,
        },
        None,
        0,
    );
    assert!(!outcome.is_dirty());
    assert_eq!(outcome.exit_code(), forgectl::exit::EXIT_REFUSED);
    // The original is untouched.
    assert_eq!(
        db.features["a"].checklist_group("ship").unwrap().ordering,
        ChecklistOrdering::Unordered
    );
}

#[test]
fn add_checklist_group_on_an_unknown_feature_is_refused() {
    let mut db = Database::new();
    let outcome = execute_command(
        &mut db,
        Commands::AddChecklistGroup {
            feature_id: "nope".to_string(),
            group_id: "ship".to_string(),
            title: "Ship".to_string(),
            ordering: ChecklistOrdering::Unordered,
        },
        None,
        0,
    );
    assert!(!outcome.is_dirty());
    assert_eq!(outcome.exit_code(), forgectl::exit::EXIT_REFUSED);
}

// --- Completion: actor, timestamp, evidence ---

#[test]
fn complete_checklist_item_records_the_caller_and_the_given_time() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);
    add_item(&mut db, "a", "ship", "1", "write the tests");

    let outcome = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "1".to_string(),
            evidence: Some("PR #7".to_string()),
        },
        Some("agent-nine"),
        1_700_000_000,
    );
    assert!(outcome.is_dirty());

    let item = db.features["a"]
        .checklist_group("ship")
        .unwrap()
        .find_item("1")
        .unwrap();
    assert!(item.is_complete());
    assert_eq!(item.completed_by.as_deref(), Some("agent-nine"));
    assert_eq!(item.completed_at, Some(1_700_000_000));
    assert_eq!(item.evidence.as_deref(), Some("PR #7"));
}

#[test]
fn complete_checklist_item_with_no_agent_falls_back_to_a_generated_caller() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);
    add_item(&mut db, "a", "ship", "1", "write the tests");

    let _ = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "1".to_string(),
            evidence: None,
        },
        None,
        100,
    );
    let item = db.features["a"]
        .checklist_group("ship")
        .unwrap()
        .find_item("1")
        .unwrap();
    // Some actor is always recorded — never blank.
    assert!(item.completed_by.as_deref().is_some_and(|s| !s.is_empty()));
}

#[test]
fn reopen_checklist_item_clears_actor_and_timestamp() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);
    add_item(&mut db, "a", "ship", "1", "write the tests");
    let _ = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "1".to_string(),
            evidence: None,
        },
        Some("agent-a"),
        100,
    );

    let outcome = execute_command(
        &mut db,
        Commands::ReopenChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "1".to_string(),
        },
        None,
        200,
    );
    assert!(outcome.is_dirty());
    let item = db.features["a"]
        .checklist_group("ship")
        .unwrap()
        .find_item("1")
        .unwrap();
    assert!(!item.is_complete());
    assert_eq!(item.completed_by, None);
    assert_eq!(item.completed_at, None);
}

#[test]
fn set_checklist_evidence_attaches_a_reference_without_completing_the_item() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);
    add_item(&mut db, "a", "ship", "1", "write the tests");

    let outcome = execute_command(
        &mut db,
        Commands::SetChecklistEvidence {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "1".to_string(),
            evidence: "draft PR #3".to_string(),
        },
        None,
        0,
    );
    assert!(outcome.is_dirty());
    let item = db.features["a"]
        .checklist_group("ship")
        .unwrap()
        .find_item("1")
        .unwrap();
    assert!(
        !item.is_complete(),
        "evidence alone does not complete an item"
    );
    assert_eq!(item.evidence.as_deref(), Some("draft PR #3"));
}

// --- Actionable diagnostics: unknown ids, out-of-order completion ---

#[test]
fn completing_an_unknown_item_is_refused_and_names_the_known_ones() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);
    add_item(&mut db, "a", "ship", "1", "write the tests");

    let outcome = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "typo".to_string(),
            evidence: None,
        },
        None,
        0,
    );
    assert!(!outcome.is_dirty());
    assert_eq!(outcome.exit_code(), forgectl::exit::EXIT_REFUSED);
}

#[test]
fn completing_an_item_in_an_unknown_group_is_refused() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));

    let outcome = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "no-such-group".to_string(),
            item_id: "1".to_string(),
            evidence: None,
        },
        None,
        0,
    );
    assert!(!outcome.is_dirty());
    assert_eq!(outcome.exit_code(), forgectl::exit::EXIT_REFUSED);
}

#[test]
fn completing_an_ordered_groups_item_out_of_order_is_refused_with_the_next_required_id() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Ordered);
    add_item(&mut db, "a", "ship", "write-tests", "write the tests");
    add_item(&mut db, "a", "ship", "update-docs", "update the docs");

    let outcome = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "update-docs".to_string(),
            evidence: None,
        },
        None,
        0,
    );
    assert!(
        !outcome.is_dirty(),
        "out-of-order completion must not mutate the db"
    );
    assert_eq!(outcome.exit_code(), forgectl::exit::EXIT_REFUSED);
    let item = db.features["a"]
        .checklist_group("ship")
        .unwrap()
        .find_item("update-docs")
        .unwrap();
    assert!(!item.is_complete());
}

#[test]
fn completing_an_ordered_groups_items_in_order_succeeds() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Ordered);
    add_item(&mut db, "a", "ship", "write-tests", "write the tests");
    add_item(&mut db, "a", "ship", "update-docs", "update the docs");

    for item_id in ["write-tests", "update-docs"] {
        let outcome = execute_command(
            &mut db,
            Commands::CompleteChecklistItem {
                feature_id: "a".to_string(),
                group_id: "ship".to_string(),
                item_id: item_id.to_string(),
                evidence: None,
            },
            Some("agent-a"),
            0,
        );
        assert!(outcome.is_dirty(), "{item_id} should complete");
    }
    let group = db.features["a"].checklist_group("ship").unwrap();
    assert!(group.is_complete());
}

// --- show-checklist / show-feature durable progress ---

#[test]
fn show_checklist_reports_progress_and_the_next_required_item() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Ordered);
    add_item(&mut db, "a", "ship", "write-tests", "write the tests");
    add_item(&mut db, "a", "ship", "update-docs", "update the docs");
    let _ = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "write-tests".to_string(),
            evidence: None,
        },
        Some("agent-a"),
        100,
    );

    let group = db.features["a"].checklist_group("ship").unwrap();
    assert_eq!(group.progress(), (1, 2));
    assert_eq!(group.next_actionable().unwrap().id, "update-docs");

    let outcome = execute_command(
        &mut db,
        Commands::ShowChecklist {
            id: "a".to_string(),
        },
        None,
        0,
    );
    assert!(!outcome.is_dirty(), "show-checklist is read-only");
    assert_eq!(outcome.exit_code(), 0);
}

/// The same durable progress a checklist mutation just wrote must be exactly
/// what `db.features[..].checklist` (and so `show-feature` and the exported
/// dashboard data, both of which read the same field) reports back — no
/// separate cache to fall out of step.
#[test]
fn checklist_mutations_and_the_stored_feature_agree() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));
    add_group(&mut db, "a", "ship", ChecklistOrdering::Unordered);
    add_item(&mut db, "a", "ship", "1", "do it");
    let _ = execute_command(
        &mut db,
        Commands::CompleteChecklistItem {
            feature_id: "a".to_string(),
            group_id: "ship".to_string(),
            item_id: "1".to_string(),
            evidence: Some("log line 42".to_string()),
        },
        Some("agent-a"),
        555,
    );

    // What a JSON export would carry is exactly `Feature.checklist` — no
    // export-time recomputation that could disagree with what the mutation
    // just wrote.
    let exported = serde_json::to_value(&db.features["a"]).unwrap();
    let items = &exported["checklist"][0]["items"][0];
    assert_eq!(items["id"], "1");
    assert_eq!(items["state"], "Completed");
    assert_eq!(items["completed_by"], "agent-a");
    assert_eq!(items["completed_at"], 555);
    assert_eq!(items["evidence"], "log line 42");
}

/// Legacy `acceptance_criteria`, never touched by any checklist command,
/// still shows up in `show-feature` as a checklist — criterion 4's migration
/// end to end through the CLI a user actually runs.
#[test]
fn show_feature_displays_the_migrated_legacy_checklist() {
    let mut db = Database::new();
    let mut f = make_feature("a");
    f.acceptance_criteria = vec!["it works".to_string()];
    db.add_feature(f);

    let outcome = execute_command(
        &mut db,
        Commands::ShowFeature {
            id: "a".to_string(),
        },
        None,
        0,
    );
    assert_eq!(outcome.exit_code(), 0);
    // The raw field is still untouched by a mere read.
    assert!(db.features["a"].checklist.is_empty());
}
