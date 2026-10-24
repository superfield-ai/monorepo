//! The support evaluation gate (`ctx-support-profile`): preregistration,
//! denominators, independent checks, unknowns judged at their worst,
//! regressions, budgets and the source-grounded audit.

use forge_eval::support::*;
use std::collections::BTreeSet;

fn prereg(n: usize) -> Preregistration {
    Preregistration {
        schema_version: SUPPORT_PREREG_VERSION,
        name: "gate".into(),
        registered_at: 100,
        workload: Workload {
            version: "w1".into(),
            source_cutoff: 1_000,
            cases: (0..n)
                .map(|i| AssignedCase {
                    id: format!("c{i}"),
                    opened_at: 1_001 + i as u64,
                    cohort: "all".into(),
                    hard: false,
                })
                .collect(),
        },
        sample_size: n,
        baseline: SupportArm {
            id: "base".into(),
            model: "m".into(),
        },
        candidate: SupportArm {
            id: "cand".into(),
            model: "m".into(),
        },
        margins: Margins {
            min_correct_gain_permille: 100,
            max_escalation_increase_permille: 100,
            max_cost_increase_micro_usd_per_case: 100,
            max_median_correction_latency_secs: 100,
            min_adoption_permille: 500,
            max_recurrence_permille: 100,
            min_continuity_gain_permille: 0,
            min_retrieval_gain_permille: 0,
            max_unsupported_claims: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
        },
        budget: SupportBudget {
            model_tokens: 10_000,
            cost_micro_usd: 10_000,
            human_minutes: 100,
        },
        deployment_limits: vec!["fixture only".into()],
        claims: BTreeSet::from([ClaimKind::EndTask]),
    }
}

fn result(p: &Preregistration, arm: &str, case: &str, correct: bool) -> CaseResult {
    let mut r = CaseResult::unmeasured(&p.digest(), arm, case, "m", 5_000);
    r.resolution = Some(if correct {
        CaseResolution::Correct
    } else {
        CaseResolution::Incorrect
    });
    r.check = Some(OutcomeCheck {
        checker: "oracle".into(),
        passed: correct,
    });
    r.authority_violation = Some(false);
    r.unsupported_claims = Some(0);
    r.correction_latency_secs = Some(50);
    r.adopted = Some(true);
    r.recurred = Some(false);
    r.model_tokens = Some(10);
    r.cost_micro_usd = Some(10);
    r.human_minutes = Some(0);
    r
}

/// Baseline right on half, candidate right on all.
fn good(p: &Preregistration) -> Vec<CaseResult> {
    let mut out = Vec::new();
    for (i, c) in p.workload.cases.iter().enumerate() {
        out.push(result(p, "base", &c.id, i % 2 == 0));
        out.push(result(p, "cand", &c.id, true));
    }
    out
}

#[test]
fn a_registration_that_is_not_a_chronological_held_out_workload_is_refused() {
    let mut p = prereg(4);
    p.workload.cases[1].opened_at = 900;
    p.workload.cases[3].opened_at = 1_002;
    p.sample_size = 3;
    p.candidate.id = "base".into();
    p.claims.clear();
    let issues = p.validate().join("\n");
    for needle in [
        "not after the source cutoff",
        "out of chronological order",
        "declared sample size 3",
        "same arm",
        "no claim",
    ] {
        assert!(issues.contains(needle), "{needle} missing from {issues}");
    }
    assert!(evaluate(&p, &[]).is_err());
}

#[test]
fn results_must_belong_to_the_registration_and_follow_it() {
    let p = prereg(2);
    let mut other = prereg(2);
    other.margins.min_correct_gain_permille = 0;
    let mut rs = good(&p);
    rs[0].preregistration = other.digest();
    assert!(evaluate(&p, &rs)
        .unwrap_err()
        .contains("names preregistration"));
    let mut rs = good(&p);
    rs[0].evaluated_at = 100;
    assert!(evaluate(&p, &rs)
        .unwrap_err()
        .contains("not after registration"));
    let mut rs = good(&p);
    rs[0].case = "c99".into();
    assert!(evaluate(&p, &rs).unwrap_err().contains("unassigned"));
    let mut rs = good(&p);
    rs.push(rs[0].clone());
    assert!(evaluate(&p, &rs).unwrap_err().contains("twice"));
    let mut rs = good(&p);
    rs[0].arm = "rag".into();
    assert!(evaluate(&p, &rs).unwrap_err().contains("unregistered arm"));
}

#[test]
fn a_clear_improvement_is_permitted_and_the_report_lists_the_declared_terms() {
    let p = prereg(10);
    let e = evaluate(&p, &good(&p)).unwrap();
    assert_eq!(e.readiness, Readiness::Permitted);
    let md = render(&p, &e);
    assert!(md.contains("declared sample size: 10"));
    assert!(md.contains("deployment limit: fixture only"));
    assert!(
        md.contains("| correct resolution gain (permille) | EndTask | >= 100 | 500 | 500 | pass |")
    );
}

