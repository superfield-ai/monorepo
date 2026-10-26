//! The shared conformance suite against the Docker backend over a real engine
//! (feature `fastenv-docker-backend`).
//!
//! The engine is whatever the `docker` client reaches through `DOCKER_HOST`. In the CI lane that is
//! forgectl's per-run, policy-checked API proxy, which refuses `exec` and `pull`, takes images only from
//! its allowlist, and stamps what it creates. On a developer host it is the local daemon. The report
//! records which engine answered. It is advisory evidence about a Docker container: never grant-tier
//! proof, and never evidence about the native backend.
//!
//! A test that cannot reach an engine or an image records itself skipped by name and is declared in
//! `ci/skips.tsv`. A case that needs `exec` skips by name inside the report when the engine refuses it.
//! Neither is a pass.

mod support;

use fastenv::backend::ImageRef;
use fastenv::conformance::docker::{DockerHarness, EngineKind};
use fastenv::conformance::{
    record_skip, run_profile, skip_is_declared, EvidenceTier, Harness, Outcome, ProviderKind,
    Report, Verdict, Workload,
};
use fastenv::docker::DockerDefeat;

/// The tests of this file that record a skip. Each is declared in `ci/skips.tsv` with its reason.
const CAN_SKIP: &[&str] = &[
    "the_docker_backend_runs_the_local_app_profile_on_a_real_engine_or_names_its_skip",
    "the_defeat_runs_are_detected_on_a_real_engine_or_name_their_skip",
];

