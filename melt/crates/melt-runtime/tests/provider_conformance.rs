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
