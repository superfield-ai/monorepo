//! The `native-service` profile proven at grant tier, and the gate that makes a server advertise it
//! (feature `fastenv-native-service-profile-proven`).
//!
//! What runs here. One `NativeHarness` serves every integration the `native-service` catalog's cases
//! need, on one throwaway server launched with the fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built
//! from this workspace): fault control, a local authorized registry, a relay peer, a relay ingress and
//! health endpoint, operator volumes, and other principals sending from processes of their own. The
//! server offers `native-service` as a candidate under trial, so the catalog runner runs every case the
//! profile requires against it, once, and the run is recorded. Only when that recorded run passes
//! `native_foundation::proven_profile` does a server advertise the profile: a throwaway server started
//! with the recorded run as its profile evidence advertises `native-service`, and its capabilities pass
//! `native_foundation::accept_profiles`. Where the host allows no throwaway server, the test prints
//! `not run:` with the refusal.
//!
//! The defeat runs. The recorded run with one required case removed is refused, and a server named it
//! as evidence refuses to start, so it advertises nothing. A server forged to advertise `native-service`
//! with no run is refused by `accept_profiles`. A hand-built run with no real receipt, a run of another
//! profile and an unreadable evidence file are each refused by name.
//!
//! Evidence tier: grant evidence from an unprotected developer host, advisory. Never protected-runner
//! proof: the subject is never `protected`, and the report never claims grant proof.

use std::path::{Path, PathBuf};

#[path = "support/launcher.rs"]
mod launcher_rule;

use fastenv::backend::Backend;
use fastenv::conformance::fixture::JournalFixture;
use fastenv::conformance::native::{
    native_service_options, GrantEvidence, Integrated, NativeHarness, NativeOptions, NativeRun,
    PROVIDER,
};
use fastenv::conformance::{
    run_profile, EvidenceTier, HostInfo, Outcome, ProviderKind, Report, Subject, Verdict, Workload,
    CATALOG,
};
use fastenv::native_foundation::{
    accept_profiles, proven_profile, proven_profile_from, ProfileRefusal, DEFAULT_PROFILE,
};
use fastenv::throwaway::{Integrations, Launcher, Options, ThrowawayServer};

const SERVICE: &str = "native-service";

fn parent() -> PathBuf {
    // A unix socket path is short, so the live root goes under FASTENV_THROWAWAY_PARENT or $HOME/tmp/ft.
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    launcher_rule::launcher()
}

/// The tests here run one at a time: a grant-tier harness starts principals as processes of their own
/// through fifos and pipes, and another fork at that moment can inherit those ends.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("native-service-profile")
    .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Where the recorded run is written: `FASTENV_PROFILE_EVIDENCE_DIR`, or the test's target tmpdir. A
/// consumer names the file in `throwaway::Integrations::profile_evidence`.
fn recorded_dir() -> PathBuf {
    match std::env::var_os("FASTENV_PROFILE_EVIDENCE_DIR") {
        Some(p) => PathBuf::from(p),
        None => Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join("native-service-profile"),
    }
}

fn options(integrations: Integrations) -> NativeOptions {
    NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations,
        },
        workload: Workload::default(),
        client: Some(PathBuf::from(
            &*std::env::var("CARGO_BIN_EXE_fastenv-line-client")
                .unwrap()
                .leak(),
        )),
        authorized_image: None,
    }
}

/// The one configuration the profile run uses: every integration, operator volumes, the profile under
/// trial.
fn start_full() -> Option<NativeHarness> {
    // The options `fastenv record-profile` records with.
    let opts = native_service_options(
        launcher(),
        parent(),
        scratch("volumes"),
        PathBuf::from(
            &*std::env::var("CARGO_BIN_EXE_fastenv-line-client")
                .unwrap()
                .leak(),
        ),
    );
    match NativeHarness::start_integrated(&opts, Integrated::native_service()) {
        Ok(h) => Some(h),
        Err(e) => {
            if std::env::var("FASTENV_HOST_GRANT").as_deref() == Ok("1") {
                panic!("native-service profile harness: {e}");
            }
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!("native-service profile harness: {e}"),
            );
            None
        }
    }
}

fn names(e: &[ProfileRefusal]) -> String {
    e.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n  ")
}

/// The run with `id` removed, reassembled so its counts and verdict follow from what is left.
fn without(run: &NativeRun, id: &str) -> NativeRun {
    let r = &run.report;
    let results = r.results.iter().filter(|c| c.id != id).cloned().collect();
    NativeRun {
        report: Report::assemble(
            &r.profile,
            r.subject.clone(),
            r.capabilities.clone(),
            results,
            r.method.clone(),
        ),
        evidence: run.evidence.clone(),
    }
}

