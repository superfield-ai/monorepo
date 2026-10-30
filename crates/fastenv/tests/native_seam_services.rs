//! The integrated native foundation (`fastenv::native_foundation`). Plan: fastenv-seam-services.
//!
//! REAL: a `wire_server::Server` is opened in process on a real journal, ledger and recovery pass, with
//! the cgroup fixture host. `observe` reads that server. It is advisory wiring evidence: no process is
//! launched, no grant host is used, and nothing here is grant-tier proof.
//! SYNTHETIC: the all-wired observation and the hand-built run are positive controls for `accept` and
//! the base of the defeat runs. They are not evidence of anything.

use std::sync::Arc;

use fastenv::conformance::foundation::*;
use fastenv::conformance::*;
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::native_foundation::*;
use fastenv::wire_server::{self, fixture};

fn open(
    tag: &str,
    tweak: impl FnOnce(&mut wire_server::Config),
) -> (tempfile::TempDir, Arc<wire_server::Server>) {
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix(&format!("fe-seam-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let host = fixture::Host::new(&tmp.path().join("host")).unwrap();
    let job = tmp.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        tmp.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    tweak(&mut cfg);
    let launcher = Arc::new(PlainHold {
        dir: job,
        defeat: None,
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap();
    (tmp, server)
}

fn wiring(o: &Observation, i: Integration) -> &Wiring {
    &o.integrations.iter().find(|(x, _)| *x == i).unwrap().1
}

fn all_wired() -> Observation {
    Observation {
        integrations: Integration::ALL
            .iter()
            .map(|&i| {
                (
                    i,
                    Wiring::Wired {
                        evidence: "advisory",
                    },
                )
            })
            .collect(),
        advertised_profiles: vec![],
    }
}

fn synthetic_run() -> FoundationRun {
    let results = NATIVE_FOUNDATION
        .requirements
        .iter()
        .map(|r| {
            let kind = CATALOG.iter().find(|c| c.id == r.case_id).unwrap().kind;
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
        head: "1".repeat(40),
        base: "2".repeat(40),
        profile: MATRIX_PROFILE.into(),
        subject: Subject {
            provider: "synthetic-native".into(),
            kind: ProviderKind::Native,
            tier_label: "grant".into(),
            evidence: EvidenceTier::Grant,
            backend_version: 1,
            protected: true,
            host: HostInfo {
                kernel: "6.8.0-synthetic".into(),
                arch: "x86_64".into(),
                hostname: "synthetic".into(),
                uid: 1000,
                host_grant: true,
            },
        },
        results,
        claimed_profiles: vec![],
    }
}

#[test]
fn a_real_server_is_observed_and_only_what_it_serves_is_published() {
    let (_t, s) = open("plain", |c| c.profiles = vec![]);
    let o = observe(&s);
    for i in [
        Integration::AuthenticatedClient,
        Integration::LifecycleJournal,
        Integration::Streams,
        Integration::Cleanup,
    ] {
        assert!(wiring(&o, i).is_wired(), "{i:?}");
    }
    // No ceiling, no relay: refused by name, never inferred.
    for i in [
        Integration::ControllerReservations,
        Integration::NetworkAndHealth,
        Integration::AuthorizedImages,
        Integration::FencedVolumes,
        Integration::Telemetry,
    ] {
        assert!(!wiring(&o, i).is_wired(), "{i:?}");
    }
    let p = publish(&o);
    assert!(p.supported.iter().all(|(_, e)| *e == "advisory"));
    assert_eq!(p.supported.len(), 4);
    for prof in NATIVE_FOUNDATION.never_claimed_profiles {
        assert!(p
            .refused
            .iter()
            .any(|(n, _)| n == &format!("profile:{prof}")));
        assert!(!p.supported.iter().any(|(n, _)| n.contains(prof)));
    }
}

#[test]
fn a_replica_ceiling_wires_controller_reservations() {
    let (_t, s) = open("ceil", |c| {
        c.worker_max.insert("render".into(), 2);
    });
    assert!(wiring(&observe(&s), Integration::ControllerReservations).is_wired());
}

#[test]
fn the_real_server_with_the_journal_fixture_run_is_refused() {
    let (_t, s) = open("refuse", |c| c.profiles = vec![]);
    let f = fastenv::conformance::fixture::JournalFixture::new().advertising(MATRIX_PROFILE);
    let report = run_profile(&f, MATRIX_PROFILE);
    let run = FoundationRun::from_report(&report, "unrecorded", "main");
    let r = accept(&NATIVE_FOUNDATION, &observe(&s), &run);
    for i in [
        Integration::AuthorizedImages,
        Integration::FencedVolumes,
        Integration::Telemetry,
    ] {
        assert!(
            r.iter().any(|x| matches!(x, AcceptanceRefusal::IntegrationUnwired { integration, .. } if *integration == i)),
            "{i:?}"
        );
    }
    assert!(r.iter().any(|x| matches!(
        x,
        AcceptanceRefusal::Run(FoundationRefusal::NotNativeProvider { .. })
    )));
}

#[test]
fn a_default_server_advertising_native_worker_is_forged_completeness() {
    let (_t, s) = open("forge", |_| {});
    assert!(observe(&s)
        .advertised_profiles
        .contains(&"native-worker".to_owned()));
    let r = accept(&NATIVE_FOUNDATION, &observe(&s), &synthetic_run());
    assert!(r.contains(&AcceptanceRefusal::ProfileAdvertised {
        profile: "native-worker".into()
    }));
}

#[test]
fn control_every_integration_and_a_satisfying_run_has_no_reason_to_refuse() {
    assert_eq!(
        accept(&NATIVE_FOUNDATION, &all_wired(), &synthetic_run()),
        vec![]
    );
}

#[test]
fn defeat_run_an_omitted_integration_fails_foundation_acceptance() {
    for omit in Integration::ALL {
        let mut o = all_wired();
        o.integrations.retain(|(i, _)| *i != omit);
        assert_eq!(
            accept(&NATIVE_FOUNDATION, &o, &synthetic_run()),
            vec![AcceptanceRefusal::IntegrationMissing { integration: omit }],
            "{omit:?}"
        );
    }
}

#[test]
fn defeat_run_forged_profile_completeness_fails_foundation_acceptance() {
    let mut o = all_wired();
    o.advertised_profiles = vec!["ci-isolated".into()];
    assert_eq!(
        accept(&NATIVE_FOUNDATION, &o, &synthetic_run()),
        vec![AcceptanceRefusal::ProfileAdvertised {
            profile: "ci-isolated".into()
        }]
    );
    let mut run = synthetic_run();
    run.claimed_profiles = vec!["native-worker".into()];
    assert_eq!(
        accept(&NATIVE_FOUNDATION, &all_wired(), &run),
        vec![AcceptanceRefusal::Run(
            FoundationRefusal::DownstreamProfileClaimed {
                profile: "native-worker".into()
            }
        )]
    );
}
