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

use fastenv::backend::{ImageRef, Limits};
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
        // The Docker cases run unlimited services, as before the default workload
        // declared the native server's required limits.
        limits: Limits::default(),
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
    if h.exec_unavailable().is_some() {
        assert!(
            !r.claims.profile_supported,
            "exec is refused by the lane proxy, so dependent cases are skipped"
        );
    } else {
        assert!(
            r.claims.profile_supported,
            "the profile is now supported on a real Docker engine"
        );
    }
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
        "readiness-health-and-ingress",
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
        match &r.verdict {
            Verdict::Supported => {}
            other => panic!("{other:?}"),
        }
        verify_app_fixture_on_real_engine(&h);
    }
}

fn verify_app_fixture_on_real_engine(h: &DockerHarness) {
    use fastenv::backend::{
        Credentials, DeploymentId, Envelope, FileMount, Generation, HealthState, Lifecycle, Limits,
        LogCursor, Mutation, NetworkSpec, Next, ReadinessProbe, RequestId, Scope, ServiceId,
        ServiceSpec, SessionId, StreamItem, VolumeMount,
    };

    let b = h.backend();
    let session = SessionId::parse("00000000-0000-0000-0000-000000000001").unwrap();
    let scope = Scope {
        deployment_id: DeploymentId::parse("dep-app-fixture").unwrap(),
        service_id: ServiceId::parse("svc-app-fixture").unwrap(),
    };

    let vol_suffix = fastenv::journal::fresh_uuid().unwrap();
    let vol_name = format!("vol-{}", &vol_suffix[..8]);
    let spec = ServiceSpec {
        image: h.workload().image,
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "echo 'app-db-ready' && cat /etc/app.conf && echo 'fixture-state' > /data/state.txt && sleep 3600".into(),
        ],
        volumes: vec![VolumeMount {
            name: vol_name,
            path: "/data".into(),
            read_only: false,
            before_service: None,
        }],
        files: vec![FileMount {
            path: "/etc/app.conf".into(),
            content: "db_url=sqlite:///data/app.db\n".into(),
            mode: Some(0o400),
        }],
        network: NetworkSpec {
            ingress: vec!["127.0.0.1:19999:8080".into()],
            ..Default::default()
        },
        readiness: Some(ReadinessProbe::Exec {
            command: vec!["/bin/cat".into(), "/etc/app.conf".into()],
        }),
        env: std::collections::BTreeMap::new(),
        limits: Limits::default(),
        tier: "grant".into(),
        profile: "local-app".into(),
        credentials: Credentials {
            mode: "file".into(),
        },
        incarnation_env: None,
        image_user: None,
    };

    let env = |gen: Option<u64>, inc: Option<&fastenv::backend::IncarnationId>, body: Mutation| {
        Envelope {
            protocol: 1,
            session: session.clone(),
            request: RequestId::parse(&fastenv::journal::fresh_uuid().unwrap()).unwrap(),
            scope: scope.clone(),
            expected_generation: gen.and_then(Generation::new),
            incarnation: inc.cloned(),
            body,
        }
    };

    // 1. Create spec
    let op = b
        .submit(&env(None, None, Mutation::Create { spec }))
        .expect("create spec");
    assert!(op.is_succeeded());

    // 2. Prepare container
    let op = b
        .submit(&env(Some(1), None, Mutation::Prepare))
        .expect("prepare container");
    assert!(op.is_succeeded());

    let snap = b.snapshot(&scope).expect("snapshot after prepare");
    let svc = snap
        .services
        .iter()
        .find(|s| s.scope == scope)
        .expect("service in snapshot");
    assert_eq!(svc.lifecycle, Lifecycle::Prepared);
    let inc = svc.incarnation.clone().expect("incarnation after prepare");

    // Check facts from signals
    let sig = h.signals().expect("signals available");
    let facts = sig.facts(&inc).expect("facts").expect("container facts");
    assert_eq!(
        facts.binds.len(),
        2,
        "binds for volume and file: {:?}",
        facts.binds
    );
    assert_eq!(facts.network_mode, "bridge");

    // 3. Activate container
    let op = b
        .submit(&env(None, Some(&inc), Mutation::Activate))
        .expect("activate container");
    assert!(op.is_succeeded());

    // Give container a moment to run sh command
    std::thread::sleep(std::time::Duration::from_millis(500));

    // 4. Check snapshot, health and note
    let snap = b.snapshot(&scope).expect("snapshot after activate");
    let svc = snap
        .services
        .iter()
        .find(|s| s.scope == scope)
        .expect("service in snapshot");
    assert_eq!(svc.lifecycle, Lifecycle::Running);
    if h.exec_unavailable().is_none() {
        assert_eq!(
            svc.health,
            HealthState::Healthy,
            "readiness probe succeeded"
        );
    }
    assert!(svc.note.as_ref().is_some_and(|n| n.contains(&facts.id)));

    // 5. Check bounded logs
    let logs_stream = b
        .logs(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
        )
        .expect("logs");
    let mut log_text = String::new();
    while let Next::Item(StreamItem::Item(chunk)) =
        logs_stream.next(std::time::Duration::from_millis(500))
    {
        log_text.push_str(&chunk.text);
    }
    assert!(
        log_text.contains("app-db-ready"),
        "expected log output in bounded logs: {log_text}"
    );

    // 6. Test restart and adoption
    let faults = h.faults().expect("fault control");
    faults.restart().expect("adapter restart");

    let snap_after = b.snapshot(&scope).expect("snapshot after restart");
    let svc_after = snap_after
        .services
        .iter()
        .find(|s| s.scope == scope)
        .expect("service in snapshot");
    assert_eq!(svc_after.lifecycle, Lifecycle::Running);
    assert_eq!(svc_after.incarnation, Some(inc.clone()));
    let adopted = sig.adopted();
    assert!(adopted.contains(&facts.id), "running container was adopted");

    // 7. Cleanup
    let _ = b.submit(&env(None, Some(&inc), Mutation::Stop { grace_secs: 1 }));
    let _ = b.submit(&env(None, Some(&inc), Mutation::Remove));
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
        (
            DockerDefeat::RefusedMountAsSupported,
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
