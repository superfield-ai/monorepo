//! The gRPC half of the context service (`ctx-flowd-service`): the
//! `ContextService` of `flowd.proto`, served beside `Flowd` on the same
//! authenticated carrier.
//!
//! Every method does the same four things in the same order: resolve the
//! bearer credential in transport metadata to a session *on the server*, check
//! that session holds the one action the method needs, check the session is
//! scoped to the namespace the request names, and only then call the domain
//! host. Nothing in a request body is authority, so no content a caller
//! supplies, and no shell on the machine, can publish: publishing needs a
//! session that holds `context.publish` for that namespace.
//!
//! Errors are gRPC statuses whose messages name a limit or a missing action.
//! They never echo a body, a credential or a selector the caller chose.

// `tonic::Status` is large and every handler returns it, as in `forge-flowd-proto-grpc`.
#![allow(clippy::result_large_err)]

use crate::context_host::{
    AdapterRequest, CaptureEventInput, ContextError, ContextHost, PublishInput, CAPABILITIES,
};
use forge_flowd_proto_grpc::pb::context_service_server::{ContextService, ContextServiceServer};
use forge_flowd_proto_grpc::pb::{
    CaptureOutcome, CaptureRequest, CaptureResponse, ContextGuarantee, ContextHandshakeRequest,
    ContextHandshakeResponse, ContextLimits, ContextOperationStats, ContextPool,
    ContextStatusRequest, ContextStatusResponse, ContextVisibleOperation, PublishSourceRequest,
    PublishSourceResponse, ReadArtifactChunk, ReadArtifactRequest, ReadEvidenceRequest,
    ReadEvidenceResponse, ServiceTarget, StageArtifactChunk, StageArtifactResponse,
};
use forge_flowd_proto_grpc::{AuthorizedContext, FlowdService, SessionStore};
use std::pin::Pin;
use std::sync::Arc;
use tonic::{Request, Response, Status, Streaming};

/// Bytes per message when an artifact is read back.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// The actions the context service checks, one per method.
pub mod action {
    pub const HANDSHAKE: &str = "server.info";
    pub const READ: &str = "context.read";
    pub const CAPTURE: &str = "context.capture";
    pub const PUBLISH: &str = "context.publish";
    pub const STAGE: &str = "context.stage";
    pub const STATUS: &str = "context.status";
}

#[derive(Clone)]
pub struct ContextGrpc {
    host: Arc<ContextHost>,
    sessions: SessionStore,
}

fn to_status(e: ContextError) -> Status {
    match e {
        ContextError::Invalid(_) => Status::invalid_argument(e.to_string()),
        ContextError::Limit(_) | ContextError::Busy { .. } => {
            Status::resource_exhausted(e.to_string())
        }
        ContextError::NotFound => Status::not_found("not found"),
        ContextError::Conflict(_) => Status::aborted(e.to_string()),
        ContextError::Store(_) => Status::internal(e.to_string()),
    }
}

impl ContextGrpc {
    pub fn new(host: Arc<ContextHost>, sessions: SessionStore) -> Self {
        ContextGrpc { host, sessions }
    }

    pub fn host(&self) -> &Arc<ContextHost> {
        &self.host
    }

    /// The server with its decoder limit set from `max_request_body_bytes`: a
    /// message past the limit is refused by the carrier before any handler runs.
    pub fn create_server(self) -> ContextServiceServer<Self> {
        let limit = usize::try_from(self.host.limits().max_request_body_bytes.saturating_mul(2))
            .unwrap_or(usize::MAX);
        ContextServiceServer::new(self).max_decoding_message_size(limit)
    }

    /// Resolve the token to a session that holds `action` and is scoped to
    /// `namespace`. A session with no namespace scope reaches none.
    fn authorize_token(
        &self,
        token: &str,
        action: &str,
        namespace: &str,
    ) -> Result<AuthorizedContext, Status> {
        if namespace.is_empty() {
            return Err(Status::invalid_argument("a namespace is required"));
        }
        let ctx = self
            .sessions
            .authenticate_and_authorize(token, action, Some(namespace))?;
        if ctx.project_id.as_deref() != Some(namespace) {
            return Err(Status::permission_denied(
                "session is not scoped to this namespace",
            ));
        }
        Ok(ctx)
    }

    fn authorize<T>(
        &self,
        request: &Request<T>,
        action: &str,
        namespace: &str,
    ) -> Result<AuthorizedContext, Status> {
        let token = FlowdService::extract_bearer_token(request)?;
        self.authorize_token(&token, action, namespace)
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ContextError> + Send + 'static,
) -> Result<T, Status> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r.map_err(to_status),
        Err(_) => Err(Status::internal("the request could not be completed")),
    }
}

