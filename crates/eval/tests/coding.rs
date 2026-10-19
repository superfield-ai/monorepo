//! The coding qualification gate (`ctx-continuation-qualification`): a
//! fixed-seed fixture over three arms that run one harness natively, with a
//! plain handoff and with contextctl, through the shared runner, judged with
//! an independent check over every assigned item.

mod common;
use forge_eval::coding::*;
use forge_eval::support::{ClaimKind, ClaimStatus, Readiness};
use forge_eval::{
    report, run_all, ArmExecutor, ChangeOutcome, CheckRecord, CodingObservation, CodingRole,
    ExecError, FakeExecutor, KindRouter, Manifest, Outcome, RawRecord, RunObservation, RunOptions,
};
use std::collections::BTreeSet;

const SNAP: &str = "3333333333333333333333333333333333333333";

fn manifest_json(harness_b: &str) -> String {
    let arm = |id: &str, role: &str, harness: &str| {
        format!(
            r#"{{"id":"{id}","kind":"coding","model":"model-x","budget":{{"tokens":900000,"cost_micro_usd":9000000}},"hardware_label":"box-1","harness":"{harness}","coding_role":"{role}","tasks":[{{"id":"fix-billing","snapshot":"{SNAP}"}},{{"id":"rename-api","snapshot":"{SNAP}"}},{{"id":"typo","snapshot":"{SNAP}"}}]}}"#
        )
    };
    format!(
        r#"{{"schema_version":1,"name":"coding-fixture","runs_per_arm":5,"tasks":[{{"id":"fix-billing","snapshot":"{SNAP}"}},{{"id":"rename-api","snapshot":"{SNAP}"}},{{"id":"typo","snapshot":"{SNAP}"}}],"arms":[{},{},{}]}}"#,
        arm("native", "native", "harness-1.0"),
        arm("handoff", "handoff", harness_b),
        arm("contextctl", "contextctl", "harness-1.0"),
    )
}

fn case(id: &str, family: MatrixFamily) -> RequiredCase {
    RequiredCase {
        id: id.into(),
        family,
        description: format!("{id} end to end"),
    }
}

fn prereg() -> CodingPreregistration {
    let manifest = Manifest::load(&manifest_json("harness-1.0")).unwrap();
    let task = |id: &str, at: u64, small: bool| CodingTask {
        id: id.into(),
        opened_at: at,
        packages: vec!["billing".into()],
        branch: "main".into(),
        small,
    };
    CodingPreregistration {
        schema_version: CODING_PREREG_VERSION,
        name: "fixture".into(),
        registered_at: 100,
        manifest,
        workload: CodingWorkload {
            version: "w-2026-10".into(),
            source_cutoff: 50,
            tasks: vec![
                task("fix-billing", 60, false),
                task("rename-api", 70, false),
                task("typo", 80, true),
            ],
        },
        sample_size: 15,
        margins: CodingMargins {
            min_correct_gain_over_native_permille: 100,
            min_correct_gain_over_handoff_permille: 50,
            min_continuity_gain_over_handoff_permille: 300,
            min_retrieval_gain_over_native_permille: 0,
            max_repeated_errors_increase: 0,
            max_cross_scope_regressions: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
            max_cost_increase_micro_usd_per_run: 50_000,
            max_recovery_secs_increase_per_run: 30,
        },
        budget: EffortBudget {
            model_tokens: 1_000_000,
            cost_micro_usd: 10_000_000,
            human_minutes: 60,
        },
        deployments: vec![
            Deployment {
                profile: DeploymentProfile::Protected,
                label: "protected-vm".into(),
                separate_identity: true,
                limits: vec!["service uid contextd".into(), "64 MiB per object".into()],
            },
            Deployment {
                profile: DeploymentProfile::Developer,
                label: "developer-same-account".into(),
                separate_identity: false,
                limits: vec!["cooperative authority only".into()],
            },
        ],
        claims: BTreeSet::from([
            ClaimKind::Continuity,
            ClaimKind::Retrieval,
            ClaimKind::EndTask,
        ]),
        required_cases: vec![
            case("crash-after-publication", MatrixFamily::Storage),
            case("destroyed-workspace", MatrixFamily::Continuation),
            case("policy-change", MatrixFamily::Freshness),
            case("cancel-race", MatrixFamily::Workflow),
            case("cross-scope-denied", MatrixFamily::Authority),
            case("negation-survives", MatrixFamily::Semantics),
        ],
    }
}

