//! Tests for `melt-runtime::native_job` (feature `platform-task-request-executor`).
//!
//! Evidence class: ADVISORY. The provider is a stateful in-process double (`Dbl`) that models create, prepare,
//! activate, exact-incarnation stop, a log stream and the refusals the native server gives. No real container,
//! no fastenv server and no protected profile ran. Image tree and volume data are not mounted into a job by the
//! native server yet, so the double refuses a source volume the way the server does (`volumes`).
//!
//! Defeat runs: `defeat_run_a_skipped_stop_leaves_the_child_running` and
//! `defeat_run_a_weakened_profile_is_visible_in_the_provider_spec`.

use fastenv::backend::*;
use melt_runtime::native_job::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

struct Inc {
    id: IncarnationId,
    lifecycle: Lifecycle,
    exit: Option<ExitView>,
}
#[derive(Default)]
struct Svc {
    spec: Option<ServiceSpec>,
    incs: Vec<Inc>,
}
#[derive(Default)]
struct Inner {
    svcs: BTreeMap<String, Svc>,
    ops: HashMap<String, (String, Operation)>,
    /// `op:service` for every mutation that took effect.
    log: Vec<String>,
    next: u64,
    unknown_on: Option<&'static str>,
    text: String,
    refuse_volumes: bool,
}

#[derive(Clone, Default)]
struct Dbl(Arc<Mutex<Inner>>);

impl Dbl {
    fn g(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap()
    }
    fn log(&self) -> Vec<String> {
        self.g().log.clone()
    }
    fn finish(&self, service: &str, exit: ExitView) {
        let mut g = self.g();
        let i = g.svcs.get_mut(service).unwrap().incs.last_mut().unwrap();
        i.lifecycle = Lifecycle::Exited;
        i.exit = Some(exit);
    }
    fn spec_of(&self, service: &str) -> ServiceSpec {
        self.g().svcs[service].spec.clone().unwrap()
    }
}

fn caps() -> Capabilities {
    Capabilities {
        provider: "test-double".into(),
        backend_version: 1,
        protocol_versions: vec![PROTOCOL_VERSION],
        tiers: vec!["grant".into()],
        profiles: vec!["native-worker".into(), "native-service".into()],
        credential_modes: vec!["none".into(), "ccsd-proxy".into()],
        operations: ["create", "prepare", "activate", "stop", "remove"]
            .map(String::from)
            .to_vec(),
        egress_endpoints: vec!["queue-api".into()],
        network_admission: NetworkAdmission::None,
        ingress_endpoints: vec![],
        health_endpoints: vec![],
        disk: None,
        durable_operations: true,
        generations: true,
        events: false,
        logs: true,
        bounds: Bounds::default(),
    }
}

fn fail(req: &Envelope, why: &str) -> Operation {
    Operation {
        request: req.request.clone(),
        digest: req.body_digest(),
        state: OperationState::Failed { reason: why.into() },
    }
}

