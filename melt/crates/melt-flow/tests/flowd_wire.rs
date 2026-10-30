//! ADVISORY evidence for the flowd wire client. The peer is an in-process tonic server on loopback that speaks the
//! same gRPC frames and the same generated messages. No real flowd, no workctl, no TLS exchange, no enrolled session.
use melt_flow::fixture::*;
use melt_flow::flowd::*;
use melt_flow::graph::*;
use melt_flow::journal::MemoryJournal;
use melt_flow::pb::flowd_server::{Flowd, FlowdServer};
use melt_flow::pb::*;
use melt_flow::runner::*;
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use tonic::{Request, Response, Status};

#[derive(Default)]
struct Seen {
    begins: Vec<(BeginExecutionRequest, Option<String>)>,
    submits: Vec<SubmitRunRequest>,
    cancels: Vec<String>,
}
#[derive(Clone)]
struct Peer {
    seen: Arc<Mutex<Seen>>,
    resolve: String,
    steps: Vec<String>,
    exit: i32,
    busy: bool,
}
fn auth(r: &Request<impl Sized>) -> Option<String> {
    r.metadata()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}
#[tonic::async_trait]
impl Flowd for Peer {
    async fn get_server_info(
        &self,
        _: Request<GetServerInfoRequest>,
    ) -> Result<Response<GetServerInfoResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn begin_execution(
        &self,
        r: Request<BeginExecutionRequest>,
    ) -> Result<Response<BeginExecutionResponse>, Status> {
        let a = auth(&r);
        self.seen.lock().unwrap().begins.push((r.into_inner(), a));
        if self.busy {
            return Ok(Response::new(BeginExecutionResponse {
                error: Some(ProtocolError {
                    code: ProtocolErrorCode::ResourceExhausted as i32,
                    message: "busy".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }));
        }
        Ok(Response::new(BeginExecutionResponse {
            execution_id: Some(OperationId {
                value: "exec-9".into(),
            }),
            resolved_manifest_digest: self.resolve.clone(),
            required_step_ids: self.steps.clone(),
            ..Default::default()
        }))
    }
    async fn submit_run(
        &self,
        r: Request<SubmitRunRequest>,
    ) -> Result<Response<SubmitRunResponse>, Status> {
        self.seen.lock().unwrap().submits.push(r.into_inner());
        Ok(Response::new(SubmitRunResponse {
            step_exit_code: self.exit,
            attempt_terminal: true,
            ..Default::default()
        }))
    }
    async fn get_execution(
        &self,
        _: Request<GetExecutionRequest>,
    ) -> Result<Response<GetExecutionResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn cancel_execution(
        &self,
        r: Request<CancelExecutionRequest>,
    ) -> Result<Response<CancelExecutionResponse>, Status> {
        let id = r.into_inner().execution_id.unwrap().value;
        self.seen.lock().unwrap().cancels.push(id.clone());
        Ok(Response::new(CancelExecutionResponse {
            result: Some(CancelResult {
                operation_id: Some(OperationId { value: id }),
                result: CancellationResult::Stopping as i32,
            }),
            error: None,
        }))
    }
}

/// Serve on loopback in a background runtime. The thread lives until the process ends.
fn serve(peer: Peer) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(l.local_addr().unwrap()).unwrap();
            tonic::transport::Server::builder()
                .add_service(FlowdServer::new(peer))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(l))
                .await
                .unwrap();
        });
    });
    format!("http://{}", rx.recv().unwrap())
}

fn pin() -> ManifestPin {
    ManifestPin {
        project_id: "proj".into(),
        workflow_digest: "sha256:wf".into(),
        source_oid: "abc123".into(),
        execution_profile: "ci".into(),
        step_id: "build".into(),
    }
}
fn peer(resolve: &str) -> (Peer, Arc<Mutex<Seen>>) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    (
        Peer {
            seen: seen.clone(),
            resolve: resolve.into(),
            steps: vec!["build".into()],
            exit: 0,
            busy: false,
        },
        seen,
    )
}
fn client(p: Peer) -> GrpcFlowdPeer {
    GrpcFlowdPeer::connect(
        &FlowdEndpoint {
            uri: serve(p),
            ca_pem: None,
            domain: None,
        },
        "tok-secret".into(),
    )
    .unwrap()
}
fn graph(attempts: u64) -> GraphIntent {
    GraphIntent {
        digest: [4; 32],
        cancellation_id: "c".into(),
        nodes: vec![NodeIntent {
            id: "work".into(),
            needs: vec![],
            action: ActionIntent::Workload {
                deployment: "job".into(),
                effect_key: "fx".into(),
            },
            attempts: NonZeroU64::new(attempts).unwrap(),
        }],
    }
}
fn go(
    g: &GraphIntent,
    ex: &dyn StepExecutor,
    ap: &FixtureApprovals,
) -> Result<RunReport, FlowError> {
    let (br, te) = (FixtureBroker::default(), FixtureTelemetry::default());
    run(
        g,
        "exec-1",
        &CancelToken::default(),
        &Ports {
            executor: ex,
            credentials: &br,
            approvals: ap,
            telemetry: &te,
        },
        &mut MemoryJournal::default(),
    )
}
fn pins() -> BTreeMap<String, ManifestPin> {
    BTreeMap::from([("job".to_string(), pin())])
}