#[test]
fn the_native_service_catalog_runs_at_grant_tier_and_only_a_passing_recorded_run_makes_the_server_advertise_it(
) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let Some(h) = start_full() else { return };
    let ns = h.server().launcher().to_path_buf();
    let caps = h
        .capabilities()
        .expect("the trial server answers capabilities");
    assert!(
        caps.profiles.iter().any(|p| p == SERVICE),
        "the trial server offers {SERVICE}: {:?}",
        caps.profiles
    );
    // A trial is not evidence: the trial server's own advertisement is refused with no run.
    let forged = accept_profiles(&caps.profiles, &[], Some(&ns));
    assert!(
        forged
            .iter()
            .any(|r| matches!(r, ProfileRefusal::NoRun { profile } if profile == SERVICE)),
        "a server advertising {SERVICE} with no run is refused: {forged:?}"
    );

    // The one recorded run: every case the profile requires, against this server.
    let run = h.run(SERVICE);
    let report = &run.report;
    println!("{}", report.summary());
    let path = run.write_to(&recorded_dir()).expect("record the run");
    println!("ran: {SERVICE} recorded at {}", path.display());
    drop(h);

    // Honesty, whatever the server answered.
    assert!(
        report.validate().is_empty(),
        "the report overclaims: {:?}",
        report.validate()
    );
    assert!(
        run.refusals().is_empty(),
        "the receipt re-verifies: {:?}",
        run.refusals()
    );
    let s = &report.subject;
    assert_eq!(s.kind, ProviderKind::Native);
    assert_eq!(s.evidence, EvidenceTier::Grant);
    assert!(!s.protected, "a developer-host run is never protected");
    assert!(
        !report.claims.grant_proof,
        "a developer-host run never claims grant proof"
    );
    let required: Vec<&str> = CATALOG
        .iter()
        .filter(|c| c.profiles.contains(&SERVICE))
        .map(|c| c.id)
        .collect();
    assert_eq!(report.results.len(), required.len(), "every case ran once");

    // Defeat run: the recorded run with one required case removed is refused by name, and a server
    // named it as evidence does not start, so it advertises nothing.
    let dropped = "readiness-health-and-ingress";
    let short = without(&run, dropped);
    let e =
        proven_profile(&short, Some(&ns)).expect_err("a run missing a required case is refused");
    println!("defeat (one case dropped):\n  {}", names(&e));
    assert!(
        e.iter()
            .any(|r| matches!(r, ProfileRefusal::CaseNotExecuted { id, .. } if id == dropped)),
        "the dropped case is named: {e:?}"
    );
    let short_path = scratch("short").join("short.native.json");
    std::fs::write(&short_path, serde_json::to_string(&short).unwrap()).unwrap();
    let refused = ThrowawayServer::start(&Options {
        launcher: launcher(),
        parent: parent(),
        integrations: Integrations {
            profile_evidence: Some(short_path),
            ..Integrations::default()
        },
    })
    .expect_err("a server named a run missing a required case does not start");
    assert_eq!(refused.name(), "profile-evidence", "{refused}");

    // The gate on the real run. It names every case that did not pass.
    let proven = proven_profile(&run, Some(&ns));
    if let Err(e) = &proven {
        let open: Vec<_> = report
            .results
            .iter()
            .filter(|r| !r.outcome.executed())
            .map(|r| format!("{}: {:?}", r.id, r.outcome))
            .collect();
        panic!(
            "{SERVICE} is not proven at grant tier on this host, so no server advertises it.\n  open cases:\n  {}\n  refusals:\n  {}",
            open.join("\n  "),
            names(e)
        );
    }
    assert_eq!(proven.unwrap(), SERVICE);
    assert_eq!(report.verdict, Verdict::Supported);
    for id in &required {
        let r = report.result(id).unwrap();
        assert!(r.outcome.executed(), "{id}: {:?}", r.outcome);
        assert!(
            !matches!(r.outcome, Outcome::RefusalVerified { .. })
                || r.kind == fastenv::conformance::CaseKind::Refusal,
            "{id}: a refusal never executes a positive case"
        );
    }
    // The same run checked against another launcher is refused: the receipt is this server's.
    let other = proven_profile(&run, Some(Path::new("/bin/true"))).expect_err("another launcher");
    assert!(other
        .iter()
        .any(|r| matches!(r, ProfileRefusal::LauncherDiffers { .. })));

    // The throwaway server advertises native-service on the recorded passing run.
    let advertised = NativeHarness::start(&options(Integrations {
        profile_evidence: Some(path.clone()),
        ..Integrations::default()
    }))
    .expect("a server named the passing run starts");
    let caps = advertised.capabilities().expect("capabilities");
    println!("advertised profiles: {:?}", caps.profiles);
    assert!(caps.profiles.iter().any(|p| p == SERVICE));
    assert!(caps.profiles.iter().any(|p| p == DEFAULT_PROFILE));
    let refusals = accept_profiles(&caps.profiles, std::slice::from_ref(&run), Some(&ns));
    assert!(
        refusals.is_empty(),
        "the advertised profiles are accepted: {refusals:?}"
    );
    // The library helper's server says the same as the wire.
    assert!(advertised
        .server()
        .server()
        .capabilities()
        .profiles
        .iter()
        .any(|p| p == SERVICE));
}

