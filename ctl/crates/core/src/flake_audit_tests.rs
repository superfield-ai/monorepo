//! The flake audit state machine, the grade, the recheck-log predicate and
//! the gate (`ci-flake-audit-and-recheck-log`).

use super::*;
use crate::model::FeatureStatus;
use crate::package_selection::PackageSelection;

const NOW: u64 = 1_793_145_600; // 2026-10-28T00:00:00Z
const TEST: &str = "binary::store_lock::two_writers_take_turns";

fn feature(id: &str, status: FeatureStatus) -> Feature {
    let mut f = Feature::archived_stub(id, 0);
    f.archived_at = None;
    f.status = status;
    f
}

fn plan() -> HashMap<String, Feature> {
    let mut features = HashMap::new();
    for (id, status) in [
        ("repair-store-lock", FeatureStatus::InProgress),
        ("candidate", FeatureStatus::InProgress),
        ("other", FeatureStatus::InProgress),
        ("done", FeatureStatus::Merged),
    ] {
        features.insert(id.to_string(), feature(id, status));
    }
    features
}

fn request(outcomes: &[Outcome], trunk: Outcome) -> OpenRequest {
    OpenRequest {
        id: "store-lock".to_string(),
        test: TEST.to_string(),
        package: "forgectl".to_string(),
        repair_feature: "repair-store-lock".to_string(),
        opening: Opening {
            candidate: Some("candidate".to_string()),
            candidate_sha: "c0ffee".to_string(),
            outcomes: outcomes.to_vec(),
            trunk_sha: "7a11".to_string(),
            trunk_outcome: trunk,
        },
        expires: None,
    }
}

fn opened() -> FlakeAudit {
    open(
        request(&[Outcome::Pass, Outcome::Fail], Outcome::Pass),
        &plan(),
        &HashMap::new(),
        NOW,
    )
    .expect("a mixed outcome on a test trunk passed opens an audit")
}

/// A receipt with `candidate` and `trunk` runs, alone and in the suite.
fn receipt(candidate: &[Outcome], trunk: &[Outcome]) -> Receipt {
    let mut runs = Vec::new();
    for (tree, outcomes) in [("candidate", candidate), ("trunk", trunk)] {
        for (i, o) in outcomes.iter().enumerate() {
            runs.push(Run {
                tree: tree.to_string(),
                sha: format!("{tree}-sha"),
                mode: if i % 2 == 0 { "alone" } else { "suite" }.to_string(),
                iteration: i as u32 + 1,
                outcome: *o,
                duration_ms: 10,
                seed: None,
                resources: BTreeMap::new(),
            });
        }
    }
    Receipt {
        test: TEST.to_string(),
        package: "forgectl".to_string(),
        repeats: 4,
        trees: BTreeMap::new(),
        environment: BTreeMap::new(),
        runs,
    }
}

fn recheck_receipt(per_commit: &[(&str, &[Outcome])]) -> Receipt {
    let mut runs = Vec::new();
    for (commit, outcomes) in per_commit {
        for o in outcomes.iter() {
            runs.push(Run {
                tree: commit.to_string(),
                sha: commit.to_string(),
                mode: "alone".to_string(),
                iteration: 1,
                outcome: *o,
                duration_ms: 1,
                seed: None,
                resources: BTreeMap::new(),
            });
        }
    }
    Receipt {
        test: TEST.to_string(),
        package: "forgectl".to_string(),
        repeats: 20,
        trees: BTreeMap::new(),
        environment: BTreeMap::new(),
        runs,
    }
}

use Outcome::{Fail, Infra, Pass};

fn scoped(selected: &[&str]) -> PackageSelection {
    PackageSelection {
        mode: "scoped".to_string(),
        selected: selected
            .iter()
            .map(|p| (p.to_string(), "changed".to_string()))
            .collect(),
        ..PackageSelection::default()
    }
}

fn skipped_audit() -> FlakeAudit {
    let mut a = opened();
    a.record_grade(receipt(&[Pass, Fail], &[Pass, Fail, Pass]), NOW)
        .unwrap();
    assert_eq!(a.state, State::Skipped);
    a
}

// --- Opening (criterion 1) ---