#[tonic::async_trait]
impl ContextService for ContextGrpc {
    async fn handshake(
        &self,
        request: Request<ContextHandshakeRequest>,
    ) -> Result<Response<ContextHandshakeResponse>, Status> {
        let token = FlowdService::extract_bearer_token(&request)?;
        self.sessions
            .authenticate_and_authorize(&token, action::HANDSHAKE, None)?;
        let req = request.into_inner();
        let host = Arc::clone(&self.host);
        let h = blocking(move || host.handshake(req.protocol_version, &req.capabilities)).await?;
        let l = self.host.limits();
        Ok(Response::new(ContextHandshakeResponse {
            protocol_version: h.protocol_version,
            targets_version: h.targets_version.to_string(),
            capabilities: h.capabilities,
            unsupported: h.unsupported,
            install_profile: h.install_profile.to_string(),
            guarantees: h
                .guarantees
                .into_iter()
                .map(|g| ContextGuarantee {
                    name: g.name.to_string(),
                    statement: g.statement.to_string(),
                })
                .collect(),
            not_guaranteed: h.not_guaranteed.into_iter().map(String::from).collect(),
            limits: Some(ContextLimits {
                max_namespaces: l.context_max_namespaces,
                max_records_per_namespace: l.context_max_records_per_namespace,
                max_record_bytes: l.context_max_record_bytes,
                max_artifact_bytes: l.context_max_artifact_bytes,
                max_artifacts_per_namespace: l.context_max_artifacts_per_namespace,
                max_events_per_capture: l.context_max_events_per_capture,
                max_selector_bytes: l.context_max_selector_bytes,
                max_history_commits: l.context_max_history_commits,
                max_evidence_read_bytes: l.context_max_evidence_read_bytes,
                capture_concurrency: l.context_capture_concurrency,
                read_concurrency: l.context_read_concurrency,
                maintenance_concurrency: l.context_maintenance_concurrency,
            }),
            targets: h
                .targets
                .into_iter()
                .map(|t| ServiceTarget {
                    operation: t.operation,
                    target_p95_millis: t.target_p95_millis,
                    measured_p95_millis: t.measured_p95_millis,
                    samples: t.samples,
                    met: t.met,
                })
                .collect(),
        }))
    }

    async fn publish_source(
        &self,
        request: Request<PublishSourceRequest>,
    ) -> Result<Response<PublishSourceResponse>, Status> {
        let ctx = self.authorize(&request, action::PUBLISH, &request.get_ref().namespace)?;
        let req = request.into_inner();
        let host = Arc::clone(&self.host);
        let published = blocking(move || {
            host.publish_source(
                &req.namespace,
                &ctx.session_id,
                PublishInput {
                    source_id: req.source_id,
                    content: req.content,
                    idempotency_key: req.idempotency_key,
                    expected_revision: req.expected_revision,
                    expect_absent: req.expect_absent,
                },
            )
        })
        .await?;
        Ok(Response::new(PublishSourceResponse {
            revision: published.revision,
            digest: published.digest,
            commit_seq: published.commit_seq,
            replayed: published.replayed,
        }))
    }

    async fn capture(
        &self,
        request: Request<CaptureRequest>,
    ) -> Result<Response<CaptureResponse>, Status> {
        self.authorize(&request, action::CAPTURE, &request.get_ref().namespace)?;
        let req = request.into_inner();
        let host = Arc::clone(&self.host);
        let adapter = req.adapter.unwrap_or_default();
        let view = blocking(move || {
            host.capture(
                &req.namespace,
                &req.stream,
                &AdapterRequest {
                    class: adapter.class,
                    payload_limit_bytes: adapter.payload_limit_bytes,
                    truncation: adapter.truncation,
                    max_admission: adapter.max_admission,
                },
                req.events
                    .into_iter()
                    .map(|e| CaptureEventInput {
                        producer: e.producer,
                        incarnation: e.incarnation,
                        sequence: e.sequence,
                        source_time: e.source_time,
                        payload: e.payload,
                    })
                    .collect(),
            )
        })
        .await?;
        Ok(Response::new(CaptureResponse {
            outcomes: view
                .outcomes
                .into_iter()
                .map(|o| CaptureOutcome {
                    kind: o.kind.to_string(),
                    producer: o.producer,
                    incarnation: o.incarnation,
                    sequence: o.sequence,
                    capture_pos: o.capture_pos,
                    commit_seq: o.commit_seq,
                })
                .collect(),
            accepted: view.accepted,
            gaps: view.gaps,
            recovered: view.recovered,
            lost: view.lost,
        }))
    }

    async fn read_evidence(
        &self,
        request: Request<ReadEvidenceRequest>,
    ) -> Result<Response<ReadEvidenceResponse>, Status> {
        self.authorize(&request, action::READ, &request.get_ref().namespace)?;
        let req = request.into_inner();
        let host = Arc::clone(&self.host);
        let (digest, content, revision) =
            blocking(move || host.read_evidence(&req.namespace, &req.selector)).await?;
        Ok(Response::new(ReadEvidenceResponse {
            digest,
            content,
            revision,
        }))
    }

