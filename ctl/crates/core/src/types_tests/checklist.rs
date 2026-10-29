use super::*;
use crate::model::{FeatureKind, FeatureStatus, GateVerdict};

fn make_feature(id: &str) -> Feature {
    Feature {
        archived_at: None,
        id: id.to_string(),
        problem: format!("problem {}", id),
        branch_name: format!("feature/{}", id),
        status: FeatureStatus::Proposed,
        acceptance_criteria: Vec::new(),
        checklist: Vec::new(),
        test_plan: Vec::new(),
        agent_handoff: String::new(),
        dependencies: Vec::new(),
        parallel_safe: false,
        parallel_group: None,
        kind: FeatureKind::Feature,
        risk: 5,
        expected_touchpoints: Vec::new(),
        test_surfaces: Vec::new(),
        branch_sha: None,
        merge_commit: None,
        draft: true,
        mergeable: false,
        branch_behind: false,
        adhoc: false,
        bumped_now: false,
        priority_rank: 0,
        barriers: Vec::new(),
        claimed_by: None,
        claim_override: None,
        claimed_at: None,
        claim_holder: None,
        ci_checks_green: false,
        ci_interrupted: false,
        ci_infrastructure_class: None,
        ci_tests_collected: 0,
        ci_tests_executed: 0,
            ci_tests_skipped: 0,
        ci_head_sha: None,
        ci_run_id: None,
        ci_run_started_at: None,
        ci_run_pid: None,
        ci_code_sha: None,
        review_verdict: GateVerdict::None,
        review_head_sha: None,
        independent_review: None,
        spec_quality: None,
        ci_output: None,
        adopted_ci_evidence: None,
        superseded_merge_commits: Vec::new(),
    }
}

fn item_ids(group: &ChecklistGroup) -> Vec<&str> {
    group.items.iter().map(|i| i.id.as_str()).collect()
}

// --- Ordered groups: completion order ---

#[test]
fn an_ordered_group_refuses_a_later_item_before_an_earlier_one_is_done() {
    let mut group = ChecklistGroup::new("ship", "Ship checklist", ChecklistOrdering::Ordered);
    group.add_item("write-tests", "write the tests").unwrap();
    group.add_item("update-docs", "update the docs").unwrap();

    let err = group
        .complete_item("update-docs", "agent-a", 100, None)
        .unwrap_err();
    assert_eq!(
        err,
        ChecklistError::OutOfOrder {
            group: "ship".to_string(),
            item: "update-docs".to_string(),
            next_required: "write-tests".to_string(),
        }
    );
    // Nothing changed.
    assert!(!group.find_item("update-docs").unwrap().is_complete());
}

#[test]
fn an_ordered_group_accepts_items_completed_in_list_order() {
    let mut group = ChecklistGroup::new("ship", "Ship checklist", ChecklistOrdering::Ordered);
    group.add_item("write-tests", "write the tests").unwrap();
    group.add_item("update-docs", "update the docs").unwrap();

    group
        .complete_item("write-tests", "agent-a", 100, None)
        .unwrap();
    group
        .complete_item("update-docs", "agent-a", 200, None)
        .unwrap();

    assert!(group.is_complete());
    assert_eq!(group.progress(), (2, 2));
    assert!(group.next_actionable().is_none());
}

#[test]
fn an_ordered_groups_next_actionable_item_is_the_first_pending_one() {
    let mut group = ChecklistGroup::new("ship", "Ship checklist", ChecklistOrdering::Ordered);
    group.add_item("a", "first").unwrap();
    group.add_item("b", "second").unwrap();
    group.add_item("c", "third").unwrap();
    group.complete_item("a", "agent-a", 100, None).unwrap();

    assert_eq!(group.next_actionable().unwrap().id, "b");
}

// --- Unordered groups: independent completion ---

#[test]
fn an_unordered_group_completes_items_in_any_order() {
    let mut group = ChecklistGroup::new("misc", "Misc", ChecklistOrdering::Unordered);
    group.add_item("a", "first").unwrap();
    group.add_item("b", "second").unwrap();

    // Completing the *second* item first must not be refused.
    group.complete_item("b", "agent-a", 100, None).unwrap();
    assert!(group.find_item("b").unwrap().is_complete());
    assert!(!group.find_item("a").unwrap().is_complete());
    assert_eq!(group.progress(), (1, 2));

    group.complete_item("a", "agent-a", 200, None).unwrap();
    assert!(group.is_complete());
}

// --- Group completion is derived, and empty groups are never "done" ---

#[test]
fn a_group_with_no_items_is_never_complete() {
    let group = ChecklistGroup::new("empty", "Empty", ChecklistOrdering::Unordered);
    assert!(!group.is_complete());
    assert_eq!(group.progress(), (0, 0));
}

// --- Completing, reopening: actor, timestamp, evidence ---