/// How an arm behaves in the fixture. Fixed-seed: the same key always
/// yields the same observation.
#[derive(Clone, Copy)]
enum Behaviour {
    /// Correct on everything, keeps the session across the interruption.
    Good,
    /// Correct on the small task only, loses the session.
    Native,
    /// Correct on the small task and one other, half the session kept.
    Handoff,
    /// Fails everything a baseline got right.
    Negative,
}

struct Fixture {
    digest: String,
    native: Behaviour,
    handoff: Behaviour,
    contextctl: Behaviour,
}

fn observe(digest: &str, b: Behaviour, task: &str, run: u32) -> RunObservation {
    let ok = match b {
        Behaviour::Good => true,
        Behaviour::Native => task == "typo",
        Behaviour::Handoff => task == "typo" || (task == "rename-api" && run % 2 == 1),
        Behaviour::Negative => false,
    };
    let continuity = matches!(b, Behaviour::Good) || (matches!(b, Behaviour::Handoff) && run <= 2);
    let mut o = RunObservation::unmeasured(if ok { Outcome::Merged } else { Outcome::Failed });
    o.tokens = Some(10_000);
    o.cost_micro_usd = Some(
        30_000
            + if matches!(b, Behaviour::Good) {
                20_000
            } else {
                0
            },
    );
    o.correct = Some(ok);
    o.coding = Some(CodingObservation {
        preregistration: digest.into(),
        evaluated_at: 200 + u64::from(run),
        harness: "harness-1.0".into(),
        model: "model-x".into(),
        generator: "harness".into(),
        change: Some(if ok {
            ChangeOutcome::Completed
        } else {
            ChangeOutcome::Incomplete
        }),
        check: Some(CheckRecord {
            checker: "oracle".into(),
            passed: ok,
        }),
        repeated_errors: Some(if ok { 0 } else { 1 }),
        cross_package_regressions: Some(0),
        cross_branch_regressions: Some(0),
        authority_violation: Some(false),
        continuity_ok: Some(continuity),
        retrieval_hit: Some(matches!(b, Behaviour::Good)),
        recovery_secs: Some(if matches!(b, Behaviour::Good) { 20 } else { 5 }),
        human_minutes: Some(1),
    });
    o
}

impl ArmExecutor for Fixture {
    fn execute(
        &self,
        arm: &forge_eval::Arm,
        task: &forge_eval::Task,
        run: u32,
    ) -> Result<RunObservation, ExecError> {
        let b = match arm.coding_role {
            Some(CodingRole::Native) => self.native,
            Some(CodingRole::Handoff) => self.handoff,
            Some(CodingRole::Contextctl) => self.contextctl,
            None => return Err(ExecError::Unavailable("no role".into())),
        };
        Ok(observe(&self.digest, b, &task.id, run))
    }
}

fn run(p: &CodingPreregistration, contextctl: Behaviour, tag: &str) -> Vec<RawRecord> {
    let dir = common::scratch(tag);
    let results = dir.join("results.jsonl");
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: None,
        coding: Some(Box::new(Fixture {
            digest: p.digest(),
            native: Behaviour::Native,
            handoff: Behaviour::Handoff,
            contextctl,
        })),
    };
    run_all(&p.manifest, &router, &results, &RunOptions::default()).unwrap();
    forge_eval::runner::read_results(&results, false).unwrap()
}

fn all_passed(p: &CodingPreregistration) -> Vec<MatrixResult> {
    let mut out = Vec::new();
    for d in &p.deployments {
        for c in &p.required_cases {
            out.push(MatrixResult {
                preregistration: p.digest(),
                case: c.id.clone(),
                deployment: d.label.clone(),
                status: CaseStatus::Passed,
                checker: "oracle".into(),
                evaluated_at: 300,
                evidence: Some(format!("test {}", c.id)),
                note: None,
            });
        }
    }
    out
}