    async fn stage_artifact(
        &self,
        request: Request<Streaming<StageArtifactChunk>>,
    ) -> Result<Response<StageArtifactResponse>, Status> {
        let token = FlowdService::extract_bearer_token(&request)?;
        let mut stream = request.into_inner();
        // The first message names the namespace; nothing is read or kept
        // before the session is checked against it.
        let first = stream
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("the upload carried no header"))?;
        let ctx = self.authorize_token(&token, action::STAGE, &first.namespace)?;
        let cap = self.host.limits().context_max_artifact_bytes;
        if first.size > cap {
            return Err(Status::resource_exhausted(format!(
                "control_plane.context_max_artifact_bytes exceeded: {} bytes declared, limit is {cap} bytes",
                first.size
            )));
        }
        let (namespace, digest, size) = (first.namespace, first.digest, first.size);
        let mut data = first.data;
        // A stream that errors or is dropped mid-upload ends here with an
        // error, and nothing has reached the store.
        while let Some(chunk) = stream.message().await? {
            if data.len() as u64 + chunk.data.len() as u64 > cap {
                return Err(Status::resource_exhausted(format!(
                    "control_plane.context_max_artifact_bytes exceeded: more than {cap} bytes uploaded"
                )));
            }
            data.extend_from_slice(&chunk.data);
        }
        let host = Arc::clone(&self.host);
        let session = ctx.session_id;
        let staged =
            blocking(move || host.stage_artifact(&namespace, &session, &digest, size, data))
                .await?;
        Ok(Response::new(StageArtifactResponse {
            digest: staged.digest,
            bytes: staged.bytes,
            commit_seq: staged.commit_seq,
            already_present: staged.already_present,
            pinned: true,
        }))
    }

    type ReadArtifactStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<ReadArtifactChunk, Status>> + Send>>;

    async fn read_artifact(
        &self,
        request: Request<ReadArtifactRequest>,
    ) -> Result<Response<Self::ReadArtifactStream>, Status> {
        self.authorize(&request, action::READ, &request.get_ref().namespace)?;
        let req = request.into_inner();
        let host = Arc::clone(&self.host);
        let bytes = blocking(move || host.read_artifact(&req.namespace, &req.digest)).await?;
        let total = bytes.len() as u64;
        let chunks: Vec<Result<ReadArtifactChunk, Status>> = if bytes.is_empty() {
            vec![Ok(ReadArtifactChunk {
                data: Vec::new(),
                offset: 0,
                total: 0,
            })]
        } else {
            bytes
                .chunks(READ_CHUNK_BYTES)
                .enumerate()
                .map(|(i, c)| {
                    Ok(ReadArtifactChunk {
                        data: c.to_vec(),
                        offset: (i * READ_CHUNK_BYTES) as u64,
                        total,
                    })
                })
                .collect()
        };
        Ok(Response::new(Box::pin(tokio_stream::iter(chunks))))
    }

    async fn status(
        &self,
        request: Request<ContextStatusRequest>,
    ) -> Result<Response<ContextStatusResponse>, Status> {
        self.authorize(&request, action::STATUS, &request.get_ref().namespace)?;
        let req = request.into_inner();
        let host = Arc::clone(&self.host);
        let s = blocking(move || host.status(&req.namespace)).await?;
        Ok(Response::new(ContextStatusResponse {
            namespace: s.namespace,
            head_commit_seq: s.head_commit_seq,
            records: s.records,
            artifacts: s.artifacts,
            pinned_artifacts: s.pinned_artifacts,
            stats: s
                .stats
                .into_iter()
                .map(|t| ContextOperationStats {
                    operation: t.operation,
                    count: t.count,
                    errors: t.errors,
                    p50_millis: t.p50_millis,
                    p95_millis: t.p95_millis,
                    bytes_in: t.bytes_in,
                    bytes_out: t.bytes_out,
                })
                .collect(),
            pools: s
                .pools
                .into_iter()
                .map(|p| ContextPool {
                    name: p.name,
                    limit: p.limit,
                    in_flight: p.in_flight,
                    refused: p.refused,
                })
                .collect(),
            recent_log: s.recent_log,
            operations: s
                .operations
                .into_iter()
                .map(|o| ContextVisibleOperation {
                    operation_id: o.operation_id,
                    state: o.state,
                    reason: o.reason,
                })
                .collect(),
        }))
    }
}

/// The capability names this service implements, for callers that build a
/// handshake request.
pub fn capabilities() -> Vec<String> {
    CAPABILITIES.iter().map(|c| c.to_string()).collect()
}
