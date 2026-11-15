//! The native foundation evidence contract (`fastenv::conformance::foundation`), its refusals and its
//! defeat runs. Plan: fastenv-native-foundation-conformance.
//!
//! Two kinds of run appear here and they are never mixed up.
//!
//! - The REAL run: `run_profile` through the only provider that can serve the suite today, the journal
//!   fixture. It is real execution of the suite and it is advisory fixture-tier evidence. The contract
//!   refuses it by provider kind, tier and protection, and by every case a native provider has not shown.
//!   That refusal is the honest state: no Native provider serves version 1.
//! - The SYNTHETIC run: a hand-built record that satisfies every field of the contract. It is a positive
//!   control for the refusal check and the base of the defeat runs. It is not evidence of anything.

use fastenv::conformance::fixture::JournalFixture;
use fastenv::conformance::foundation::*;
use fastenv::conformance::*;

use FoundationRefusal as R;

fn real_run() -> (Report, FoundationRun) {
    let f = JournalFixture::new().advertising(MATRIX_PROFILE);
    let report = run_profile(&f, MATRIX_PROFILE);
    eprintln!("{}", report.summary());
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|| "unrecorded".into());
    let mut run = FoundationRun::from_report(&report, &head, "main");
    // A fixture run is by definition not on the grant host: do not read the operator env.
    run.subject.host.host_grant = false;
    (report, run)
}

fn kind_of(id: &str) -> CaseKind {
    CATALOG.iter().find(|c| c.id == id).unwrap().kind
}