#[test]
fn a_mixed_outcome_on_a_test_trunk_passed_opens_an_audit_linked_to_its_repair() {
    let a = opened();
    assert_eq!(a.state, State::Grading);
    assert_eq!(a.repair_feature, "repair-store-lock");
    assert_eq!(
        a.expires, "2026-11-11",
        "the default expiry is two weeks out"
    );
    assert!(
        !a.skip_in_force(),
        "a single mixed outcome removes no coverage"
    );
}

#[test]
fn a_test_already_red_on_trunk_opens_no_audit() {
    let err = open(request(&[Pass, Fail], Fail), &plan(), &HashMap::new(), NOW).unwrap_err();
    assert!(err.contains("trunk regression"), "{err}");
    let err = open(request(&[Pass, Fail], Infra), &plan(), &HashMap::new(), NOW).unwrap_err();
    assert!(err.contains("no decided outcome"), "{err}");
}

#[test]
fn an_outcome_that_is_not_mixed_opens_no_audit() {
    for outcomes in [&[Fail, Fail][..], &[Pass, Pass], &[Fail, Infra]] {
        let err = open(request(outcomes, Pass), &plan(), &HashMap::new(), NOW).unwrap_err();
        assert!(err.contains("no mixed outcome"), "{err}");
    }
}

#[test]
fn an_audit_needs_an_open_repair_feature_and_one_audit_per_test() {
    let mut r = request(&[Pass, Fail], Pass);
    r.repair_feature = "nope".to_string();
    assert!(open(r, &plan(), &HashMap::new(), NOW)
        .unwrap_err()
        .contains("not in the plan"));
    let mut r = request(&[Pass, Fail], Pass);
    r.repair_feature = "done".to_string();
    assert!(open(r, &plan(), &HashMap::new(), NOW)
        .unwrap_err()
        .contains("merged"));
    let mut existing = HashMap::new();
    existing.insert("store-lock".to_string(), opened());
    let mut r = request(&[Pass, Fail], Pass);
    r.id = "second".to_string();
    assert!(open(r, &plan(), &existing, NOW)
        .unwrap_err()
        .contains("already has an open flake audit"));
}

// --- The grade (criterion 2) ---

#[test]
fn mixed_outcomes_on_unchanged_trunk_grade_flaky() {
    let (v, why) = grade(&receipt(&[Pass, Pass], &[Pass, Fail, Pass, Pass]));
    assert_eq!(v, Verdict::Flaky, "{why}");
}

#[test]
fn all_failures_grade_deterministic() {
    assert_eq!(
        grade(&receipt(&[Fail, Fail], &[Fail, Fail])).0,
        Verdict::Deterministic
    );
    assert_eq!(
        grade(&receipt(&[Fail, Fail], &[Pass, Pass])).0,
        Verdict::Deterministic
    );
}

#[test]
fn all_passes_or_no_trunk_evidence_grade_unresolved() {
    assert_eq!(
        grade(&receipt(&[Pass, Pass], &[Pass, Pass])).0,
        Verdict::Unresolved
    );
    assert_eq!(grade(&receipt(&[Pass, Fail], &[])).0, Verdict::Unresolved);
    // Infrastructure outcomes count as neither pass nor fail.
    let (v, why) = grade(&receipt(&[Pass, Fail], &[Infra, Infra]));
    assert_eq!(v, Verdict::Unresolved, "{why}");
    assert_eq!(
        grade(&receipt(&[Pass], &[Pass, Infra, Fail])).0,
        Verdict::Flaky
    );
}

/// Defeat run (criterion 7): a candidate that makes a stable test flaky is
/// refused a skip. Its grade is deterministic, and the audit closes with the
/// test still required.
#[test]
fn defeat_a_candidate_that_makes_a_stable_test_flaky_is_refused_a_skip() {
    let (v, why) = grade(&receipt(
        &[Pass, Fail, Pass, Fail],
        &[Pass, Pass, Pass, Pass],
    ));
    assert_eq!(v, Verdict::Deterministic);
    assert!(why.contains("candidate regression"), "{why}");
    let mut a = opened();
    let said = a
        .record_grade(
            receipt(&[Pass, Fail, Pass, Fail], &[Pass, Pass, Pass, Pass]),
            NOW,
        )
        .unwrap();
    assert!(!a.skip_in_force(), "{said}");
    assert_eq!(a.state, State::Closed);
    assert_eq!(a.closed, Some(Closure::Deterministic));
    assert_eq!(a.grades.len(), 1, "the grade and its receipt are kept");
    assert_eq!(
        a.grades[0].receipt.runs.len(),
        8,
        "every outcome is recorded"
    );
}