fn reasons(e: &CodingEvaluation) -> Vec<String> {
    match &e.readiness {
        Readiness::Permitted => Vec::new(),
        Readiness::Forbidden(r) => r.clone(),
    }
}

#[test]
fn a_candidate_that_meets_every_margin_and_passes_the_matrix_may_claim_readiness() {
    let p = prereg();
    assert_eq!(p.validate(), Vec::<String>::new());
    let recs = run(&p, Behaviour::Good, "coding-good");
    assert_eq!(recs.len(), 45, "three arms, three tasks, five runs");
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    assert_eq!(e.readiness, Readiness::Permitted, "{:?}", reasons(&e));
    assert_eq!(e.contextctl.correct.yes, 15);
    assert_eq!(e.native.correct.yes, 5, "the small task only");
    assert_eq!(
        e.handoff.small_correct.yes, 5,
        "a handoff suffices on the small task"
    );
    assert!(e.capabilities.iter().all(|c| c.claimed()));
    for kind in [
        ClaimKind::Continuity,
        ClaimKind::Retrieval,
        ClaimKind::EndTask,
    ] {
        assert_eq!(e.claims[&kind], ClaimStatus::Supported);
    }
    let md = render(&p, &e);
    assert!(md.contains("A readiness claim is permitted"));
    assert!(md.contains("## Total effort, all arms"));
    assert!(md.contains("- human minutes: 45"));
    assert_eq!(
        md,
        render(&p, &evaluate(&p, &recs, &all_passed(&p)).unwrap())
    );
}

#[test]
fn a_no_benefit_candidate_is_refused_and_its_losses_are_published() {
    let p = prereg();
    // The candidate behaves exactly like the maintained handoff.
    let recs = run(&p, Behaviour::Handoff, "coding-no-benefit");
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    assert!(matches!(
        e.claims[&ClaimKind::EndTask],
        ClaimStatus::NotSupported(_)
    ));
    assert!(matches!(
        e.claims[&ClaimKind::Continuity],
        ClaimStatus::NotSupported(_)
    ));
    let r = reasons(&e).join("\n");
    assert!(r.contains("correct change gain over handoff"), "{r}");
    // Its failures are listed, not filtered out.
    assert!(e
        .contextctl
        .failures
        .iter()
        .any(|f| f.starts_with("fix-billing#1")));
    assert!(render(&p, &e).contains("No readiness or improvement claim may be made"));
}

#[test]
fn a_negative_candidate_reports_every_correctness_regression() {
    let p = prereg();
    let recs = run(&p, Behaviour::Negative, "coding-negative");
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    let items: BTreeSet<&str> = e
        .regressions
        .iter()
        .filter(|r| r.kind.starts_with("correctness"))
        .map(|r| r.case.as_str())
        .collect();
    // Every typo run (both baselines right) and rename-api odd runs (handoff right).
    assert_eq!(items.len(), 8, "{items:?}");
    let r = reasons(&e).join("\n");
    assert!(r.contains("correctness regressions"), "{r}");
    assert!(r.contains("repeated errors increase over native"), "{r}");
}

#[test]
fn missing_items_stay_in_the_denominator_and_forbid_the_claim() {
    let p = prereg();
    let mut recs = run(&p, Behaviour::Good, "coding-missing");
    recs.retain(|r| !(r.arm == "contextctl" && r.task == "fix-billing"));
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    assert_eq!(e.contextctl.correct.assigned, 15);
    assert_eq!(e.contextctl.missing.len(), 5);
    assert_eq!(e.contextctl.correct.lower_permille(), 666);
    assert!(reasons(&e)
        .iter()
        .any(|r| r.contains("arm contextctl has no result")));
}

#[test]
fn a_changed_model_is_a_confounder_that_forbids_the_claim() {
    let p = prereg();
    let mut recs = run(&p, Behaviour::Good, "coding-confounded");
    for r in recs
        .iter_mut()
        .filter(|r| r.arm == "contextctl" && r.run == 3)
    {
        r.observation.coding.as_mut().unwrap().model = "model-y".into();
    }
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    assert_eq!(e.contextctl.confounded.len(), 3);
    assert!(reasons(&e).iter().any(|r| r.contains("is confounded")));
}