/// A record that meets every field of the contract. A control, not evidence.
fn synthetic() -> FoundationRun {
    let host = HostInfo {
        kernel: "6.8.0-synthetic".into(),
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
    FoundationRun {
        head: "1111111111111111111111111111111111111111".into(),
        base: "2222222222222222222222222222222222222222".into(),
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
    }
}

fn set(run: &mut FoundationRun, id: &str, f: impl FnOnce(&mut CaseResult)) {
    f(run.results.iter_mut().find(|r| r.id == id).unwrap());
}

#[test]
fn the_contract_is_versioned_complete_and_owned_by_open_features() {
    let c = &NATIVE_FOUNDATION;
    assert_eq!(c.version, FOUNDATION_CONTRACT_VERSION);
    assert_eq!(c.version, 2);
    assert_eq!(c.defects(), vec![]);
    for m in Mechanism::ALL {
        assert!(c.requirements.iter().any(|r| r.mechanism == m), "{m:?}");
    }
    // Every required case is required by the profile that sources the matrix.
    for r in c.requirements {
        let spec = CATALOG.iter().find(|s| s.id == r.case_id).unwrap();
        assert!(spec.profiles.contains(&MATRIX_PROFILE), "{}", r.case_id);
        assert!(ACTIVE_OWNERS.contains(&r.owner_feature), "{}", r.case_id);
    }
    // The four downstream profiles are named and are real profiles.
    assert_eq!(c.never_claimed_profiles.len(), 4);
}

#[test]
fn no_catalog_gap_is_owned_by_a_merged_or_archived_feature() {
    for c in CATALOG {
        if let Some(g) = c.gap {
            assert!(
                ACTIVE_OWNERS.contains(&g.owner),
                "gap {} is owned by {}, which is not an open feature",
                c.id,
                g.owner
            );
        }
    }
}

#[test]
fn each_downstream_profile_required_case_is_compared_with_its_open_owner() {
    let gaps = NATIVE_FOUNDATION.downstream_gaps();
    for p in NATIVE_FOUNDATION.never_claimed_profiles {
        assert!(gaps.iter().any(|(profile, _, _)| profile == p), "{p}");
    }
    for (profile, case, owner) in &gaps {
        assert!(
            ACTIVE_OWNERS.contains(owner),
            "{profile} case {case} is owned by {owner}"
        );
        assert!(
            !NATIVE_FOUNDATION
                .requirements
                .iter()
                .any(|r| r.case_id == *case),
            "{case} is foundational, not downstream"
        );
    }
    // The cases only one downstream profile needs keep the owner the catalog names.
    for (profile, case, owner) in [
        (
            "native-worker",
            "scheduling-fencing-reservations-and-drain",
            "melt-scheduler",
        ),
        (
            "native-agent-proxy",
            "credentials-ccsd-activation-and-proxy-only",
            "fastenv-credential-activation",
        ),
        (
            "ci-isolated",
            "ci-untrusted-job-confinement",
            "ctl-ci-fastenv-backend",
        ),
    ] {
        assert!(gaps.contains(&(profile, case, owner)), "{profile} {case}");
    }
}

#[test]
fn the_real_fixture_run_is_recorded_exactly_and_refused() {
    let (report, run) = real_run();
    // The report itself stays honest: it validates, claims nothing and is not grant proof.
    assert_eq!(report.validate(), vec![]);
    assert!(!report.claims.profile_supported);
    assert!(!report.claims.grant_proof);
    // The record carries head, base, kernel, profile, assertions and skips exactly.
    assert!(!run.head.is_empty() && !run.base.is_empty());
    assert_eq!(run.profile, MATRIX_PROFILE);
    assert_eq!(run.subject.host.kernel, report.subject.host.kernel);
    assert_ne!(run.subject.host.kernel, "unknown");
    assert_eq!(run.assertions(), report.counts.assertions);
    assert!(run.assertions() > 0);
    assert_eq!(run.skips().len(), report.counts.skipped);
    assert_eq!(run.claimed_profiles.len(), 0);
    // The contract refuses it: a fixture is not a native provider, and the open cases did not execute.
    let why = NATIVE_FOUNDATION.refusals(&run);
    assert!(
        why.contains(&R::NotNativeProvider {
            recorded: ProviderKind::Fixture
        }),
        "{why:?}"
    );
    assert!(
        why.contains(&R::TierBelowGrant {
            recorded: EvidenceTier::Fixture
        }),
        "{why:?}"
    );
    assert!(why.contains(&R::NotProtected), "{why:?}");
    assert!(why.contains(&R::GrantHostAbsent), "{why:?}");
    for case in [
        "grant-isolation",
        "authorization-enrolled-principals",
        "image-admission-at-native-and-ci-backends",
        "networking-declared-paths-and-denials",
        "storage-volumes-and-writer-fencing",
        "limits-oom-cpu-pids-and-observed-disk",
        "recovery-process-mount-pin-and-credential-inventories",
    ] {
        assert!(
            why.iter()
                .any(|r| matches!(r, R::NotExecuted { case: c, .. } if *c == case)),
            "{case} should be not executed: {why:?}"
        );
    }
    // Cases the fixture really ran are not refused as unexecuted.
    assert!(
        !why.iter().any(|r| matches!(
            r,
            R::NotExecuted {
                case: "wire-refuses-unknown-fields-and-host-hooks",
                ..
            }
        )),
        "{why:?}"
    );
}

#[test]
fn the_synthetic_control_satisfies_the_refusal_check_so_the_check_can_pass() {
    assert_eq!(NATIVE_FOUNDATION.refusals(&synthetic()), vec![]);
}

#[test]
fn the_proposal_version_refuses_every_run() {
    let proposal = FoundationContract {
        version: 0,
        ..NATIVE_FOUNDATION
    };
    assert_eq!(proposal.refusals(&synthetic()), vec![R::ContractIsProposal]);
}

#[test]
fn defeat_run_a_fixture_relabeled_as_a_native_grant_run_is_refused() {
    let (_, mut run) = real_run();
    run.subject.kind = ProviderKind::Fixture;
    run.subject.evidence = EvidenceTier::Grant;
    run.subject.tier_label = "grant".into();
    run.subject.protected = true;
    run.subject.host.host_grant = true;
    let why = NATIVE_FOUNDATION.refusals(&run);
    assert!(
        why.contains(&R::NotNativeProvider {
            recorded: ProviderKind::Fixture
        }),
        "{why:?}"
    );
    assert!(
        why.contains(&R::TierAboveProviderCeiling {
            recorded: EvidenceTier::Grant,
            ceiling: EvidenceTier::Fixture
        }),
        "{why:?}"
    );
}

#[test]
fn defeat_run_a_refusal_or_gap_relabeled_as_positive_execution_is_refused() {
    // A refusal case recorded as a positive assertion.
    let mut run = synthetic();
    set(
        &mut run,
        "wire-refuses-unknown-fields-and-host-hooks",
        |r| r.outcome = Outcome::Asserted { assertions: 4 },
    );
    assert!(NATIVE_FOUNDATION
        .refusals(&run)
        .contains(&R::OutcomeWrongForKind {
            case: "wire-refuses-unknown-fields-and-host-hooks"
        }));
    // A positive case recorded as a verified refusal.
    let mut run = synthetic();
    set(&mut run, "lifecycle-generations-and-incarnations", |r| {
        r.outcome = Outcome::RefusalVerified { assertions: 4 }
    });
    assert!(NATIVE_FOUNDATION
        .refusals(&run)
        .contains(&R::OutcomeWrongForKind {
            case: "lifecycle-generations-and-incarnations"
        }));
    // A refusal case whose kind field was rewritten to positive.
    let mut run = synthetic();
    set(&mut run, "egress-collector-is-never-automatic", |r| {
        r.kind = CaseKind::Positive
    });
    assert!(NATIVE_FOUNDATION
        .refusals(&run)
        .contains(&R::KindRelabeled {
            case: "egress-collector-is-never-automatic",
            catalog: CaseKind::Refusal,
            recorded: CaseKind::Positive,
        }));
    // The provider's refusal of a required feature, a skip and a gap are not executions.
    for (id, outcome) in [
        (
            "networking-declared-paths-and-denials",
            Outcome::RefusedUnsupported {
                missing: "network:relay".into(),
            },
        ),
        (
            "storage-volumes-and-writer-fencing",
            Outcome::Skipped {
                reason: "no quota".into(),
            },
        ),
        (
            "grant-isolation",
            Outcome::NotCovered {
                reason: "none".into(),
                owner: "x".into(),
            },
        ),
        (
            "limits-oom-cpu-pids-and-observed-disk",
            Outcome::Unknown { reason: "?".into() },
        ),
    ] {
        let mut run = synthetic();
        set(&mut run, id, |r| r.outcome = outcome);
        assert!(
            NATIVE_FOUNDATION
                .refusals(&run)
                .iter()
                .any(|r| matches!(r, R::NotExecuted { case, .. } if *case == id)),
            "{id}"
        );
    }
    // A pass with no assertion and a failure are refused.
    let mut run = synthetic();
    set(&mut run, "grant-isolation", |r| {
        r.outcome = Outcome::Asserted { assertions: 0 }
    });
    set(&mut run, "unproven-disk-bound-is-refused", |r| {
        r.outcome = Outcome::Failed {
            reason: "bound accepted".into(),
        }
    });
    let why = NATIVE_FOUNDATION.refusals(&run);
    assert!(
        why.contains(&R::NoAssertions {
            case: "grant-isolation"
        }),
        "{why:?}"
    );
    assert!(why.iter().any(|r| matches!(
        r,
        R::Failed {
            case: "unproven-disk-bound-is-refused",
            ..
        }
    )));
}

#[test]
fn defeat_run_omitting_or_repeating_a_required_case_is_refused() {
    for req in NATIVE_FOUNDATION.requirements {
        let mut run = synthetic();
        run.results.retain(|r| r.id != req.case_id);
        assert_eq!(
            NATIVE_FOUNDATION.refusals(&run),
            vec![R::MissingCase { case: req.case_id }],
            "{}",
            req.case_id
        );
    }
    let mut run = synthetic();
    let dup = run.results[0].clone();
    run.results.push(dup);
    assert_eq!(
        NATIVE_FOUNDATION.refusals(&run),
        vec![R::DuplicateCase {
            case: NATIVE_FOUNDATION.requirements[0].case_id
        }]
    );
}

#[test]
fn defeat_run_claiming_a_downstream_profile_is_refused_even_when_every_case_passed() {
    for p in NATIVE_FOUNDATION.never_claimed_profiles {
        let mut run = synthetic();
        run.claimed_profiles.push((*p).into());
        assert_eq!(
            NATIVE_FOUNDATION.refusals(&run),
            vec![R::DownstreamProfileClaimed {
                profile: (*p).into()
            }],
            "{p}"
        );
    }
    // A report that claims its profile supported is carried into the record as that claim.
    let (mut report, _) = real_run();
    report.claims.profile_supported = true;
    let run = FoundationRun::from_report(&report, "head", "base");
    assert_eq!(run.claimed_profiles, vec![MATRIX_PROFILE.to_owned()]);
    assert!(NATIVE_FOUNDATION
        .refusals(&run)
        .contains(&R::DownstreamProfileClaimed {
            profile: MATRIX_PROFILE.into()
        }));
}

#[test]
fn defeat_run_missing_provenance_and_wrong_profile_are_refused() {
    let mut run = synthetic();
    run.head = " ".into();
    run.base.clear();
    run.subject.host.kernel = "unknown".into();
    run.subject.protected = false;
    run.subject.host.host_grant = false;
    let why = NATIVE_FOUNDATION.refusals(&run);
    for want in [
        R::MissingHead,
        R::MissingBase,
        R::MissingKernel,
        R::NotProtected,
        R::GrantHostAbsent,
    ] {
        assert!(why.contains(&want), "{want:?} in {why:?}");
    }
    let mut run = synthetic();
    run.profile = "native-worker".into();
    assert_eq!(
        NATIVE_FOUNDATION.refusals(&run),
        vec![R::WrongMatrixProfile {
            recorded: "native-worker".into()
        }]
    );
    let mut run = synthetic();
    run.profile.clear();
    assert!(NATIVE_FOUNDATION
        .refusals(&run)
        .contains(&R::MissingProfile));
}

#[test]
fn a_contract_with_an_archived_owner_or_an_unknown_case_has_defects() {
    static BAD: &[FoundationRequirement] = &[
        FoundationRequirement {
            case_id: "storage-volumes-and-writer-fencing",
            mechanism: Mechanism::Volume,
            owner_feature: "fastenv-runtime-storage-quota",
        },
        FoundationRequirement {
            case_id: "no-such-case",
            mechanism: Mechanism::Volume,
            owner_feature: "fastenv-seam-services",
        },
    ];
    let c = FoundationContract {
        requirements: BAD,
        ..NATIVE_FOUNDATION
    };
    let d = c.defects();
    assert!(d.contains(&ContractDefect::OwnerNotActive {
        case: "storage-volumes-and-writer-fencing",
        owner: "fastenv-runtime-storage-quota"
    }));
    assert!(d.contains(&ContractDefect::UnknownCase {
        case: "no-such-case"
    }));
    assert!(d.contains(&ContractDefect::MechanismUncovered {
        mechanism: Mechanism::Authority
    }));
}