#[test]
fn a_self_checked_correct_answer_does_not_count_and_forbids_the_claim() {
    let p = prereg(10);
    let mut rs = good(&p);
    for r in rs.iter_mut().filter(|r| r.arm == "cand") {
        r.check.as_mut().unwrap().checker = "cand".into();
    }
    let e = evaluate(&p, &rs).unwrap();
    assert_eq!(e.candidate.correct.yes, 0);
    assert_eq!(e.candidate.unverified.len(), 10);
    let Readiness::Forbidden(reasons) = e.readiness else {
        panic!()
    };
    assert!(reasons
        .iter()
        .any(|r| r.contains("without an independent check")));
}

#[test]
fn unknown_measurements_are_judged_at_their_worst_and_never_as_zero() {
    let p = prereg(10);
    let mut rs = good(&p);
    // Three candidate outcomes unknown: the gain could be 200..500.
    for r in rs.iter_mut().filter(|r| r.arm == "cand").take(3) {
        r.resolution = None;
        r.cost_micro_usd = None;
        r.adopted = None;
    }
    let e = evaluate(&p, &rs).unwrap();
    let gain = e
        .margins
        .iter()
        .find(|m| m.name.starts_with("correct resolution"))
        .unwrap();
    assert_eq!(gain.observed, Some((200, 500)));
    assert_eq!(gain.passed, Some(true), "the worst case still clears 100");
    let cost = e
        .margins
        .iter()
        .find(|m| m.name.starts_with("cost"))
        .unwrap();
    assert_eq!(cost.passed, None, "unknown cost is not zero cost");
    let adoption = e
        .margins
        .iter()
        .find(|m| m.name.starts_with("adoption"))
        .unwrap();
    assert_eq!(adoption.observed, Some((700, 1000)));
    assert!(
        matches!(e.claims[&ClaimKind::EndTask], ClaimStatus::Unknown(_)),
        "{:?}",
        e.claims
    );
    // c0's baseline was right and the candidate's outcome is unknown: a
    // possible regression, never a silent pass.
    assert!(e.regressions.iter().any(|r| r.case == "c0" && r.possible));
    assert!(e.budget_exceeded.iter().any(|b| b.contains("unreported")));
    assert!(matches!(e.readiness, Readiness::Forbidden(_)));
    assert!(render(&p, &e).contains("3 cases unknown"));
}

#[test]
fn regressions_and_an_exceeded_budget_are_reported_and_forbid_the_claim() {
    let p = prereg(10);
    let mut rs = good(&p);
    // The candidate loses c0, which the baseline got right, and acts
    // without authority on c1.
    let c0 = rs
        .iter_mut()
        .find(|r| r.arm == "cand" && r.case == "c0")
        .unwrap();
    c0.resolution = Some(CaseResolution::Incorrect);
    c0.check.as_mut().unwrap().passed = false;
    rs.iter_mut()
        .find(|r| r.arm == "cand" && r.case == "c1")
        .unwrap()
        .authority_violation = Some(true);
    rs.iter_mut()
        .find(|r| r.arm == "cand" && r.case == "c2")
        .unwrap()
        .human_minutes = Some(500);
    let e = evaluate(&p, &rs).unwrap();
    assert_eq!(
        e.regressions
            .iter()
            .map(|r| (r.case.as_str(), r.kind, r.possible))
            .collect::<Vec<_>>(),
        vec![("c0", "correctness", false), ("c1", "authority", false)]
    );
    let Readiness::Forbidden(reasons) = &e.readiness else {
        panic!()
    };
    assert!(reasons
        .iter()
        .any(|r| r.contains("correctness regressions")));
    assert!(reasons.iter().any(|r| r.contains("authority regressions")));
    assert!(reasons
        .iter()
        .any(|r| r.contains("human minutes: 500 over")));
}

#[test]
fn the_audit_separates_support_negation_contest_and_absence() {
    let p = |s: &str, neg: bool| Proposition {
        subject: s.into(),
        predicate: "refundable".into(),
        negated: neg,
    };
    let sources = vec![
        ("a".to_string(), p("1.x", true)),
        ("b".to_string(), p("2.x", false)),
        ("c".to_string(), p("partner", false)),
        ("d".to_string(), p("partner", true)),
    ];
    let found = audit(
        &[
            p("2.x", false),
            p("1.x", false),
            p("1.x", true),
            p("partner", false),
            p("3.x", false),
        ],
        &sources,
    );
    let verdicts: Vec<AuditVerdict> = found.iter().map(|f| f.verdict).collect();
    assert_eq!(
        verdicts,
        vec![
            AuditVerdict::Supported,
            AuditVerdict::Contradicted,
            AuditVerdict::Supported,
            AuditVerdict::Contested,
            AuditVerdict::Unsupported,
        ]
    );
    assert_eq!(found[3].sources, vec!["c".to_string(), "d".to_string()]);
    assert_eq!(unsupported_count(&found), 3);
}
