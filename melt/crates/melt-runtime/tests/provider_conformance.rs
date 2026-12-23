//! `LocalProvider` against the shared `fastenv::backend` adapter contract vectors, plus the rules only the
//! launcher wrapper can break. No test here starts a container, so none needs root. A test that cannot open a
//! runtime fails loudly and never skips.

mod support;

use std::path::PathBuf;
use std::sync::Arc;

use fastenv::backend::*;
use melt_runtime::{LocalProvider, Runtime, RuntimeConfig};
use serde_json::json;
use support::TempDir;

fn provider(dir: &TempDir) -> LocalProvider {
    let rt = Runtime::open(RuntimeConfig {
        root: dir.path().join("root"),
        cgroup_root: PathBuf::from("melt-provider-conformance"),
    })
    .expect("a runtime opens as an ordinary user");
    LocalProvider::new(Arc::new(rt), DeploymentId::parse("contract").unwrap())
}

fn stop(
    deployment: &str,
    service: &str,
    incarnation: Option<&str>,
    generation: Option<u64>,
) -> Envelope {
    serde_json::from_value(json!({
        "protocol": 1,
        "session": "5b2f4c1e-0000-4000-8000-000000000001",
        "request": "b827906d-b0cd-493d-a436-1e307de05c64",
        "scope": {"deployment_id": deployment, "service_id": service},
        "expected_generation": generation,
        "incarnation": incarnation,
        "body": {"op": "stop", "grace_secs": 1}
    }))
    .unwrap()
}

#[test]
fn local_provider_passes_the_shared_adapter_contract() {
    let dir = TempDir::new("provider-contract");
    let p = provider(&dir);
    let results = run_adapter_contract(&p);
    assert!(results.len() >= 7, "ran {} vectors", results.len());
    for (name, r) in results {
        assert!(r.is_ok(), "vector {name}: {r:?}");
    }
}

#[test]
fn it_reports_its_actual_profile_and_capability_set() {
    let dir = TempDir::new("provider-caps");
    let c = provider(&dir).capabilities().unwrap();
    assert_eq!(c.provider, "melt-local");
    assert!(
        c.tiers.is_empty() && c.profiles.is_empty(),
        "the launcher proves no contract profile: {c:?}"
    );
    assert_eq!(c.operations, vec!["stop".to_string()]);
    assert!(!c.generations && !c.events && !c.durable_operations);
    assert!(c.disk.is_none());
}

#[test]
fn unsupported_mutations_are_refused_not_reported_implemented() {
    let dir = TempDir::new("provider-refuse");
    let p = provider(&dir);
    for op in ["create", "replace"] {
        let env: Envelope = serde_json::from_value(json!({
            "protocol": 1,
            "session": "5b2f4c1e-0000-4000-8000-000000000001",
            "request": "b827906d-b0cd-493d-a436-1e307de05c64",
            "scope": {"deployment_id": "contract", "service_id": "web"},
            "body": {"op": op, "spec": {
                "image": {"repository": "acme/web", "digest": format!("sha256:{}", "a".repeat(64))},
                "command": ["/web"], "tier": "grant", "profile": "native-worker", "credentials": {"mode": "none"}
            }}
        }))
        .unwrap();
        match p.submit(&env) {
            Err(BackendError::Refused(r)) => assert_eq!(r.field, "op", "{op}: {r}"),
            other => panic!("{op}: {other:?}"),
        }
    }
    assert!(matches!(
        p.events(&stop("contract", "web", None, None).scope, Cursor(0)),
        Err(BackendError::Refused(r)) if r.field == "events"
    ));
}

#[test]
fn stop_refuses_a_generation_a_wrong_deployment_and_a_missing_incarnation() {
    let dir = TempDir::new("provider-stop-refuse");
    let p = provider(&dir);
    let inc = "0d8f2a3c-0000-4000-8000-0000000000aa";
    let field = |e: Envelope| match p.submit(&e) {
        Err(BackendError::Refused(r)) => r.field,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        field(stop("contract", "web", Some(inc), Some(1))),
        "expected_generation"
    );
    assert_eq!(
        field(stop("elsewhere", "web", Some(inc), None)),
        "scope.deployment_id"
    );
    assert_eq!(field(stop("contract", "web", None, None)), "incarnation");
    assert_eq!(
        field(stop("contract", "Web_1", Some(inc), None)),
        "scope.service_id"
    );
}

