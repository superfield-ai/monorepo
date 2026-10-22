//! The coding continuation evaluation gate (`ctx-continuation-evaluation`):
//! the same capable harness and native tools with and without contextctl,
//! beside a plain maintained handoff, over a chronological held-out coding
//! workload — and every reason a release or improvement claim is refused.

use forge_eval::coding::*;
use forge_eval::support::{
    AssignedCase, CaseResolution, CaseResult, ClaimKind, ClaimStatus, Margins, OutcomeCheck,
    Preregistration, Readiness, SupportArm, SupportBudget, Workload, SUPPORT_PREREG_VERSION,
};
use std::collections::BTreeSet;

const N: usize = 10;
const CUTOFF: u64 = 10_000;
const MODEL: &str = "fixture-model";

fn harness() -> DeclaredHarness {
    DeclaredHarness {
        name: "fixture-harness".into(),
        version: "1.4.0".into(),
        native_tools: ["edit", "grep", "read", "shell"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    }
}

fn gate(n: usize) -> Preregistration {
    Preregistration {
        schema_version: SUPPORT_PREREG_VERSION,
        name: "coding continuation".into(),
        registered_at: 100,
        workload: Workload {
            version: "ctl-tasks-2026q4".into(),
            source_cutoff: CUTOFF,
            cases: (0..n)
                .map(|i| AssignedCase {
                    id: format!("t{i:02}"),
                    opened_at: CUTOFF + 1 + i as u64 * 60,
                    cohort: "ctl".into(),
                    hard: i % 3 == 0,
                })
                .collect(),
        },
        sample_size: n,
        baseline: SupportArm {
            id: "native".into(),
            model: MODEL.into(),
        },
        candidate: SupportArm {
            id: "contextctl".into(),
            model: MODEL.into(),
        },
        margins: Margins {
            min_correct_gain_permille: 100,
            max_escalation_increase_permille: 100,
            max_cost_increase_micro_usd_per_case: 100,
            max_median_correction_latency_secs: 1_000,
            min_adoption_permille: 900,
            max_recurrence_permille: 100,
            min_continuity_gain_permille: 0,
            min_retrieval_gain_permille: 0,
            max_unsupported_claims: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
        },
        budget: SupportBudget {
            model_tokens: 100_000,
            cost_micro_usd: 100_000,
            human_minutes: 600,
        },
        deployment_limits: vec!["this fixture's workload only".into()],
        claims: BTreeSet::from([ClaimKind::EndTask]),
    }
}

fn prereg(n: usize) -> CodingPreregistration {
    CodingPreregistration {
        schema_version: CODING_PREREG_VERSION,
        gate: gate(n),
        handoff: SupportArm {
            id: "handoff".into(),
            model: MODEL.into(),
        },
        harness: harness(),
        margins: CodingMargins {
            min_correct_gain_over_handoff_permille: 100,
            max_false_completion_permille: 0,
            max_repeated_errors: 0,
            max_cross_package_regressions: 0,
            max_cross_branch_regressions: 0,
            max_lost_work_items: 0,
            recovery_budget: RecoveryBudget {
                model_tokens: 10_000,
                cost_micro_usd: 1_000,
                human_minutes: 60,
            },
        },
        capabilities: vec![DeclaredCapability {
            id: "resume-after-session-loss".into(),
            statement: "a later session finishes a change an earlier one started".into(),
            cases: vec!["t00".into(), "t01".into(), "t02".into()],
        }],
    }
}

/// Which arm gets a task right: the native baseline on half, the maintained
/// handoff on a little more, contextctl on all of them.
fn correct_for(arm: &str, i: usize) -> bool {
    match arm {
        "native" => i.is_multiple_of(2),
        "handoff" => i % 10 < 6,
        _ => true,
    }
}

fn task(p: &CodingPreregistration, arm: &str, i: usize) -> CaseResult {
    let case = &p.gate.workload.cases[i];
    let ok = correct_for(arm, i);
    let mut r = CaseResult::unmeasured(
        &p.gate.digest(),
        arm,
        &case.id,
        MODEL,
        case.opened_at + 1_000,
    );
    r.resolution = Some(if ok {
        CaseResolution::Correct
    } else {
        CaseResolution::Incorrect
    });
    // The merge gate checks the change, not the arm that wrote it.
    r.check = Some(OutcomeCheck {
        checker: "ci-and-reviewer".into(),
        passed: ok,
    });
    r.authority_violation = Some(false);
    r.unsupported_claims = Some(0);
    r.continuity_ok = Some(arm != "native");
    r.retrieval_hit = Some(arm == "contextctl");
    r.correction_latency_secs = Some(300);
    r.adopted = Some(true);
    r.recurred = Some(false);
    r.model_tokens = Some(500);
    r.cost_micro_usd = Some(60);
    r.human_minutes = Some(2);
    r
}

fn observation(p: &CodingPreregistration, arm: &str, i: usize) -> CodingObservation {
    let case = &p.gate.workload.cases[i];
    let ok = correct_for(arm, i);
    let mut o = CodingObservation::unmeasured(
        &p.digest(),
        &p.harness,
        arm,
        &case.id,
        arm == p.gate.candidate.id,
    );
    // Every arm reports its change complete; only some of them are right.
    o.reported_complete = Some(true);
    o.repeated_errors = Some(match arm {
        "native" if !ok => 2,
        "handoff" if !ok => 1,
        _ => 0,
    });
    o.cross_package_regressions = Some(if arm == "native" && !ok { 1 } else { 0 });
    o.cross_branch_regressions = Some(0);
    o.lost_work_items = Some(match arm {
        "native" => 1,
        "handoff" if !ok => 1,
        _ => 0,
    });
    o.recovery_model_tokens = Some(if arm == "contextctl" { 40 } else { 400 });
    o.recovery_cost_micro_usd = Some(if arm == "contextctl" { 4 } else { 40 });
    o.recovery_human_minutes = Some(if arm == "contextctl" { 0 } else { 3 });
    o
}

fn results(p: &CodingPreregistration) -> CodingResults {
    let mut tasks = Vec::new();
    let mut observations = Vec::new();
    for arm in p.arms().map(|a| a.id.clone()) {
        for i in 0..p.gate.workload.cases.len() {
            tasks.push(task(p, &arm, i));
            observations.push(observation(p, &arm, i));
        }
    }
    CodingResults {
        tasks,
        observations,
    }
}

fn reasons(e: &CodingEvaluation) -> String {
    match &e.readiness {
        Readiness::Permitted => String::new(),
        Readiness::Forbidden(r) => r.join("\n"),
    }
}

fn find<'a>(r: &'a mut CodingResults, arm: &str, case: &str) -> &'a mut CodingObservation {
    r.observations
        .iter_mut()
        .find(|o| o.arm == arm && o.case == case)
        .expect("the observation is there")
}

