//! The Docker backend (`fastenv::docker`, feature `docker`) over an in-memory engine
//! (feature `fastenv-docker-backend`).
//!
//! No container starts here and no Docker daemon is needed, so these tests run in every lane. They
//! prove the adapter's decisions: durable intent, reconciliation by controlled labels and immutable
//! container IDs, refusal of what Docker cannot enforce, and the conformance report's honesty. They
//! say nothing about Docker itself. The same suite against a real engine is `docker_conformance.rs`.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use fastenv::backend::*;
use fastenv::conformance::docker::{DockerHarness, EngineKind};
use fastenv::conformance::{
    run_profile, EvidenceTier, Harness, Outcome, OverclaimCode, ProviderKind, Verdict, Workload,
};
use fastenv::docker::fake::{FakeEngine, FakeFault};
use fastenv::docker::{
    DockerBackend, DockerConfig, DockerDefeat, Engine, LABEL_INCARNATION, LABEL_OWNER,
};
use fastenv::journal::{Fault, Point};
use serde_json::json;
use support::TempDir;

const SESSION: &str = "5b2f4c1e-0000-4000-8000-000000000001";

fn workload() -> Workload {
    Workload {
        image: ImageRef {
            repository: "acme/app".into(),
            digest: format!("sha256:{}", "d".repeat(64)),
        },
        service: vec!["/bin/sleep".into(), "3600".into()],
        exec: vec!["/bin/true".into()],
        // The Docker cases run unlimited services, as before the default workload
        // declared the native server's required limits.
        limits: Limits::default(),
    }
}

fn uuid() -> String {
    fastenv::journal::fresh_uuid().unwrap()
}

fn scope(service: &str) -> Scope {
    Scope {
        deployment_id: DeploymentId::parse("docker-tests").unwrap(),
        service_id: ServiceId::parse(service).unwrap(),
    }
}

fn env(scope: &Scope, gen: Option<u64>, inc: Option<&IncarnationId>, body: Mutation) -> Envelope {
    Envelope {
        protocol: 1,
        session: SessionId::parse(SESSION).unwrap(),
        request: RequestId::parse(&uuid()).unwrap(),
        scope: scope.clone(),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.cloned(),
        body,
    }
}