#[test]
fn stopping_a_service_that_is_not_running_fails_and_does_not_signal_anything() {
    let dir = TempDir::new("provider-stop-absent");
    let p = provider(&dir);
    let env = stop(
        "contract",
        "web",
        Some("0d8f2a3c-0000-4000-8000-0000000000aa"),
        None,
    );
    let op = p.submit(&env).unwrap();
    assert!(matches!(op.state, OperationState::Failed { .. }), "{op:?}");
    // The same request returns the stored result, and a changed body is refused.
    assert_eq!(p.submit(&env).unwrap(), op);
    let mut changed = env.clone();
    changed.body = Mutation::Stop { grace_secs: 9 };
    assert!(matches!(p.submit(&changed), Err(BackendError::Refused(_))));
    assert_eq!(p.operation(&env.session, &env.request).unwrap(), op);
    let snap = p.snapshot(&env.scope).unwrap();
    assert!(snap.services.is_empty(), "{snap:?}");
}

#[test]
fn an_unseen_request_is_not_invented_after_a_restart() {
    let dir = TempDir::new("provider-unseen");
    let p = provider(&dir);
    let s = SessionId::parse("5b2f4c1e-0000-4000-8000-000000000001").unwrap();
    let r = RequestId::parse("c0ffee00-0000-4000-8000-0000000000ff").unwrap();
    assert!(
        matches!(p.operation(&s, &r), Err(BackendError::Refused(x)) if x.missing_capability.as_deref() == Some("durable_operations"))
    );
}

#[test]
fn incarnation_ids_are_stable_per_container_and_differ_between_starts() {
    let a = LocalProvider::incarnation_of("web-0123456789ab-ff01");
    assert_eq!(a, LocalProvider::incarnation_of("web-0123456789ab-ff01"));
    assert_ne!(a, LocalProvider::incarnation_of("web-0123456789ab-ff02"));
    assert_ne!(a.as_str(), "web", "a service name is never an incarnation");
}

// ---- profile-level conformance (fastenv-runtime-conformance) ---------------------------------
//
// The shared suite of `fastenv::conformance` run against the migration provider and the journal
// fixture. It records provider, tier, version, host and kernel, and it keeps a correct refusal, a
// skipped prerequisite and an uncovered requirement apart from a pass. The fixture is no isolation
// evidence and neither is `LocalProvider`: only a `Native` provider on a protected grant host is
// grant proof, and none exists. Both runs are developer-host or unprivileged-CI (advisory) evidence.

use fastenv::conformance::fixture::{FixtureDefeat, JournalFixture};
use fastenv::conformance::{
    run_profile, skip_is_declared, CaseKind, EvidenceTier, Harness, HostInfo, Outcome,
    OverclaimCode, ProviderKind, Report, Subject, Verdict, CORE_PROFILE, PROFILES,
};

/// The tests of this file that record a skip when the host lacks a prerequisite. Each is declared in
/// `ci/skips.tsv` with its reason. `every_test_that_can_skip_is_declared` holds the list to the file.
const CAN_SKIP: &[&str] = &[
    "the_journal_fixture_meets_the_executable_contract_or_names_its_skip",
    "local_provider_is_unsupported_for_every_profile_and_its_refusals_pass_separately",
];

struct LocalHarness(LocalProvider);

impl Harness for LocalHarness {
    fn subject(&self) -> Subject {
        Subject {
            provider: "melt-local".into(),
            kind: ProviderKind::LocalLauncher,
            tier_label: "local-launcher".into(),
            evidence: EvidenceTier::LocalLauncher,
            backend_version: self.0.capabilities().unwrap().backend_version,
            protected: false,
            host: HostInfo::observe(),
        }
    }
    fn backend(&self) -> &dyn Backend {
        &self.0
    }
}

fn codes(r: &Report) -> Vec<OverclaimCode> {
    r.validate().into_iter().map(|o| o.code).collect()
}

/// Skips are recorded under this test's name, which `ci/skips.tsv` declares. Returns the report.
fn run_recording_skips(h: &dyn Harness, profile: &str) -> Report {
    let r = run_profile(h, profile);
    eprintln!("{}", r.summary());
    r.record_skips("provider_conformance");
    assert_eq!(r.validate(), vec![], "the report overclaims");
    r
}

#[test]
fn the_journal_fixture_meets_the_executable_contract_or_names_its_skip() {
    let f = JournalFixture::new();
    let r = run_recording_skips(&f, CORE_PROFILE);
    let skipped: Vec<_> = r.skips().iter().map(|(id, _)| id.to_string()).collect();
    if skipped.is_empty() {
        assert_eq!(r.verdict, Verdict::Supported, "{}", r.summary());
        assert_eq!(r.counts.executed, r.counts.required);
    } else {
        // A host without the prerequisite: the only skip is the process case, and it is not a pass.
        assert_eq!(
            skipped,
            ["host-process-identity-is-pinned"],
            "{}",
            r.summary()
        );
        assert!(
            matches!(r.verdict, Verdict::Incomplete { .. }),
            "{}",
            r.summary()
        );
    }
    assert!(!r.claims.grant_proof, "a fixture is never grant proof");
    assert_eq!(r.subject.evidence, EvidenceTier::Fixture);
    assert_eq!(r.counts.failed + r.counts.unknown + r.counts.not_covered, 0);
}