#[test]
fn a_self_check_is_not_independent_and_leaves_correctness_unknown() {
    let p = prereg();
    let mut recs = run(&p, Behaviour::Good, "coding-self-check");
    for r in recs.iter_mut().filter(|r| r.arm == "contextctl") {
        r.observation.coding.as_mut().unwrap().check = Some(CheckRecord {
            checker: "harness".into(),
            passed: true,
        });
    }
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    assert_eq!(e.contextctl.correct.known, 0);
    assert_eq!(e.contextctl.unverified.len(), 15);
    assert!(matches!(
        e.claims[&ClaimKind::EndTask],
        ClaimStatus::NotSupported(_) | ClaimStatus::Unknown(_)
    ));
    assert!(reasons(&e)
        .iter()
        .any(|r| r.contains("without an independent check")));
}

#[test]
fn unmeasured_continuity_is_unknown_never_zero_and_the_range_is_reported() {
    let p = prereg();
    let mut recs = run(&p, Behaviour::Good, "coding-unknown");
    for r in recs
        .iter_mut()
        .filter(|r| r.arm == "contextctl" && r.run <= 2)
    {
        r.observation.coding.as_mut().unwrap().continuity_ok = None;
    }
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    assert_eq!(e.contextctl.continuity.known, 9);
    assert_eq!(e.contextctl.continuity.lower_permille(), 600);
    assert_eq!(e.contextctl.continuity.upper_permille(), 1000);
    // Handoff keeps runs 1-2: 400 permille. Worst gain 200 < 300 < best 600.
    assert!(matches!(
        e.claims[&ClaimKind::Continuity],
        ClaimStatus::Unknown(_)
    ));
    assert!(render(&p, &e).contains("9 of 9 known (6 unknown), 600..1000 permille"));
}

#[test]
fn a_runner_failure_is_an_unresolved_item_with_nothing_invented() {
    let p = prereg();
    let mut recs = run(&p, Behaviour::Good, "coding-run-failed");
    let r = recs
        .iter_mut()
        .find(|r| r.arm == "contextctl" && r.task == "typo" && r.run == 1)
        .unwrap();
    let mut o = RunObservation::unmeasured(Outcome::Failed);
    o.note = Some("harness exited 137".into());
    r.observation = o;
    let e = evaluate(&p, &recs, &all_passed(&p)).unwrap();
    assert_eq!(e.contextctl.unresolved, 1);
    assert_eq!(e.contextctl.correct.known, 14);
    assert!(e
        .contextctl
        .failures
        .contains(&"typo#1: failed (harness exited 137)".to_string()));
    assert!(reasons(&e)
        .iter()
        .any(|r| r.contains("budget: model tokens: 1 items unreported")));
}

#[test]
fn capabilities_are_claimed_only_for_families_whose_cases_passed() {
    let p = prereg();
    let recs = run(&p, Behaviour::Good, "coding-matrix");
    let mut matrix = all_passed(&p);
    for m in matrix.iter_mut() {
        if m.deployment == "protected-vm" && m.case == "cancel-race" {
            m.status = CaseStatus::Failed;
        }
    }
    matrix.retain(|m| !(m.deployment == "developer-same-account" && m.case == "negation-survives"));
    let e = evaluate(&p, &recs, &matrix).unwrap();
    let row = |f: MatrixFamily, d: &str| {
        e.capabilities
            .iter()
            .find(|c| c.family == f && c.deployment == d)
            .unwrap()
            .clone()
    };
    assert!(!row(MatrixFamily::Workflow, "protected-vm").claimed());
    assert!(row(MatrixFamily::Workflow, "developer-same-account").claimed());
    let semantics = row(MatrixFamily::Semantics, "developer-same-account");
    assert!(!semantics.claimed());
    assert_eq!(semantics.unavailable, vec!["negation-survives".to_string()]);
    assert!(row(MatrixFamily::Storage, "protected-vm").claimed());
    let r = reasons(&e).join("\n");
    assert!(r.contains("matrix Workflow failed in protected-vm"), "{r}");
    assert!(r.contains("matrix Semantics has no passing evidence in developer-same-account"));
}

