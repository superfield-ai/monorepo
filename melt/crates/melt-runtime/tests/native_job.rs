//! Tests for `melt-runtime::native_job` (feature `platform-task-request-executor`).
//!
//! Evidence class: ADVISORY. The provider is `native_job_fixture::FixtureProvider`, a stateful in-process double
//! that models create, prepare, activate, exact-incarnation stop, a log stream and the refusals the native server
//! gives. One test drives the real `fastenv` wire client against the fixture over a unix socket. No real
//! container, no fastenv server and no protected profile ran. Image tree and volume data are not mounted into a
//! job by the native server yet, so the fixture refuses a source volume the way the server does.
//!
//! Defeat runs: `defeat_run_a_skipped_stop_leaves_the_child_running` and
//! `defeat_run_a_weakened_profile_is_visible_in_the_provider_spec`.

use melt_runtime::native_job::*;
use melt_runtime::native_job_fixture::{serve, FixtureProvider};
use std::collections::BTreeMap;
use std::sync::Arc;

const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

type Dbl = FixtureProvider;

fn job(id: &str) -> JobSpec {
    JobSpec {
        id: id.into(),
        image_repository: "registry.example/task".into(),
        image_digest: format!("sha256:{}", "ab".repeat(32)),
        command: vec!["/task".into()],
        env: BTreeMap::new(),
        profile: "native-worker".into(),
        credentials_mode: "none".into(),
        egress: vec![],
        memory_bytes: 1 << 28,
        cpus: Some(1.0),
        pids: Some(64),
        wall_clock_secs: 30,
        source_mount: None,
    }
}

fn jobs(d: &Dbl) -> NativeJobs {
    NativeJobs::new(Arc::new(d.clone()), "tasks", SESSION).unwrap()
}

#[test]
fn a_job_starts_once_runs_to_exit_and_its_log_is_read() {
    let d = Dbl::new();
    let j = jobs(&d);
    let start = j.start(&job("op-1")).unwrap();
    assert_eq!(
        d.effects(),
        ["create:op-1", "prepare:op-1", "activate:op-1"]
    );
    // A retry after a lost reply resends the same requests and starts nothing.
    let again = j.start(&job("op-1")).unwrap();
    assert_eq!(again, start);
    assert_eq!(d.effects().len(), 3);
    let seen = j.observe("op-1").unwrap();
    assert_eq!(seen.phase, JobPhase::Running);
    assert!(seen.alive());
    assert_eq!(
        seen.incarnation.as_deref(),
        Some(start.incarnation.as_str())
    );
    d.finish("op-1", 0);
    let seen = j.observe("op-1").unwrap();
    assert_eq!(seen.phase, JobPhase::Exited);
    assert_eq!(seen.exit, Some(JobExit::Code(0)));
    assert!(!seen.alive());
    assert_eq!(j.logs(&start.incarnation).unwrap(), "task op-1 running\n");
    assert_eq!(j.observe("never").unwrap().phase, JobPhase::Absent);
}

#[test]
fn the_provider_spec_carries_the_bounds_the_job_asked_for() {
    let d = Dbl::new();
    let mut spec = job("op-2");
    spec.egress = vec!["queue-api".into()];
    jobs(&d).start(&spec).unwrap();
    let wire = d.spec_json("op-2").unwrap();
    assert_eq!(wire["profile"], "native-worker");
    assert_eq!(wire["tier"], "grant");
    assert_eq!(wire["credentials"]["mode"], "none");
    assert_eq!(wire["network"]["egress"][0], "queue-api");
    assert_eq!(wire["network"]["ingress"].as_array().unwrap().len(), 0);
    assert_eq!(wire["limits"]["wall_clock_secs"], 30);
    assert_eq!(wire["limits"]["memory_bytes"], 1 << 28);
    assert_eq!(wire["limits"]["pids"], 64);
}

#[test]
fn an_unproven_request_is_unsupported_and_nothing_is_started() {
    let d = Dbl::new();
    let j = jobs(&d);
    let mut spec = job("op-3");
    spec.profile = "ci-isolated".into();
    assert!(matches!(
        j.start(&spec),
        Err(JobError::Unsupported { field, missing, .. })
            if field == "profile" && missing.as_deref() == Some("profile:ci-isolated")
    ));
    let mut spec = job("op-3");
    spec.egress = vec!["collector".into()];
    assert!(matches!(
        j.start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "network.egress"
    ));
    let mut spec = job("op-3");
    spec.image_digest = "registry/task:latest".into();
    assert!(matches!(
        j.start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "image.digest"
    ));
    assert!(d.effects().is_empty(), "a refusal changes nothing");
}