#[test]
fn completing_an_item_records_actor_timestamp_and_evidence() {
    let mut group = ChecklistGroup::new("ship", "Ship", ChecklistOrdering::Unordered);
    group.add_item("a", "do the thing").unwrap();

    group
        .complete_item("a", "agent-seven", 1_700_000_000, Some("PR #42".to_string()))
        .unwrap();

    let item = group.find_item("a").unwrap();
    assert_eq!(item.state, ChecklistItemState::Completed);
    assert_eq!(item.completed_by.as_deref(), Some("agent-seven"));
    assert_eq!(item.completed_at, Some(1_700_000_000));
    assert_eq!(item.evidence.as_deref(), Some("PR #42"));
}

#[test]
fn completing_an_already_complete_item_is_refused_not_a_no_op() {
    let mut group = ChecklistGroup::new("ship", "Ship", ChecklistOrdering::Unordered);
    group.add_item("a", "do the thing").unwrap();
    group.complete_item("a", "agent-a", 100, None).unwrap();

    let err = group.complete_item("a", "agent-b", 200, None).unwrap_err();
    assert_eq!(
        err,
        ChecklistError::AlreadyComplete {
            group: "ship".to_string(),
            item: "a".to_string(),
        }
    );
    // The original completion is untouched.
    let item = group.find_item("a").unwrap();
    assert_eq!(item.completed_by.as_deref(), Some("agent-a"));
    assert_eq!(item.completed_at, Some(100));
}

#[test]
fn reopening_clears_actor_and_timestamp_but_keeps_evidence() {
    let mut group = ChecklistGroup::new("ship", "Ship", ChecklistOrdering::Unordered);
    group.add_item("a", "do the thing").unwrap();
    group
        .complete_item("a", "agent-a", 100, Some("see log".to_string()))
        .unwrap();

    group.reopen_item("a").unwrap();

    let item = group.find_item("a").unwrap();
    assert_eq!(item.state, ChecklistItemState::Pending);
    assert_eq!(item.completed_by, None);
    assert_eq!(item.completed_at, None);
    // Evidence is a reference to what was looked at, not a claim that lives
    // or dies with completion — reopening does not erase it.
    assert_eq!(item.evidence.as_deref(), Some("see log"));
}

#[test]
fn reopening_a_pending_item_is_refused() {
    let mut group = ChecklistGroup::new("ship", "Ship", ChecklistOrdering::Unordered);
    group.add_item("a", "do the thing").unwrap();

    let err = group.reopen_item("a").unwrap_err();
    assert_eq!(
        err,
        ChecklistError::AlreadyPending {
            group: "ship".to_string(),
            item: "a".to_string(),
        }
    );
}

#[test]
fn reopening_an_ordered_groups_item_cascades_forward() {
    let mut group = ChecklistGroup::new("ship", "Ship", ChecklistOrdering::Ordered);
    group.add_item("a", "first").unwrap();
    group.add_item("b", "second").unwrap();
    group.add_item("c", "third").unwrap();
    group.complete_item("a", "agent-a", 100, None).unwrap();
    group.complete_item("b", "agent-a", 200, None).unwrap();
    group.complete_item("c", "agent-a", 300, None).unwrap();
    assert!(group.is_complete());

    // Reopening the *first* item must also reopen everything after it: "b"
    // and "c" could only have been completed because "a" was.
    group.reopen_item("a").unwrap();

    assert!(!group.find_item("a").unwrap().is_complete());
    assert!(!group.find_item("b").unwrap().is_complete());
    assert!(!group.find_item("c").unwrap().is_complete());
    assert_eq!(group.next_actionable().unwrap().id, "a");
}

#[test]
fn reopening_an_unordered_groups_item_does_not_touch_the_others() {
    let mut group = ChecklistGroup::new("misc", "Misc", ChecklistOrdering::Unordered);
    group.add_item("a", "first").unwrap();
    group.add_item("b", "second").unwrap();
    group.complete_item("a", "agent-a", 100, None).unwrap();
    group.complete_item("b", "agent-a", 200, None).unwrap();

    group.reopen_item("a").unwrap();

    assert!(!group.find_item("a").unwrap().is_complete());
    assert!(group.find_item("b").unwrap().is_complete(), "b was not reopened");
}

// --- Unknown ids ---

#[test]
fn completing_an_unknown_item_names_the_known_ones() {
    let mut group = ChecklistGroup::new("ship", "Ship", ChecklistOrdering::Unordered);
    group.add_item("a", "first").unwrap();

    let err = group
        .complete_item("nope", "agent-a", 100, None)
        .unwrap_err();
    assert_eq!(
        err,
        ChecklistError::ItemNotFound {
            group: "ship".to_string(),
            item: "nope".to_string(),
            known: vec!["a".to_string()],
        }
    );
    assert!(err.to_string().contains("nope"));
    assert!(err.to_string().contains('a'));
}