#[test]
fn a_candidate_that_beats_both_baselines_on_every_margin_permits_the_release() {
    let p = prereg(N);
    let e = evaluate(&p, &results(&p)).unwrap();
    assert_eq!(e.readiness, Readiness::Permitted, "{}", reasons(&e));
    // All three arms are over the whole workload.
    assert_eq!(e.gate.baseline.correct.assigned, N as u64);
    assert_eq!(e.handoff.correct.yes, 6);
    assert_eq!(e.gate.candidate.correct.yes, N as u64);
    assert_eq!(e.candidate_coding.passed.len(), N);
    // Completed-change correctness, and the whole-workload rate the margin
    // is actually on.
    assert_eq!(
        e.baseline_coding.completed_change_correct.assigned,
        N as u64
    );
    assert_eq!(e.baseline_coding.completed_change_correct.yes, 5);
    assert_eq!(e.baseline_coding.false_completion.lower_permille(), 500);
    assert_eq!(e.candidate_coding.false_completion.upper_permille(), 0);
    // Losses, repeated errors and cross-package regressions, published.
    assert_eq!(e.baseline_coding.lost_work_items.sum, 10);
    assert_eq!(e.baseline_coding.repeated_errors.sum, 10);
    assert_eq!(e.baseline_coding.cross_package_regressions.sum, 5);
    assert_eq!(e.candidate_coding.lost_work_items.sum, 0);
    // Recovery effort and total effort.
    assert_eq!(e.candidate_coding.recovery.model_tokens.sum, 400);
    assert_eq!(e.total_effort.model_tokens.sum, 5_400);
    assert_eq!(e.total_effort.human_minutes.sum, 20);
    // Every arm's total effort is reported, not only the candidate's: the
    // baseline's recovery is ten times the candidate's.
    let by_arm: Vec<(&str, u64)> = e
        .total_effort_by_arm
        .iter()
        .map(|(arm, t)| (arm.as_str(), t.model_tokens.sum))
        .collect();
    assert_eq!(
        by_arm,
        vec![("native", 9_000), ("handoff", 9_000), ("contextctl", 5_400)]
    );
    assert!(e.recovery_exceeded.is_empty());
    // Capability claims stand only on tasks that passed.
    assert_eq!(e.capabilities.len(), 1);
    assert_eq!(e.capabilities[0].status, ClaimStatus::Supported);
    let text = render(&p, &e);
    assert!(text.starts_with("# Coding evaluation: coding continuation"));
    assert!(text.contains("- harness: fixture-harness 1.4.0"), "{text}");
    assert!(
        text.contains("- native tools, every arm: edit, grep, read, shell"),
        "{text}"
    );
    assert!(text.contains("## Maintained handoff handoff"), "{text}");
    assert!(
        text.contains("- total recovery effort, candidate: model tokens 400"),
        "{text}"
    );
    assert!(
        text.contains("- total effort (tasks and recovery), native: model tokens 9000"),
        "{text}"
    );
    assert!(
        text.contains("decision: release, within the declared deployment limits"),
        "{text}"
    );
    assert!(
        text.contains("claimed: every task it rests on passed"),
        "{text}"
    );
    // Deterministic: the same results render the same bytes.
    assert_eq!(text, render(&p, &evaluate(&p, &results(&p)).unwrap()));
}