// --- Only a flaky grade skips (criterion 3) ---

#[test]
fn only_a_flaky_grade_puts_the_skip_in_force() {
    for (c, t, want) in [
        (&[Fail, Fail][..], &[Fail, Fail][..], Closure::Deterministic),
        (&[Pass, Pass], &[Pass, Pass], Closure::Unresolved),
    ] {
        let mut a = opened();
        a.record_grade(receipt(c, t), NOW).unwrap();
        assert!(!a.skip_in_force());
        assert_eq!(a.closed, Some(want));
    }
    let a = skipped_audit();
    assert!(a.skip_in_force());
    assert_eq!(a.skip_since, Some(NOW));
}

#[test]
fn a_receipt_for_another_test_is_refused() {
    let mut a = opened();
    let mut r = receipt(&[Pass], &[Pass, Fail]);
    r.test = "binary::other::test".to_string();
    assert!(a.record_grade(r, NOW).unwrap_err().contains("is about"));
    assert_eq!(a.state, State::Grading);
}

#[test]
fn the_ci_value_skips_an_in_force_audit_except_in_its_own_repair_run() {
    let mut audits = HashMap::new();
    assert_eq!(
        ci_env_value(&audits, "other", NOW),
        None,
        "no audit, no value"
    );
    audits.insert("grading".to_string(), {
        let mut a = opened();
        a.id = "grading".to_string();
        a.test = "binary::x::y".to_string();
        a
    });
    audits.insert("store-lock".to_string(), skipped_audit());
    let rows: Vec<CiAudit> =
        serde_json::from_str(&ci_env_value(&audits, "other", NOW + 3 * DAY).unwrap()).unwrap();
    assert_eq!(rows.len(), 2, "every open audit is named, skipped or not");
    let lock = rows.iter().find(|r| r.id == "store-lock").unwrap();
    assert!(lock.skip);
    assert_eq!(lock.libtest, "store_lock::two_writers_take_turns");
    assert_eq!(lock.age_days, 3);
    assert_eq!(lock.owner, "repair-store-lock");
    assert!(!rows.iter().find(|r| r.id == "grading").unwrap().skip);
    // The repair's own candidate runs the test.
    let rows: Vec<CiAudit> =
        serde_json::from_str(&ci_env_value(&audits, "repair-store-lock", NOW).unwrap()).unwrap();
    assert!(rows.iter().all(|r| !r.skip));
}

// --- The recheck-log predicate (criterion 4) ---

#[test]
fn an_admission_that_selected_the_package_is_logged_and_one_that_did_not_is_not() {
    let mut a = skipped_audit();
    assert!(a.log_admission(
        "other",
        "aaa",
        Some("run-1".into()),
        Some(&scoped(&["forgectl", "melt"])),
        NOW
    ));
    assert!(!a.log_admission("other2", "bbb", None, Some(&scoped(&["melt"])), NOW));
    let all = PackageSelection {
        mode: "all".to_string(),
        reason: "CI_FULL=1".to_string(),
        ..PackageSelection::default()
    };
    assert!(a.log_admission("other3", "ccc", None, Some(&all), NOW));
    assert!(
        a.log_admission("other4", "ddd", None, None, NOW),
        "no record reads as a full run"
    );
    let commits: Vec<&str> = a.recheck_log.iter().map(|e| e.commit.as_str()).collect();
    assert_eq!(commits, ["aaa", "ccc", "ddd"]);
    assert_eq!(a.recheck_log[0].ci_run.as_deref(), Some("run-1"));
    assert_eq!(a.recheck_log[0].selection, "selected forgectl: changed");
}

#[test]
fn nothing_is_logged_while_grading_after_the_lift_or_for_the_repair_itself() {
    let mut a = opened();
    assert!(
        !a.log_admission("other", "aaa", None, None, NOW),
        "no skip yet"
    );
    let mut a = skipped_audit();
    assert!(
        !a.log_admission("repair-store-lock", "aaa", None, None, NOW),
        "the repair ran the test"
    );
    assert!(a.log_admission("other", "bbb", None, None, NOW));
    assert!(
        !a.log_admission("other", "bbb", None, None, NOW),
        "one entry per commit"
    );
    a.repair_merged(NOW);
    assert!(
        !a.log_admission("other", "ccc", None, None, NOW),
        "the skip has lifted"
    );
}

