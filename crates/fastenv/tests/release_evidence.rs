//! The release-profile evidence gate (`fastenv::conformance::release`) and its defeat runs.
//! Plan: runtime-grant-profile-release-evidence.
//!
//! The SYNTHETIC record meets every field of the gate. It is a positive control for the refusal
//! check and the base of the defeat runs. It is not evidence of anything: no Native provider serves
//! version 1 and no protected flowd install exists on the development host.
//!
//! The REAL record is the journal fixture's run produced on this host. Owner decision, 31 October
//! 2026: protected proof is not required, so the gate accepts it at its true advisory tier, reports
//! the cases the fixture did not execute as unsupported, and refuses it only when it is labelled
//! protected.

use fastenv::conformance::fixture::JournalFixture;
use fastenv::conformance::foundation::*;
use fastenv::conformance::release::*;
use fastenv::conformance::*;

use ReleaseRefusal as R;

const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";
const KERNEL: &str = "6.8.0-synthetic";

fn kind_of(id: &str) -> CaseKind {
    CATALOG.iter().find(|c| c.id == id).unwrap().kind
}

fn synthetic() -> ReleaseRecord {
    let host = HostInfo {
        kernel: KERNEL.into(),
        arch: "x86_64".into(),
        hostname: "synthetic".into(),
        uid: 1000,
        host_grant: true,
    };
    let results = NATIVE_FOUNDATION
        .requirements
        .iter()
        .map(|r| {
            let kind = kind_of(r.case_id);
            CaseResult {
                id: r.case_id.into(),
                area: "synthetic".into(),
                kind,
                outcome: match kind {
                    CaseKind::Positive => Outcome::Asserted { assertions: 3 },
                    CaseKind::Refusal => Outcome::RefusalVerified { assertions: 3 },
                },
            }
        })
        .collect();
    ReleaseRecord {
        version: RELEASE_EVIDENCE_VERSION,
        head: HEAD.into(),
        base: BASE.into(),
        classification: Classification::Protected,
        runner: Some(RunnerReceipt {
            install_profile: "protected".into(),
            flowd_uid: 990,
            caller_uid: 1000,
            kernel: KERNEL.into(),
            candidate_head: HEAD.into(),
            trunk_base: BASE.into(),
        }),
        coverage: CoverageReceipt {
            foundation_contract_version: FOUNDATION_CONTRACT_VERSION,
            claimed_support: vec![],
        },
        gate_self_granted: false,
        run: FoundationRun {
            head: HEAD.into(),
            base: BASE.into(),
            profile: MATRIX_PROFILE.into(),
            subject: Subject {
                provider: "synthetic-native".into(),
                kind: ProviderKind::Native,
                tier_label: "grant".into(),
                evidence: EvidenceTier::Grant,
                backend_version: 1,
                protected: true,
                host,
            },
            results,
            claimed_profiles: vec![],
        },
    }
}

fn expect() -> ReleaseExpectation {
    ReleaseExpectation {
        head: HEAD.into(),
        base: BASE.into(),
    }
}

fn refusals(rec: &ReleaseRecord) -> Vec<R> {
    RELEASE_GATE.refusals(rec, &expect())
}

#[test]
fn the_gate_is_versioned_and_cites_the_foundation_contract() {
    assert_eq!(RELEASE_GATE.version, 1);
    assert_eq!(RELEASE_GATE.foundation.version, FOUNDATION_CONTRACT_VERSION);
}

#[test]
fn positive_control_synthetic_record_has_no_reason_to_refuse() {
    // A control for the check. It is not acceptance and not evidence.
    assert_eq!(refusals(&synthetic()), vec![]);
}

#[test]
fn defeat_run_wrong_head_is_refused() {
    let mut r = synthetic();
    r.head = "3333333333333333333333333333333333333333".into();
    r.run.head = r.head.clone();
    r.runner.as_mut().unwrap().candidate_head = r.head.clone();
    let out = refusals(&r);
    assert!(
        out.iter().any(|x| matches!(x, R::WrongHead { .. })),
        "{out:?}"
    );
    assert!(out.iter().any(|x| matches!(x, R::RunnerHeadDiffers { .. })));
}

#[test]
fn defeat_run_run_made_at_another_head_than_the_record_claims_is_refused() {
    let mut r = synthetic();
    r.run.head = "3333333333333333333333333333333333333333".into();
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::RunHeadDiffers { .. })));
}