impl Backend for Dbl {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(caps())
    }
    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        caps().admit(env)?;
        let mut g = self.g();
        let key = env.request.to_string();
        let digest = env.body_digest();
        if let Some((d, op)) = g.ops.get(&key) {
            assert_eq!(*d, digest, "a request id was reused with another body");
            return Ok(op.clone());
        }
        let name = env.scope.service_id.to_string();
        let ok = |result: Value| Operation {
            request: env.request.clone(),
            digest: digest.clone(),
            state: OperationState::Succeeded { result },
        };
        if g.unknown_on == Some(env.body.op()) {
            g.unknown_on = None;
            let op = Operation {
                request: env.request.clone(),
                digest: digest.clone(),
                state: OperationState::Unknown {
                    reason: "the double lost the reply".into(),
                },
            };
            g.ops.insert(key, (digest, op.clone()));
            return Ok(op);
        }
        let op = match &env.body {
            Mutation::Create { spec } => {
                if g.refuse_volumes && !spec.volumes.is_empty() {
                    return Err(BackendError::Refused(Refusal::new(
                        "launcher",
                        "the launcher mounts no job root or volume",
                        Some("job-root-and-volume-mounts"),
                    )));
                }
                if g.svcs.get(&name).is_some_and(|s| s.spec.is_some()) {
                    fail(env, "already-exists")
                } else {
                    g.log.push(format!("create:{name}"));
                    g.svcs.entry(name).or_default().spec = Some(spec.clone());
                    ok(json!({"generation": 1}))
                }
            }
            Mutation::Prepare => {
                g.next += 1;
                let id = IncarnationId::parse(&format!("11111111-0000-4000-8000-{:012x}", g.next))
                    .unwrap();
                g.log.push(format!("prepare:{name}"));
                g.svcs.get_mut(&name).unwrap().incs.push(Inc {
                    id: id.clone(),
                    lifecycle: Lifecycle::Prepared,
                    exit: None,
                });
                ok(json!({"incarnation": id.to_string()}))
            }
            Mutation::Activate => {
                let want = env.incarnation.clone().unwrap();
                let i = g
                    .svcs
                    .get_mut(&name)
                    .and_then(|s| s.incs.iter_mut().find(|i| i.id == want))
                    .unwrap();
                i.lifecycle = Lifecycle::Running;
                g.log.push(format!("activate:{name}"));
                ok(json!({"incarnation": want.to_string()}))
            }
            Mutation::Stop { .. } => {
                let want = env.incarnation.clone().unwrap();
                match g
                    .svcs
                    .get_mut(&name)
                    .and_then(|s| s.incs.iter_mut().find(|i| i.id == want))
                {
                    Some(i) if i.lifecycle == Lifecycle::Running => {
                        i.lifecycle = Lifecycle::Exited;
                        i.exit = Some(ExitView::Signal(15));
                        g.log.push(format!("stop:{name}"));
                        ok(json!({"incarnation": want.to_string()}))
                    }
                    _ => fail(env, "wrong-incarnation or not running"),
                }
            }
            other => fail(env, &format!("double does not run {}", other.op())),
        };
        g.ops.insert(key, (digest, op.clone()));
        Ok(op)
    }
    fn operation(&self, _: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.g()
            .ops
            .get(&r.to_string())
            .map(|(_, o)| o.clone())
            .ok_or_else(|| BackendError::Refused(Refusal::new("request", "no record", None)))
    }
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let g = self.g();
        let mut services = Vec::new();
        if let Some(i) = g
            .svcs
            .get(scope.service_id.as_str())
            .and_then(|s| s.incs.last())
        {
            services.push(ServiceView {
                scope: scope.clone(),
                generation: Generation::new(1),
                incarnation: Some(i.id.clone()),
                lifecycle: i.lifecycle,
                health: HealthState::Unobserved,
                exit: i.exit,
                note: None,
            });
        }
        Ok(Snapshot {
            revision: 0,
            cursor: Cursor(0),
            services,
        })
    }
    fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
        Err(BackendError::Refused(Refusal::new("events", "none", None)))
    }
    fn logs(&self, inc: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
        let (tx, rx) = stream(8, None);
        let text = self.g().text.clone();
        let gap = StreamItem::Gap {
            snapshot_revision: 0,
            earliest_cursor: Cursor(0),
        };
        tx.offer(
            LogChunk {
                incarnation: inc.clone(),
                at: LogCursor {
                    segment: 0,
                    offset: 0,
                },
                text,
            },
            gap,
        );
        tx.end_with_reason(StreamEnd::Closed);
        Ok(rx)
    }
}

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
    let d = Dbl::default();
    d.g().text = "hello from the job\n".into();
    let j = jobs(&d);
    let start = j.start(&job("op-1")).unwrap();
    assert_eq!(d.log(), ["create:op-1", "prepare:op-1", "activate:op-1"]);
    // A retry after a lost reply resends the same requests and starts nothing.
    let again = j.start(&job("op-1")).unwrap();
    assert_eq!(again, start);
    assert_eq!(d.log().len(), 3);
    let seen = j.observe("op-1").unwrap();
    assert_eq!(seen.phase, JobPhase::Running);
    assert!(seen.alive());
    assert_eq!(seen.incarnation.as_deref(), Some(start.incarnation.as_str()));
    d.finish("op-1", ExitView::Code(0));
    let seen = j.observe("op-1").unwrap();
    assert_eq!(seen.phase, JobPhase::Exited);
    assert_eq!(seen.exit, Some(JobExit::Code(0)));
    assert!(!seen.alive());
    assert_eq!(j.logs(&start.incarnation).unwrap(), "hello from the job\n");
    assert_eq!(j.observe("never").unwrap().phase, JobPhase::Absent);
}

#[test]
fn the_provider_spec_carries_the_bounds_the_job_asked_for() {
    let d = Dbl::default();
    let mut spec = job("op-2");
    spec.egress = vec!["queue-api".into()];
    jobs(&d).start(&spec).unwrap();
    let wire = d.spec_of("op-2");
    assert_eq!(wire.profile, "native-worker");
    assert_eq!(wire.tier, "grant");
    assert_eq!(wire.credentials.mode, "none");
    assert_eq!(wire.network.egress, ["queue-api"]);
    assert!(wire.network.ingress.is_empty());
    assert_eq!(wire.limits.wall_clock_secs, Some(30));
    assert_eq!(wire.limits.memory_bytes, Some(1 << 28));
    assert_eq!(wire.limits.pids, Some(64));
}

#[test]
fn an_unproven_request_is_unsupported_and_nothing_is_started() {
    let d = Dbl::default();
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
    assert!(d.log().is_empty(), "a refusal changes nothing");
}

#[test]
fn a_credential_mode_that_needs_activation_is_never_started_without_it() {
    let d = Dbl::default();
    let mut spec = job("op-4");
    spec.credentials_mode = "ccsd-proxy".into();
    // The double lists ccsd-proxy, yet this client runs no activation: unsupported, not started.
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "credentials.activation"
    ));
    assert!(d.log().is_empty());
}

#[test]
fn a_source_volume_the_provider_does_not_mount_is_refused_by_name() {
    let d = Dbl::default();
    d.g().refuse_volumes = true;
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
    assert!(d.log().is_empty());
}

#[test]
fn an_unknown_outcome_is_never_retried_as_new_work() {
    let d = Dbl::default();
    d.g().unknown_on = Some("activate");
    let j = jobs(&d);
    assert!(matches!(j.start(&job("op-6")), Err(JobError::Unknown(_))));
    // The retry resends the same request IDs: the stored unknown is returned, and nothing starts twice.
    assert!(matches!(j.start(&job("op-6")), Err(JobError::Unknown(_))));
    assert_eq!(d.log(), ["create:op-6", "prepare:op-6"]);
}

#[test]
fn stop_names_the_exact_incarnation_and_ends_the_child() {
    let d = Dbl::default();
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
    let d = Dbl::default();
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
    let d = Dbl::default();
    let j = jobs(&d);
    j.set_defeat(JobDefeat::WeakenProfile);
    j.start(&job("op-9")).unwrap();
    assert_ne!(
        d.spec_of("op-9").profile,
        "native-worker",
        "the defeat weakens the profile, and the assertion in the other test fails on it"
    );
}