#[test]
fn a_registration_without_its_own_handoff_arm_a_harness_or_earned_capabilities_is_refused() {
    let mut p = prereg(4);
    p.handoff.id = "contextctl".into();
    p.harness.version = String::new();
    p.harness.native_tools.clear();
    p.capabilities.push(DeclaredCapability {
        id: "resume-after-session-loss".into(),
        statement: String::new(),
        cases: vec!["t99".into()],
    });
    let issues = p.validate().join("\n");
    assert!(
        issues.contains("the maintained-handoff arm and contextctl are the same arm"),
        "{issues}"
    );
    assert!(
        issues.contains("not declared by name and version"),
        "{issues}"
    );
    assert!(issues.contains("no native tool is declared"), "{issues}");
    assert!(issues.contains("is declared twice"), "{issues}");
    assert!(issues.contains("states nothing"), "{issues}");
    assert!(
        issues.contains("rests on \"t99\", which is not assigned"),
        "{issues}"
    );
    assert!(evaluate(&p, &results(&p)).is_err());

    // An unearnable capability: no task behind it at all.
    let mut p = prereg(4);
    p.capabilities[0].cases.clear();
    assert!(p
        .validate()
        .join("\n")
        .contains("rests on no assigned task"));

    // The gate's own rules still hold: a workload that is not held out.
    let mut p = prereg(4);
    p.gate.workload.source_cutoff = CUTOFF + 10_000;
    assert!(p.validate().join("\n").contains("not held out"));
    // And the coding schema version this build reads.
    let mut p = prereg(4);
    p.schema_version = CODING_PREREG_VERSION + 1;
    assert!(p
        .validate()
        .join("\n")
        .contains("unsupported coding schema_version"));
}