#[test]
fn a_step_over_the_wire_sends_only_a_pin_and_an_idempotency_key() {
    let (p, seen) = peer("sha256:wf");
    let c = client(p);
    let ex = FlowdStepExecutor::new(&c, pins());
    assert_eq!(
        go(&graph(1), &ex, &Default::default()).unwrap().state,
        RunState::Completed
    );
    let s = seen.lock().unwrap();
    let (b, a) = &s.begins[0];
    assert_eq!(a.as_deref(), Some("Bearer tok-secret"));
    assert_eq!(b.idempotency_key, "exec-1/work/1/begin");
    let spec = b.spec.as_ref().unwrap();
    assert_eq!(
        (
            spec.project_id.as_str(),
            spec.workflow_digest.as_str(),
            spec.source_oid.as_str()
        ),
        ("proj", "sha256:wf", "abc123")
    );
    // zero caller-asserted scope
    assert!(spec.commands.is_empty() && spec.env.is_empty() && spec.capabilities.is_empty());
    assert!(
        spec.secrets.is_empty()
            && spec.cache.is_empty()
            && spec.resources.is_none()
            && spec.max_runtime_seconds == 0
    );
    assert!(
        b.workspace.is_empty()
            && b.destination_ref.is_empty()
            && b.staging_ref.is_empty()
            && b.candidate_oid.is_empty()
    );
    assert_eq!(s.submits.len(), 1);
    assert_eq!(s.submits[0].step_id, "build");
    assert_eq!(s.submits[0].idempotency_key, "exec-1/work/1/step");
    assert!(s.submits[0].spec.is_none());
    assert!(!format!("{c:?}").contains("tok-secret"));
}

#[test]
fn defeat_run_flowd_resolving_a_different_manifest_cancels_and_runs_nothing() {
    let (p, seen) = peer("sha256:OTHER");
    let c = client(p);
    let ex = FlowdStepExecutor::new(&c, pins());
    let rep = go(&graph(3), &ex, &Default::default()).unwrap();
    assert!(matches!(rep.state, RunState::Failed { .. }));
    let s = seen.lock().unwrap();
    assert!(s.submits.is_empty(), "no step ran");
    assert_eq!(s.cancels, ["exec-9"]);
    assert_eq!(s.begins.len(), 1, "a pin mismatch is not retried");
}

#[test]
fn defeat_run_a_step_flowd_does_not_require_is_refused() {
    let (mut p, seen) = peer("sha256:wf");
    p.steps = vec!["other".into()];
    let c = client(p);
    let ex = FlowdStepExecutor::new(&c, pins());
    assert!(matches!(
        go(&graph(1), &ex, &Default::default()).unwrap().state,
        RunState::Failed { .. }
    ));
    assert!(seen.lock().unwrap().submits.is_empty());
}

#[test]
fn defeat_run_approval_bypass_never_reaches_flowd() {
    let mut g = graph(1);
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
            artifact_digest: [2; 32],
            environment: "stage".into(),
            approver: "x".into(),
        }),
    );
    let (p, seen) = peer("sha256:wf");
    let c = client(p);
    let ex = FlowdStepExecutor::new(&c, pins());
    assert!(matches!(go(&g, &ex, &ap), Err(FlowError::Refused(_))));
    assert!(seen.lock().unwrap().begins.is_empty());
}

#[test]
fn busy_flowd_is_retried_within_the_bound_and_a_nonzero_exit_retries() {
    let (mut p, seen) = peer("sha256:wf");
    p.busy = true;
    let c = client(p);
    let ex = FlowdStepExecutor::new(&c, pins());
    assert!(matches!(
        go(&graph(2), &ex, &Default::default()).unwrap().state,
        RunState::Failed { .. }
    ));
    assert_eq!(seen.lock().unwrap().begins.len(), 2);
    let (mut p, seen) = peer("sha256:wf");
    p.exit = 2;
    let c = client(p);
    let ex = FlowdStepExecutor::new(&c, pins());
    assert!(matches!(
        go(&graph(2), &ex, &Default::default()).unwrap().state,
        RunState::Failed { .. }
    ));
    assert_eq!(seen.lock().unwrap().submits.len(), 2);
}

#[test]
fn an_unreachable_flowd_is_a_retry_and_an_unpinned_deployment_is_refused() {
    let c = GrpcFlowdPeer::connect(
        &FlowdEndpoint {
            uri: "http://127.0.0.1:1".into(),
            ca_pem: None,
            domain: None,
        },
        "t".into(),
    )
    .unwrap();
    let ex = FlowdStepExecutor::new(&c, pins());
    assert!(matches!(
        go(&graph(1), &ex, &Default::default()).unwrap().state,
        RunState::Failed { .. }
    ));
    let ex = FlowdStepExecutor::new(&c, BTreeMap::new());
    assert!(matches!(
        go(&graph(1), &ex, &Default::default()).unwrap().state,
        RunState::Failed { .. }
    ));
    assert!(GrpcFlowdPeer::connect(
        &FlowdEndpoint {
            uri: "https://x".into(),
            ca_pem: None,
            domain: None
        },
        "t".into()
    )
    .is_err());
}

#[test]
fn the_vendored_proto_is_pinned() {
    use std::process::Command;
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/proto/flowd.proto");
    let out = Command::new("sha256sum").arg(path).output().unwrap();
    let got = String::from_utf8(out.stdout).unwrap();
    assert!(
        got.starts_with("c0e16ac2a716520cbfc546da02320d8a02520d21e2a2d16620b5cf7593c3e508"),
        "{got}"
    );
}
