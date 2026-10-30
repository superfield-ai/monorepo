//! ADVISORY evidence for the runtime-provider adapter and the flowd semantic seam. The provider is an in-process
//! fake `Backend`, the flowd peer is an in-process fake. No container, kernel mount, wire exchange or real flowd ran.
use fastenv::backend::*;
use melt_flow::fixture::*;
use melt_flow::flowd::*;
use melt_flow::graph::*;
use melt_flow::journal::MemoryJournal;
use melt_flow::runner::*;
use melt_flow::runtime::RuntimeStepExecutor;
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Mutex;

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

fn spec(tag_only: bool, volumes: bool, mode: &str) -> ServiceSpec {
    serde_json::from_value(serde_json::json!({
        "image": {"repository": "reg/app", "digest": if tag_only { "latest" } else { DIGEST }},
        "command": ["run"], "tier": "grant", "profile": "job",
        "credentials": {"mode": mode},
        "volumes": if volumes { serde_json::json!([{"name":"v","path":"/data"}]) } else { serde_json::json!([]) },
    }))
    .unwrap()
}

/// Fake native provider: refuses volumes (the job root and volumes are not mounted), runs a scripted exit.
#[derive(Default)]
struct FakeBackend {
    ops: Mutex<BTreeMap<String, Operation>>,
    submits: Mutex<Vec<String>>,
    state: Mutex<BTreeMap<String, ServiceView>>,
    exit_code: i32,
    hang: bool,
}
impl FakeBackend {
    fn caps() -> Capabilities {
        Capabilities {
            provider: "fake-native".into(),
            backend_version: 1,
            protocol_versions: vec![1],
            tiers: vec!["grant".into()],
            profiles: vec!["job".into()],
            credential_modes: vec!["none".into()],
            operations: ["create", "prepare", "activate", "stop"]
                .map(String::from)
                .to_vec(),
            egress_endpoints: vec![],
            network_admission: Default::default(),
            ingress_endpoints: vec![],
            health_endpoints: vec![],
            disk: None,
            durable_operations: false,
            generations: false,
            events: false,
            logs: false,
            bounds: Default::default(),
        }
    }
}
impl Backend for FakeBackend {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(Self::caps())
    }
    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        self.submits.lock().unwrap().push(env.body.op().into());
        let key = env.scope.service_id.to_string();
        let result = match &env.body {
            Mutation::Create { spec } => {
                if !spec.volumes.is_empty() {
                    return Err(BackendError::Refused(Refusal::new(
                        "volumes",
                        "not mounted into the job",
                        Some("job-root-and-volume-mounts"),
                    )));
                }
                serde_json::json!({})
            }
            Mutation::Prepare => {
                serde_json::json!({"incarnation": "00000000-0000-0000-0000-000000000001"})
            }
            Mutation::Activate => {
                let (lc, exit) = if self.hang {
                    (Lifecycle::Running, None)
                } else {
                    (Lifecycle::Exited, Some(ExitView::Code(self.exit_code)))
                };
                self.state.lock().unwrap().insert(
                    key.clone(),
                    ServiceView {
                        scope: env.scope.clone(),
                        generation: None,
                        incarnation: env.incarnation.clone(),
                        lifecycle: lc,
                        health: HealthState::Unobserved,
                        exit,
                        note: None,
                    },
                );
                serde_json::json!({})
            }
            Mutation::Stop { .. } => {
                if let Some(v) = self.state.lock().unwrap().get_mut(&key) {
                    v.lifecycle = Lifecycle::Exited;
                    v.exit = Some(ExitView::Signal(15));
                }
                serde_json::json!({})
            }
            _ => serde_json::json!({}),
        };
        let op = Operation {
            request: env.request.clone(),
            digest: env.body_digest(),
            state: OperationState::Succeeded { result },
        };
        self.ops
            .lock()
            .unwrap()
            .insert(env.request.to_string(), op.clone());
        Ok(op)
    }
    fn operation(&self, _s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.ops
            .lock()
            .unwrap()
            .get(r.as_str())
            .cloned()
            .ok_or(BackendError::Backend("no op".into()))
    }
    fn snapshot(&self, _scope: &Scope) -> Result<Snapshot, BackendError> {
        Ok(Snapshot {
            revision: 1,
            cursor: Cursor(0),
            services: self.state.lock().unwrap().values().cloned().collect(),
        })
    }
    fn events(&self, _: &Scope, _: Cursor) -> Result<EventStream, BackendError> {
        Err(BackendError::Backend("unsupported".into()))
    }
    fn logs(&self, _: &IncarnationId, _: LogCursor) -> Result<LogStream, BackendError> {
        Err(BackendError::Backend("unsupported".into()))
    }
}