#[test]
fn adding_a_duplicate_group_id_is_refused() {
    let mut feature = make_feature("f");
    feature
        .add_checklist_group("ship", "Ship", ChecklistOrdering::Unordered)
        .unwrap();
    let err = feature
        .add_checklist_group("ship", "Ship again", ChecklistOrdering::Ordered)
        .unwrap_err();
    assert_eq!(
        err,
        ChecklistError::DuplicateGroup {
            group: "ship".to_string()
        }
    );
}

#[test]
fn adding_a_duplicate_item_id_is_refused() {
    let mut group = ChecklistGroup::new("ship", "Ship", ChecklistOrdering::Unordered);
    group.add_item("a", "first").unwrap();
    let err = group.add_item("a", "again").unwrap_err();
    assert_eq!(
        err,
        ChecklistError::DuplicateItem {
            group: "ship".to_string(),
            item: "a".to_string(),
        }
    );
}

#[test]
fn a_feature_level_group_lookup_names_the_known_groups() {
    let mut feature = make_feature("f");
    feature
        .add_checklist_group("ship", "Ship", ChecklistOrdering::Unordered)
        .unwrap();

    let err = feature
        .complete_checklist_item("no-such-group", "a", "agent-a", 100, None)
        .unwrap_err();
    assert_eq!(
        err,
        ChecklistError::GroupNotFound {
            group: "no-such-group".to_string(),
            known: vec!["ship".to_string()],
        }
    );
}

// --- Legacy migration ---

#[test]
fn a_feature_with_no_checklist_reads_its_prose_criteria_as_a_default_group() {
    let mut feature = make_feature("f");
    feature.acceptance_criteria = vec![
        "first criterion".to_string(),
        "second criterion, verbatim".to_string(),
    ];
    feature.checklist = Vec::new();

    let effective = feature.effective_checklist();
    assert_eq!(effective.len(), 1);
    let group = &effective[0];
    assert_eq!(group.id, LEGACY_CHECKLIST_GROUP_ID);
    assert_eq!(group.ordering, ChecklistOrdering::Unordered);
    assert_eq!(
        group.items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(),
        vec!["first criterion", "second criterion, verbatim"],
    );
    // Nothing is fabricated as complete.
    assert!(group.items.iter().all(|i| !i.is_complete()));

    // The raw field is untouched — effective_checklist is a read-only view.
    assert!(feature.checklist.is_empty());
}

#[test]
fn a_feature_with_a_real_checklist_is_not_migrated() {
    let mut feature = make_feature("f");
    feature.acceptance_criteria = vec!["ignored".to_string()];
    feature
        .add_checklist_group("real", "Real checklist", ChecklistOrdering::Unordered)
        .unwrap();

    let effective = feature.effective_checklist();
    assert_eq!(effective.len(), 1);
    assert_eq!(effective[0].id, "real");
}

#[test]
fn completing_a_legacy_item_materializes_the_group_into_storage() {
    let mut feature = make_feature("f");
    feature.acceptance_criteria = vec!["only criterion".to_string()];
    assert!(feature.checklist.is_empty());

    feature
        .complete_checklist_item(
            LEGACY_CHECKLIST_GROUP_ID,
            "legacy-1",
            "agent-a",
            100,
            Some("done".to_string()),
        )
        .unwrap();

    // Now materialized: a real group with the completion recorded.
    assert_eq!(feature.checklist.len(), 1);
    let group = &feature.checklist[0];
    assert_eq!(group.id, LEGACY_CHECKLIST_GROUP_ID);
    assert_eq!(item_ids(group), vec!["legacy-1"]);
    let item = group.find_item("legacy-1").unwrap();
    assert!(item.is_complete());
    assert_eq!(item.completed_by.as_deref(), Some("agent-a"));
    assert_eq!(item.evidence.as_deref(), Some("done"));

    // And it agrees with the effective view.
    assert_eq!(feature.effective_checklist(), feature.checklist);
}

#[test]
fn a_wrong_group_id_never_materializes_the_legacy_group() {
    let mut feature = make_feature("f");
    feature.acceptance_criteria = vec!["only criterion".to_string()];

    let err = feature
        .complete_checklist_item("typo-group", "legacy-1", "agent-a", 100, None)
        .unwrap_err();
    assert!(matches!(err, ChecklistError::GroupNotFound { .. }));
    // A refusal for an unrelated group must not have side effects — a
    // shell session that goes on to save after this refusal must not
    // silently pick up a materialized legacy group nobody asked for.
    assert!(feature.checklist.is_empty());
}

// --- set_acceptance_criteria: the explicit rewrite keeps the legacy group in step ---