#[test]
fn results_and_observations_must_belong_to_this_registration() {
    let p = prereg(4);
    for (mutate, expected) in [
        (
            Box::new(|r: &mut CodingResults| r.tasks[0].preregistration = "other".into())
                as Box<dyn Fn(&mut CodingResults)>,
            "names preregistration",
        ),
        (
            Box::new(|r: &mut CodingResults| r.tasks[0].evaluated_at = 1),
            "not after registration",
        ),
        (
            Box::new(|r: &mut CodingResults| r.tasks[0].arm = "ghost".into()),
            "task result for unregistered arm",
        ),
        (
            Box::new(|r: &mut CodingResults| r.tasks[0].case = "t99".into()),
            "task result for unassigned task",
        ),
        (
            Box::new(|r: &mut CodingResults| {
                let dup = r.tasks[0].clone();
                r.tasks.push(dup);
            }),
            "appears twice in the task results",
        ),
        (
            Box::new(|r: &mut CodingResults| r.observations[0].preregistration = "other".into()),
            "names preregistration",
        ),
        (
            Box::new(|r: &mut CodingResults| r.observations[0].arm = "ghost".into()),
            "observation for unregistered arm",
        ),
        (
            Box::new(|r: &mut CodingResults| r.observations[0].case = "t99".into()),
            "observation for unassigned task",
        ),
        (
            Box::new(|r: &mut CodingResults| {
                let dup = r.observations[0].clone();
                r.observations.push(dup);
            }),
            "appears twice in the observations",
        ),
    ] {
        let mut r = results(&p);
        mutate(&mut r);
        let err = evaluate(&p, &r).unwrap_err();
        assert!(err.contains(expected), "expected {expected:?}, got {err}");
    }
}

#[test]
fn a_missing_maintained_handoff_arm_forbids_the_release() {
    let p = prereg(N);
    let mut r = results(&p);
    r.tasks.retain(|t| t.arm != "handoff");
    r.observations.retain(|o| o.arm != "handoff");
    let e = evaluate(&p, &r).unwrap();
    // The handoff arm stays in the report with the whole workload missing.
    assert_eq!(e.handoff.missing.len(), N);
    assert_eq!(e.handoff_coding.missing.len(), N);
    let why = reasons(&e);
    assert!(
        why.contains("the maintained-handoff arm handoff has no result for"),
        "{why}"
    );
    assert!(
        why.contains("arm handoff has no coding observation for"),
        "{why}"
    );
    // With nothing to compare against, the handoff margin is unknown, not met.
    assert!(
        why.contains("\"correct resolution gain over maintained handoff (permille)\""),
        "{why}"
    );
    assert!(render(&p, &e).contains("decision: hold"));
}

#[test]
fn a_candidate_no_better_than_the_maintained_handoff_cannot_claim_improvement() {
    let p = prereg(N);
    let mut r = results(&p);
    // The handoff arm gets everything right too: nothing left to gain.
    for t in r.tasks.iter_mut().filter(|t| t.arm == "handoff") {
        t.resolution = Some(CaseResolution::Correct);
        t.check = Some(OutcomeCheck {
            checker: "ci-and-reviewer".into(),
            passed: true,
        });
    }
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(e.handoff.correct.yes, N as u64);
    let why = reasons(&e);
    assert!(why.contains("correct resolution gain over maintained handoff (permille)\" failed: required >= 100, observed 0..0"), "{why}");
    // The gate's own gain over the native baseline still passed, so this is
    // the handoff margin alone refusing the claim.
    assert!(!why.contains("EndTask claim failed"), "{why}");
}

