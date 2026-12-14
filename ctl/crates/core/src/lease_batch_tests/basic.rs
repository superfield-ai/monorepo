use super::*;
use crate::model::FeatureKind;
use crate::types::{CompletionRule, Feature, Group, GroupChild};

fn make_feature(id: &str) -> Feature {
    Feature {
        archived_at: None,
        id: id.to_string(),
        problem: format!("problem {}", id),
        branch_name: format!("feature/{}", id),
        status: FeatureStatus::Proposed,
        acceptance_criteria: vec!["crit 1".to_string()],
        checklist: Vec::new(),
        test_plan: vec!["test 1".to_string()],
        agent_handoff: "do stuff".to_string(),
        dependencies: Vec::new(),
        kind: FeatureKind::Feature,
        risk: 5,
        expected_touchpoints: Vec::new(),
        test_surfaces: Vec::new(),
        branch_sha: None,
        merge_commit: None,
        pending_merge: None,
        draft: true,
        mergeable: false,
        branch_behind: false,
        adhoc: false,
        bumped_now: false,
        priority_rank: 0,
        barriers: Vec::new(),
        external_dependencies: Vec::new(),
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
        spec_quality: None,
        ci_output: None,
        adopted_ci_evidence: None,
        superseded_merge_commits: Vec::new(),
        force_closes: Vec::new(),
    }
}

fn make_group(id: &str) -> Group {
    Group {
        archived_at: None,
        id: id.to_string(),
        name: format!("Group {}", id),
        goal: "g".to_string(),
        children: Vec::new(),
        depends_on: Vec::new(),
        completion: CompletionRule::AllChildrenDone,
        scout_feature_id: None,
        paths: Vec::new(),
    }
}

/// Two disjoint, cross-group features: the wave claims both
/// and returns them primary-then-speculative, and both actually carry a
/// live claim on the database afterward — the "atomic" half of the
/// contract, checked on the mutation the caller would otherwise have to
/// trust happened.
#[test]
fn claims_the_whole_wave_atomically() {
    let mut db = Database::new();
    let mut primary = make_feature("primary");
    primary.expected_touchpoints = vec!["a.rs".to_string()];
    let mut spec = make_feature("spec");
    spec.expected_touchpoints = vec!["b.rs".to_string()];
    db.features.insert("primary".to_string(), primary);
    db.features.insert("spec".to_string(), spec);
    let mut g1 = make_group("g1");
    g1.children = vec![GroupChild::Feature("primary".to_string())];
    let mut g2 = make_group("g2");
    g2.children = vec![GroupChild::Feature("spec".to_string())];
    db.groups.insert("g1".to_string(), g1);
    db.groups.insert("g2".to_string(), g2);

    let result = db.lease_batch("agent-1", 1_000, 2);

    assert_eq!(result.outcome, LeaseOutcome::Dispatch);
    assert_eq!(result.assignments.len(), 2, "{:?}", result.assignments);
    assert_eq!(result.assignments[0].feature_id, "primary");
    assert_eq!(result.assignments[0].role, AssignmentRole::Primary);
    assert_eq!(result.assignments[1].feature_id, "spec");
    assert_eq!(result.assignments[1].role, AssignmentRole::Speculative);
    for id in ["primary", "spec"] {
        let f = &db.features[id];
        assert_eq!(f.claimed_by.as_deref(), Some("agent-1"));
        assert_eq!(f.claimed_at, Some(1_000));
        assert_eq!(f.status, FeatureStatus::InProgress);
    }
}

/// `capacity: 0` is the read-only shape: nothing is selected, nothing is
/// claimed, and — the point of the test — nothing is recorded toward the
/// spin guard either, even called repeatedly.
#[test]
fn capacity_zero_claims_nothing_and_records_nothing() {
    let mut db = Database::new();
    db.features.insert("solo".to_string(), make_feature("solo"));

    for _ in 0..5 {
        let result = db.lease_batch("agent-1", 1_000, 0);
        assert!(result.assignments.is_empty());
    }

    assert!(
        db.select_history.is_empty(),
        "a capacity-0 run must never feed the spin guard: {:?}",
        db.select_history
    );
    assert!(db.features["solo"].claimed_by.is_none());
}

/// A feature the caller already holds, but that the new wave would never
/// re-offer (it lost every slot to unrelated ready work), still gets its
/// lease renewed — the fix for a caller's own in-flight work expiring out
/// from under it while the wave fills up on other candidates.
/// A merged feature waiting on its checklist has nothing to build: a claim on
/// it by name is neither renewed nor reported.
#[test]
fn skips_a_waiting_feature_the_caller_claimed_by_name() {
    let mut db = Database::new();
    let mut waiting = make_feature("waiting");
    waiting.pending_merge = Some("c28b560c28b560c28b560c28b560c28b560c28b5".to_string());
    waiting.status = FeatureStatus::MergedPendingCriteria;
    waiting.claimed_by = Some("me".to_string());
    waiting.claimed_at = Some(1_000);
    db.features.insert("waiting".to_string(), waiting);

    let result = db.lease_batch("me", 2_000, 2);

    assert!(result.renewed.is_empty(), "{result:?}");
    assert!(result.merge_ready.is_empty(), "{result:?}");
    assert!(result.assignments.is_empty(), "{result:?}");
    assert_eq!(db.features["waiting"].claimed_at, Some(1_000));
}