fn feature_with_materialized_legacy(criteria: &[&str]) -> Feature {
    let mut f = make_feature("a");
    f.acceptance_criteria = criteria.iter().map(|c| c.to_string()).collect();
    f.checklist = vec![legacy_checklist_group(&f.acceptance_criteria)];
    f
}

#[test]
fn set_acceptance_criteria_rebuilds_an_all_pending_legacy_group() {
    let mut f = feature_with_materialized_legacy(&["one", "two"]);
    f.set_acceptance_criteria(vec!["x".into(), "y".into(), "z".into()])
        .unwrap();

    assert_eq!(f.acceptance_criteria, vec!["x", "y", "z"]);
    assert_eq!(f.checklist.len(), 1);
    let legacy = f.checklist_group(LEGACY_CHECKLIST_GROUP_ID).unwrap();
    let texts: Vec<&str> = legacy.items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(texts, vec!["x", "y", "z"]);
    let ids: Vec<&str> = legacy.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, vec!["legacy-1", "legacy-2", "legacy-3"]);
    assert!(legacy.items.iter().all(|i| !i.is_complete()));
    // Stored and effective views agree.
    assert_eq!(f.effective_checklist(), f.checklist);
}

#[test]
fn set_acceptance_criteria_refuses_when_a_legacy_item_is_complete_and_changes_nothing() {
    let mut f = feature_with_materialized_legacy(&["one", "two"]);
    f.complete_checklist_item(LEGACY_CHECKLIST_GROUP_ID, "legacy-2", "me", 7, None)
        .unwrap();
    let before = f.clone();

    let err = f
        .set_acceptance_criteria(vec!["x".into()])
        .unwrap_err();
    match &err {
        ChecklistError::LegacyItemsComplete { feature, items } => {
            assert_eq!(feature, "a");
            assert_eq!(items, &vec!["legacy-2".to_string()]);
        }
        other => panic!("expected LegacyItemsComplete, got {other:?}"),
    }
    let msg = err.to_string();
    assert!(msg.contains("legacy-2"), "{msg}");
    assert!(
        msg.contains("reopen-checklist-item a legacy-acceptance-criteria"),
        "{msg}"
    );
    assert_eq!(f.acceptance_criteria, before.acceptance_criteria);
    assert_eq!(f.checklist, before.checklist);
}

#[test]
fn set_acceptance_criteria_leaves_a_non_legacy_checklist_alone() {
    let mut f = make_feature("a");
    f.acceptance_criteria = vec!["one".into()];
    f.add_checklist_group("ship", "Ship", ChecklistOrdering::Ordered)
        .unwrap();
    f.add_checklist_item("ship", "1", "write it").unwrap();
    f.complete_checklist_item("ship", "1", "me", 1, None).unwrap();
    let checklist_before = f.checklist.clone();

    f.set_acceptance_criteria(vec!["x".into(), "y".into()]).unwrap();

    assert_eq!(f.acceptance_criteria, vec!["x", "y"]);
    assert_eq!(f.checklist, checklist_before);
}

#[test]
fn set_acceptance_criteria_synthesizes_the_legacy_group_when_there_is_no_checklist() {
    let mut f = make_feature("a");
    f.set_acceptance_criteria(vec!["x".into()]).unwrap();
    assert_eq!(f.checklist.len(), 1);
    assert_eq!(f.checklist[0].id, LEGACY_CHECKLIST_GROUP_ID);
    assert_eq!(f.checklist[0].items[0].text, "x");
}

// --- `workctl-restart-reclaims-dead-instance-claims` ---

#[test]
fn claim_holder_round_trips_and_an_old_claim_still_parses() {
    let mut f = make_feature("held");
    f.claimed_by = Some("agent".to_string());
    f.claimed_at = Some(10);
    f.claim_holder = Some(ClaimHolder {
        pid: 4242,
        started: Some("Sat Oct 24 10:00:00 2026".to_string()),
        host: "node-a".to_string(),
    });
    let json = serde_json::to_string(&f).unwrap();
    let back: Feature = serde_json::from_str(&json).unwrap();
    assert_eq!(back.claim_holder, f.claim_holder);

    // A plan written before the field existed has no `claim_holder` key.
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value.as_object_mut().unwrap().remove("claim_holder");
    let old: Feature = serde_json::from_value(value).unwrap();
    assert_eq!(old.claimed_by.as_deref(), Some("agent"));
    assert_eq!(old.claim_holder, None, "no identity: the holder cannot be verified");
}

#[test]
fn releasing_a_claim_drops_its_holder() {
    let mut f = make_feature("held");
    f.claimed_by = Some("agent".to_string());
    f.claim_holder = Some(ClaimHolder { pid: 1, started: None, host: "h".to_string() });
    assert!(crate::dag::release_claim(&mut f));
    assert_eq!(f.claim_holder, None);
}