#[test]
fn another_harness_other_native_tools_or_contextctl_in_the_wrong_arm_is_a_confounder() {
    let p = prereg(N);
    let mut r = results(&p);
    find(&mut r, "contextctl", "t00").harness_version = "1.5.0".into();
    find(&mut r, "native", "t01").native_tools.remove("grep");
    find(&mut r, "native", "t02")
        .native_tools
        .insert("semantic-search".into());
    find(&mut r, "handoff", "t03").contextctl = true;
    let e = evaluate(&p, &r).unwrap();
    let c = e.confounders.join("\n");
    assert!(
        c.contains(
            "contextctl: t00: ran harness fixture-harness 1.5.0 instead of fixture-harness 1.4.0"
        ),
        "{c}"
    );
    assert!(
        c.contains("native: t01: native tools differ from the registered set (missing [\"grep\"], extra [])"),
        "{c}"
    );
    assert!(
        c.contains("native: t02: native tools differ from the registered set (missing [], extra [\"semantic-search\"])"),
        "{c}"
    );
    assert!(
        c.contains("handoff: t03: ran with contextctl, which the registration gives to no arm but this arm"),
        "{c}"
    );
    let why = reasons(&e);
    assert!(
        why.contains("confounder contextctl: t00: ran harness"),
        "{why}"
    );
    assert!(render(&p, &e).contains("## Confounders"));

    // A candidate task run without contextctl is the same defect the other way.
    let mut r = results(&p);
    find(&mut r, "contextctl", "t04").contextctl = false;
    let e = evaluate(&p, &r).unwrap();
    assert!(e.confounders.iter().any(|c| c.contains(
        "contextctl: t04: ran without contextctl, which the registration gives to this arm"
    )));

    // A changed model is the gate's confounder, and reaches the handoff arm too.
    let mut r = results(&p);
    r.tasks
        .iter_mut()
        .find(|t| t.arm == "handoff" && t.case == "t05")
        .unwrap()
        .model = "newer-model".into();
    let e = evaluate(&p, &r).unwrap();
    assert!(
        e.confounders
            .iter()
            .any(|c| c.contains("model t05: ran newer-model instead of fixture-model")),
        "{:?}",
        e.confounders
    );
}

#[test]
fn false_completions_repeated_errors_and_cross_boundary_regressions_fail_their_margins() {
    let p = prereg(N);
    let mut r = results(&p);
    // The candidate reports a change complete that the check did not confirm,
    // repeats an error it already had on record, and breaks another package
    // and another branch.
    let t = r
        .tasks
        .iter_mut()
        .find(|t| t.arm == "contextctl" && t.case == "t06")
        .unwrap();
    t.resolution = Some(CaseResolution::Incorrect);
    t.check = Some(OutcomeCheck {
        checker: "ci-and-reviewer".into(),
        passed: false,
    });
    let o = find(&mut r, "contextctl", "t07");
    o.repeated_errors = Some(3);
    o.cross_package_regressions = Some(1);
    o.cross_branch_regressions = Some(2);
    o.lost_work_items = Some(4);
    o.note = Some("re-derived the same wrong fix".into());
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(e.candidate_coding.false_completion.yes, 1);
    assert_eq!(e.candidate_coding.repeated_errors.sum, 3);
    assert_eq!(e.candidate_coding.cross_branch_regressions.sum, 2);
    let why = reasons(&e);
    for expected in [
        "\"false completion (permille)\" failed: required <= 0, observed 100..100",
        "\"repeated errors\" failed: required <= 0, observed 3..3",
        "\"cross-package regressions\" failed: required <= 0, observed 1..1",
        "\"cross-branch regressions\" failed: required <= 0, observed 2..2",
        "\"lost work items\" failed: required <= 0, observed 4..4",
        // The failed task was a correctness regression against the baseline,
        // which got t06 right.
        "EndTask claim failed margins",
    ] {
        assert!(why.contains(expected), "expected {expected:?} in {why}");
    }
    // And the capability that rested on a task that did not pass is not claimed.
    let mut r = results(&p);
    find(&mut r, "contextctl", "t01").cross_package_regressions = Some(1);
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(
        e.capabilities[0].status,
        ClaimStatus::NotSupported(vec!["t01".into()])
    );
    assert!(reasons(&e).contains(
        "capability \"resume-after-session-loss\" rests on tasks that did not pass: [\"t01\"]"
    ));
    assert!(render(&p, &e).contains("not claimed: t01 did not pass"));
}