// ---- defeat runs that need no passing run --------------------------------------------------------

/// A server forged to advertise `native-service` (here, offered under trial) with no recorded run is
/// refused by `accept_profiles`, and a server with no evidence advertises only `native-worker`.
#[test]
fn defeat_a_forged_native_service_claim_with_no_run_is_refused() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    let plain = match NativeHarness::start(&options(Integrations::default())) {
        Ok(h) => h,
        Err(e) => {
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!("native harness: {e}"),
            );
            return;
        }
    };
    let caps = plain.capabilities().expect("capabilities");
    assert_eq!(caps.profiles, vec![DEFAULT_PROFILE.to_owned()]);
    assert!(accept_profiles(&caps.profiles, &[], None).is_empty());
    drop(plain);

    let forged = NativeHarness::start_integrated(
        &options(Integrations::default()),
        Integrated {
            trial: Some(SERVICE.to_owned()),
            ..Integrated::default()
        },
    )
    .expect("the forged server starts");
    let caps = forged.capabilities().expect("capabilities");
    assert!(caps.profiles.iter().any(|p| p == SERVICE));
    let e = accept_profiles(&caps.profiles, &[], Some(forged.server().launcher()));
    println!("defeat (forged, no run):\n  {}", names(&e));
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(matches!(&e[0], ProfileRefusal::NoRun { profile } if profile == SERVICE));
}

/// An evidence file that is not there refuses the server by name.
#[test]
fn defeat_an_unreadable_evidence_file_refuses_the_server() {
    let missing = scratch("missing").join("absent.native.json");
    assert!(matches!(
        proven_profile_from(&missing, None).unwrap_err().as_slice(),
        [ProfileRefusal::Unreadable { .. }]
    ));
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    match ThrowawayServer::start(&Options {
        launcher: launcher(),
        parent: parent(),
        integrations: Integrations {
            profile_evidence: Some(missing),
            ..Integrations::default()
        },
    }) {
        Ok(_) => panic!("a server named an absent run started"),
        Err(e) if e.name() == "profile-evidence" => {}
        Err(e) => eprintln!("part of the test not run: throwaway server: {e}"),
    }
}

/// A hand-built native-service run, the kind every earlier "native" record was: a fixture's results
/// under a synthetic `Native` subject and a receipt naming a launcher that is not one. Refused for its
/// receipt and its verdict.
#[test]
fn defeat_a_hand_built_run_is_refused() {
    let fx = JournalFixture::new();
    let r = run_profile(&fx, SERVICE);
    let subject = Subject {
        provider: PROVIDER.to_owned(),
        kind: ProviderKind::Native,
        tier_label: "grant".to_owned(),
        evidence: EvidenceTier::Grant,
        backend_version: 1,
        protected: false,
        host: HostInfo::observe(),
    };
    let report = Report::assemble(SERVICE, subject, r.capabilities, r.results, r.method);
    let run = NativeRun {
        report,
        evidence: GrantEvidence {
            launcher: PathBuf::from("/bin/true"),
            launcher_sha256: format!("sha256:{}", "0".repeat(64)),
            features: vec!["barrier".into(), "relay".into(), "pinned-root".into()],
            probe: "ok".into(),
            boot_id: "forged".into(),
            kernel: HostInfo::observe().kernel,
            uid: HostInfo::observe().uid,
        },
    };
    let e = proven_profile(&run, None).expect_err("a hand-built run is refused");
    println!("defeat (hand-built):\n  {}", names(&e));
    assert!(e
        .iter()
        .any(|r| matches!(r, ProfileRefusal::Receipt { .. })));
    assert!(e
        .iter()
        .any(|r| matches!(r, ProfileRefusal::NotSupported { .. })));
}

/// The forged-completeness refusal still holds for every other profile: a run of one is refused as
/// not provable, and a server advertising one is refused whatever runs are offered.
#[test]
fn defeat_every_other_profile_is_refused_as_not_provable() {
    for p in ["native-agent-proxy", "native-nested", "ci-isolated"] {
        let fx = JournalFixture::new();
        let r = run_profile(&fx, p);
        let run = NativeRun {
            report: r,
            evidence: GrantEvidence {
                launcher: PathBuf::from("/bin/true"),
                launcher_sha256: String::new(),
                features: vec![],
                probe: "ok".into(),
                boot_id: String::new(),
                kernel: String::new(),
                uid: 0,
            },
        };
        let e = proven_profile(&run, None).expect_err("not provable");
        assert!(
            e.iter()
                .any(|r| matches!(r, ProfileRefusal::NotProvable { profile } if profile == p)),
            "{p}: {e:?}"
        );
        let e = accept_profiles(&[p.to_owned()], &[run], None);
        assert!(
            matches!(e.as_slice(), [ProfileRefusal::NotProvable { profile }] if profile == p),
            "{p}: {e:?}"
        );
    }
}