fn session() -> SessionId {
    SessionId::parse("11111111-1111-1111-1111-111111111111").unwrap()
}
fn one_step_graph(attempts: u64) -> GraphIntent {
    GraphIntent {
        digest: [5; 32],
        cancellation_id: "c1".into(),
        nodes: vec![NodeIntent {
            id: "work".into(),
            needs: vec![],
            action: ActionIntent::Workload {
                deployment: "job".into(),
                effect_key: "fx-work".into(),
            },
            attempts: NonZeroU64::new(attempts).unwrap(),
        }],
    }
}
fn catalog(s: ServiceSpec) -> BTreeMap<String, ServiceSpec> {
    BTreeMap::from([("job".to_string(), s)])
}
fn go(
    g: &GraphIntent,
    ex: &dyn StepExecutor,
    ap: &FixtureApprovals,
    cancel: &CancelToken,
) -> Result<RunReport, FlowError> {
    let (br, te) = (FixtureBroker::default(), FixtureTelemetry::default());
    run(
        g,
        "exec-1",
        cancel,
        &Ports {
            executor: ex,
            credentials: &br,
            approvals: ap,
            telemetry: &te,
        },
        &mut MemoryJournal::default(),
    )
}

#[test]
fn a_step_runs_create_prepare_activate_on_the_provider() {
    let b = FakeBackend::default();
    let ex = RuntimeStepExecutor::new(&b, session(), catalog(spec(false, false, "none")));
    let rep = go(
        &one_step_graph(1),
        &ex,
        &Default::default(),
        &CancelToken::default(),
    )
    .unwrap();
    assert_eq!(rep.state, RunState::Completed);
    assert_eq!(
        *b.submits.lock().unwrap(),
        ["create", "prepare", "activate"]
    );
}

#[test]
fn a_nonzero_exit_retries_within_the_bound_and_then_fails() {
    let b = FakeBackend {
        exit_code: 3,
        ..Default::default()
    };
    let ex = RuntimeStepExecutor::new(&b, session(), catalog(spec(false, false, "none")));
    let rep = go(
        &one_step_graph(2),
        &ex,
        &Default::default(),
        &CancelToken::default(),
    )
    .unwrap();
    assert!(matches!(rep.state, RunState::Failed { .. }));
    assert_eq!(
        b.submits
            .lock()
            .unwrap()
            .iter()
            .filter(|o| *o == "create")
            .count(),
        2
    );
}

#[test]
fn what_the_native_provider_refuses_stays_refused_with_no_weaker_run() {
    // volumes (not mounted into the job), ccsd-proxy (no activation wire), a tag-only image (not pinned)
    for s in [
        spec(false, true, "none"),
        spec(false, false, "ccsd-proxy"),
        spec(true, false, "none"),
    ] {
        let b = FakeBackend::default();
        let ex = RuntimeStepExecutor::new(&b, session(), catalog(s));
        let rep = go(
            &one_step_graph(3),
            &ex,
            &Default::default(),
            &CancelToken::default(),
        )
        .unwrap();
        assert!(matches!(rep.state, RunState::Failed { .. }));
        assert!(
            !b.submits.lock().unwrap().iter().any(|o| o == "activate"),
            "nothing activated"
        );
    }
    // an unpinned deployment name is refused before the provider is called
    let b = FakeBackend::default();
    let ex = RuntimeStepExecutor::new(&b, session(), BTreeMap::new());
    let rep = go(
        &one_step_graph(1),
        &ex,
        &Default::default(),
        &CancelToken::default(),
    )
    .unwrap();
    assert!(matches!(rep.state, RunState::Failed { .. }));
    assert!(b.submits.lock().unwrap().is_empty());
}