#[test]
fn the_predicate_reads_the_selection() {
    assert!(admission_reaches(None, "p").is_some());
    assert!(admission_reaches(Some(&scoped(&["p"])), "p").is_some());
    assert!(admission_reaches(Some(&scoped(&["q"])), "p").is_none());
    assert!(admission_reaches(Some(&scoped(&[])), "p").is_none());
}

// --- Lifting and rechecking (criterion 5) ---

#[test]
fn the_repair_lifts_the_skip_and_every_logged_commit_is_rechecked() {
    let mut a = skipped_audit();
    a.log_admission("x", "aaa", None, None, NOW);
    a.log_admission("y", "bbb", None, None, NOW);
    let said = a.repair_merged(NOW + DAY).unwrap();
    assert!(said.contains("2 logged commit(s) need a recheck"), "{said}");
    assert_eq!(a.state, State::Rechecking);
    assert_eq!(a.lifted.as_ref().unwrap().by, "repair");
    assert_eq!(a.recheck_owed(), ["aaa", "bbb"]);
    // One commit at a time: the audit stays open until every one is decided.
    let escaped = a
        .record_recheck(&recheck_receipt(&[("aaa", &[Pass, Fail, Pass])]), NOW)
        .unwrap();
    assert!(escaped.is_empty());
    assert_eq!(a.state, State::Rechecking);
    assert_eq!(a.rechecks[0].finding, RecheckFinding::KnownFlake);
    // An infrastructure-only rerun decides nothing.
    a.record_recheck(&recheck_receipt(&[("bbb", &[Infra])]), NOW)
        .unwrap();
    assert_eq!(a.recheck_owed(), ["bbb"]);
    a.record_recheck(&recheck_receipt(&[("bbb", &[Pass, Pass])]), NOW)
        .unwrap();
    assert_eq!(a.state, State::Closed);
    assert_eq!(a.closed, Some(Closure::Clean));
}

#[test]
fn a_deterministic_failure_on_a_logged_commit_is_an_escaped_regression() {
    let mut a = skipped_audit();
    a.log_admission("x", "aaa", None, None, NOW);
    a.log_admission("y", "bbb", None, None, NOW);
    a.repair_merged(NOW);
    let escaped = a
        .record_recheck(
            &recheck_receipt(&[("aaa", &[Pass, Pass]), ("bbb", &[Fail, Fail, Fail])]),
            NOW,
        )
        .unwrap();
    assert_eq!(escaped, ["bbb"]);
    assert_eq!(a.closed, Some(Closure::Escaped));
    let f = recovery_feature(&a, &escaped);
    assert_eq!(f.id, "store-lock-escaped-regression");
    assert!(f.problem.contains("bbb"), "{}", f.problem);
    assert!(!f.status.is_done());
    assert!(!f.acceptance_criteria.is_empty());
}

#[test]
fn a_non_flaky_regrade_lifts_the_skip_too() {
    let mut a = skipped_audit();
    a.log_admission("x", "aaa", None, None, NOW);
    let said = a
        .record_grade(receipt(&[Pass, Pass], &[Pass, Pass]), NOW)
        .unwrap();
    assert!(said.contains("1 logged commit(s) need a recheck"), "{said}");
    assert_eq!(a.state, State::Rechecking);
    assert_eq!(a.lifted.as_ref().unwrap().by, "grade:unresolved");
    // A flaky regrade keeps it.
    let mut b = skipped_audit();
    b.record_grade(receipt(&[Pass], &[Pass, Fail]), NOW)
        .unwrap();
    assert!(b.skip_in_force());
}

#[test]
fn a_lift_with_an_empty_log_closes_at_once() {
    let mut a = skipped_audit();
    a.repair_merged(NOW);
    assert_eq!(a.closed, Some(Closure::Clean));
    let mut b = opened();
    b.repair_merged(NOW);
    assert_eq!(
        b.closed,
        Some(Closure::Clean),
        "a repair before the grade closes it"
    );
}