#[test]
fn local_provider_is_unsupported_for_every_profile_and_its_refusals_pass_separately() {
    let dir = TempDir::new("provider-profiles");
    let h = LocalHarness(provider(&dir));
    for p in PROFILES {
        let r = run_recording_skips(&h, p);
        assert!(
            matches!(r.verdict, Verdict::Unsupported { .. }),
            "{p}: {}",
            r.summary()
        );
        assert!(!r.claims.profile_supported && !r.claims.grant_proof, "{p}");
        assert_eq!(r.subject.provider, "melt-local");
        assert_eq!(r.subject.evidence, EvidenceTier::LocalLauncher);
        // The launcher listed no profile, so no positive case ran as an execution.
        for c in &r.results {
            if c.kind == CaseKind::Positive && c.id != "host-process-identity-is-pinned" {
                assert!(
                    !c.outcome.executed(),
                    "{p}: {} executed on a provider that lists no profile",
                    c.id
                );
            }
        }
        // The refusal cases denied their requests before any side effect.
        for id in [
            "adapter-contract-vectors",
            "wire-refuses-unknown-fields-and-host-hooks",
            "egress-collector-is-never-automatic",
            "unproven-disk-bound-is-refused",
        ] {
            let c = r.result(id).unwrap();
            assert!(
                matches!(c.outcome, Outcome::RefusalVerified { assertions } if assertions > 0),
                "{p}: {id}: {:?}",
                c.outcome
            );
        }
    }
    // The launcher stayed untouched: nothing it was asked to do created a service.
    assert!(h
        .0
        .snapshot(&stop("contract", "web", None, None).scope)
        .unwrap()
        .services
        .is_empty());
}

#[test]
fn a_required_capability_refusal_reports_the_profile_unsupported_not_executed() {
    let f = JournalFixture::new();
    let r = run_profile(&f, "native-worker");
    assert!(
        matches!(&r.verdict, Verdict::Unsupported { missing } if missing == &["profile:native-worker"]),
        "{}",
        r.summary()
    );
    assert!(r.counts.refused_unsupported > 0);
    for c in &r.results {
        if let Outcome::RefusedUnsupported { .. } = c.outcome {
            assert_eq!(c.kind, CaseKind::Positive, "{}", c.id);
        }
    }
    assert!(r.validate().is_empty());
}

#[test]
fn defeat_runs_the_suite_rejects_each_overclaim() {
    // Retry identity removed from the provider: the retry cases fail.
    let f = JournalFixture::new().defeated(FixtureDefeat::IgnoreRetryIdentity);
    let r = run_profile(&f, CORE_PROFILE);
    match &r.verdict {
        Verdict::Failed { cases } => assert!(
            cases
                .iter()
                .any(|c| c == "retry-identity-duplicate-returns-recorded-state"),
            "{cases:?}"
        ),
        other => panic!("{other:?}"),
    }

    // Retry identity removed from the report: the missing case is an overclaim.
    let f = JournalFixture::new();
    let mut r = run_profile(&f, CORE_PROFILE);
    r.results
        .retain(|c| c.id != "retry-identity-duplicate-returns-recorded-state");
    assert!(codes(&r).contains(&OverclaimCode::CaseMissing));

    // A weaker tier relabeled as the grant tier.
    let mut r = run_profile(&f, CORE_PROFILE);
    r.subject.tier_label = "grant".into();
    r.subject.evidence = EvidenceTier::Grant;
    r.claims.grant_proof = true;
    let c = codes(&r);
    assert!(c.contains(&OverclaimCode::TierRelabeled), "{c:?}");
    assert!(c.contains(&OverclaimCode::GrantProofUnearned), "{c:?}");

    // A refusal counted as the execution of a required feature.
    let mut r = run_profile(&f, "native-service");
    for c in &mut r.results {
        if matches!(c.outcome, Outcome::RefusedUnsupported { .. }) {
            c.outcome = Outcome::Asserted { assertions: 1 };
        }
    }
    r.claims.profile_supported = true;
    let c = codes(&r);
    assert!(c.contains(&OverclaimCode::CountMismatch), "{c:?}");
    assert!(c.contains(&OverclaimCode::SupportedWithoutProof), "{c:?}");
}

#[test]
fn every_test_that_can_skip_is_declared() {
    let tsv = std::fs::read_to_string(
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/../../../ci/skips.tsv"
        )
        .leak(),
    )
    .expect("ci/skips.tsv is in the checkout");
    for t in CAN_SKIP {
        assert!(
            skip_is_declared(&tsv, &format!("provider_conformance::{t}")),
            "{t} can skip and ci/skips.tsv does not declare it with a reason"
        );
    }
    // The list names real tests of this file.
    let src = include_str!("provider_conformance.rs");
    for t in CAN_SKIP {
        assert!(src.contains(&format!("fn {t}(")), "{t} is not a test here");
    }
}