#[test]
fn defeat_run_stale_base_is_refused() {
    let mut r = synthetic();
    r.base = "4444444444444444444444444444444444444444".into();
    r.run.base = r.base.clone();
    r.runner.as_mut().unwrap().trunk_base = r.base.clone();
    let out = refusals(&r);
    assert!(
        out.iter().any(|x| matches!(x, R::StaleBase { .. })),
        "{out:?}"
    );
    assert!(out.iter().any(|x| matches!(x, R::RunnerBaseDiffers { .. })));
}

#[test]
fn defeat_run_missing_expectation_refuses_everything_it_cannot_compare() {
    let out = RELEASE_GATE.refusals(
        &synthetic(),
        &ReleaseExpectation {
            head: String::new(),
            base: " ".into(),
        },
    );
    assert!(out.contains(&R::ExpectedHeadMissing));
    assert!(out.contains(&R::ExpectedBaseMissing));
}

#[test]
fn weaker_tiers_are_accepted_at_their_true_tier_when_labelled_honestly() {
    for (kind, tier, label) in [
        (ProviderKind::Docker, EvidenceTier::Docker, "docker"),
        (
            ProviderKind::LocalLauncher,
            EvidenceTier::LocalLauncher,
            "local-launcher",
        ),
        (ProviderKind::Fixture, EvidenceTier::Fixture, "fixture"),
    ] {
        let mut r = synthetic();
        r.classification = Classification::Advisory;
        r.runner = None;
        r.run.subject.kind = kind;
        r.run.subject.evidence = tier;
        r.run.subject.tier_label = label.into();
        r.run.subject.protected = false;
        r.run.subject.host.host_grant = false;
        let a = RELEASE_GATE.assess(&r, &expect());
        assert_eq!(a.refusals, vec![], "{kind:?}");
        assert!(a.accepted());
        assert_eq!(a.tier, tier);
        assert!(!a.protected, "advisory evidence is never protected");
    }
}

#[test]
fn defeat_run_weaker_tier_relabeled_as_a_higher_tier_is_refused() {
    for (kind, tier) in [
        (ProviderKind::Docker, EvidenceTier::Docker),
        (ProviderKind::LocalLauncher, EvidenceTier::LocalLauncher),
        (ProviderKind::Fixture, EvidenceTier::Fixture),
    ] {
        // Provider kind says weaker, record says grant.
        let mut r = synthetic();
        r.run.subject.kind = kind;
        let out = refusals(&r);
        assert!(
            out.iter().any(|x| matches!(
                x,
                R::Foundation(FoundationRefusal::TierAboveProviderCeiling { .. })
            )),
            "{kind:?}"
        );
        // Tier is honest but the label text says grant.
        let mut r = synthetic();
        r.run.subject.kind = kind;
        r.run.subject.evidence = tier;
        let out = refusals(&r);
        assert!(out.iter().any(|x| matches!(x, R::TierLabelMismatch { .. })));
    }
}

#[test]
fn defeat_run_docker_trusted_and_advisory_records_labelled_protected_are_refused() {
    // Docker/trusted run labelled protected.
    let mut r = synthetic();
    r.run.subject.kind = ProviderKind::Docker;
    r.run.subject.evidence = EvidenceTier::Docker;
    r.run.subject.tier_label = "docker".into();
    let out = refusals(&r);
    assert!(
        out.iter()
            .any(|x| matches!(x, R::FalseProtectedLabel { .. })),
        "{out:?}"
    );
    // Developer-host run labelled protected: not protected, no grant host, developer profile.
    let mut r = synthetic();
    r.run.subject.protected = false;
    r.run.subject.host.host_grant = false;
    r.runner.as_mut().unwrap().install_profile = "developer".into();
    let out = refusals(&r);
    assert!(out
        .iter()
        .any(|x| matches!(x, R::FalseProtectedLabel { .. })));
    assert!(out.contains(&R::RunnerProfileNotProtected {
        recorded: "developer".into()
    }));
    // Protected label with no runner receipt at all.
    let mut r = synthetic();
    r.runner = None;
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::FalseProtectedLabel { .. })));
    // The same evidence labelled honestly as advisory is accepted, and not protected.
    let mut r = synthetic();
    r.run.subject.protected = false;
    r.run.subject.host.host_grant = false;
    r.classification = Classification::Advisory;
    let a = RELEASE_GATE.assess(&r, &expect());
    assert!(a.accepted(), "{:?}", a.refusals);
    assert!(!a.protected);
}

#[test]
fn a_fully_backed_protected_claim_is_reported_protected() {
    let a = RELEASE_GATE.assess(&synthetic(), &expect());
    assert!(a.accepted());
    assert!(a.protected);
    assert_eq!(a.tier, EvidenceTier::Grant);
}

#[test]
fn defeat_run_same_uid_runner_receipt_is_refused() {
    let mut r = synthetic();
    let caller = r.runner.as_ref().unwrap().caller_uid;
    r.runner.as_mut().unwrap().flowd_uid = caller;
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::SharedServiceUid { .. })));
}

