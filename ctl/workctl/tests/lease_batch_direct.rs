//! Proves `workctl` can drive `forge_core::Database::lease_batch` as a plain
//! Cargo dependency call — no subprocess, no `forgectl` binary, no plan
//! store on disk — rather than only through `forgectl`'s CLI wrapper around
//! it.
//!
//! `workctl` already depends on `forge-core` directly (`workctl/Cargo.toml`)
//! for reading and writing the plan; `merge_feature` is the one operation it
//! still reaches only by shelling out to the `forgectl` binary (see
//! `workctl/tests/merge_contract.rs`'s own doc comment on why: a merge has to
//! be re-verified by the forge that owns readiness, not asserted by the
//! harness driving it). `lease_batch` was deliberately kept in `forge-core`
//! instead of the `forgectl` binary crate specifically so a caller like
//! `workctl` never has to pay a subprocess's cost to reach it — this is the
//! test that pins that.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_core::{Database, Feature, FeatureKind, FeatureStatus, GateVerdict, LeaseOutcome};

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

#[test]
fn workctl_calls_lease_batch_through_its_own_forge_core_dependency() {
    let mut db = Database::new();
    db.add_feature(make_feature("a"));

    // No `Command::new(..)`, no `CARGO_BIN_EXE_forgectl`, no plan store on
    // disk at all: this is workctl's own `forge-core` dependency edge, used
    // directly, which is the whole of what this test exists to demonstrate.
    let result = db.lease_batch("workctl-agent", 1_000, 2);

    assert_eq!(result.outcome, LeaseOutcome::Dispatch);
    assert_eq!(result.assignments.len(), 1);
    assert_eq!(result.assignments[0].feature_id, "a");
    assert_eq!(
        db.features["a"].claimed_by.as_deref(),
        Some("workctl-agent"),
        "the claim landed on the same Database this test built, not on a subprocess's copy"
    );
}