#[test]
fn renews_an_owned_lease_the_wave_does_not_reoffer() {
    let mut db = Database::new();
    let mut owned = make_feature("owned");
    owned.status = FeatureStatus::Coded;
    owned.claimed_by = Some("agent-1".to_string());
    owned.claimed_at = Some(100);
    // Not merge-ready: CI has not gone green yet.
    owned.branch_sha = Some("sha1".to_string());
    db.features.insert("owned".to_string(), owned);

    // `capacity: 0` isolates the renewal step from wave selection so this
    // test cannot pass by coincidence (the wave reselecting "owned" itself).
    let result = db.lease_batch("agent-1", 5_000, 0);

    assert!(result.assignments.is_empty());
    assert_eq!(result.merge_ready, Vec::new());
    assert_eq!(result.renewed.len(), 1);
    assert_eq!(result.renewed[0].feature_id, "owned");
    assert_eq!(db.features["owned"].claimed_at, Some(5_000));
    assert_eq!(result.outcome, LeaseOutcome::Wait);
}

/// Reconcile turns an owned feature with every gate already green into
/// `merge_ready` rather than `renewed`, without it ever passing through the
/// wave (`capacity: 0` again isolates the reconcile/renew half).
#[test]
fn reports_an_owned_feature_as_merge_ready() {
    let mut db = Database::new();
    let mut owned = make_feature("owned");
    owned.status = FeatureStatus::Qa;
    owned.claimed_by = Some("agent-1".to_string());
    owned.claimed_at = Some(100);
    owned.draft = false;
    owned.mergeable = true;
    owned.branch_sha = Some("sha1".to_string());
    owned.ci_checks_green = true;
    owned.ci_head_sha = Some("sha1".to_string());
    db.features.insert("owned".to_string(), owned);

    let result = db.lease_batch("agent-1", 5_000, 0);

    assert!(result.assignments.is_empty());
    assert!(result.renewed.is_empty());
    assert_eq!(result.merge_ready.len(), 1);
    assert_eq!(result.merge_ready[0].feature_id, "owned");
    assert_eq!(result.outcome, LeaseOutcome::MergeReady);
}

/// A candidate someone else actively holds is never claimed, and shows up
/// as a blocker naming when its lease will let go — the refusal path this
/// operation has to have, since claiming it would defeat the lease the
/// other caller is relying on.
#[test]
fn never_claims_a_feature_another_caller_actively_holds() {
    let mut db = Database::new();
    let mut taken = make_feature("taken");
    taken.claimed_by = Some("agent-2".to_string());
    taken.claimed_at = Some(1_000);
    db.features.insert("taken".to_string(), taken);

    let result = db.lease_batch("agent-1", 1_500, 2);

    assert!(result.assignments.is_empty());
    assert_eq!(db.features["taken"].claimed_by.as_deref(), Some("agent-2"));
    assert_eq!(result.blockers.len(), 1);
    assert_eq!(result.blockers[0].feature_id, "taken");
    assert!(
        result.blockers[0].retry_after_secs.is_some(),
        "a live claim blocking the caller must carry a retry time: {:?}",
        result.blockers[0]
    );
    assert_eq!(result.outcome, LeaseOutcome::Wait);
}

/// Nothing ready, nothing owned, nothing blocking that a clock will fix:
/// `needs-operator`, the outcome that says a human has to look rather than
/// a caller retrying blind.
#[test]
fn empty_plan_needs_an_operator() {
    let mut db = Database::new();
    let result = db.lease_batch("agent-1", 1_000, 2);
    assert!(result.assignments.is_empty());
    assert!(result.merge_ready.is_empty());
    assert!(result.renewed.is_empty());
    assert_eq!(result.retry_after_secs, None);
    assert_eq!(result.outcome, LeaseOutcome::NeedsOperator);
}

/// Real claims still feed the spin guard exactly as before: three lease-batch
/// runs that each actually claim the same never-moving feature trip it, and
/// the fourth run reports it as a `Spinning` blocker with no assignments —
/// distinguishing "recorded because claimed" from "recorded because merely
/// selected", which is the whole of what this feature changes about spin
/// detection.
#[test]
fn a_real_repeated_claim_still_trips_the_spin_guard() {
    let mut db = Database::new();
    let mut stuck = make_feature("stuck");
    stuck.branch_sha = Some("deadbeef".to_string());
    db.features.insert("stuck".to_string(), stuck);

    // The branch never moves between runs — a real `branch_sha` comes from
    // git, and this fixture leaves it fixed at "deadbeef" throughout — which
    // is what "spinning" means.
    for i in 0..3 {
        let result = db.lease_batch("agent-1", 1_000 + i, 1);
        assert_eq!(
            result.assignments.len(),
            1,
            "run {} should still claim the only ready feature",
            i
        );
    }

    let result = db.lease_batch("agent-1", 2_000, 1);
    assert!(
        result.assignments.is_empty(),
        "the spin guard should have taken the candidate out of the wave: {:?}",
        result.assignments
    );
    assert!(result
        .blockers
        .iter()
        .any(|b| b.feature_id == "stuck" && b.retry_after_secs.is_none()),
        "a spinning candidate must be named and must not claim a retry time: {:?}",
        result.blockers
    );
    assert_eq!(result.outcome, LeaseOutcome::NeedsOperator);
}
