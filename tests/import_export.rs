mod support;
use support::lib_helpers::*;

#[test]

fn export_then_import_round_trips_a_feature_and_group() {
    let path = import_test_path("round-trip");

    let mut db = Database::new();

    db.add_feature(make_feature("x"));

    let mut g = make_group("g");

    g.children.push(GroupChild::Feature("x".to_string()));

    db.add_group(g);

    let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &db });

    let raw = serde_json::to_string(&envelope).unwrap();

    let (features, groups, version) = import_database(&path, &raw, false).unwrap();

    assert_eq!((features, groups, version), (1, 1, SCHEMA_VERSION));

    let loaded = Database::load(&path).unwrap();

    assert_eq!(loaded.features.len(), 1);

    assert_eq!(loaded.features["x"].problem, "problem x");

    assert_eq!(loaded.groups.len(), 1);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]

fn import_refuses_an_existing_file_without_force() {
    let path = import_test_path("existing");

    // An existing *store*, since that is what a plan path names now: the

    // refusal is about not overwriting somebody's plan, and a save into a

    // stray regular file is not a thing that can happen any more.

    Database::new().save(&path).unwrap();

    let db = Database::new();

    let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &db });

    let raw = serde_json::to_string(&envelope).unwrap();

    let err = import_database(&path, &raw, false).unwrap_err();

    assert!(err.contains("--force"), "{}", err);

    // --force clears the same refusal.

    assert!(import_database(&path, &raw, true).is_ok());

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]

fn import_tolerates_json_from_a_field_removal_bump() {
    let path = import_test_path("field-removal");

    let raw = r#"{

"schema_version": 999,

"db": {

"features": {

    "x": {

        "id": "x", "problem": "problem x", "branch_name": "feature/x",

        "status": "Proposed", "acceptance_criteria": [], "test_plan": [],

        "agent_handoff": "", "dependencies": [], "parallel_safe": false,

        "parallel_group": null, "kind": "Feature", "risk": 5,

        "expected_touchpoints": [], "test_surfaces": [],

        "branch_sha": null, "draft": true, "mergeable": false, "branch_behind": false,

        "adhoc": false, "bumped_now": false,

        "ci_checks_green": false, "ci_tests_collected": 0, "ci_tests_executed": 0,

        "compliance_verdict": "None", "compliance_head_sha": null,

        "review_verdict": "None", "review_head_sha": null,

        "spec_quality": null, "ci_output": null

    }

},

"groups": {},

"compliance_command": ""

}

}"#;

    let (features, _, version) = import_database(&path, raw, false).unwrap();

    assert_eq!(features, 1);

    assert_eq!(
        version, 999,
        "the reported version should be the export's, not this binary's"
    );

    let loaded = Database::load(&path).unwrap();

    assert_eq!(loaded.features["x"].problem, "problem x");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]

fn import_defaults_fields_missing_from_an_older_export() {
    let path = import_test_path("field-addition");

    let raw = r#"{

"schema_version": 1,

"db": {

"features": {

    "x": {

        "id": "x", "problem": "problem x", "branch_name": "feature/x",

        "status": "Proposed", "acceptance_criteria": [], "test_plan": [],

        "agent_handoff": "", "dependencies": [], "parallel_safe": false,

        "parallel_group": null, "kind": "Feature", "risk": 5,

        "expected_touchpoints": [], "test_surfaces": [],

        "branch_sha": null, "draft": true, "mergeable": false, "branch_behind": false,

        "adhoc": false, "bumped_now": false,

        "ci_checks_green": false, "ci_tests_collected": 0, "ci_tests_executed": 0,

        "review_verdict": "None", "review_head_sha": null,

        "spec_quality": null, "ci_output": null

    }

},

"groups": {}

}

}"#;

    let (features, _, _) = import_database(&path, raw, false).unwrap();

    assert_eq!(features, 1);

    let loaded = Database::load(&path).unwrap();

    assert_eq!(loaded.features["x"].claimed_by, None);

    assert_eq!(loaded.features["x"].claimed_at, None);

    assert_eq!(loaded.features["x"].ci_head_sha, None);

    assert_eq!(loaded.features["x"].ci_run_id, None);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]

fn import_force_replaces_the_plan_rather_than_merging_into_it() {
    let path = import_test_path("force-replaces");

    let mut full = Database::new();

    full.add_feature(make_feature("a"));

    full.add_feature(make_feature("b"));

    let mut archived = make_feature("gone");

    archived.status = FeatureStatus::Merged;

    full.add_feature(archived);

    full.add_group(make_group("g"));

    full.save(&path).unwrap();

    let archived_file = find_one_archived(&path);

    let mut smaller = Database::new();

    smaller.add_feature(make_feature("a"));

    let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &smaller });

    let raw = serde_json::to_string(&envelope).unwrap();

    import_database(&path, &raw, true).unwrap();

    let loaded = Database::load(&path).unwrap();

    let ids: Vec<&String> = loaded.features.keys().collect();

    assert_eq!(ids, vec!["a"], "the import merged instead of replacing");

    assert!(
        loaded.groups.is_empty(),
        "a group the export omits survived"
    );

    assert!(
        !path.join("features/b.yaml").exists(),
        "features/b.yaml survived a replace"
    );

    assert!(
        !archived_file.exists(),
        "{} survived a replace",
        archived_file.display()
    );

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]

fn import_force_replaces_the_node_local_state_too() {
    let path = import_test_path("force-replaces-local");

    let mut full = Database::new();

    full.remediation_attempts.insert("stale".to_string(), 3);

    full.save(&path).unwrap();

    assert_eq!(Database::load(&path).unwrap().remediation_attempts.len(), 1);

    let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &Database::new() });

    let raw = serde_json::to_string(&envelope).unwrap();

    import_database(&path, &raw, true).unwrap();

    assert!(
        Database::load(&path)
            .unwrap()
            .remediation_attempts
            .is_empty(),
        "node-local state the imported export does not contain survived the replace"
    );

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]

fn import_rejects_a_payload_missing_the_db_field() {
    let path = import_test_path("no-db-field");

    let err = import_database(&path, r#"{"schema_version": 1}"#, false).unwrap_err();

    assert!(err.contains("`db` field"), "{}", err);
}

#[test]

fn import_rejects_invalid_json() {
    let path = import_test_path("bad-json");

    let err = import_database(&path, "not json at all", false).unwrap_err();

    assert!(err.contains("not valid JSON"), "{}", err);
}