#[test]
fn a_credential_mode_that_needs_activation_is_never_started_without_it() {
    let d = Dbl::new();
    d.set_credential_modes(&["none", "ccsd-proxy"]);
    let mut spec = job("op-4");
    spec.credentials_mode = "ccsd-proxy".into();
    // The double lists ccsd-proxy, yet this client runs no activation: unsupported, not started.
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "credentials.activation"
    ));
    assert!(d.effects().is_empty());
}

#[test]
fn a_source_volume_the_provider_does_not_mount_is_refused_by_name() {
    let d = Dbl::new();
    d.refuse_volumes(true);
    let mut spec = job("op-5");
    spec.source_mount = Some(SourceMount {
        volume: "src-1".into(),
        path: "/workspace".into(),
    });
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { missing, .. })
            if missing.as_deref() == Some("job-root-and-volume-mounts")
    ));
    assert!(d.effects().is_empty());
}

#[test]
fn an_unknown_outcome_is_never_retried_as_new_work() {
    let d = Dbl::new();
    d.lose_reply_on("activate");
    let j = jobs(&d);
    assert!(matches!(j.start(&job("op-6")), Err(JobError::Unknown(_))));
    // The retry resends the same request IDs: the stored unknown is returned, and nothing starts twice.
    assert!(matches!(j.start(&job("op-6")), Err(JobError::Unknown(_))));
    assert_eq!(d.effects(), ["create:op-6", "prepare:op-6"]);
}

#[test]
fn stop_names_the_exact_incarnation_and_ends_the_child() {
    let d = Dbl::new();
    let j = jobs(&d);
    let s = j.start(&job("op-7")).unwrap();
    j.stop("op-7", &s.incarnation, 5).unwrap();
    let seen = j.observe("op-7").unwrap();
    assert_eq!(seen.phase, JobPhase::Exited);
    assert_eq!(seen.exit, Some(JobExit::Signal(15)));
    // A repeat is harmless.
    j.stop("op-7", &s.incarnation, 5).unwrap();
}

#[test]
fn defeat_run_a_skipped_stop_leaves_the_child_running() {
    let d = Dbl::new();
    let j = jobs(&d);
    let s = j.start(&job("op-8")).unwrap();
    j.set_defeat(JobDefeat::SkipStop);
    j.stop("op-8", &s.incarnation, 5).unwrap();
    assert!(
        j.observe("op-8").unwrap().alive(),
        "the defeat leaves a live child, which is what the guard exists to prevent"
    );
    j.set_defeat(JobDefeat::None);
    j.stop("op-8", &s.incarnation, 5).unwrap();
    assert!(!j.observe("op-8").unwrap().alive());
}

#[test]
fn defeat_run_a_weakened_profile_is_visible_in_the_provider_spec() {
    let d = Dbl::new();
    let j = jobs(&d);
    j.set_defeat(JobDefeat::WeakenProfile);
    j.start(&job("op-9")).unwrap();
    assert_ne!(
        d.spec_json("op-9").unwrap()["profile"],
        "native-worker",
        "the defeat weakens the profile, and the assertion in the other test fails on it"
    );
}

#[test]
fn the_real_wire_client_runs_a_job_against_the_fixture_server() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("nj-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("fastenv.sock");
    let token = dir.join("token");
    std::fs::write(&token, "job-token\n").unwrap();
    let d = Dbl::new();
    serve(&sock, Arc::new(d.clone())).unwrap();
    let j = NativeJobs::connect(&sock, &token, "tasks", SESSION).unwrap();
    let caps = j.capabilities().unwrap();
    assert!(caps.profiles.iter().any(|p| p == "native-worker"));
    let mut spec = job("op-w1");
    spec.command = vec!["/task".into(), "exit".into(), "3".into()];
    let s = j.start(&spec).unwrap();
    let seen = j.observe("op-w1").unwrap();
    assert_eq!(seen.phase, JobPhase::Exited);
    assert_eq!(seen.exit, Some(JobExit::Code(3)));
    assert_eq!(j.logs(&s.incarnation).unwrap(), "task op-w1 exit 3\n");
    // A refusal on the wire is unsupported, by name, and changes nothing.
    let mut bad = job("op-w2");
    bad.profile = "ci-isolated".into();
    assert!(matches!(j.start(&bad), Err(JobError::Unsupported { .. })));
    assert!(!d.services().contains(&"op-w2".to_string()));
    // A retry resends the same requests and starts nothing twice.
    assert_eq!(j.start(&spec).unwrap(), s);
    assert_eq!(
        d.effects()
            .iter()
            .filter(|e| e.starts_with("create"))
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}