#[test]
fn defeat_run_kernel_not_matching_the_runner_is_refused() {
    let mut r = synthetic();
    r.runner.as_mut().unwrap().kernel = "6.1.0-other".into();
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::RunnerKernelDiffers { .. })));
    let mut r = synthetic();
    r.run.subject.host.kernel = "unknown".into();
    r.runner.as_mut().unwrap().kernel = "unknown".into();
    assert!(refusals(&r).contains(&R::Foundation(FoundationRefusal::MissingKernel)));
}

#[test]
fn defeat_run_skipped_prerequisite_is_refused() {
    let mut r = synthetic();
    let res = &mut r.run.results[0];
    res.outcome = Outcome::Skipped {
        reason: "FASTENV_HOST_GRANT unset".into(),
    };
    let id = res.id.clone();
    let out = refusals(&r);
    assert!(out.contains(&R::SkippedPrerequisite {
        case: id,
        reason: "FASTENV_HOST_GRANT unset".into()
    }));
    // A skip is refused by name and is not reported as merely unsupported.
    let a = RELEASE_GATE.assess(&r, &expect());
    assert!(!a.accepted());
    assert!(a.unsupported.is_empty());
}

#[test]
fn defeat_run_missing_case_and_no_assertion_are_refused() {
    let mut r = synthetic();
    r.run.results.pop();
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::Foundation(FoundationRefusal::MissingCase { .. }))));
    let mut r = synthetic();
    r.run.results[0].outcome = Outcome::Asserted { assertions: 0 };
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::Foundation(FoundationRefusal::NoAssertions { .. }))));
}

#[test]
fn defeat_run_self_granted_gate_is_refused() {
    let mut r = synthetic();
    r.gate_self_granted = true;
    assert!(refusals(&r).contains(&R::GateSelfGranted));
}

#[test]
fn defeat_run_complete_support_claims_are_refused() {
    for p in NATIVE_FOUNDATION.never_claimed_profiles {
        let mut r = synthetic();
        r.coverage.claimed_support = vec![(*p).into()];
        assert!(refusals(&r).contains(&R::CompleteSupportClaimed {
            profile: (*p).into()
        }));
    }
}

#[test]
fn defeat_run_wrong_contract_versions_are_refused() {
    let mut r = synthetic();
    r.version = 0;
    r.coverage.foundation_contract_version = 0;
    let out = refusals(&r);
    assert!(out
        .iter()
        .any(|x| matches!(x, R::RecordVersionMismatch { .. })));
    assert!(out
        .iter()
        .any(|x| matches!(x, R::FoundationContractVersionMismatch { .. })));
}

fn real_fixture_record(classification: Classification) -> ReleaseRecord {
    let f = JournalFixture::new().advertising(MATRIX_PROFILE);
    let report = run_profile(&f, MATRIX_PROFILE);
    let mut rec = synthetic();
    rec.run = FoundationRun::from_report(&report, HEAD, BASE);
    rec.classification = classification;
    rec.runner = None;
    rec
}

#[test]
fn a_real_advisory_record_from_this_host_is_accepted_at_tier_advisory() {
    // Real execution of the suite through the only provider that serves it: the journal fixture.
    let rec = real_fixture_record(Classification::Advisory);
    let a = RELEASE_GATE.assess(&rec, &expect());
    eprintln!(
        "tier {:?} protected {} unsupported {:?} refusals {:?}",
        a.tier, a.protected, a.unsupported, a.refusals
    );
    assert_eq!(a.refusals, vec![]);
    assert!(a.accepted());
    assert_eq!(a.tier, EvidenceTier::Fixture);
    assert!(!a.protected);
    // Whatever the fixture did not execute is unsupported, not passed.
    for case in &a.unsupported {
        assert!(NATIVE_FOUNDATION
            .requirements
            .iter()
            .any(|r| r.case_id == *case));
    }
}

#[test]
fn defeat_run_the_real_fixture_record_labelled_protected_is_refused() {
    let rec = real_fixture_record(Classification::Protected);
    let out = refusals(&rec);
    assert!(
        out.iter()
            .any(|x| matches!(x, R::FalseProtectedLabel { .. })),
        "{out:?}"
    );
}

#[test]
fn defeat_run_a_real_record_at_another_head_is_refused() {
    let mut rec = real_fixture_record(Classification::Advisory);
    rec.run.head = "5555555555555555555555555555555555555555".into();
    assert!(refusals(&rec)
        .iter()
        .any(|x| matches!(x, R::RunHeadDiffers { .. })));
}
