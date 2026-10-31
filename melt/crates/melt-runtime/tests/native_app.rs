//! Tests for `melt-runtime::native_app` (feature `platform-customer-deploy-executor`).
//!
//! Evidence class: ADVISORY. The provider is `native_job_fixture::FixtureProvider`, a stateful in-process double.
//! It models create, prepare, activate, exact-incarnation stop, a relay-style ingress and readiness table, health,
//! and a single writer per writable volume. No real container, no fastenv server and no protected profile ran.
//!
//! Defeat run: `defeat_run_without_admission_a_second_service_would_start_before_the_first_is_refused` shows the
//! plan-wide admission is what keeps a refused plan from starting any service.

use melt_runtime::native_app::*;
use melt_runtime::native_job::{JobError, JobPhase, NativeJobs};
use melt_runtime::native_job_fixture::FixtureProvider;
use std::collections::BTreeMap;
use std::sync::Arc;

const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

fn provider() -> FixtureProvider {
    let d = FixtureProvider::new();
    d.set_egress(&["queue-api"]);
    d.set_relay(&["app-http"], &[("hc", 9100, &["/healthz"])]);
    d
}

fn apps(d: &FixtureProvider) -> NativeJobs {
    NativeJobs::new(Arc::new(d.clone()), "apps", SESSION).unwrap()
}

fn svc(id: &str) -> AppSpec {
    AppSpec {
        id: id.into(),
        image_repository: "registry.example/app".into(),
        image_digest: format!("sha256:{}", "cd".repeat(32)),
        command: vec!["/app".into(), "serve".into()],
        env: BTreeMap::new(),
        profile: "native-service".into(),
        egress: vec!["queue-api".into()],
        ingress: vec!["app-http".into()],
        memory_bytes: 1 << 28,
        cpus: None,
        pids: Some(64),
        wall_clock_secs: None,
        volumes: vec![AppVolume {
            name: "v-data".into(),
            path: "/data".into(),
        }],
        readiness: Some(AppProbe::Http {
            port: 9100,
            path: "/healthz".into(),
        }),
    }
}

#[test]
fn a_service_starts_once_reports_health_and_stops_by_its_exact_incarnation() {
    let d = provider();
    let a = apps(&d);
    let start = AppHost::start(&a, &svc("web")).unwrap();
    assert_eq!(
        AppHost::start(&a, &svc("web")).unwrap(),
        start,
        "a retry starts nothing"
    );
    assert_eq!(d.effects(), ["create:web", "prepare:web", "activate:web"]);
    let o = AppHost::observe(&a, "web").unwrap();
    assert_eq!(o.phase, JobPhase::Running);
    assert_eq!(o.health, AppHealth::Healthy);
    assert_eq!(o.incarnation.as_deref(), Some(start.incarnation.as_str()));
    // The ingress, the probe and the volume reached the provider as asked.
    let spec = d.spec_json("web").unwrap();
    assert_eq!(spec["network"]["ingress"], serde_json::json!(["app-http"]));
    assert_eq!(spec["readiness"]["kind"], "http");
    assert_eq!(spec["volumes"][0]["read_only"], false);
    assert_eq!(spec["credentials"]["mode"], "none");
    AppHost::stop(&a, "web", &start.incarnation, 5).unwrap();
    let o = AppHost::observe(&a, "web").unwrap();
    assert!(!o.alive(), "{o:?}");
    assert!(AppHost::logs(&a, &start.incarnation)
        .unwrap()
        .contains("web"));
}

#[test]
fn a_service_with_no_probe_reports_health_not_observed_never_healthy() {
    let d = provider();
    let a = apps(&d);
    let mut s = svc("worker");
    s.readiness = None;
    s.ingress.clear();
    s.volumes.clear();
    AppHost::start(&a, &s).unwrap();
    assert_eq!(
        AppHost::observe(&a, "worker").unwrap().health,
        AppHealth::Unobserved
    );
}

#[test]
fn health_follows_the_provider() {
    let d = provider();
    let a = apps(&d);
    AppHost::start(&a, &svc("web")).unwrap();
    d.set_health("web", AppHealth::Unhealthy);
    assert_eq!(
        AppHost::observe(&a, "web").unwrap().health,
        AppHealth::Unhealthy
    );
    d.set_health("web", AppHealth::Starting);
    assert_eq!(
        AppHost::observe(&a, "web").unwrap().health,
        AppHealth::Starting
    );
}

