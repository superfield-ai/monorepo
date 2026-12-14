use crate::support;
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

/// Criterion 2: checklist item state — completion, an actor, a timestamp and
/// evidence — survives a full export/import round trip through both a JSON
/// envelope and the on-disk YAML store `import_database` writes and
/// `Database::load` reads back.
#[test]
fn export_then_import_round_trips_a_checklist_group() {
    let path = import_test_path("checklist-round-trip");

    let mut db = Database::new();
    let mut f = make_feature("x");
    f.add_checklist_group("ship", "Ship checklist", ChecklistOrdering::Ordered)
        .unwrap();
    f.add_checklist_item("ship", "write-tests", "write the tests")
        .unwrap();
    f.add_checklist_item("ship", "update-docs", "update the docs")
        .unwrap();
    f.complete_checklist_item(
        "ship",
        "write-tests",
        "agent-nine",
        1_700_000_000,
        Some("PR #7".to_string()),
    )
    .unwrap();
    db.add_feature(f);

    let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &db });
    let raw = serde_json::to_string(&envelope).unwrap();
    let (features, _groups, _version) = import_database(&path, &raw, false).unwrap();
    assert_eq!(features, 1);

    let loaded = Database::load(&path).unwrap();
    let group = loaded.features["x"].checklist_group("ship").unwrap();
    assert_eq!(group.ordering, ChecklistOrdering::Ordered);
    assert_eq!(group.items.len(), 2);

    let done = group.find_item("write-tests").unwrap();
    assert!(done.is_complete());
    assert_eq!(done.completed_by.as_deref(), Some("agent-nine"));
    assert_eq!(done.completed_at, Some(1_700_000_000));
    assert_eq!(done.evidence.as_deref(), Some("PR #7"));

    let pending = loaded.features["x"]
        .checklist_group("ship")
        .unwrap()
        .find_item("update-docs")
        .unwrap();
    assert!(!pending.is_complete());
    assert_eq!(pending.completed_by, None);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn export_command_carries_claim_verdicts_and_active_membership() {
    let path = import_test_path("claim-surface");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut held = make_feature("held");
    held.claimed_by = Some("live-agent".to_string());
    held.claimed_at = Some(now - 60);
    let mut expired = make_feature("expired");
    expired.claimed_by = Some("old-agent".to_string());
    expired.claimed_at = Some(now - ClaimState::lease_secs() - 60);
    let mut archived = make_feature("archived");
    archived.status = FeatureStatus::Wontfix;
    archived.claimed_by = Some("done-agent".to_string());
    archived.claimed_at = Some(now - 60);

    let mut db = Database::new();
    db.add_feature(held);
    db.add_feature(expired);
    db.add_feature(archived);
    db.add_feature(make_feature("unclaimed"));
    db.save(&path).unwrap();

    let out = crate::support::forgectl()
        .args(["--db", path.to_str().unwrap(), "export"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let export: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let features = &export["db"]["features"];

    assert_eq!(export["schema_version"], SCHEMA_VERSION);
    assert!(export["taken_at"].as_u64().is_some());
    assert_eq!(export["lease_length"], ClaimState::lease_secs());
    assert_eq!(features["held"]["claim_state"], "held");
    assert_eq!(features["held"]["claim_reclaimable"], false);
    assert!(features["held"]["lease_remaining"].as_u64().is_some());
    assert_eq!(features["expired"]["claim_state"], "expired");
    assert_eq!(features["expired"]["claim_reclaimable"], true);
    assert!(features["expired"]["lease_expired_ago"].as_u64().is_some());
    assert_eq!(features["archived"]["claim_state"], "released");
    assert_eq!(features["archived"]["active"], false);
    assert_eq!(features["unclaimed"]["claim_state"], "unclaimed");
    assert_eq!(features["unclaimed"]["active"], true);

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

        "agent_handoff": "", "dependencies": [],

        "kind": "Feature", "risk": 5,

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

        "agent_handoff": "", "dependencies": [],

        "kind": "Feature", "risk": 5,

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

#[test]
fn dashboard_views_keep_specs_out_of_the_overview_and_read_one_archive_month() {
    let path = import_test_path("dashboard-view");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ancient = 1_700_000_000;
    let mut db = Database::new();
    let mut active = make_feature("open");
    active.problem = "summary\nlong spec body".into();
    active.acceptance_criteria = vec!["full criterion".into()];
    active.test_plan = vec!["full test plan".into()];
    active.claimed_at = Some(now.saturating_sub(60));
    active.claimed_by = Some("tester".into());
    db.add_feature(active);
    for (id, at) in [("old", ancient), ("recent", now.saturating_sub(120))] {
        let mut closed = make_feature(id);
        closed.status = FeatureStatus::Wontfix;
        closed.archived_at = Some(at);
        db.add_feature(closed);
        db.seed_completion_fact(id, at, plan::schema::CompletionSource::Established);
    }
    db.save(&path).unwrap();

    let run = |args: &[&str]| -> serde_json::Value {
        let out = crate::support::forgectl()
            .args(["--db", path.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let overview = run(&["dashboard-view", "overview"]);
    let rows = overview["features"].as_object().unwrap();
    assert!(rows.get("old").is_none());
    assert!(rows.contains_key("recent"));
    assert_eq!(overview["archived_features"], 2);
    let open = &rows["open"];
    assert_eq!(open["problem"], "summary");
    assert_eq!(open["claim_state"], "held");
    assert_eq!(open["specced"], true);
    for key in [
        "acceptance_criteria",
        "test_plan",
        "ci_output",
        "lease_elapsed",
        "lease_remaining",
    ] {
        assert!(open.get(key).is_none(), "unexpected overview field {key}");
    }

    let months = run(&["dashboard-view", "history"]);
    assert!(months["months"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("2023-11")));
    let archive = run(&["dashboard-view", "history", "2023-11"]);
    assert_eq!(archive["features"].as_object().unwrap().len(), 1);
    assert_eq!(archive["features"]["old"]["status"], "Wontfix");

    let detail = run(&["dashboard-view", "feature", "open"]);
    assert_eq!(detail["problem"], "summary\nlong spec body");
    assert_eq!(detail["acceptance_criteria"][0], "full criterion");
    assert_eq!(detail["test_plan"][0], "full test plan");

    let backup = run(&["export"]);
    assert_eq!(backup["db"]["features"].as_object().unwrap().len(), 3);
    assert_eq!(
        backup["db"]["features"]["open"]["test_plan"][0],
        "full test plan"
    );

    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