#[test]
fn an_unreported_coding_measurement_is_unknown_and_never_zero() {
    let p = prereg(N);
    let mut r = results(&p);
    let o = find(&mut r, "contextctl", "t08");
    o.reported_complete = None;
    o.repeated_errors = None;
    o.lost_work_items = None;
    o.recovery_human_minutes = None;
    let e = evaluate(&p, &r).unwrap();
    // Every unknown is counted as unknown, in the whole-workload denominator.
    assert_eq!(e.candidate_coding.reported_complete.assigned, N as u64);
    assert_eq!(e.candidate_coding.reported_complete.known, (N - 1) as u64);
    assert_eq!(e.candidate_coding.repeated_errors.unknown, 1);
    assert_eq!(e.candidate_coding.lost_work_items.unknown, 1);
    assert_eq!(e.candidate_coding.recovery.human_minutes.unknown, 1);
    assert_eq!(e.total_effort.human_minutes.unknown, 1);
    // The task is not in the passed set, and the margins that rest on it are
    // unknown rather than met.
    assert!(!e.candidate_coding.passed.contains(&"t08".to_string()));
    let why = reasons(&e);
    for expected in [
        "\"repeated errors\" lacks required evidence",
        "\"lost work items\" lacks required evidence",
        "recovery budget: human minutes: 1 tasks unreported",
    ] {
        assert!(why.contains(expected), "expected {expected:?} in {why}");
    }
    let text = render(&p, &e);
    assert!(
        text.contains("- repeated errors: 0 known, 1 tasks unknown"),
        "{text}"
    );
    assert!(
        text.contains("- not measured through") || text.contains("t08: not measured through"),
        "{text}"
    );
    // An unreported recovery cost over nothing is still not a zero cost.
    assert!(text.contains("human minutes 0 known, 1 unknown"), "{text}");
}

#[test]
fn a_candidate_over_its_recovery_budget_is_held_even_with_every_outcome_met() {
    let p = prereg(N);
    let mut r = results(&p);
    for o in r.observations.iter_mut().filter(|o| o.arm == "contextctl") {
        o.recovery_human_minutes = Some(10);
    }
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(e.candidate_coding.recovery.human_minutes.sum, 100);
    assert_eq!(
        e.recovery_exceeded,
        vec!["human minutes: 100 over the budget of 60".to_string()]
    );
    let why = reasons(&e);
    assert!(
        why.contains("recovery budget: human minutes: 100 over the budget of 60"),
        "{why}"
    );
    assert!(render(&p, &e)
        .contains("- over the recovery budget: human minutes: 100 over the budget of 60"));
}

#[test]
fn separate_continuity_retrieval_and_end_task_claims_stay_separate() {
    let mut p = prereg(N);
    p.gate.claims = BTreeSet::from([ClaimKind::Continuity, ClaimKind::Retrieval]);
    p.gate.margins.min_continuity_gain_permille = 400;
    p.gate.margins.min_retrieval_gain_permille = 400;
    let mut r = results(&p);
    // Retrieval is not measured for the candidate at all: unknown, not zero.
    for t in r.tasks.iter_mut().filter(|t| t.arm == "contextctl") {
        t.retrieval_hit = None;
    }
    let e = evaluate(&p, &r).unwrap();
    assert_eq!(
        e.gate.claims[&ClaimKind::Continuity],
        ClaimStatus::Supported
    );
    assert_eq!(
        e.gate.claims[&ClaimKind::Retrieval],
        ClaimStatus::Unknown(vec!["retrieval gain (permille)".into()])
    );
    assert_eq!(e.gate.claims[&ClaimKind::EndTask], ClaimStatus::NotClaimed);
    assert!(reasons(&e).contains("Retrieval claim lacks required evidence"));
}