#[test]
fn what_the_provider_has_not_proven_is_unsupported_and_names_the_field() {
    // No ingress and no probe declared.
    let bare = FixtureProvider::new();
    bare.set_egress(&["queue-api"]);
    let a = apps(&bare);
    for (what, edit) in [(
        "network.ingress",
        Box::new(|_: &mut AppSpec| {}) as Box<dyn Fn(&mut AppSpec)>,
    )] {
        let mut s = svc("web");
        edit(&mut s);
        match AppHost::admit(&a, &s) {
            Err(JobError::Unsupported { field, .. }) => assert_eq!(field, what),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            AppHost::start(&a, &s),
            Err(JobError::Unsupported { .. })
        ));
    }
    assert!(bare.effects().is_empty(), "nothing started");
    // An ingress endpoint, a probe port or a profile the provider did not declare.
    let d = provider();
    let a = apps(&d);
    let mut s = svc("web");
    s.ingress = vec!["admin".into()];
    assert!(
        matches!(AppHost::admit(&a, &s), Err(JobError::Unsupported { field, .. }) if field == "network.ingress")
    );
    let mut s = svc("web");
    s.readiness = Some(AppProbe::Tcp { port: 1234 });
    assert!(
        matches!(AppHost::admit(&a, &s), Err(JobError::Unsupported { field, .. }) if field == "readiness")
    );
    let mut s = svc("web");
    s.profile = "local-app".into();
    assert!(
        matches!(AppHost::admit(&a, &s), Err(JobError::Unsupported { field, .. }) if field == "profile")
    );
    assert!(d.effects().is_empty());
}

#[test]
fn a_writable_volume_has_one_writer_at_a_time() {
    let d = provider();
    let a = apps(&d);
    let first = AppHost::start(&a, &svc("web-1")).unwrap();
    // The second writer cannot start while the first runs. It is prepared and never activated.
    assert!(AppHost::start(&a, &svc("web-2")).is_err());
    assert_ne!(
        AppHost::observe(&a, "web-2").unwrap().phase,
        JobPhase::Running
    );
    assert_eq!(
        AppHost::observe(&a, "web-1").unwrap().phase,
        JobPhase::Running
    );
    AppHost::stop(&a, "web-1", &first.incarnation, 5).unwrap();
    assert!(!AppHost::observe(&a, "web-1").unwrap().alive());
}

#[test]
fn a_stop_names_the_exact_incarnation_and_a_wrong_one_stops_nothing() {
    let d = provider();
    let a = apps(&d);
    let start = AppHost::start(&a, &svc("web")).unwrap();
    AppHost::stop(&a, "web", "11111111-0000-4000-8000-0000000000aa", 5).unwrap();
    assert!(
        AppHost::observe(&a, "web").unwrap().alive(),
        "a wrong incarnation stops nothing"
    );
    AppHost::stop(&a, "web", &start.incarnation, 5).unwrap();
    assert!(!AppHost::observe(&a, "web").unwrap().alive());
}

#[test]
fn a_mode_that_needs_activation_is_never_started_without_it() {
    // AppSpec carries no credential mode: the seam admits mode none only, so the native client never starts a
    // service without the credential it would need.
    let d = provider();
    let a = apps(&d);
    AppHost::start(&a, &svc("web")).unwrap();
    assert_eq!(d.spec_json("web").unwrap()["credentials"]["mode"], "none");
}

/// Defeat run: the plan-wide admission is what refuses a whole plan before its first side effect. Starting each
/// service without admitting the plan first lets the first service start before the second is refused.
#[test]
fn defeat_run_without_admission_a_second_service_would_start_before_the_first_is_refused() {
    let d = provider();
    let a = apps(&d);
    let ok = svc("web");
    let mut bad = svc("worker");
    bad.profile = "local-app".into();
    // The deployer admits every spec first: nothing starts.
    let plan = [ok.clone(), bad.clone()];
    assert!(plan.iter().any(|s| AppHost::admit(&a, s).is_err()));
    assert!(d.effects().is_empty());
    // The defeat: skip admission, start in order.
    AppHost::start(&a, &ok).unwrap();
    assert!(AppHost::start(&a, &bad).is_err());
    assert!(
        !d.effects().is_empty(),
        "a partial deployment is left behind"
    );
}