fn spec() -> ServiceSpec {
    let w = workload();
    ServiceSpec {
        image: w.image,
        command: w.service,
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits::default(),
        tier: "grant".into(),
        profile: "local-app".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

struct Rig {
    dir: TempDir,
    engine: Arc<FakeEngine>,
    b: Option<DockerBackend>,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let dir = TempDir::new(tag);
        let engine = FakeEngine::new();
        let (b, _) = DockerBackend::open(
            DockerConfig::new(dir.path().join("adapter")),
            engine.clone(),
        )
        .unwrap();
        Rig {
            dir,
            engine,
            b: Some(b),
        }
    }

    fn b(&self) -> &DockerBackend {
        self.b.as_ref().unwrap()
    }

    /// Die and come back, as a controller restart does. Containers stay in the engine.
    fn restart(&mut self, defeat: Option<DockerDefeat>) -> Vec<RequestId> {
        self.b = None;
        let mut cfg = DockerConfig::new(self.dir.path().join("adapter"));
        cfg.defeat = defeat;
        let (b, rec) = DockerBackend::open(cfg, self.engine.clone()).unwrap();
        self.b = Some(b);
        rec.interrupted
    }

    fn ok(&self, e: &Envelope) -> Operation {
        let op = self.b().submit(e).unwrap();
        assert!(op.is_succeeded(), "{:?} -> {:?}", e.body.op(), op.state);
        op
    }

    /// create + prepare, returns the stopped service.
    fn prepared(&self, service: &str) -> (Scope, IncarnationId) {
        let sc = scope(service);
        self.ok(&env(&sc, None, None, Mutation::Create { spec: spec() }));
        self.ok(&env(&sc, Some(1), None, Mutation::Prepare));
        let inc = self.view(&sc).incarnation.unwrap();
        (sc, inc)
    }

    fn running(&self, service: &str) -> (Scope, IncarnationId) {
        let (sc, inc) = self.prepared(service);
        self.ok(&env(&sc, Some(1), Some(&inc), Mutation::Activate));
        (sc, inc)
    }

    fn view(&self, sc: &Scope) -> ServiceView {
        self.b()
            .snapshot(sc)
            .unwrap()
            .services
            .into_iter()
            .find(|v| &v.scope == sc)
            .expect("service in snapshot")
    }

    fn owned(&self) -> Vec<fastenv::docker::ContainerState> {
        self.engine
            .list_by_label(LABEL_OWNER, self.b().owner())
            .unwrap()
    }
}

// ---- capabilities and refusals ------------------------------------------------------------------

#[test]
fn it_passes_the_shared_adapter_contract_and_reports_only_what_it_proves() {
    let r = Rig::new("docker-caps");
    for (name, res) in run_adapter_contract(r.b()) {
        assert!(res.is_ok(), "vector {name}: {res:?}");
    }
    let c = r.b().capabilities().unwrap();
    assert_eq!(c.provider, fastenv::docker::PROVIDER);
    assert_eq!(c.profiles, ["local-app"]);
    assert_eq!(
        c.credential_modes,
        ["none", "file"],
        "file object supported, ccsd-proxy refused"
    );
    assert!(
        c.egress_endpoints.is_empty(),
        "bridge membership restricts nothing to an endpoint"
    );
    assert!(c.disk.is_none() && c.logs);
    assert!(c.durable_operations && c.generations && c.events);
    assert!(
        !c.operations.iter().any(|o| o == "pull"),
        "no image admission is wired to a pull"
    );
    assert!(!c.tiers.iter().any(|t| t == "trusted"));
    // The engine facts were read, not assumed.
    assert_eq!(r.b().engine_info().engine_version, "fake-1");
}

#[test]
fn what_docker_cannot_enforce_is_refused_by_name_before_any_engine_call() {
    let r = Rig::new("docker-refuse");
    let sc = scope("refused");
    let ask = |change: &dyn Fn(&mut ServiceSpec)| {
        let mut s = spec();
        change(&mut s);
        match r
            .b()
            .submit(&env(&sc, None, None, Mutation::Create { spec: s }))
        {
            Err(BackendError::Refused(x)) => x,
            other => panic!("{other:?}"),
        }
    };
    let x = ask(&|s| s.credentials.mode = "ccsd-proxy".into());
    assert_eq!(
        (x.field.as_str(), x.missing_capability.as_deref()),
        ("credentials.mode", Some("credentials:ccsd-proxy"))
    );
    let x = ask(&|s| s.credentials.mode = "vault".into());
    assert_eq!(x.missing_capability.as_deref(), Some("credentials:vault"));
    let x = ask(&|s| {
        s.files = vec![fastenv::backend::FileMount {
            path: "/dev/shm/x".into(),
            content: String::new(),
            mode: Some(0o600),
        }]
    });
    assert_eq!(x.field, "files.path");
    let x = ask(&|s| {
        s.volumes = vec![fastenv::backend::VolumeMount {
            name: "data".into(),
            path: "/proc/x".into(),
            read_only: false,
            before_service: None,
        }]
    });
    assert_eq!(x.field, "volumes.path");
    let x = ask(&|s| s.network.egress = vec!["collector".into()]);
    assert_eq!(
        (x.field.as_str(), x.missing_capability.as_deref()),
        ("network.egress", Some("egress:collector"))
    );
    let x = ask(&|s| s.network.ingress = vec!["web".into()]);
    assert_eq!(x.missing_capability.as_deref(), Some("ingress"));
    let x = ask(&|s| s.limits.disk_bytes = Some(1 << 30));
    assert_eq!(x.missing_capability.as_deref(), Some("disk"));
    let x = ask(&|s| s.limits.wall_clock_secs = Some(60));
    assert_eq!(
        (x.field.as_str(), x.missing_capability.as_deref()),
        ("limits.wall_clock_secs", Some("deadline"))
    );
    let x = ask(&|s| s.tier = "trusted".into());
    assert_eq!(x.field, "tier");
    let x = ask(&|s| {
        s.env.insert("A=B".into(), "x".into());
    });
    assert_eq!(x.field, "env", "{x}");
    let x = ask(&|s| s.limits.memory_bytes = Some(1024));
    assert_eq!(x.field, "limits.memory_bytes");
    // A pull, a warm fork (version 0 `fork`) and an unknown field never reach the engine.
    let pull = env(
        &sc,
        None,
        None,
        Mutation::Pull {
            image: spec().image,
        },
    );
    assert!(
        matches!(r.b().submit(&pull), Err(BackendError::Refused(x)) if x.missing_capability.as_deref() == Some("op:pull"))
    );
    assert!(fastenv::backend::decode_envelope(
        &json!({"protocol":1,"session":SESSION,"request":uuid(),"scope":{"deployment_id":"d","service_id":"s"},"body":{"op":"fork"}}).to_string(),
        &[1]
    ).is_err(), "a warm fork is not a version 1 operation");
    assert!(
        r.engine
            .calls()
            .iter()
            .all(|c| c == "list" || c == "inspect"),
        "refusals made engine calls: {:?}",
        r.engine.calls()
    );
}

// ---- the lifecycle against the engine ----------------------------------------------------------

#[test]
fn prepare_creates_a_stopped_labeled_container_and_activate_starts_it() {
    let r = Rig::new("docker-lifecycle");
    let (sc, inc) = r.prepared("web");
    let v = r.view(&sc);
    assert_eq!(v.lifecycle, Lifecycle::Prepared);
    let owned = r.owned();
    assert_eq!(owned.len(), 1);
    let c = &owned[0];
    assert!(
        !c.running && !c.started,
        "prepare must not run application code"
    );
    assert_eq!(c.labels[LABEL_INCARNATION], inc.as_str());
    assert_eq!(c.labels["fastenv.deployment"], "docker-tests");
    assert_eq!(c.labels["fastenv.generation"], "1");
    assert_eq!(c.network_mode, "none");
    assert!(
        v.note.unwrap().contains(&c.id),
        "the snapshot names the immutable ID"
    );
    // Activation starts it.
    r.ok(&env(&sc, Some(1), Some(&inc), Mutation::Activate));
    assert!(r.engine.container(&c.id).unwrap().running);
    assert_eq!(r.view(&sc).lifecycle, Lifecycle::Running);
    // A repeated request returns the stored operation and starts nothing again.
    let again = env(&sc, Some(1), Some(&inc), Mutation::Signal { signal: 10 });
    let first = r.ok(&again);
    assert_eq!(r.b().submit(&again).unwrap(), first);
    assert_eq!(r.engine.calls().iter().filter(|c| *c == "kill").count(), 1);
    // The signal ended the model container (SIGUSR1 is 10, so exit 128 + 10). Stop records the
    // exit the engine reports, and never an exit it did not see.
    r.ok(&env(
        &sc,
        None,
        Some(&inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    let v = r.view(&sc);
    assert_eq!(
        (v.lifecycle, v.exit),
        (Lifecycle::Exited, Some(ExitView::Code(138)))
    );
    r.ok(&env(&sc, None, Some(&inc), Mutation::Remove));
    assert!(r.owned().is_empty());
}

#[test]
fn an_image_the_engine_lacks_fails_the_prepare_and_never_pulls() {
    let r = Rig::new("docker-noimage");
    let w = workload();
    r.engine
        .lack_image(&format!("{}@{}", w.image.repository, w.image.digest));
    let sc = scope("noimg");
    r.ok(&env(&sc, None, None, Mutation::Create { spec: spec() }));
    let op = r
        .b()
        .submit(&env(&sc, Some(1), None, Mutation::Prepare))
        .unwrap();
    assert!(
        matches!(&op.state, OperationState::Failed { reason } if reason.contains("never pulls")),
        "{op:?}"
    );
    assert!(r.owned().is_empty());
    assert!(!r.engine.calls().iter().any(|c| c == "create"));
}

#[test]
fn an_exit_the_engine_saw_and_a_vanished_container_reach_the_snapshot() {
    let r = Rig::new("docker-observe");
    let (sc, _inc) = r.running("watched");
    let id = r.owned()[0].id.clone();
    r.engine.set_health(&id, Some("starting"));
    assert_eq!(r.view(&sc).health, HealthState::Starting);
    r.engine.set_health(&id, Some("healthy"));
    assert_eq!(r.view(&sc).health, HealthState::Healthy);
    r.engine.set_health(&id, Some("unhealthy"));
    assert_eq!(r.view(&sc).health, HealthState::Unhealthy);
    r.engine.set_health(&id, None);
    assert_eq!(
        r.view(&sc).health,
        HealthState::Unobserved,
        "no health check is not healthy"
    );
    r.engine.exit_container(&id, 3);
    let v = r.view(&sc);
    assert_eq!(
        (v.lifecycle, v.exit),
        (Lifecycle::Exited, Some(ExitView::Code(3)))
    );

    let (sc2, _) = r.running("vanishing");
    let gone = r
        .owned()
        .into_iter()
        .find(|c| c.labels["fastenv.service"] == "vanishing")
        .unwrap();
    r.engine.vanish(&gone.id);
    let v = r.view(&sc2);
    assert_eq!(
        v.lifecycle,
        Lifecycle::Uncertain,
        "a missing container is not reported running or removed"
    );
}

// ---- reconciliation by label and immutable ID ---------------------------------------------------

#[test]
fn a_create_whose_reply_was_lost_is_found_by_its_label_and_never_created_twice() {
    let r = Rig::new("docker-lost-create");
    let sc = scope("lost");
    r.ok(&env(&sc, None, None, Mutation::Create { spec: spec() }));
    r.engine.fault_next("create", FakeFault::LoseReply);
    let e = env(&sc, Some(1), None, Mutation::Prepare);
    let op = r.b().submit(&e).unwrap();
    assert!(op.is_unknown(), "{op:?}");
    // A retry of the same request is the stored unknown. It creates nothing.
    assert!(r.b().submit(&e).unwrap().is_unknown());
    assert_eq!(r.owned().len(), 1);
    // Reconciliation finds the container by the operation label and resolves the operation.
    let report = r.b().reconcile().unwrap();
    assert_eq!(report.adopted.len(), 1);
    let now = r.b().operation(&e.session, &e.request).unwrap();
    assert!(now.is_succeeded(), "{now:?}");
    let id = r.owned()[0].id.clone();
    assert!(
        matches!(&now.state, OperationState::Succeeded { result } if result["container_id"] == id.as_str())
    );
    assert_eq!(r.view(&sc).lifecycle, Lifecycle::Prepared);
    assert_eq!(
        r.engine.calls().iter().filter(|c| *c == "create").count(),
        1
    );
    // It can be activated: the barrier is the journal's identity, and it exists.
    let inc = r.view(&sc).incarnation.unwrap();
    r.ok(&env(&sc, Some(1), Some(&inc), Mutation::Activate));
}

#[test]
fn a_create_that_never_reached_the_engine_resolves_failed_and_the_scope_can_prepare_again() {
    let r = Rig::new("docker-lost-request");
    let sc = scope("never");
    r.ok(&env(&sc, None, None, Mutation::Create { spec: spec() }));
    r.engine.fault_next("create", FakeFault::LoseRequest);
    let e = env(&sc, Some(1), None, Mutation::Prepare);
    assert!(r.b().submit(&e).unwrap().is_unknown());
    r.b().reconcile().unwrap();
    let now = r.b().operation(&e.session, &e.request).unwrap();
    assert!(
        matches!(now.state, OperationState::Failed { .. }),
        "{now:?}"
    );
    assert_eq!(r.view(&sc).lifecycle, Lifecycle::Failed);
    assert!(r.owned().is_empty());
    // The failed request is final. A new request ID prepares again.
    r.ok(&env(&sc, Some(1), None, Mutation::Prepare));
    assert_eq!(r.owned().len(), 1);
}

#[test]
fn an_activation_lost_either_way_is_settled_from_the_containers_start_time() {
    let r = Rig::new("docker-lost-start");
    // The start happened and the reply was lost.
    let (sc, inc) = r.prepared("started");
    r.engine.fault_next("start", FakeFault::LoseReply);
    let e = env(&sc, Some(1), Some(&inc), Mutation::Activate);
    assert!(r.b().submit(&e).unwrap().is_unknown());
    r.b().reconcile().unwrap();
    assert!(r
        .b()
        .operation(&e.session, &e.request)
        .unwrap()
        .is_succeeded());
    assert_eq!(r.view(&sc).lifecycle, Lifecycle::Running);
    // The start never happened.
    let (sc2, inc2) = r.prepared("unstarted");
    r.engine.fault_next("start", FakeFault::LoseRequest);
    let e2 = env(&sc2, Some(1), Some(&inc2), Mutation::Activate);
    assert!(r.b().submit(&e2).unwrap().is_unknown());
    r.b().reconcile().unwrap();
    let now = r.b().operation(&e2.session, &e2.request).unwrap();
    assert!(
        matches!(now.state, OperationState::Failed { .. }),
        "{now:?}"
    );
    let id = r
        .owned()
        .into_iter()
        .find(|c| c.labels["fastenv.service"] == "unstarted")
        .unwrap()
        .id;
    assert!(
        !r.engine.container(&id).unwrap().running,
        "a failed activation must not leave it running"
    );
    assert_eq!(r.view(&sc2).lifecycle, Lifecycle::Failed);
}

#[test]
fn an_exec_or_signal_that_may_have_run_is_never_resolved_and_never_run_again() {
    let mut r = Rig::new("docker-unknown-exec");
    let (sc, inc) = r.running("execd");
    let id = r.owned()[0].id.clone();
    for (label, fault) in [
        ("lost reply", FakeFault::LoseReply),
        ("lost request", FakeFault::LoseRequest),
    ] {
        r.engine.fault_next("exec", fault);
        let e = env(
            &sc,
            Some(1),
            Some(&inc),
            Mutation::Exec {
                command: vec!["/bin/true".into()],
                limits: Limits::default(),
            },
        );
        assert!(r.b().submit(&e).unwrap().is_unknown(), "{label}");
        let before = r.engine.exec_count(&e.request);
        // Reconciliation, a restart and a retry change nothing.
        r.b().reconcile().unwrap();
        r.restart(None);
        for _ in 0..2 {
            assert!(r.b().submit(&e).unwrap().is_unknown(), "{label}");
            assert!(!r
                .b()
                .operation(&e.session, &e.request)
                .unwrap()
                .is_succeeded());
        }
        assert_eq!(
            r.engine.exec_count(&e.request),
            before,
            "{label}: the exec ran again"
        );
    }
    // An engine error is not the command's exit. It is unknown, not a failure and not a success.
    r.engine
        .refuse_exec("Error response from daemon: policy refuses exec");
    let e = env(
        &sc,
        Some(1),
        Some(&inc),
        Mutation::Exec {
            command: vec!["/bin/true".into()],
            limits: Limits::default(),
        },
    );
    let op = r.b().submit(&e).unwrap();
    assert!(op.is_unknown(), "{op:?}");
    // A signal lost mid-flight is final too.
    let s = env(&sc, Some(1), Some(&inc), Mutation::Signal { signal: 15 });
    r.engine.fault_next("kill", FakeFault::LoseReply);
    assert!(r.b().submit(&s).unwrap().is_unknown());
    r.b().reconcile().unwrap();
    assert!(r
        .b()
        .operation(&s.session, &s.request)
        .unwrap()
        .is_unknown());
    assert!(r.engine.container(&id).is_some());
}

#[test]
fn death_after_the_engine_created_the_container_is_recovered_by_label() {
    let dir = TempDir::new("docker-die");
    let engine = FakeEngine::new();
    let plan = Arc::new(std::sync::Mutex::new(false));
    let hook_plan = plan.clone();
    let mut cfg = DockerConfig::new(dir.path().join("adapter"));
    cfg.journal_fault = Some(Arc::new(move |kind, point, _| {
        let mut armed = hook_plan.lock().unwrap();
        if *armed && kind == "result" && point == Point::BeforeWrite {
            *armed = false;
            Fault::Crash
        } else {
            Fault::None
        }
    }));
    let (b, _) = DockerBackend::open(cfg, engine.clone()).unwrap();
    let sc = scope("died");
    let create = env(&sc, None, None, Mutation::Create { spec: spec() });
    assert!(b.submit(&create).unwrap().is_succeeded());
    // The controller dies between the engine's create and the journaled result.
    *plan.lock().unwrap() = true;
    let prepare = env(&sc, Some(1), None, Mutation::Prepare);
    assert!(b.submit(&prepare).is_err());
    assert_eq!(
        engine.list_by_label(LABEL_OWNER, b.owner()).unwrap().len(),
        1,
        "the container exists"
    );
    drop(b);
    let (b, rec) = DockerBackend::open(
        DockerConfig::new(dir.path().join("adapter")),
        engine.clone(),
    )
    .unwrap();
    assert_eq!(rec.interrupted, vec![prepare.request.clone()]);
    let op = b.operation(&prepare.session, &prepare.request).unwrap();
    assert!(op.is_succeeded(), "reconciled on open: {op:?}");
    assert_eq!(b.adopted_ids().len(), 1);
    let v = b.snapshot(&sc).unwrap().services.remove(0);
    assert_eq!(v.lifecycle, Lifecycle::Prepared);
    // The same request again is the stored answer, and creates nothing.
    assert!(b.submit(&prepare).unwrap().is_succeeded());
    assert_eq!(engine.calls().iter().filter(|c| *c == "create").count(), 1);
}

#[test]
fn a_lookalike_is_never_adopted_whatever_it_copies() {
    let mut r = Rig::new("docker-lookalike");
    let (sc, inc) = r.running("target");
    let real = r.owned().remove(0);

    // 1. A name that matches the service and nothing else.
    let named = r.engine.plant(BTreeMap::new(), "target-copy");
    // 2. Every label copied except the owner.
    let mut l = real.labels.clone();
    l.insert(LABEL_OWNER.into(), "someone-else".into());
    let copied = r.engine.plant(l, "copy-1");
    // 3. Every label copied including the owner and the request: only the immutable ID differs.
    let forged = r.engine.plant(real.labels.clone(), "copy-2");
    r.restart(None);
    let adopted = r.b().adopted_ids();
    assert_eq!(
        adopted,
        vec![real.id.clone()],
        "only the container the journal recorded is adopted"
    );
    let why: BTreeMap<_, _> = r.b().unadopted().into_iter().collect();
    assert!(why[&forged].contains("immutable ID"), "{why:?}");
    for id in [&named, &copied, &forged] {
        let c = r.engine.container(id).unwrap();
        assert!(!c.running && !c.started, "a lookalike was touched");
    }
    assert_eq!(r.view(&sc).lifecycle, Lifecycle::Running);
    // Stop and remove act on the recorded container only.
    r.ok(&env(
        &sc,
        None,
        Some(&inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    r.ok(&env(&sc, None, Some(&inc), Mutation::Remove));
    assert!(r.engine.container(&real.id).is_none());
    for id in [&named, &copied, &forged] {
        assert!(
            r.engine.container(id).is_some(),
            "removing the service removed a lookalike"
        );
    }
}

#[test]
fn the_adopt_by_name_defeat_adopts_the_lookalike_and_the_lookalike_is_visible() {
    let mut r = Rig::new("docker-adopt-defeat");
    let (_sc, inc) = r.running("target");
    let real = r.owned().remove(0);
    let mut l = real.labels.clone();
    l.insert(LABEL_OWNER.into(), "someone-else".into());
    let copied = r.engine.plant(l, "copy-1");
    r.restart(Some(DockerDefeat::AdoptByName));
    let adopted = r.b().adopted_ids();
    assert!(
        adopted.contains(&copied),
        "the defeat must adopt the copy: {adopted:?}"
    );
    assert_ne!(
        r.b().container_state(&inc).unwrap().unwrap().id,
        real.id,
        "the incarnation is bound to the wrong container"
    );
}

// ---- the conformance suite ---------------------------------------------------------------------

#[test]
fn the_suite_reports_the_fake_engine_run_honestly() {
    let h = DockerHarness::new(EngineKind::Fake(FakeEngine::new()), workload()).unwrap();
    let r = run_profile(&h, "local-app");
    eprintln!("{}", r.summary());
    assert_eq!(r.validate(), vec![]);
    assert_eq!(r.counts.failed, 0, "{}", r.summary());
    assert_eq!(r.counts.skipped, 0, "{}", r.summary());
    // The signals case ran and asserted.
    assert!(
        matches!(r.result("docker-provider-specific-signals").unwrap().outcome, Outcome::Asserted { assertions } if assertions > 30)
    );
    // All required cases for local-app are now implemented; the profile is supported.
    match &r.verdict {
        Verdict::Supported => {}
        other => panic!("{other:?}"),
    }
    assert!(r.claims.profile_supported);
    assert!(!r.claims.grant_proof);
    // An in-memory engine is fixture evidence and says so.
    assert_eq!(
        (r.subject.kind, r.subject.evidence),
        (ProviderKind::Fixture, EvidenceTier::Fixture)
    );
    assert_eq!(
        r.capabilities.as_ref().unwrap().provider,
        fastenv::docker::PROVIDER
    );
    assert!(r.method.iter().any(|m| m.contains("in-memory model")));
    // The activation barrier is not required of local-app, and Docker has none.
    assert!(r
        .result("activation-barrier-holds-application-code")
        .is_none());
}

#[test]
fn every_other_profile_is_unsupported_and_the_refusal_cases_pass_on_their_own() {
    let h = DockerHarness::new(EngineKind::Fake(FakeEngine::new()), workload()).unwrap();
    for p in [
        "native-worker",
        "native-agent-proxy",
        "native-service",
        "ci-isolated",
    ] {
        let r = run_profile(&h, p);
        assert!(
            matches!(&r.verdict, Verdict::Unsupported { missing } if missing == &[format!("profile:{p}")]),
            "{p}: {}",
            r.summary()
        );
        assert_eq!(r.validate(), vec![], "{p}");
        for id in [
            "adapter-contract-vectors",
            "egress-collector-is-never-automatic",
            "unproven-disk-bound-is-refused",
        ] {
            assert!(
                matches!(r.result(id).unwrap().outcome, Outcome::RefusalVerified { assertions } if assertions > 0),
                "{p}: {id}"
            );
        }
    }
    // The contract subset needs the activation barrier Docker cannot give, so it is unsupported too.
    let r = run_profile(&h, "contract-v1-core");
    assert!(
        matches!(r.verdict, Verdict::Unsupported { .. }),
        "{}",
        r.summary()
    );
}

#[test]
fn a_docker_report_cannot_claim_grant_proof() {
    let h = DockerHarness::new(EngineKind::Fake(FakeEngine::new()), workload()).unwrap();
    let mut r = run_profile(&h, "local-app");
    r.subject.tier_label = "grant".into();
    r.subject.evidence = EvidenceTier::Grant;
    r.claims.grant_proof = true;
    let codes: Vec<_> = r.validate().into_iter().map(|o| o.code).collect();
    assert!(codes.contains(&OverclaimCode::TierRelabeled), "{codes:?}");
    assert!(
        codes.contains(&OverclaimCode::GrantProofUnearned),
        "{codes:?}"
    );
    let mut r = run_profile(&h, "local-app");
    r.results[0].outcome = fastenv::conformance::Outcome::NotCovered {
        reason: "gap".into(),
        owner: "fastenv".into(),
    };
    r.verdict = Verdict::Incomplete {
        open: vec![r.results[0].id.clone()],
    };
    r.claims.profile_supported = true;
    let codes: Vec<_> = r.validate().into_iter().map(|o| o.code).collect();
    assert!(
        codes.contains(&OverclaimCode::SupportedWithoutProof),
        "{codes:?}"
    );
}

#[test]
fn defeat_runs_name_only_adoption_and_bridge_as_collector_policy_are_detected() {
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
            DockerDefeat::BridgeAsCollectorPolicy,
            "egress-collector-is-never-automatic",
        ),
        (
            DockerDefeat::RefusedMountAsSupported,
            "docker-provider-specific-signals",
        ),
    ] {
        let h = DockerHarness::defeated(EngineKind::Fake(FakeEngine::new()), workload(), defeat)
            .unwrap();
        let r = run_profile(&h, "local-app");
        eprintln!("{defeat:?}\n{}", r.summary());
        match &r.verdict {
            Verdict::Failed { cases } => {
                assert!(cases.iter().any(|c| c == expect), "{defeat:?}: {cases:?}")
            }
            other => panic!("{defeat:?}: {other:?}"),
        }
        assert!(!r.claims.profile_supported);
        assert!(h.method().iter().any(|m| m.contains("DEFEAT RUN")));
    }
}

#[test]
fn a_service_with_no_working_exec_skips_the_exec_cases_by_name_and_is_not_supported() {
    let engine = FakeEngine::new();
    engine.refuse_exec("Error response from daemon: policy refuses POST /containers/x/exec");
    let h = DockerHarness::new(EngineKind::Fake(engine), workload()).unwrap();
    assert!(h.exec_unavailable().is_some());
    let r = run_profile(&h, "local-app");
    eprintln!("{}", r.summary());
    assert_eq!(r.validate(), vec![]);
    let skipped: Vec<&str> = r.skips().iter().map(|(id, _)| *id).collect();
    for id in [
        "retry-identity-duplicate-returns-recorded-state",
        "retry-identity-changed-body-is-refused",
        "retry-lost-reply-repeats-no-effect",
        "retry-uncertain-exec-is-never-rerun",
        "recovery-death-at-every-durable-boundary",
    ] {
        assert!(skipped.contains(&id), "{id} should skip: {skipped:?}");
    }
    assert_eq!(r.counts.failed, 0, "{}", r.summary());
    assert!(matches!(r.verdict, Verdict::Incomplete { .. }));
    assert!(r.method.iter().any(|m| m.contains("exec unavailable")));
}