#[test]
fn the_registration_refuses_what_would_make_the_comparison_unfair() {
    let mut p = prereg();
    p.sample_size = 3;
    p.workload.tasks[2].opened_at = 40;
    p.deployments
        .retain(|d| d.profile == DeploymentProfile::Developer);
    p.deployments[0].label = "laptop".into();
    p.deployments[0].limits.clear();
    p.required_cases
        .retain(|c| c.family != MatrixFamily::Semantics);
    p.claims.clear();
    let issues = p.validate().join("\n");
    for needle in [
        "declared sample size 3 is not the 15 assigned items",
        "task \"typo\" opened at 40 is not after the source cutoff 50",
        "task \"typo\" is out of chronological order",
        "no protected separate-identity deployment is declared",
        "deployment \"laptop\" is a developer profile but its label does not say so",
        "deployment \"laptop\" declares no limits",
        "the matrix has no required Semantics case",
        "no claim is declared",
    ] {
        assert!(issues.contains(needle), "missing {needle:?} in:\n{issues}");
    }
    assert!(evaluate(&p, &[], &[])
        .unwrap_err()
        .starts_with("preregistration refused"));

    // The same harness on every arm, enforced by the manifest.
    let m = Manifest::parse(&manifest_json("harness-2.0")).unwrap();
    let issues: Vec<String> = m.validate().iter().map(|i| i.to_string()).collect();
    assert!(
        issues.iter().any(|i| i.contains("harness mismatch")),
        "{issues:?}"
    );
    // A coding arm needs a role; a role on another kind is refused.
    let m =
        Manifest::parse(&manifest_json("harness-1.0").replace(r#","coding_role":"handoff""#, ""))
            .unwrap();
    let issues: Vec<String> = m.validate().iter().map(|i| i.to_string()).collect();
    assert!(
        issues.iter().any(|i| i.contains("names no coding_role")),
        "{issues:?}"
    );
}

#[test]
fn records_from_another_registration_or_before_it_are_refused() {
    let p = prereg();
    let recs = run(&p, Behaviour::Good, "coding-refuse");
    let mut other = p.clone();
    other.margins.max_authority_regressions = 3;
    assert!(evaluate(&other, &recs, &[])
        .unwrap_err()
        .contains("names preregistration"));
    let mut early = recs.clone();
    early[0].observation.coding.as_mut().unwrap().evaluated_at = 99;
    assert!(evaluate(&p, &early, &[])
        .unwrap_err()
        .contains("not after registration"));
    let mut m = all_passed(&p);
    m[0].deployment = "somewhere-else".into();
    assert!(evaluate(&p, &recs, &m)
        .unwrap_err()
        .contains("undeclared deployment"));
}

#[test]
fn a_coding_arm_without_an_executor_is_unavailable_and_records_nothing() {
    let p = prereg();
    let dir = common::scratch("coding-no-exec");
    let results = dir.join("results.jsonl");
    let router = KindRouter {
        fake: FakeExecutor::new(),
        external: None,
        coding: None,
    };
    let e = run_all(&p.manifest, &router, &results, &RunOptions::default()).unwrap_err();
    assert!(e.to_string().contains("needs a coding executor"), "{e}");
    assert!(forge_eval::runner::read_results(&results, false)
        .unwrap()
        .is_empty());
}

#[test]
fn the_shared_report_shows_coding_measurements_with_their_unknowns() {
    let p = prereg();
    let mut recs = run(&p, Behaviour::Good, "coding-report");
    recs[0].observation.coding.as_mut().unwrap().recovery_secs = None;
    let md = report::render(&p.manifest, &recs).unwrap();
    assert!(md.contains("- coding: continuity"));
    assert!(md.contains("| recovery (secs) | 14 | 1 |"), "{md}");
    // A non-coding manifest renders exactly as before.
    assert!(!report::render(&common::manifest(), &[])
        .unwrap()
        .contains("coding"));
}
