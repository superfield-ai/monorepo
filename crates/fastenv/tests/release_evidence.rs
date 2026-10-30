//! The release-profile evidence gate (`fastenv::conformance::release`) and its defeat runs.
//! Plan: runtime-grant-profile-release-evidence.
//!
//! The SYNTHETIC record meets every field of the gate. It is a positive control for the refusal
//! check and the base of the defeat runs. It is not evidence of anything: no Native provider serves
//! version 1 and no protected flowd install exists on the development host.
//!
//! The REAL record is the journal fixture's run, submitted as native protected evidence. The gate
//! refuses it. That refusal is the honest state today.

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
        runner: RunnerReceipt {
            install_profile: "protected".into(),
            flowd_uid: 990,
            caller_uid: 1000,
            kernel: KERNEL.into(),
            candidate_head: HEAD.into(),
            trunk_base: BASE.into(),
        },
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
    r.runner.candidate_head = r.head.clone();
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
    r.runner.trunk_base = r.base.clone();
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
fn defeat_run_weaker_tier_relabeled_as_grant_is_refused() {
    for (kind, tier) in [
        (ProviderKind::Docker, EvidenceTier::Docker),
        (ProviderKind::LocalLauncher, EvidenceTier::LocalLauncher),
        (ProviderKind::Fixture, EvidenceTier::Fixture),
    ] {
        // Honest weaker tier.
        let mut r = synthetic();
        r.run.subject.kind = kind;
        r.run.subject.evidence = tier;
        let out = refusals(&r);
        assert!(
            out.contains(&R::Foundation(FoundationRefusal::NotNativeProvider {
                recorded: kind
            })),
            "{kind:?}"
        );
        assert!(
            out.contains(&R::Foundation(FoundationRefusal::TierBelowGrant {
                recorded: tier
            }))
        );
        assert!(out.iter().any(|x| matches!(x, R::TierLabelMismatch { .. })));
        // Weaker provider relabeled as grant.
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
    }
}

#[test]
fn defeat_run_docker_trusted_and_advisory_records_are_refused_as_protected() {
    for c in [Classification::DockerTrusted, Classification::Advisory] {
        let mut r = synthetic();
        r.classification = c;
        assert!(refusals(&r).contains(&R::NotClassifiedProtected { recorded: c }));
    }
    // Developer-host run: not protected, no grant host, developer install profile.
    let mut r = synthetic();
    r.classification = Classification::Advisory;
    r.run.subject.protected = false;
    r.run.subject.host.host_grant = false;
    r.runner.install_profile = "developer".into();
    let out = refusals(&r);
    assert!(out.contains(&R::Foundation(FoundationRefusal::NotProtected)));
    assert!(out.contains(&R::Foundation(FoundationRefusal::GrantHostAbsent)));
    assert!(out.contains(&R::RunnerProfileNotProtected {
        recorded: "developer".into()
    }));
}

#[test]
fn defeat_run_same_uid_runner_receipt_is_refused() {
    let mut r = synthetic();
    r.runner.flowd_uid = r.runner.caller_uid;
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::SharedServiceUid { .. })));
}

#[test]
fn defeat_run_kernel_not_matching_the_runner_is_refused() {
    let mut r = synthetic();
    r.runner.kernel = "6.1.0-other".into();
    assert!(refusals(&r)
        .iter()
        .any(|x| matches!(x, R::RunnerKernelDiffers { .. })));
    let mut r = synthetic();
    r.run.subject.host.kernel = "unknown".into();
    r.runner.kernel = "unknown".into();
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
    assert!(out
        .iter()
        .any(|x| matches!(x, R::Foundation(FoundationRefusal::NotExecuted { .. }))));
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

#[test]
fn the_real_fixture_run_submitted_as_native_protected_evidence_is_refused() {
    // Real execution of the suite through the only provider that serves it. Advisory fixture tier.
    let f = JournalFixture::new().advertising(MATRIX_PROFILE);
    let report = run_profile(&f, MATRIX_PROFILE);
    let mut rec = synthetic();
    rec.run = FoundationRun::from_report(&report, HEAD, BASE);
    // The submitter relabels everything it can: classification, install profile, claimed tier text.
    rec.classification = Classification::Protected;
    rec.runner.kernel = rec.run.subject.host.kernel.clone();
    let out = refusals(&rec);
    assert!(!out.is_empty());
    assert!(
        out.contains(&R::Foundation(FoundationRefusal::NotNativeProvider {
            recorded: ProviderKind::Fixture
        }))
    );
    assert!(out.contains(&R::Foundation(FoundationRefusal::NotProtected)));
    assert!(out.iter().any(|x| matches!(x, R::TierLabelMismatch { .. })
        || matches!(x, R::Foundation(FoundationRefusal::TierBelowGrant { .. }))));
}