#[test]
fn defeat_run_approval_bypass_through_the_adapter_never_reaches_the_provider() {
    let mut g = one_step_graph(1);
    g.nodes.insert(
        0,
        NodeIntent {
            id: "ok".into(),
            needs: vec![],
            attempts: NonZeroU64::new(1).unwrap(),
            action: ActionIntent::HumanApproval {
                action_digest: [1; 32],
                artifact_digest: [2; 32],
                environment: "prod".into(),
            },
        },
    );
    g.nodes[1].needs = vec!["ok".into()];
    let ap = FixtureApprovals::default();
    ap.set(
        "ok",
        ApprovalDecision::Granted(ApprovalGrant {
            action_digest: [1; 32],
            artifact_digest: [9; 32],
            environment: "prod".into(),
            approver: "x".into(),
        }),
    );
    let b = FakeBackend::default();
    let ex = RuntimeStepExecutor::new(&b, session(), catalog(spec(false, false, "none")));
    assert!(matches!(
        go(&g, &ex, &ap, &CancelToken::default()),
        Err(FlowError::Refused(_))
    ));
    assert!(b.submits.lock().unwrap().is_empty());
}

#[test]
fn cancel_stops_the_exact_incarnation_and_leaves_no_child() {
    let b = FakeBackend {
        hang: true,
        ..Default::default()
    };
    let mut ex = RuntimeStepExecutor::new(&b, session(), catalog(spec(false, false, "none")));
    ex.poll_interval = std::time::Duration::from_millis(1);
    let cancel = CancelToken::default();
    let c2 = cancel.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        c2.cancel();
    });
    let rep = go(&one_step_graph(1), &ex, &Default::default(), &cancel).unwrap();
    t.join().unwrap();
    assert_eq!(rep.state, RunState::Cancelled);
    assert!(b.submits.lock().unwrap().iter().any(|o| o == "stop"));
    assert_eq!(ex.active_children("exec-1"), 0);
}

// ---- flowd semantic seam ----

#[derive(Default)]
struct FakePeer {
    calls: Mutex<Vec<String>>,
    resolve_other: bool,
    exit: i32,
}
impl FlowdPeer for FakePeer {
    fn begin_execution(&self, manifest: &str, key: &str) -> Result<Begun, PeerError> {
        self.calls.lock().unwrap().push(format!("begin {key}"));
        Ok(Begun {
            execution_id: "e1".into(),
            resolved_manifest_digest: if self.resolve_other {
                "other".into()
            } else {
                manifest.into()
            },
            required_step_ids: vec!["build".into()],
        })
    }
    fn submit_step(&self, _e: &str, step: &str, key: &str) -> Result<StepResult, PeerError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("step {step} {key}"));
        Ok(StepResult {
            exit_code: self.exit,
            attempt_terminal: true,
        })
    }
    fn cancel_execution(&self, _e: &str) -> Result<(), PeerError> {
        self.calls.lock().unwrap().push("cancel".into());
        Ok(())
    }
}
fn flow_steps() -> BTreeMap<String, ManifestStep> {
    BTreeMap::from([(
        "job".to_string(),
        ManifestStep {
            manifest_digest: "m1".into(),
            step_id: "build".into(),
        },
    )])
}

#[test]
fn flowd_seam_uses_idempotency_keys_and_the_pinned_step() {
    let p = FakePeer::default();
    let ex = FlowdStepExecutor::new(&p, flow_steps());
    let rep = go(
        &one_step_graph(1),
        &ex,
        &Default::default(),
        &CancelToken::default(),
    )
    .unwrap();
    assert_eq!(rep.state, RunState::Completed);
    assert_eq!(
        *p.calls.lock().unwrap(),
        ["begin exec-1/work/1/begin", "step build exec-1/work/1/step"]
    );
}

#[test]
fn defeat_run_flowd_resolving_a_different_manifest_is_refused_and_cancelled() {
    let p = FakePeer {
        resolve_other: true,
        ..Default::default()
    };
    let ex = FlowdStepExecutor::new(&p, flow_steps());
    let rep = go(
        &one_step_graph(3),
        &ex,
        &Default::default(),
        &CancelToken::default(),
    )
    .unwrap();
    assert!(matches!(rep.state, RunState::Failed { .. }));
    assert!(
        !p.calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("step")),
        "no step ran"
    );
    assert!(p.calls.lock().unwrap().iter().any(|c| c == "cancel"));
}