#[test]
fn retiring_the_test_closes_the_log_without_reruns() {
    let mut a = skipped_audit();
    a.log_admission("x", "aaa", None, None, NOW);
    let said = a
        .retire("the test was deleted with its feature", NOW)
        .unwrap();
    assert!(said.contains("without reruns"), "{said}");
    assert_eq!(a.closed, Some(Closure::Retired));
    assert!(a.rechecks.is_empty());
    assert!(a.retire("again", NOW).is_err());
    assert!(skipped_audit().retire("  ", NOW).is_err());
    assert!(a
        .record_recheck(&recheck_receipt(&[("aaa", &[Fail])]), NOW)
        .is_err());
}

#[test]
fn a_renewal_needs_a_fresh_flaky_receipt_and_a_later_date() {
    let mut a = skipped_audit();
    assert!(a
        .renew(receipt(&[Pass], &[Pass, Pass]), "2026-12-01", NOW)
        .is_err());
    assert!(a
        .renew(receipt(&[Pass], &[Pass, Fail]), "2026-10-01", NOW)
        .is_err());
    a.renew(receipt(&[Pass], &[Pass, Fail]), "2026-12-01", NOW)
        .unwrap();
    assert_eq!(a.expires, "2026-12-01");
    assert_eq!(a.grades.len(), 2);
}

// --- Expiry and the gate (criteria 6 and 7) ---

#[test]
fn an_audit_expires_the_day_after_its_expiry_date() {
    let a = opened();
    assert_eq!(a.expires, "2026-11-11");
    assert!(
        !a.expired(NOW + 14 * DAY),
        "the expiry day itself still passes"
    );
    assert!(!a.expired(NOW + 15 * DAY - 1));
    assert!(a.expired(NOW + 15 * DAY), "the day after fails");
    let mut closed = a.clone();
    closed.retire("gone", NOW).unwrap();
    assert!(
        !closed.expired(NOW + 100 * DAY),
        "a closed audit never expires"
    );
}

/// Defeat run (criterion 7): an expired audit fails the gate for every
/// feature but its own repair.
#[test]
fn defeat_an_expired_audit_fails_the_gate() {
    let features = plan();
    let mut audits = HashMap::new();
    audits.insert("store-lock".to_string(), skipped_audit());
    assert!(gate_reasons(&audits, &features, "other", NOW).is_empty());
    let later = NOW + 15 * DAY;
    assert_eq!(
        gate_reasons(&audits, &features, "other", later),
        ["flake-audit-expired"]
    );
    assert!(gate_reasons(&audits, &features, "repair-store-lock", later).is_empty());
    assert!(open_audit_lines(&audits, later)[1].contains("(EXPIRED)"));
}

#[test]
fn the_gate_holds_the_candidate_while_grading_and_names_a_closed_repair() {
    let mut features = plan();
    let mut audits = HashMap::new();
    audits.insert("store-lock".to_string(), opened());
    assert_eq!(
        gate_reasons(&audits, &features, "candidate", NOW),
        ["flake-audit-grading"]
    );
    assert!(gate_reasons(&audits, &features, "other", NOW).is_empty());
    features.get_mut("repair-store-lock").unwrap().status = FeatureStatus::Wontfix;
    assert!(gate_reasons(&audits, &features, "other", NOW).contains(&"flake-audit-repair-closed"));
}

#[test]
fn the_plan_views_print_every_open_audit_with_age_owner_expiry_and_log_length() {
    let mut audits = HashMap::new();
    assert!(open_audit_lines(&audits, NOW).is_empty());
    let mut a = skipped_audit();
    a.log_admission("x", "aaa", None, None, NOW);
    audits.insert(a.id.clone(), a);
    let lines = open_audit_lines(&audits, NOW + 2 * DAY);
    assert_eq!(
        lines[0],
        "FLAKE AUDITS: 1 open, 1 provisional skip(s) in force (reduced coverage)"
    );
    assert_eq!(
        lines[1],
        format!(
            "  flake audit store-lock: {TEST} [skipped] age 2d, owner repair-store-lock, expires \
             2026-11-11, recheck log 1"
        )
    );
}

#[test]
fn the_libtest_name_drops_the_crate_segment() {
    assert_eq!(libtest_name("binary::a::b"), "a::b");
    assert_eq!(
        libtest_name("forge_sandbox::volumes::tests::t"),
        "volumes::tests::t"
    );
    assert!(valid_date("2026-11-11"));
    assert!(!valid_date("2026-13-01"));
    assert!(!valid_date("26-11-11"));
}