/// An image the engine holds, by digest: `FASTENV_DOCKER_TEST_IMAGE` (`repository@sha256:...`), else
/// `docker.io/library/alpine` at the digest `alpine:3` resolves to. That spelling is the one the lane's
/// image allowlist pins, so the proxy accepts it, and a local daemon reads it as `alpine`. `Err` says
/// why there is none.
fn image() -> Result<ImageRef, String> {
    let want = match std::env::var("FASTENV_DOCKER_TEST_IMAGE") {
        Ok(v) if !v.is_empty() => v,
        _ => {
            let out = std::process::Command::new("docker")
                .args([
                    "image",
                    "inspect",
                    "--format",
                    "{{index .RepoDigests 0}}",
                    "alpine:3",
                ])
                .output()
                .map_err(|e| format!("no docker client: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "the engine does not hold alpine:3 ({}); set FASTENV_DOCKER_TEST_IMAGE",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let seen = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let digest = seen.split_once('@').map(|(_, d)| d).unwrap_or_default();
            format!("docker.io/library/alpine@{digest}")
        }
    };
    let (repository, digest) = want
        .split_once('@')
        .ok_or_else(|| format!("{want:?} is not repository@sha256:digest"))?;
    Ok(ImageRef {
        repository: repository.to_owned(),
        digest: digest.to_owned(),
    })
}

fn workload(image: ImageRef) -> Workload {
    Workload {
        image,
        service: vec!["/bin/sleep".into(), "3600".into()],
        exec: vec!["/bin/true".into()],
    }
}

/// A harness over the real engine, or the reason there is none.
fn harness(defeat: Option<DockerDefeat>) -> Result<DockerHarness, String> {
    let image = image()?;
    let w = workload(image);
    match defeat {
        Some(d) => DockerHarness::defeated(EngineKind::Cli, w, d),
        None => DockerHarness::new(EngineKind::Cli, w),
    }
}

fn report(h: &DockerHarness) -> Report {
    let r = run_profile(h, "local-app");
    eprintln!("{}", r.summary());
    for line in h.method() {
        eprintln!("  method: {line}");
    }
    r.record_skips("docker_conformance");
    if let Some(dir) = std::env::var_os("CONFORMANCE_REPORT_DIR") {
        r.write_to(&std::path::PathBuf::from(dir))
            .expect("write the report");
    }
    assert_eq!(r.validate(), vec![], "the report overclaims");
    r
}

#[test]
fn the_docker_backend_runs_the_local_app_profile_on_a_real_engine_or_names_its_skip() {
    let h = match harness(None) {
        Ok(h) => h,
        Err(why) => {
            return record_skip(
                "docker_conformance",
                &format!("no usable container engine or image: {why}"),
            )
        }
    };
    let r = report(&h);
    // The subject is Docker, at Docker's evidence tier, and nothing more.
    assert_eq!(
        (r.subject.kind, r.subject.evidence),
        (ProviderKind::Docker, EvidenceTier::Docker)
    );
    assert_eq!(r.subject.tier_label, "docker");
    assert!(
        !r.subject.protected,
        "a developer host or an unprivileged lane is advisory"
    );
    assert!(
        !r.claims.grant_proof,
        "Docker evidence is never grant proof"
    );
    assert!(
        !r.claims.profile_supported,
        "the profile still has uncovered cases"
    );
    assert_eq!(r.counts.failed, 0, "{}", r.summary());
    assert_eq!(r.counts.unknown, 0, "{}", r.summary());
    // The Docker-specific case ran against real containers.
    let c = r.result("docker-provider-specific-signals").unwrap();
    assert!(
        matches!(c.outcome, Outcome::Asserted { assertions } if assertions > 30),
        "{:?}",
        c.outcome
    );
    // The engine that answered is on the record.
    assert!(
        r.method.iter().any(|m| m.starts_with("engine: docker ")),
        "{:?}",
        r.method
    );
    // Only the cases that need `exec` may skip, and only when the engine refuses it.
    let exec_cases = [
        "retry-identity-duplicate-returns-recorded-state",
        "retry-identity-changed-body-is-refused",
        "retry-lost-reply-repeats-no-effect",
        "retry-uncertain-exec-is-never-rerun",
        "recovery-death-at-every-durable-boundary",
    ];
    for (id, _) in r.skips() {
        assert!(
            exec_cases.contains(&id),
            "{id} skipped for a reason other than exec"
        );
    }
    if h.exec_unavailable().is_none() {
        assert!(r.skips().is_empty(), "{}", r.summary());
        // Real exec ran: the unknown-exec recovery case asserted against the engine.
        assert!(r
            .result("retry-uncertain-exec-is-never-rerun")
            .unwrap()
            .outcome
            .executed());
    }
    // The uncovered requirements are named, never counted.
    match &r.verdict {
        Verdict::Incomplete { open } => {
            for id in [
                "image-admission-at-the-backend",
                "limits-oom-cpu-pids-and-observed-disk",
                "readiness-health-and-ingress",
                "recovery-process-mount-pin-and-credential-inventories",
            ] {
                assert!(open.iter().any(|o| o == id), "{id} missing from {open:?}");
            }
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_defeat_runs_are_detected_on_a_real_engine_or_name_their_skip() {
    for (defeat, expect) in [
        (
            DockerDefeat::AdoptByName,
            "docker-provider-specific-signals",
        ),
        (
            DockerDefeat::BridgeAsCollectorPolicy,
            "docker-provider-specific-signals",
        ),
    ] {
        let h = match harness(Some(defeat)) {
            Ok(h) => h,
            Err(why) => {
                return record_skip(
                    "docker_conformance",
                    &format!("no usable container engine or image: {why}"),
                )
            }
        };
        let r = report(&h);
        match &r.verdict {
            Verdict::Failed { cases } => {
                assert!(cases.iter().any(|c| c == expect), "{defeat:?}: {cases:?}")
            }
            other => panic!("{defeat:?} was not detected: {other:?}"),
        }
        assert!(!r.claims.profile_supported && !r.claims.grant_proof);
    }
}

#[test]
fn every_test_that_can_skip_is_declared() {
    let tsv = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../ci/skips.tsv"
    ))
    .expect("ci/skips.tsv is in the checkout");
    for t in CAN_SKIP {
        assert!(
            skip_is_declared(&tsv, &format!("docker_conformance::{t}")),
            "{t} can skip and ci/skips.tsv does not declare it with a reason"
        );
    }
    let src = include_str!("docker_conformance.rs");
    for t in CAN_SKIP {
        assert!(src.contains(&format!("fn {t}(")), "{t} is not a test here");
    }
    // The cases that skip inside the report when the engine refuses `exec` run under these tests'
    // names, so the same two entries declare them.
    assert!(src.contains("record_skips(\"docker_conformance\")"));
}
