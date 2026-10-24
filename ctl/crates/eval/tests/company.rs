//! The company evaluation gate (`ctx-company-profile`): held-out decisions
//! before and after independently evaluated interventions, maintenance cost,
//! confounders, and every reason a claim is forbidden.

use forge_eval::company::*;
use forge_eval::support::{
    AssignedCase, CaseResolution, CaseResult, ClaimKind, ClaimStatus, Margins, OutcomeCheck,
    Preregistration, Readiness, SupportArm, SupportBudget, Workload,
};
use std::collections::BTreeSet;

fn prereg(n: usize) -> CompanyPreregistration {
    CompanyPreregistration {
        schema_version: COMPANY_PREREG_VERSION,
        gate: Preregistration {
            schema_version: forge_eval::support::SUPPORT_PREREG_VERSION,
            name: "company gate".into(),
            registered_at: 100,
            workload: Workload {
                version: "decisions-2026q3".into(),
                source_cutoff: 1_000,
                cases: (0..n)
                    .map(|i| AssignedCase {
                        id: format!("d{i}"),
                        opened_at: 1_001 + i as u64,
                        cohort: "all".into(),
                        hard: false,
                    })
                    .collect(),
            },
            sample_size: n,
            baseline: SupportArm {
                id: "before".into(),
                model: "m1".into(),
            },
            candidate: SupportArm {
                id: "after".into(),
                model: "m1".into(),
            },
            margins: Margins {
                min_correct_gain_permille: 100,
                max_escalation_increase_permille: 100,
                max_cost_increase_micro_usd_per_case: 100,
                max_median_correction_latency_secs: 1_000,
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
        },
        interventions: vec![DeclaredIntervention {
            id: "i1".into(),
            proposer: "agent-a".into(),
            hypothesis: "the travel policy summary omits the 2026 per-diem change".into(),
            failure_observed_at: 900,
        }],
        maintenance_budget: MaintenanceBudget {
            model_tokens: 1_000,
            cost_micro_usd: 1_000,
            human_minutes: 60,
        },
        min_correction_quality_permille: 1_000,
        max_median_correction_latency_secs: 200,
    }
}

fn decision(p: &CompanyPreregistration, arm: &str, case: &str, correct: bool) -> CaseResult {
    let mut r = CaseResult::unmeasured(&p.gate.digest(), arm, case, "m1", 5_000);
    r.resolution = Some(if correct {
        CaseResolution::Correct
    } else {
        CaseResolution::Incorrect
    });
    r.check = Some(OutcomeCheck {
        checker: "decision-log".into(),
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

fn outcome(p: &CompanyPreregistration) -> InterventionOutcome {
    InterventionOutcome {
        evaluator: Some("reviewer-b".into()),
        evaluation_passed: Some(true),
        evaluated_at: Some(950),
        accepted_at: Some(960),
        applied_to_candidate: true,
        correction_latency_secs: Some(60),
        model_tokens: Some(300),
        cost_micro_usd: Some(200),
        human_minutes: Some(20),
        ..InterventionOutcome::unmeasured(&p.digest(), "i1")
    }
}

/// Before: right on half. After: right on all.
fn good(p: &CompanyPreregistration) -> CompanyResults {
    let mut decisions = Vec::new();
    for (i, c) in p.gate.workload.cases.iter().enumerate() {
        decisions.push(decision(p, "before", &c.id, i % 2 == 0));
        decisions.push(decision(p, "after", &c.id, true));
    }
    CompanyResults {
        decisions,
        interventions: vec![outcome(p)],
        changes: Vec::new(),
    }
}

fn reasons(e: &CompanyEvaluation) -> String {
    match &e.readiness {
        Readiness::Permitted => String::new(),
        Readiness::Forbidden(r) => r.join("\n"),
    }
}

#[test]
fn an_independently_evaluated_intervention_that_clears_every_margin_permits_the_claim() {
    let p = prereg(4);
    let e = evaluate(&p, &good(&p)).unwrap();
    assert_eq!(e.readiness, Readiness::Permitted, "{}", reasons(&e));
    assert_eq!(e.gate.claims[&ClaimKind::EndTask], ClaimStatus::Supported);
    assert_eq!(e.correction_quality.yes, 1);
    assert_eq!(e.correction_latency.median, Some(60));
    // Total effort is maintenance plus the candidate's decisions.
    assert_eq!(e.maintenance.model_tokens.sum, 300);
    assert_eq!(e.total_effort.model_tokens.sum, 340);
    assert_eq!(e.total_effort.human_minutes.sum, 20);
    let text = render(&p, &e);
    assert!(text.starts_with("# Company evaluation: company gate"));
    assert!(text.contains("total effort (maintenance and candidate decisions): model tokens 340"));
    assert!(text.contains("An improvement claim is permitted"));
    assert_eq!(text, render(&p, &evaluate(&p, &good(&p)).unwrap()));
}

#[test]
fn a_registration_whose_intervention_rests_on_post_cutoff_evidence_is_refused() {
    let mut p = prereg(2);
    p.interventions[0].failure_observed_at = 1_500;
    p.interventions.push(p.interventions[0].clone());
    let issues = p.validate().join("\n");
    assert!(issues.contains("observed after the cutoff"), "{issues}");
    assert!(issues.contains("declared twice"), "{issues}");
    let mut empty = prereg(2);
    empty.interventions.clear();
    assert!(empty.validate().join("\n").contains("no intervention"));
    assert!(evaluate(&empty, &good(&empty)).is_err());
}

#[test]
fn outcomes_must_belong_to_the_registration_and_name_declared_interventions() {
    let p = prereg(2);
    let mut r = good(&p);
    r.interventions[0].id = "i9".into();
    r.interventions[0].preregistration = p.digest();
    assert!(evaluate(&p, &r).unwrap_err().contains("undeclared"));
    let mut r = good(&p);
    r.interventions[0].preregistration = "other".into();
    assert!(evaluate(&p, &r)
        .unwrap_err()
        .contains("names preregistration"));
    let mut r = good(&p);
    r.interventions.push(r.interventions[0].clone());
    assert!(evaluate(&p, &r).unwrap_err().contains("twice"));
}

#[test]
fn an_intervention_judged_by_its_proposer_or_after_the_cutoff_forbids_the_claim() {
    let p = prereg(4);
    let mut r = good(&p);
    r.interventions[0].evaluator = Some("agent-a".into());
    let e = evaluate(&p, &r).unwrap();
    let why = reasons(&e);
    assert!(
        why.contains("not evaluated by anyone other than its proposer"),
        "{why}"
    );
    // Self-evaluation never counts towards quality: worst case is zero.
    assert_eq!(e.correction_quality.known, 0);
    assert!(why.contains("correction quality is unknown"), "{why}");

    let mut r = good(&p);
    r.interventions[0].accepted_at = Some(1_200);
    let why = reasons(&evaluate(&p, &r).unwrap());
    assert!(
        why.contains("accepted at 1200, after the held-out cutoff"),
        "{why}"
    );
}

#[test]
fn a_failed_or_withdrawn_intervention_applied_to_the_candidate_forbids_the_claim() {
    let p = prereg(4);
    let mut r = good(&p);
    r.interventions[0].evaluation_passed = Some(false);
    let why = reasons(&evaluate(&p, &r).unwrap());
    assert!(why.contains("without a passing evaluation"), "{why}");
    assert!(
        why.contains("correction quality 0 permille is under"),
        "{why}"
    );

    let mut r = good(&p);
    r.interventions[0].withdrawn = true;
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(e.withdrawn, vec!["i1".to_string()]);
    assert!(reasons(&e).contains("withdrawn but still applied"));

    // Withdrawn and not applied: the after arm ran without it. The claim
    // still needs the decision margins, which this arm meets.
    r.interventions[0].applied_to_candidate = false;
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(e.readiness, Readiness::Permitted, "{}", reasons(&e));
}

#[test]
fn a_changed_model_or_source_between_the_arms_is_a_confounder_that_forbids_the_claim() {
    let p = prereg(4);
    let mut r = good(&p);
    for d in r.decisions.iter_mut().filter(|d| d.arm == "after") {
        d.model = "m2".into();
    }
    let e = evaluate(&p, &r).unwrap();
    assert!(e
        .confounders
        .iter()
        .any(|c| c.contains("ran m2 instead of m1")));
    assert!(reasons(&e).contains("arm after is confounded"));

    let mut r = good(&p);
    r.changes.push(ObservedChange {
        kind: "source".into(),
        name: "hr-handbook".into(),
        before: "v7".into(),
        after: "v8".into(),
    });
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(
        e.confounders,
        vec!["source hr-handbook: v7 -> v8".to_string()]
    );
    assert!(reasons(&e).contains("confounder source hr-handbook changed between the arms"));
    assert!(render(&p, &e).contains("- confounders: source hr-handbook: v7 -> v8"));
}

#[test]
fn unresolved_and_missing_decisions_stay_in_the_denominator_and_unknown_cost_is_unknown() {
    let p = prereg(4);
    let mut r = good(&p);
    // One after-arm decision unresolved, one missing entirely.
    let d1 = r
        .decisions
        .iter_mut()
        .find(|d| d.arm == "after" && d.case == "d1")
        .unwrap();
    d1.resolution = Some(CaseResolution::Unresolved);
    d1.check = None;
    r.decisions
        .retain(|d| !(d.arm == "after" && d.case == "d3"));
    r.interventions[0].human_minutes = None;
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(e.gate.candidate.assigned, 4);
    assert_eq!(e.gate.candidate.unresolved, 1);
    assert_eq!(e.gate.candidate.missing, vec!["d3".to_string()]);
    assert_eq!(e.gate.candidate.correct.lower_permille(), 500);
    assert_eq!(e.maintenance.human_minutes.unknown, 1);
    // The missing decision's effort is unknown too, so total effort is.
    assert_eq!(e.total_effort.human_minutes.unknown, 2);
    let why = reasons(&e);
    assert!(
        why.contains("maintenance human minutes: 1 interventions unreported"),
        "{why}"
    );
    assert!(why.contains("no result for [\"d3\"]"), "{why}");
}

#[test]
fn no_benefit_and_negative_candidates_fail_their_margins() {
    let p = prereg(4);
    // No benefit: after equals before.
    let mut r = good(&p);
    for (i, d) in r.decisions.iter_mut().enumerate() {
        if d.arm == "after" {
            let ok = (i / 2) % 2 == 0;
            *d = decision(&p, "after", &d.case.clone(), ok);
        }
    }
    let e = evaluate(&p, &r).unwrap();
    assert!(reasons(&e).contains("correct resolution gain"));
    assert!(e.gate.regressions.is_empty());

    // Negative: after is wrong where before was right.
    let mut r = good(&p);
    for d in r.decisions.iter_mut().filter(|d| d.arm == "after") {
        *d = decision(&p, "after", &d.case.clone(), false);
    }
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(
        e.gate
            .regressions
            .iter()
            .filter(|g| g.kind == "correctness")
            .count(),
        2
    );
    assert!(reasons(&e).contains("correctness regressions"));
}

#[test]
fn maintenance_over_budget_and_slow_corrections_forbid_the_claim() {
    let p = prereg(4);
    let mut r = good(&p);
    r.interventions[0].human_minutes = Some(61);
    r.interventions[0].correction_latency_secs = Some(500);
    let why = reasons(&evaluate(&p, &r).unwrap());
    assert!(
        why.contains("maintenance human minutes: 61 over the budget of 60"),
        "{why}"
    );
    assert!(
        why.contains("median correction latency 500s is over the margin 200s"),
        "{why}"
    );
}
