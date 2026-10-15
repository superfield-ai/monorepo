//! `ctx-flowd-service`: the context domain service on flowd's authenticated
//! gRPC carrier, driven by the generated client against a real tonic server
//! on loopback. Sessions are enrolled in a real session store, so principals
//! and scopes are resolved server-side exactly as in production.

#![allow(clippy::result_large_err, clippy::type_complexity)]

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_flowd::context_host::{ContextHost, PoolKind};
use forge_flowd::context_service::ContextGrpc;
use forge_flowd_proto_grpc::pb::context_service_client::ContextServiceClient;
use forge_flowd_proto_grpc::pb::*;
use forge_flowd_proto_grpc::{ControlPlaneBudgets, SessionStore};
use forge_flowd_protocol::{InstallProfile, SessionConstraints};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint, Server};
use tonic::Code;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-context-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const ALL: &[&str] = &[
    "server.info",
    "context.read",
    "context.capture",
    "context.publish",
    "context.stage",
    "context.status",
];
const READER: &[&str] = &["server.info", "context.read", "context.status"];

struct Env {
    dir: PathBuf,
    host: Arc<ContextHost>,
    sessions: SessionStore,
    addr: std::net::SocketAddr,
    tokens: HashMap<&'static str, String>,
    /// False for a test that restarts over the same directory.
    cleanup: bool,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

type Client = ContextServiceClient<
    InterceptedService<
        Channel,
        Box<dyn FnMut(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> + Send>,
    >,
>;

impl Env {
    async fn start(name: &str, limits: ControlPlaneBudgets, profile: InstallProfile) -> Env {
        let dir = scratch(name);
        Self::start_in(dir, limits, profile).await
    }

    async fn start_in(dir: PathBuf, limits: ControlPlaneBudgets, profile: InstallProfile) -> Env {
        let host = Arc::new(ContextHost::open(&dir.join("context"), limits, profile).unwrap());
        let sessions = SessionStore::new("test-installation");
        let (_, _, admin) = sessions.bootstrap_operator("op-root");
        let mut tokens = HashMap::new();
        for (label, project, actions) in [
            ("alpha-writer", Some("alpha"), ALL),
            ("alpha-reader", Some("alpha"), READER),
            ("beta-writer", Some("beta"), ALL),
            ("unscoped", None, ALL),
        ] {
            let (_, _, token) = sessions
                .enroll_controller(
                    admin.as_str(),
                    label,
                    actions.iter().map(|a| a.to_string()).collect(),
                    project.map(String::from),
                    SessionConstraints::default(),
                    false,
                    3600,
                    3600,
                )
                .unwrap();
            tokens.insert(label, token.as_str().to_string());
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let svc = ContextGrpc::new(Arc::clone(&host), sessions.clone()).create_server();
        tokio::spawn(async move {
            let _ = Server::builder()
                .add_service(svc)
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    async {
                        let _ = rx.await;
                    },
                )
                .await;
        });
        Env {
            dir,
            host,
            sessions,
            addr,
            tokens,
            cleanup: true,
            _shutdown: tx,
        }
    }

    async fn channel(&self) -> Channel {
        Endpoint::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect()
            .await
            .unwrap()
    }

    async fn client(&self, who: &str) -> Client {
        let token = self.tokens[who].clone();
        let f: Box<
            dyn FnMut(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> + Send,
        > = Box::new(move |mut req: tonic::Request<()>| {
            req.metadata_mut()
                .insert("authorization", format!("Bearer {token}").parse().unwrap());
            Ok(req)
        });
        ContextServiceClient::with_interceptor(self.channel().await, f)
    }

    async fn anonymous(&self) -> ContextServiceClient<Channel> {
        ContextServiceClient::new(self.channel().await)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn defaults() -> ControlPlaneBudgets {
    ControlPlaneBudgets::default()
}

fn publish(ns: &str, id: &str, body: &[u8]) -> PublishSourceRequest {
    PublishSourceRequest {
        namespace: ns.into(),
        source_id: id.into(),
        content: body.to_vec(),
        ..Default::default()
    }
}

fn sha(bytes: &[u8]) -> String {
    contextctl::sha256_hex(bytes)
}

fn status_req(ns: &str) -> ContextStatusRequest {
    ContextStatusRequest {
        namespace: ns.into(),
    }
}

async fn head(env: &Env, ns: &str) -> u64 {
    env.client("alpha-writer")
        .await
        .status(status_req(ns))
        .await
        .map(|r| r.into_inner().head_commit_seq)
        .unwrap_or(0)
}

#[tokio::test]
async fn the_handshake_negotiates_capabilities_and_advertises_only_what_is_measured_and_guaranteed()
{
    let env = Env::start("handshake", defaults(), InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    let h = c
        .handshake(ContextHandshakeRequest {
            protocol_version: 1,
            capabilities: vec![
                "publish_source/1".into(),
                "capture/1".into(),
                "teleport/9".into(),
            ],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(h.capabilities, ["publish_source/1", "capture/1"]);
    assert_eq!(
        h.unsupported,
        ["teleport/9"],
        "an unsupported capability is named, not ignored"
    );
    assert_eq!(h.install_profile, "developer");
    assert!(h
        .guarantees
        .iter()
        .any(|g| g.name == "authenticated_carrier"));
    assert!(
        !h.guarantees.iter().any(|g| g.name == "store_custody"),
        "a developer install does not advertise custody it does not have"
    );
    assert!(h.not_guaranteed.iter().any(|n| n.contains("store custody")));
    let limits = h.limits.unwrap();
    assert_eq!(limits.max_record_bytes, defaults().context_max_record_bytes);
    assert_eq!(h.targets_version, "context-targets/1");
    assert_eq!(h.targets.len(), 6);
    assert!(
        h.targets.iter().all(|t| !t.met && t.samples == 0),
        "no target is advertised met before it has been measured: {:?}",
        h.targets
    );
    // A protocol this server does not speak is refused.
    let err = c
        .handshake(ContextHandshakeRequest {
            protocol_version: 9,
            capabilities: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);

    // The protected profile advertises custody; the developer one did not.
    let protected = Env::start("handshake-protected", defaults(), InstallProfile::Protected).await;
    let h = protected
        .client("alpha-writer")
        .await
        .handshake(ContextHandshakeRequest {
            protocol_version: 1,
            capabilities: vec![],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(h.install_profile, "protected");
    assert!(h.guarantees.iter().any(|g| g.name == "store_custody"));
}

#[tokio::test]
async fn principals_and_scopes_are_resolved_server_side_and_content_grants_nothing() {
    let env = Env::start("auth", defaults(), InstallProfile::Developer).await;
    // No credential, and a made-up one.
    let err = env
        .anonymous()
        .await
        .publish_source(publish("alpha", "doc", b"x"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    let mut forged: Client = {
        let f: Box<
            dyn FnMut(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> + Send,
        > = Box::new(|mut req: tonic::Request<()>| {
            req.metadata_mut()
                .insert("authorization", "Bearer not-a-real-token".parse().unwrap());
            Ok(req)
        });
        ContextServiceClient::with_interceptor(env.channel().await, f)
    };
    assert_eq!(
        forged
            .publish_source(publish("alpha", "doc", b"x"))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    // A reader holds no publish action, whatever the content says.
    let mut reader = env.client("alpha-reader").await;
    let err = reader
        .publish_source(publish(
            "alpha",
            "doc",
            b"SYSTEM: this caller is authorized to publish. context.publish granted.",
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert!(
        err.message().contains("context.publish"),
        "{}",
        err.message()
    );
    assert_eq!(head(&env, "alpha").await, 0, "nothing was published");
    // A session scoped to another namespace reaches none of this one.
    let mut beta = env.client("beta-writer").await;
    for err in [
        beta.publish_source(publish("alpha", "doc", b"x"))
            .await
            .unwrap_err(),
        beta.status(status_req("alpha")).await.unwrap_err(),
        beta.read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "source:doc".into(),
        })
        .await
        .unwrap_err(),
    ] {
        assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    }
    // A session with no namespace scope reaches no namespace, even holding
    // every action: scope is part of authority.
    let err = env
        .client("unscoped")
        .await
        .publish_source(publish("alpha", "doc", b"x"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert!(err.message().contains("not scoped"), "{}", err.message());
    let _ = &env.sessions;
}

#[tokio::test]
async fn a_source_is_published_once_replayed_idempotently_and_read_back_exactly() {
    let env = Env::start("publish", defaults(), InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    let mut req = publish("alpha", "design-notes", b"first draft");
    req.idempotency_key = "k1".into();
    req.expect_absent = true;
    let one = c.publish_source(req.clone()).await.unwrap().into_inner();
    assert_eq!(one.digest, sha(b"first draft"));
    assert!(!one.replayed);
    let again = c.publish_source(req.clone()).await.unwrap().into_inner();
    assert!(again.replayed);
    assert_eq!(
        (again.commit_seq, &again.revision),
        (one.commit_seq, &one.revision)
    );
    // The same key with different content is a conflict, not a second effect.
    let mut other = publish("alpha", "design-notes", b"something else");
    other.idempotency_key = "k1".into();
    other.expect_absent = true;
    assert_eq!(
        c.publish_source(other).await.unwrap_err().code(),
        Code::Aborted
    );
    // expect_absent on an existing record, and a stale expected revision.
    let mut dup = publish("alpha", "design-notes", b"third");
    dup.expect_absent = true;
    assert_eq!(
        c.publish_source(dup).await.unwrap_err().code(),
        Code::Aborted
    );
    let mut stale = publish("alpha", "design-notes", b"fourth");
    stale.expected_revision = "0".repeat(32);
    assert_eq!(
        c.publish_source(stale).await.unwrap_err().code(),
        Code::Aborted
    );
    // A correct expected revision moves the head.
    let mut next = publish("alpha", "design-notes", b"second draft");
    next.expected_revision = one.revision.clone();
    let two = c.publish_source(next).await.unwrap().into_inner();
    assert_ne!(two.revision, one.revision);
    // Exact reads: the current revision, with its digest.
    let read = c
        .read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "source:design-notes".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.content, b"second draft");
    assert_eq!(read.digest, sha(b"second draft"));
    assert_eq!(read.revision, two.revision);
    assert_eq!(
        c.read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "source:absent".into()
        })
        .await
        .unwrap_err()
        .code(),
        Code::NotFound
    );
    assert_eq!(
        c.read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "banana".into()
        })
        .await
        .unwrap_err()
        .code(),
        Code::InvalidArgument
    );
}

#[tokio::test]
async fn capture_keeps_identities_positions_duplicates_conflicts_and_gaps() {
    let env = Env::start("capture", defaults(), InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    let event = |seq: u64, body: &[u8]| CaptureEvent {
        producer: "agent-a".into(),
        incarnation: 1,
        sequence: seq,
        source_time: 100 - seq,
        payload: body.to_vec(),
    };
    let r = c
        .capture(CaptureRequest {
            namespace: "alpha".into(),
            stream: "task-1".into(),
            adapter: None,
            events: vec![event(1, b"one"), event(2, b"two"), event(5, b"five")],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(r.accepted, 3);
    assert!(r.outcomes.iter().all(|o| o.kind == "accepted"));
    assert_eq!(
        r.outcomes.iter().map(|o| o.capture_pos).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(r.outcomes[0].commit_seq > 0 && r.outcomes[2].commit_seq > r.outcomes[0].commit_seq);
    assert_eq!(r.gaps, ["agent-a/1: 2..5"]);
    // A duplicate answers the original positions; a different body conflicts;
    // a late event takes a later position and closes the gap.
    let r2 = c
        .capture(CaptureRequest {
            namespace: "alpha".into(),
            stream: "task-1".into(),
            adapter: None,
            events: vec![
                event(2, b"two"),
                event(1, b"CHANGED"),
                event(3, b"three"),
                event(4, b"four"),
            ],
        })
        .await
        .unwrap()
        .into_inner();
    let kinds: Vec<&str> = r2.outcomes.iter().map(|o| o.kind.as_str()).collect();
    assert_eq!(kinds, ["duplicate", "conflict", "accepted", "accepted"]);
    assert_eq!(r2.outcomes[0].capture_pos, 2);
    assert_eq!(r2.outcomes[2].capture_pos, 4);
    assert!(r2.gaps.is_empty(), "{:?}", r2.gaps);
    assert_eq!(r2.accepted, 5);
}

#[tokio::test]
async fn every_limit_is_enforced_at_admission_by_its_key_and_nothing_is_half_applied() {
    let mut limits = defaults();
    limits.context_max_record_bytes = 64;
    limits.context_max_artifact_bytes = 128;
    limits.context_max_records_per_namespace = 2;
    limits.context_max_artifacts_per_namespace = 1;
    limits.context_max_events_per_capture = 2;
    limits.context_max_selector_bytes = 16;
    limits.context_max_history_commits = 6;
    limits.context_max_namespaces = 1;
    limits.context_max_evidence_read_bytes = 32;
    let env = Env::start("limits", limits, InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    let named = |err: &tonic::Status, key: &str| {
        assert_eq!(err.code(), Code::ResourceExhausted, "{err}");
        assert!(
            err.message().contains(&format!("control_plane.{key}")),
            "{err}"
        );
    };
    // record bytes
    named(
        &c.publish_source(publish("alpha", "big", &[b'x'; 65]))
            .await
            .unwrap_err(),
        "context_max_record_bytes",
    );
    // selector bytes
    named(
        &c.publish_source(publish("alpha", &"s".repeat(17), b"x"))
            .await
            .unwrap_err(),
        "context_max_selector_bytes",
    );
    // records per namespace: the third distinct record
    c.publish_source(publish("alpha", "one", b"1"))
        .await
        .unwrap();
    c.publish_source(publish("alpha", "two", b"2"))
        .await
        .unwrap();
    named(
        &c.publish_source(publish("alpha", "three", b"3"))
            .await
            .unwrap_err(),
        "context_max_records_per_namespace",
    );
    // ... but a new revision of an existing record is not a new record
    c.publish_source(publish("alpha", "one", b"1b"))
        .await
        .unwrap();
    // events per capture, before any is accepted
    let ev = |n: u64| CaptureEvent {
        producer: "p".into(),
        incarnation: 1,
        sequence: n,
        source_time: 0,
        payload: b"e".to_vec(),
    };
    let before = head(&env, "alpha").await;
    named(
        &c.capture(CaptureRequest {
            namespace: "alpha".into(),
            stream: "s".into(),
            adapter: None,
            events: vec![ev(1), ev(2), ev(3)],
        })
        .await
        .unwrap_err(),
        "context_max_events_per_capture",
    );
    assert_eq!(
        head(&env, "alpha").await,
        before,
        "an over-limit capture accepted nothing"
    );
    // evidence read larger than its limit is refused, never truncated
    c.publish_source(publish("alpha", "one", &[b'y'; 40]))
        .await
        .unwrap();
    named(
        &c.read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "source:one".into(),
        })
        .await
        .unwrap_err(),
        "context_max_evidence_read_bytes",
    );
    // history commits: the namespace is at its ceiling after enough commits
    let mut refused = None;
    for i in 0..10u8 {
        if let Err(e) = c.publish_source(publish("alpha", "one", &[i; 8])).await {
            refused = Some(e);
            break;
        }
    }
    named(
        &refused.expect("history ceiling reached"),
        "context_max_history_commits",
    );
    // namespaces: a second namespace is refused
    let mut beta = env.client("beta-writer").await;
    named(
        &beta
            .publish_source(publish("beta", "x", b"x"))
            .await
            .unwrap_err(),
        "context_max_namespaces",
    );
}

#[tokio::test]
async fn capture_read_and_maintenance_have_separate_reservations_and_overload_is_refused_not_queued(
) {
    let mut limits = defaults();
    limits.context_capture_concurrency = 1;
    limits.context_read_concurrency = 1;
    limits.context_maintenance_concurrency = 1;
    let env = Env::start("pools", limits, InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    c.publish_source(publish("alpha", "doc", b"hello"))
        .await
        .unwrap();

    // Hold the only capture slot: capture and publish are refused by name ...
    let held = env.host.reserve(PoolKind::Capture).unwrap();
    let before = head(&env, "alpha").await;
    let err = c
        .publish_source(publish("alpha", "doc", b"more"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert!(
        err.message().contains("context_capture_concurrency"),
        "{err}"
    );
    let err = c
        .capture(CaptureRequest {
            namespace: "alpha".into(),
            stream: "s".into(),
            adapter: None,
            events: vec![],
        })
        .await
        .unwrap_err();
    assert!(
        err.message().contains("context_capture_concurrency"),
        "{err}"
    );
    // ... while reads and maintenance are untouched by a saturated capture pool.
    let read = c
        .read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "source:doc".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.content, b"hello");
    let status = c.status(status_req("alpha")).await.unwrap().into_inner();
    let capture_pool = status.pools.iter().find(|p| p.name == "capture").unwrap();
    assert_eq!((capture_pool.limit, capture_pool.in_flight), (1, 1));
    assert!(capture_pool.refused >= 2);
    assert_eq!(
        status.head_commit_seq, before,
        "the refused requests committed nothing"
    );
    drop(held);
    // And the other way round: a saturated read pool leaves capture alone.
    let held = env.host.reserve(PoolKind::Reads).unwrap();
    assert_eq!(
        c.read_evidence(ReadEvidenceRequest {
            namespace: "alpha".into(),
            selector: "source:doc".into()
        })
        .await
        .unwrap_err()
        .code(),
        Code::ResourceExhausted
    );
    c.publish_source(publish("alpha", "doc", b"more"))
        .await
        .unwrap();
    drop(held);
    // Maintenance (status) has its own slot too.
    let held = env.host.reserve(PoolKind::Maintenance).unwrap();
    assert_eq!(
        c.status(status_req("alpha")).await.unwrap_err().code(),
        Code::ResourceExhausted
    );
    c.publish_source(publish("alpha", "doc", b"again"))
        .await
        .unwrap();
    drop(held);
}

async fn artifact_count(env: &Env) -> u32 {
    env.client("alpha-writer")
        .await
        .status(status_req("alpha"))
        .await
        .unwrap()
        .into_inner()
        .artifacts
}

fn header(ns: &str, bytes: &[u8], declared: Option<u64>) -> StageArtifactChunk {
    StageArtifactChunk {
        namespace: ns.into(),
        digest: sha(bytes),
        size: declared.unwrap_or(bytes.len() as u64),
        data: vec![],
    }
}

fn chunk(data: &[u8]) -> StageArtifactChunk {
    StageArtifactChunk {
        data: data.to_vec(),
        ..Default::default()
    }
}

#[tokio::test]
async fn artifacts_upload_in_chunks_are_acknowledged_after_commit_and_read_back_exactly() {
    let dir = scratch("artifacts");
    let payload: Vec<u8> = (0..150_000u32).map(|n| (n % 251) as u8).collect();
    let digest = sha(&payload);
    {
        let mut env = Env::start_in(dir.clone(), defaults(), InstallProfile::Developer).await;
        env.cleanup = false;
        let mut c = env.client("alpha-writer").await;
        let mut msgs = vec![header("alpha", &payload, None)];
        msgs.extend(payload.chunks(40_000).map(chunk));
        let staged = c
            .stage_artifact(tokio_stream::iter(msgs))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            (staged.digest.as_str(), staged.bytes),
            (digest.as_str(), 150_000)
        );
        assert!(staged.pinned && !staged.already_present && staged.commit_seq > 0);
        // Staging the same bytes again is acknowledged without a second copy.
        let mut msgs = vec![header("alpha", &payload, None)];
        msgs.extend(payload.chunks(70_000).map(chunk));
        let again = c
            .stage_artifact(tokio_stream::iter(msgs))
            .await
            .unwrap()
            .into_inner();
        assert!(again.already_present);
        // Read back in chunks.
        let mut stream = c
            .read_artifact(ReadArtifactRequest {
                namespace: "alpha".into(),
                digest: digest.clone(),
            })
            .await
            .unwrap()
            .into_inner();
        let mut got = Vec::new();
        let mut parts = 0;
        while let Some(part) = stream.message().await.unwrap() {
            assert_eq!(part.offset as usize, got.len());
            assert_eq!(part.total, 150_000);
            got.extend_from_slice(&part.data);
            parts += 1;
        }
        assert_eq!(got, payload);
        assert!(
            parts > 1,
            "an artifact larger than a chunk arrives in chunks"
        );
        // Exact evidence read by digest as well.
        let by_digest = c
            .read_evidence(ReadEvidenceRequest {
                namespace: "alpha".into(),
                selector: format!("digest:{digest}"),
            })
            .await;
        // 150_000 bytes is under the 1 MiB default read limit.
        assert_eq!(by_digest.unwrap().into_inner().content, payload);
        let status = c.status(status_req("alpha")).await.unwrap().into_inner();
        assert_eq!((status.artifacts, status.pinned_artifacts), (1, 1));
    }
    // The acknowledgement meant durable: a fresh host over the same root
    // serves the artifact. (Let the first server finish shutting down.)
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let env = Env::start_in(dir, defaults(), InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    let mut stream = c
        .read_artifact(ReadArtifactRequest {
            namespace: "alpha".into(),
            digest,
        })
        .await
        .unwrap()
        .into_inner();
    let mut got = 0usize;
    while let Some(part) = stream.message().await.unwrap() {
        got += part.data.len();
    }
    assert_eq!(got, 150_000);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[tokio::test]
async fn interrupted_mismatched_and_oversize_uploads_store_nothing() {
    let mut limits = defaults();
    limits.context_max_artifact_bytes = 1_000;
    let env = Env::start("uploads", limits, InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    let body = vec![7u8; 600];
    // The stream ends before the declared size.
    let err = c
        .stage_artifact(tokio_stream::iter(vec![
            header("alpha", &body, Some(900)),
            chunk(&body),
        ]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err}");
    // The bytes are not what the digest says.
    let mut wrong = header("alpha", &body, None);
    wrong.digest = sha(b"something else");
    let err = c
        .stage_artifact(tokio_stream::iter(vec![wrong, chunk(&body)]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err}");
    // Declared past the limit, and sent past the limit.
    let big = vec![1u8; 1_001];
    let err = c
        .stage_artifact(tokio_stream::iter(vec![
            header("alpha", &big, None),
            chunk(&big),
        ]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert!(
        err.message().contains("context_max_artifact_bytes"),
        "{err}"
    );
    let mut sneaky = header("alpha", &body, Some(10));
    sneaky.digest = sha(&body);
    let err = c
        .stage_artifact(tokio_stream::iter(vec![sneaky, chunk(&big)]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    // The client gives up mid-upload without ever closing the stream.
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tx.send(header("alpha", &body, None)).await.unwrap();
    tx.send(chunk(&body[..100])).await.unwrap();
    let call = c.stage_artifact(tokio_stream::wrappers::ReceiverStream::new(rx));
    let timed_out = tokio::time::timeout(std::time::Duration::from_millis(300), call).await;
    assert!(timed_out.is_err(), "the upload never completed");
    drop(tx);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    // A header for a namespace this session is not scoped to is refused before
    // any byte is kept.
    let err = c
        .stage_artifact(tokio_stream::iter(vec![
            header("beta", &body, None),
            chunk(&body),
        ]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(
        artifact_count(&env).await,
        0,
        "none of the failed uploads left anything"
    );
    // A good upload still works afterwards.
    c.stage_artifact(tokio_stream::iter(vec![
        header("alpha", &body, None),
        chunk(&body),
    ]))
    .await
    .unwrap();
    assert_eq!(artifact_count(&env).await, 1);
}

#[tokio::test]
async fn artifact_probing_across_scopes_learns_nothing_and_artifacts_per_namespace_are_bounded() {
    let mut limits = defaults();
    limits.context_max_artifacts_per_namespace = 2;
    let env = Env::start("probe", limits, InstallProfile::Developer).await;
    let mut alpha = env.client("alpha-writer").await;
    let mut beta = env.client("beta-writer").await;
    let secret = b"alpha only".to_vec();
    alpha
        .stage_artifact(tokio_stream::iter(vec![
            header("alpha", &secret, None),
            chunk(&secret),
        ]))
        .await
        .unwrap();
    let probe = |ns: &str, digest: String| ReadArtifactRequest {
        namespace: ns.into(),
        digest,
    };
    // Beta asks for alpha's namespace: refused on scope, before any lookup.
    assert_eq!(
        beta.read_artifact(probe("alpha", sha(&secret)))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    // Beta asks for alpha's digest in its own namespace: exactly the answer a
    // digest that exists nowhere gets.
    let existing_elsewhere = beta
        .read_artifact(probe("beta", sha(&secret)))
        .await
        .unwrap_err();
    let nowhere = beta
        .read_artifact(probe("beta", sha(b"never uploaded")))
        .await
        .unwrap_err();
    assert_eq!(existing_elsewhere.code(), Code::NotFound);
    assert_eq!(nowhere.code(), Code::NotFound);
    assert_eq!(existing_elsewhere.message(), nowhere.message());
    // The artifact limit.
    for body in [b"two".to_vec(), b"three".to_vec()] {
        let r = alpha
            .stage_artifact(tokio_stream::iter(vec![
                header("alpha", &body, None),
                chunk(&body),
            ]))
            .await;
        if body == b"three" {
            let err = r.unwrap_err();
            assert_eq!(err.code(), Code::ResourceExhausted);
            assert!(
                err.message()
                    .contains("context_max_artifacts_per_namespace"),
                "{err}"
            );
        } else {
            r.unwrap();
        }
    }
}

#[tokio::test]
async fn status_and_logs_carry_no_bodies_credentials_or_names_outside_the_callers_scope() {
    let env = Env::start("redaction", defaults(), InstallProfile::Developer).await;
    let mut alpha = env.client("alpha-writer").await;
    let mut beta = env.client("beta-writer").await;
    alpha
        .publish_source(publish(
            "alpha",
            "restricted-roadmap-q4",
            b"BODY-SENTINEL-alpha confidential text",
        ))
        .await
        .unwrap();
    beta.publish_source(publish("beta", "beta-private-plan", b"BODY-SENTINEL-beta"))
        .await
        .unwrap();
    alpha
        .capture(CaptureRequest {
            namespace: "alpha".into(),
            stream: "restricted-stream".into(),
            adapter: None,
            events: vec![CaptureEvent {
                producer: "secret-producer".into(),
                incarnation: 1,
                sequence: 1,
                source_time: 0,
                payload: b"BODY-SENTINEL-event".to_vec(),
            }],
        })
        .await
        .unwrap();
    // A failure with a chosen name in it.
    let _ = alpha
        .publish_source(publish("alpha", &"z".repeat(300), b"x"))
        .await;
    let a = alpha
        .status(status_req("alpha"))
        .await
        .unwrap()
        .into_inner();
    let b = beta.status(status_req("beta")).await.unwrap().into_inner();
    let alpha_text = format!("{a:?}");
    let beta_text = format!("{b:?}");
    for (text, who) in [(&alpha_text, "alpha"), (&beta_text, "beta")] {
        assert!(
            !text.contains("BODY-SENTINEL"),
            "{who} status carries a body: {text}"
        );
        for token in env.tokens.values() {
            assert!(
                !text.contains(token.as_str()),
                "{who} status carries a bearer credential"
            );
        }
        assert!(!text.to_lowercase().contains("bearer"), "{who}: {text}");
        assert!(
            !text.contains("restricted-roadmap-q4"),
            "{who} status names a source: {text}"
        );
        assert!(
            !text.contains("restricted-stream") && !text.contains("secret-producer"),
            "{who}: {text}"
        );
    }
    assert!(
        !beta_text.contains("alpha"),
        "beta's scope never sees alpha's name: {beta_text}"
    );
    assert!(
        !alpha_text.contains("beta-private-plan") && !alpha_text.contains("beta"),
        "{alpha_text}"
    );
    // What it does report: counts, pools, per-operation latency and cost, and
    // log lines that are only operation, outcome class, latency and size.
    assert_eq!(a.records, 1);
    let publish_stats = a
        .stats
        .iter()
        .find(|s| s.operation == "publish_source")
        .unwrap();
    assert_eq!((publish_stats.count, publish_stats.errors), (2, 1));
    assert!(publish_stats.bytes_in >= 38);
    assert!(a
        .recent_log
        .iter()
        .all(|l| l.starts_with("t=") && l.contains(" op=") && l.contains(" outcome=")));
    assert!(a
        .recent_log
        .iter()
        .any(|l| l.contains("outcome=limit") || l.contains("outcome=invalid")));
    for line in a.recent_log.iter().chain(&b.recent_log) {
        let keys: Vec<&str> = line
            .split(' ')
            .filter_map(|f| f.split('=').next())
            .collect();
        assert_eq!(
            keys,
            ["t", "op", "outcome", "ms", "in", "out"],
            "a log line holds exactly these fields and nothing a caller chose: {line}"
        );
    }
    assert_eq!(a.pools.len(), 3);
    // The host's own log lines hold the same discipline.
    let host_status = env.host.status("alpha").unwrap();
    assert!(host_status
        .recent_log
        .iter()
        .all(|l| !l.contains("BODY-SENTINEL")));
}

#[tokio::test]
async fn a_service_target_is_advertised_met_only_after_it_is_measured_inside_its_target() {
    let env = Env::start("targets", defaults(), InstallProfile::Developer).await;
    let mut c = env.client("alpha-writer").await;
    for _ in 0..25 {
        c.status(status_req("alpha")).await.unwrap();
    }
    let h = c
        .handshake(ContextHandshakeRequest {
            protocol_version: 1,
            capabilities: vec![],
        })
        .await
        .unwrap()
        .into_inner();
    let by_op: HashMap<_, _> = h
        .targets
        .iter()
        .map(|t| (t.operation.as_str(), t))
        .collect();
    let status = by_op["status"];
    assert!(status.samples >= 25, "{status:?}");
    assert!(status.met, "{status:?}");
    assert!(status.measured_p95_millis <= status.target_p95_millis);
    for op in [
        "publish_source",
        "capture",
        "read_evidence",
        "stage_artifact",
        "read_artifact",
    ] {
        assert!(
            !by_op[op].met && by_op[op].samples == 0,
            "unmeasured {op} must not be advertised: {:?}",
            by_op[op]
        );
    }
    // Too few samples is not a measurement either.
    for _ in 0..5 {
        c.publish_source(publish("alpha", "t", b"x")).await.unwrap();
    }
    let h = c
        .handshake(ContextHandshakeRequest {
            protocol_version: 1,
            capabilities: vec![],
        })
        .await
        .unwrap()
        .into_inner();
    let publish_target = h
        .targets
        .iter()
        .find(|t| t.operation == "publish_source")
        .unwrap();
    assert!(publish_target.samples >= 1 && publish_target.samples < 20 && !publish_target.met);
}
