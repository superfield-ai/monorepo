//! flowd v2 client — transport-agnostic client interface and gRPC carrier.
//!
//! This crate defines the client-side API and production gRPC carrier. It depends
//! only on the protocol crate, gRPC carrier crate, and TLS primitives, carrying no
//! plan, vendor, or server-side credential dependencies.

// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

pub use forge_flowd_proto_grpc::ControlPlaneBudgets;
use forge_flowd_protocol::{
    AttemptStatus, BearerToken, CancelResult, ExecutionSpec, ExecutionState, GateAction,
    OperationId, ProtocolError, Request, Response, ServerInfo, SessionConstraints, SessionInfo,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::future::Future;
use std::pin::Pin;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls::ClientConfig as RustlsClientConfig;
use tokio_rustls::rustls::RootCertStore;

pub mod descriptor;
pub mod downgrade;
pub mod grants;
pub use downgrade::{
    DowngradeDecision, DowngradeMatrix, DowngradeScenario, FallbackPolicy, V1Migration,
    IMPLICIT_DOWNGRADE_REFUSED,
};

pub mod qualification;

pub mod redirect_guard;
pub mod trust;
pub use qualification::{
    ContainerBridgeProvisioner, DeploymentChecks, DeploymentProfile, DeploymentReport,
    DeploymentVerifier, EndpointError, LauncherPolicy, LauncherRefusal, LoopbackKind,
    LoopbackPolicy, OperatingSystem, PlatformCredentialLoader, PlatformPathHelper,
    QualificationStatus, SupportMatrix, SupportMatrixEntry,
};

/// Transport-agnostic client trait.
///
/// Implementations provide the actual RPC mechanism (gRPC production carrier)
/// while exposing the same typed surface.
#[async_trait::async_trait]
pub trait FlowdClient: Send + Sync {
    /// Register one workflow version. `flow.digest` is its name. The operator's policy decides who may.
    async fn register_workflow(
        &self,
        _project_id: &str,
        _flow: &forge_flowd_protocol::GateFlowPin,
        _file: &[u8],
    ) -> Result<forge_flowd_protocol::forge_host::RegisteredWorkflow, ClientError> {
        Err(ClientError::Protocol(ProtocolError::UnsupportedProtocol(
            "this client registers no workflow".to_string(),
        )))
    }

    /// The workflow versions a project registered, newest first. It needs what registering needs.
    async fn list_workflows(
        &self,
        _project_id: &str,
    ) -> Result<forge_flowd_protocol::forge_host::RegisteredWorkflows, ClientError> {
        Err(ClientError::Protocol(ProtocolError::UnsupportedProtocol(
            "this client registers no workflow".to_string(),
        )))
    }

    /// What flowd predicted in shadow about reuse. Every check still ran.
    async fn reuse_predictions(
        &self,
        _project_id: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ReusePredictions, ClientError> {
        Err(ClientError::Protocol(ProtocolError::UnsupportedProtocol(
            "this client reads no reuse prediction".to_string(),
        )))
    }

    /// Ask flowd to answer this request with an earlier run's result. No receipt means it must run.
    async fn request_reuse(
        &self,
        _project_id: &str,
        _source_oid: &str,
        _workflow_version: &str,
        _idempotency_key: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ReuseAnswer, ClientError> {
        Err(ClientError::Protocol(ProtocolError::UnsupportedProtocol(
            "this client asks for no reuse".to_string(),
        )))
    }

    /// The manifest digest a run of `version` at `source_oid` must pin.
    async fn resolve_workflow(
        &self,
        _project_id: &str,
        _version: &str,
        _source_oid: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ResolvedWorkflow, ClientError> {
        Err(ClientError::Protocol(ProtocolError::UnsupportedProtocol(
            "this client registers no workflow".to_string(),
        )))
    }

    /// Get server information (protocol version, build, installation, profiles).
    async fn get_server_info(&self) -> Result<ServerInfo, ClientError>;

    /// Submit a run for execution.
    async fn submit_run(
        &self,
        spec: ExecutionSpec,
        idempotency_key: String,
    ) -> Result<OperationId, ClientError>;

    /// Begin an execution attempt: admit preparation, reserve slot, return
    /// execution and preparation IDs.
    async fn begin_execution(
        &self,
        spec: ExecutionSpec,
        idempotency_key: String,
        options: BeginExecutionOptions,
    ) -> Result<(OperationId, OperationId, String, Vec<String>), ClientError>;

    /// Submit exactly the next manifest step of an admitted execution
    /// attempt.
    async fn submit_step(
        &self,
        spec: ExecutionSpec,
        idempotency_key: String,
        execution_id: OperationId,
        step_id: String,
    ) -> Result<StepSubmission, ClientError>;

    /// Get execution attempt state.
    async fn get_execution(&self, execution_id: OperationId)
        -> Result<ExecutionState, ClientError>;

    /// Cancel an entire execution attempt (invalidates for passing evidence).
    async fn cancel_execution(
        &self,
        execution_id: OperationId,
    ) -> Result<CancelResult, ClientError>;

    /// Perform a gate action.
    async fn perform_gate(
        &self,
        action: GateAction,
        idempotency_key: String,
    ) -> Result<serde_json::Value, ClientError>;

    /// Perform a gate action, and on a timeout retry once with the same
    /// idempotency key. The server runs a key once: the retry gets the first
    /// attempt's recorded result, or `aborted` while that attempt is still in
    /// flight, and never runs the gate again.
    async fn perform_gate_with_recovery(
        &self,
        action: GateAction,
        idempotency_key: String,
    ) -> Result<serde_json::Value, ClientError> {
        match self
            .perform_gate(action.clone(), idempotency_key.clone())
            .await
        {
            Err(ClientError::Timeout) => self.perform_gate(action, idempotency_key).await,
            other => other,
        }
    }

    /// Watch operation events (long-running stream).
    async fn watch_operation(
        &self,
        operation_id: OperationId,
        from_sequence: u64,
    ) -> Result<
        Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = Result<forge_flowd_protocol::OperationEvent, ClientError>,
                    > + Send,
            >,
        >,
        ClientError,
    >;

    /// Delegate a bounded child session.
    async fn create_child_session(
        &self,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: Option<SessionConstraints>,
        may_delegate: bool,
        duration_seconds: u64,
        one_action_request_digest: Option<String>,
    ) -> Result<(SessionInfo, String, BearerToken), ClientError>;

    /// Rotate credentials for the calling session.
    async fn rotate_credential(
        &self,
        overlap_seconds: u64,
    ) -> Result<(String, String, BearerToken, u64), ClientError>;

    /// Revoke a session and all its descendants.
    async fn revoke_session(
        &self,
        session_id: String,
        emergency: bool,
    ) -> Result<(String, u64, u32), ClientError>;

    /// Close the client and release resources.
    async fn close(&self) -> Result<(), ClientError>;
}

/// Client configuration.
#[derive(Debug, Clone)]
pub struct FlowdClientConfig {
    /// The endpoint to connect to.
    pub endpoint: forge_flowd_protocol::Endpoint,
    /// Root CA certificates PEM bytes for server authentication.
    pub ca_cert_pem: Option<Vec<u8>>,
    /// Optional TLS domain name override for server certificate verification.
    pub tls_domain: Option<String>,
    /// TLS client configuration (server auth).
    pub tls_config: Option<RustlsClientConfig>,
    /// Optional bearer credential presented on RPC calls.
    pub bearer_token: Option<BearerToken>,
    /// Channel-wide ceiling for any RPC, including long execution calls
    /// (`SubmitRun`, `PerformGate`). Control RPCs get the tighter
    /// `control_plane.control_rpc_deadline_secs` per call.
    pub request_timeout: std::time::Duration,
    /// Stream idle timeout.
    pub stream_idle_timeout: std::time::Duration,
}

impl Default for FlowdClientConfig {
    fn default() -> Self {
        FlowdClientConfig {
            endpoint: forge_flowd_protocol::Endpoint::loopback("installation-42", 7443),
            ca_cert_pem: None,
            tls_domain: None,
            tls_config: None,
            bearer_token: None,
            request_timeout: std::time::Duration::from_secs(30),
            stream_idle_timeout: std::time::Duration::from_secs(300),
        }
    }
}

impl FlowdClientConfig {
    pub fn new(endpoint: forge_flowd_protocol::Endpoint) -> Self {
        Self {
            endpoint,
            ..Default::default()
        }
    }

    pub fn with_ca_cert(mut self, ca_cert_pem: Vec<u8>) -> Self {
        self.ca_cert_pem = Some(ca_cert_pem);
        self
    }

    pub fn with_bearer_token(mut self, token: impl Into<BearerToken>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }
}

/// Options carried on a `BeginExecution` call beyond the spec itself
/// (`flowd-v2-execution-attempts-provenance`, §7.1/§7.3).
#[derive(Debug, Clone, Default)]
pub struct BeginExecutionOptions {
    /// Developer mutable-workspace run: labeled non-gating, can never
    /// satisfy a protected gate.
    pub workspace: Option<String>,
    /// Exact merge-candidate binding: the destination ref the gate would
    /// protect.
    pub destination_ref: Option<String>,
    /// Exact merge-candidate binding: the allowed staging ref the candidate
    /// was published to.
    pub staging_ref: Option<String>,
    /// Exact merge-candidate binding: the candidate object id.
    pub candidate_oid: Option<String>,
}

/// What submitting one manifest step produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSubmission {
    /// The durably admitted operation this step ran under.
    pub operation_id: OperationId,
    pub exit_code: Option<i32>,
    /// `true` once the attempt reached a terminal state.
    pub attempt_terminal: bool,
    /// The attempt's status after this step (None when the response did not
    /// name one).
    pub attempt_status: Option<AttemptStatus>,
    /// Steps still required for a passing result; empty once terminal.
    pub remaining_step_ids: Vec<String>,
}

/// Client errors.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("transport error: {0}")]
    Transport(String),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("connection closed")]
    ConnectionClosed,
    #[error("timeout")]
    Timeout,
    #[error("invalid response: {0}")]
    InvalidResponse(String),
    /// A `control_plane.*` budget fired, on this side or the server's. The
    /// message starts with the key (`control_plane.connect_timeout_secs`,
    /// `control_plane.control_rpc_deadline_secs`, ...).
    #[error("{0}")]
    BudgetExceeded(String),
    /// A v1 transport use was refused by name
    /// (`downgrade::IMPLICIT_DOWNGRADE_REFUSED` and friends).
    #[error("{0}")]
    DowngradeRefused(String),
    /// An HTTP redirect on a request that carried a bearer credential was
    /// refused (`trust-rotation-wiring`); the text is the
    /// [`trust::RedirectRefused`] display. No second request was sent.
    #[error("{0}")]
    RedirectRefused(String),
}

impl From<tokio_rustls::rustls::Error> for ClientError {
    fn from(e: tokio_rustls::rustls::Error) -> Self {
        ClientError::Tls(e.to_string())
    }
}

/// Prefix of the named refusal for tonic's transport deadline
/// (`TimeoutExpired`, surfaced as `CANCELLED: Timeout expired`), fired by
/// the channel-wide `request_timeout` or the call's `grpc-timeout` header,
/// on either end.
pub const TRANSPORT_DEADLINE: &str = "flowd client request deadline exceeded";

/// tonic's message for its own deadline layer firing.
const TONIC_TIMEOUT_EXPIRED: &str = "Timeout expired";

impl From<tonic::Status> for ClientError {
    fn from(s: tonic::Status) -> Self {
        let msg = s.message().to_string();
        if s.code() == tonic::Code::Cancelled && msg == TONIC_TIMEOUT_EXPIRED {
            return ClientError::BudgetExceeded(format!(
                "{TRANSPORT_DEADLINE}: the channel request_timeout or this call's grpc-timeout elapsed before flowd replied (tonic: {msg})"
            ));
        }
        if msg.starts_with(redirect_guard::REFUSAL_PREFIX) {
            return ClientError::RedirectRefused(msg);
        }
        let msg_lower = msg.to_lowercase();
        if msg_lower.contains("cancelling") || msg_lower.contains("canceling") {
            return ClientError::Protocol(ProtocolError::Cancelling(msg));
        }
        if msg_lower.contains("wrong identity:") {
            return ClientError::Protocol(ProtocolError::WrongIdentity {
                expected: "installation".to_string(),
                got: msg.clone(),
            });
        }
        if msg_lower.contains("unsupported protocol")
            || msg_lower.contains("unsupported capability")
        {
            return ClientError::Protocol(ProtocolError::UnsupportedProtocol(msg));
        }

        match s.code() {
            tonic::Code::Unauthenticated => {
                ClientError::Protocol(ProtocolError::Unauthenticated(msg))
            }
            tonic::Code::PermissionDenied => {
                ClientError::Protocol(ProtocolError::PolicyDenied(msg))
            }
            tonic::Code::NotFound | tonic::Code::InvalidArgument | tonic::Code::AlreadyExists => {
                ClientError::Protocol(ProtocolError::InvalidRequest(msg))
            }
            tonic::Code::ResourceExhausted => {
                ClientError::Protocol(ProtocolError::ResourceExhausted(msg))
            }
            tonic::Code::Unavailable => ClientError::Protocol(ProtocolError::Unavailable(msg)),
            tonic::Code::FailedPrecondition => {
                if msg_lower.contains("result expired") {
                    ClientError::Protocol(ProtocolError::ResultExpired(msg))
                } else {
                    ClientError::Protocol(ProtocolError::StalePrecondition(msg))
                }
            }
            tonic::Code::Unimplemented => {
                ClientError::Protocol(ProtocolError::UnsupportedProtocol(msg))
            }
            tonic::Code::Cancelled => ClientError::Protocol(ProtocolError::Cancelled(msg)),
            tonic::Code::Internal => ClientError::Protocol(ProtocolError::ExecutionFailed(msg)),
            tonic::Code::Unknown => ClientError::Protocol(ProtocolError::UnknownOutcome(msg)),
            // The server's named control deadline keeps its key; a bare
            // deadline from anywhere else stays the recovery-triggering
            // `Timeout`.
            tonic::Code::DeadlineExceeded if msg.starts_with("control_plane.") => {
                ClientError::BudgetExceeded(msg)
            }
            tonic::Code::DeadlineExceeded => ClientError::Timeout,
            _ => ClientError::Transport(format!("gRPC error {}: {}", s.code(), msg)),
        }
    }
}

impl From<tonic::transport::Error> for ClientError {
    fn from(e: tonic::transport::Error) -> Self {
        let mut err_str = e.to_string();
        let mut source = std::error::Error::source(&e);
        let mut is_tls = false;
        while let Some(src) = source {
            let s = src.to_string();
            err_str.push_str(": ");
            err_str.push_str(&s);
            if s.contains("invalid peer certificate")
                || s.contains("UnknownIssuer")
                || s.contains("CertNotValidForName")
                || s.contains("Certificate")
                || s.contains("tls")
                || s.contains("handshake")
                || s.contains("Custom { kind: InvalidData")
            {
                is_tls = true;
            }
            source = std::error::Error::source(src);
        }

        if is_tls
            || err_str.contains("invalid peer certificate")
            || err_str.contains("UnknownIssuer")
            || err_str.contains("CertNotValidForName")
            || err_str.contains("Certificate")
            || err_str.contains("tls")
            || err_str.contains("handshake")
        {
            ClientError::Tls(err_str)
        } else {
            ClientError::Transport(err_str)
        }
    }
}

/// Interceptor that attaches bearer credentials to gRPC metadata.
#[derive(Clone)]
pub struct AuthInterceptor {
    token: Option<BearerToken>,
}

impl tonic::service::Interceptor for AuthInterceptor {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(token) = &self.token {
            let auth_val = format!("Bearer {}", token.as_str());
            if let Ok(meta_val) = auth_val.parse() {
                req.metadata_mut().insert("authorization", meta_val);
            }
        }
        Ok(req)
    }
}

/// Production gRPC client implementing FlowdClient.
#[derive(Clone)]
pub struct GrpcFlowdClient {
    inner: forge_flowd_proto_grpc::pb::flowd_client::FlowdClient<
        tonic::service::interceptor::InterceptedService<
            redirect_guard::RedirectGuard<tonic::transport::Channel>,
            AuthInterceptor,
        >,
    >,
    expected_installation: Option<String>,
    /// Client-enforced `control_plane:` budgets (`control-plane-budgets`).
    control_plane: ControlPlaneBudgets,
}

impl GrpcFlowdClient {
    /// Construct a GrpcFlowdClient from an existing Channel and optional BearerToken.
    pub fn new(channel: tonic::transport::Channel, bearer_token: Option<BearerToken>) -> Self {
        Self::new_with_installation(channel, bearer_token, None)
    }

    /// Construct a GrpcFlowdClient with expected installation validation.
    pub fn new_with_installation(
        channel: tonic::transport::Channel,
        bearer_token: Option<BearerToken>,
        expected_installation: Option<String>,
    ) -> Self {
        let interceptor = AuthInterceptor {
            token: bearer_token,
        };
        let inner = forge_flowd_proto_grpc::pb::flowd_client::FlowdClient::with_interceptor(
            redirect_guard::RedirectGuard::new(channel),
            interceptor,
        );
        Self {
            inner,
            expected_installation,
            control_plane: ControlPlaneBudgets::default(),
        }
    }

    /// Apply the `control_plane:` budgets this client enforces on its own
    /// control calls (`connect` does this from the config automatically).
    pub fn with_control_plane_budgets(mut self, budgets: ControlPlaneBudgets) -> Self {
        self.control_plane = budgets;
        self
    }

    /// A control RPC request carrying `control_plane.control_rpc_deadline_secs`
    /// as its `grpc-timeout`, so the server sees the same deadline this
    /// client enforces in [`Self::within_control_deadline`].
    fn control_request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request.set_timeout(self.control_plane.control_rpc_deadline());
        request
    }

    /// Client-side half of `control_plane.control_rpc_deadline_secs`: the
    /// call is abandoned by name once the budget elapses, whatever the
    /// channel-wide `request_timeout` says.
    async fn within_control_deadline<T, F>(&self, fut: F) -> Result<T, ClientError>
    where
        F: Future<Output = Result<T, ClientError>>,
    {
        let deadline = self.control_plane.control_rpc_deadline();
        match tokio::time::timeout(deadline, fut).await {
            // tonic's own deadline layer enforces this call's `grpc-timeout`
            // (set from the same budget by `control_request`) on both ends
            // and can fire a hair before the timer here. Its bare
            // `Timeout expired` is this budget, so it is named as such.
            Ok(Err(ClientError::BudgetExceeded(msg))) if msg.starts_with(TRANSPORT_DEADLINE) => {
                Err(ClientError::BudgetExceeded(format!(
                    "{} exceeded: no reply within {} s (tonic: Timeout expired)",
                    forge_flowd_proto_grpc::budgets::key_name("control_rpc_deadline_secs"),
                    self.control_plane.control_rpc_deadline_secs
                )))
            }
            Ok(result) => result,
            Err(_) => Err(ClientError::BudgetExceeded(format!(
                "{} exceeded: no reply within {} s",
                forge_flowd_proto_grpc::budgets::key_name("control_rpc_deadline_secs"),
                self.control_plane.control_rpc_deadline_secs
            ))),
        }
    }

    /// Establish a connection using server-authenticated TLS under the
    /// default `control_plane:` budgets (`connect_with_budgets`).
    pub async fn connect(config: &FlowdClientConfig) -> Result<Self, ClientError> {
        Self::connect_with_budgets(config, &ControlPlaneBudgets::default()).await
    }

    /// Establish a connection under an explicit `control_plane:` block —
    /// the client-side half of `control-plane-budgets` (TCP connect, TLS
    /// handshake, per-call control deadline). Mirror the server's block so
    /// both ends refuse at the same numbers.
    pub async fn connect_with_budgets(
        config: &FlowdClientConfig,
        budgets: &ControlPlaneBudgets,
    ) -> Result<Self, ClientError> {
        let channel = connect_channel(config, budgets).await?;

        let expected_installation = if config.endpoint.installation.is_empty() {
            None
        } else {
            Some(config.endpoint.installation.clone())
        };

        Ok(
            Self::new_with_installation(
                channel,
                config.bearer_token.clone(),
                expected_installation,
            )
            .with_control_plane_budgets(budgets.clone()),
        )
    }
}

/// Open the TLS channel both clients share, under the `control_plane:`
/// connect and TLS budgets:
///
/// - `control_plane.connect_timeout_secs` is tonic's `connect_timeout`,
///   which bounds only the TCP connect (hyper's connector);
/// - `control_plane.tls_handshake_timeout_secs` is enforced by wrapping the
///   whole `Endpoint::connect` in `connect + tls_handshake`: if that fires,
///   TCP connect already finished inside its own budget, so what overran was
///   the handshake (or the HTTP/2 preface), and the refusal names that key;
/// - `request_timeout` stays the channel-wide ceiling for long RPCs.
pub async fn connect_channel(
    config: &FlowdClientConfig,
    budgets: &ControlPlaneBudgets,
) -> Result<tonic::transport::Channel, ClientError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let endpoint = tonic::transport::Endpoint::from_shared(config.endpoint.address.clone())
        .map_err(|e| ClientError::Transport(e.to_string()))?
        .timeout(config.request_timeout)
        .connect_timeout(budgets.connect_timeout());

    let domain = config
        .tls_domain
        .clone()
        .or_else(|| {
            let stripped = config
                .endpoint
                .address
                .strip_prefix("https://")
                .or_else(|| config.endpoint.address.strip_prefix("http://"))
                .unwrap_or(&config.endpoint.address);
            stripped.split(':').next().map(|s| s.to_string())
        })
        .unwrap_or_else(|| "localhost".to_string());

    let mut tls = tonic::transport::ClientTlsConfig::new().domain_name(domain);

    if let Some(ca_pem) = &config.ca_cert_pem {
        tls = tls.ca_certificate(tonic::transport::Certificate::from_pem(ca_pem));
    }

    let endpoint = endpoint
        .tls_config(tls)
        .map_err(|e| ClientError::Tls(e.to_string()))?;

    let overall = budgets.connect_timeout() + budgets.tls_handshake_timeout();
    let started = std::time::Instant::now();
    match tokio::time::timeout(overall, endpoint.connect()).await {
        Ok(Ok(channel)) => Ok(channel),
        Ok(Err(e)) => {
            let text = e.to_string();
            if text.contains("timed out") && started.elapsed() >= budgets.connect_timeout() {
                Err(ClientError::BudgetExceeded(format!(
                    "{} exceeded: TCP connect to {} did not complete within {} s",
                    forge_flowd_proto_grpc::budgets::key_name("connect_timeout_secs"),
                    config.endpoint.address,
                    budgets.connect_timeout_secs
                )))
            } else {
                Err(ClientError::from(e))
            }
        }
        Err(_) => Err(ClientError::BudgetExceeded(format!(
            "{} exceeded: TLS handshake with {} did not complete within {} s after connect",
            forge_flowd_proto_grpc::budgets::key_name("tls_handshake_timeout_secs"),
            config.endpoint.address,
            budgets.tls_handshake_timeout_secs
        ))),
    }
}

#[async_trait::async_trait]
impl FlowdClient for GrpcFlowdClient {
    async fn get_server_info(&self) -> Result<ServerInfo, ClientError> {
        let req = forge_flowd_proto_grpc::pb::GetServerInfoRequest {};
        let resp = self
            .within_control_deadline(async {
                Ok(self
                    .inner
                    .clone()
                    .get_server_info(self.control_request(req))
                    .await?)
            })
            .await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let info_pb = inner
            .info
            .ok_or_else(|| ClientError::InvalidResponse("missing server info".to_string()))?;
        let info: ServerInfo = info_pb.into();

        if let Some(expected) = &self.expected_installation {
            if &info.installation != expected {
                return Err(ClientError::Protocol(ProtocolError::WrongIdentity {
                    expected: expected.clone(),
                    got: info.installation,
                }));
            }
        }

        Ok(info)
    }

    async fn submit_run(
        &self,
        spec: ExecutionSpec,
        idempotency_key: String,
    ) -> Result<OperationId, ClientError> {
        let req = forge_flowd_proto_grpc::pb::SubmitRunRequest {
            spec: Some(spec.into()),
            idempotency_key,
            execution_id: None,
            step_id: String::new(),
        };
        let resp = self.inner.clone().submit_run(req).await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let op_id = inner
            .operation_id
            .ok_or_else(|| ClientError::InvalidResponse("missing operation id".to_string()))?;
        Ok(op_id.into())
    }

    /// Submit exactly the next manifest step of an admitted execution
    /// attempt (§7.1): flowd accepts only the next permitted step from the
    /// resolved manifest, never an arbitrary replacement command.
    async fn submit_step(
        &self,
        spec: ExecutionSpec,
        idempotency_key: String,
        execution_id: OperationId,
        step_id: String,
    ) -> Result<StepSubmission, ClientError> {
        let req = forge_flowd_proto_grpc::pb::SubmitRunRequest {
            spec: Some(spec.into()),
            idempotency_key,
            execution_id: Some(execution_id.into()),
            step_id,
        };
        let resp = self.inner.clone().submit_run(req).await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let op_id = inner
            .operation_id
            .ok_or_else(|| ClientError::InvalidResponse("missing operation id".to_string()))?;
        let attempt_status = forge_flowd_protocol::AttemptStatus::from_str(&inner.attempt_status);
        Ok(StepSubmission {
            operation_id: op_id.into(),
            exit_code: (inner.step_exit_code >= 0).then_some(inner.step_exit_code),
            attempt_terminal: inner.attempt_terminal,
            attempt_status,
            remaining_step_ids: inner.remaining_step_ids,
        })
    }

    async fn perform_gate(
        &self,
        action: GateAction,
        idempotency_key: String,
    ) -> Result<serde_json::Value, ClientError> {
        let req = forge_flowd_proto_grpc::pb::PerformGateRequest {
            action: Some(action.into()),
            idempotency_key,
        };
        let resp = self.inner.clone().perform_gate(req).await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let val = serde_json::from_str(&inner.output_json).map_err(ClientError::Serialization)?;
        Ok(val)
    }

    async fn watch_operation(
        &self,
        operation_id: OperationId,
        from_sequence: u64,
    ) -> Result<
        Pin<
            Box<
                dyn tokio_stream::Stream<
                        Item = Result<forge_flowd_protocol::OperationEvent, ClientError>,
                    > + Send,
            >,
        >,
        ClientError,
    > {
        let req = forge_flowd_proto_grpc::pb::WatchOperationRequest {
            operation_id: Some(operation_id.into()),
            from_sequence,
        };
        let resp = self
            .within_control_deadline(async {
                Ok(self
                    .inner
                    .clone()
                    .watch_operation(self.control_request(req))
                    .await?)
            })
            .await?;
        let mut stream = resp.into_inner();

        let s = async_stream::stream! {
            use tokio_stream::StreamExt;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(resp) => {
                        if let Some(err) = resp.error {
                            yield Err(ClientError::Protocol(err.into()));
                        } else {
                            for ev in resp.events {
                                yield Ok(ev.into());
                            }
                        }
                    }
                    Err(status) => {
                        yield Err(ClientError::from(status));
                    }
                }
            }
        };

        Ok(Box::pin(s))
    }

    async fn register_workflow(
        &self,
        project_id: &str,
        flow: &forge_flowd_protocol::GateFlowPin,
        file: &[u8],
    ) -> Result<forge_flowd_protocol::forge_host::RegisteredWorkflow, ClientError> {
        let req = forge_flowd_proto_grpc::pb::RegisterWorkflowRequest {
            project_id: project_id.to_string(),
            name: flow.name.clone(),
            path: flow.path.clone(),
            digest: flow.digest.clone(),
            file: file.to_vec(),
        };
        let held = self
            .within_control_deadline(async {
                let mut inner = self.inner.clone();
                Ok(inner.register_workflow(self.control_request(req)).await?)
            })
            .await?
            .into_inner();
        Ok(forge_flowd_protocol::forge_host::RegisteredWorkflow {
            flow: forge_flowd_protocol::GateFlowPin {
                digest: held.version,
                ..flow.clone()
            },
            registered_by: held.registered_by,
            registered_at: held.registered_at,
            created: held.created,
            step_ids: held.step_ids,
        })
    }

    async fn list_workflows(
        &self,
        project_id: &str,
    ) -> Result<forge_flowd_protocol::forge_host::RegisteredWorkflows, ClientError> {
        let req = forge_flowd_proto_grpc::pb::ListWorkflowsRequest {
            project_id: project_id.to_string(),
        };
        let listed = self
            .within_control_deadline(async {
                let mut inner = self.inner.clone();
                Ok(inner.list_workflows(self.control_request(req)).await?)
            })
            .await?
            .into_inner();
        let workflows = listed.workflows.into_iter();
        Ok(forge_flowd_protocol::forge_host::RegisteredWorkflows {
            workflows: workflows
                .map(|w| forge_flowd_protocol::forge_host::RegisteredWorkflow {
                    flow: forge_flowd_protocol::GateFlowPin {
                        name: w.name,
                        path: w.path,
                        digest: w.version,
                    },
                    registered_by: w.registered_by,
                    registered_at: w.registered_at,
                    created: false,
                    step_ids: w.step_ids,
                })
                .collect(),
            more: listed.more,
        })
    }

    async fn reuse_predictions(
        &self,
        project_id: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ReusePredictions, ClientError> {
        let req = forge_flowd_proto_grpc::pb::ReadReusePredictionsRequest {
            project_id: project_id.to_string(),
        };
        let read = self
            .within_control_deadline(async {
                let mut inner = self.inner.clone();
                let request = self.control_request(req);
                Ok(inner.read_reuse_predictions(request).await?)
            })
            .await?
            .into_inner();
        serde_json::from_str(&read.predictions_json)
            .map_err(|e| ClientError::InvalidResponse(format!("unreadable reuse predictions: {e}")))
    }

    async fn request_reuse(
        &self,
        project_id: &str,
        source_oid: &str,
        workflow_version: &str,
        idempotency_key: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ReuseAnswer, ClientError> {
        let req = forge_flowd_proto_grpc::pb::RequestReuseRequest {
            project_id: project_id.to_string(),
            source_oid: source_oid.to_string(),
            workflow_version: workflow_version.to_string(),
            idempotency_key: idempotency_key.to_string(),
        };
        let answer = self
            .within_control_deadline(async {
                let mut inner = self.inner.clone();
                Ok(inner.request_reuse(self.control_request(req)).await?)
            })
            .await?
            .into_inner();
        let receipt = match answer.receipt_json.as_str() {
            "" => None,
            text => Some(serde_json::from_str(text).map_err(|e| {
                ClientError::InvalidResponse(format!("unreadable reuse receipt: {e}"))
            })?),
        };
        Ok(forge_flowd_protocol::forge_host::ReuseAnswer {
            receipt,
            manifest_digest: answer.manifest_digest,
            rerun_because: answer.rerun_because,
        })
    }

    async fn resolve_workflow(
        &self,
        project_id: &str,
        version: &str,
        source_oid: &str,
    ) -> Result<forge_flowd_protocol::forge_host::ResolvedWorkflow, ClientError> {
        let req = forge_flowd_proto_grpc::pb::ResolveWorkflowRequest {
            project_id: project_id.to_string(),
            version: version.to_string(),
            source_oid: source_oid.to_string(),
        };
        let resolved = self
            .within_control_deadline(async {
                let mut inner = self.inner.clone();
                Ok(inner.resolve_workflow(self.control_request(req)).await?)
            })
            .await?
            .into_inner();
        Ok(forge_flowd_protocol::forge_host::ResolvedWorkflow {
            manifest_digest: resolved.manifest_digest,
            required_step_ids: resolved.required_step_ids,
            policy_version: resolved.policy_version,
        })
    }

    async fn begin_execution(
        &self,
        spec: ExecutionSpec,
        idempotency_key: String,
        options: BeginExecutionOptions,
    ) -> Result<(OperationId, OperationId, String, Vec<String>), ClientError> {
        let req = forge_flowd_proto_grpc::pb::BeginExecutionRequest {
            spec: Some(spec.into()),
            idempotency_key,
            workspace: options.workspace.unwrap_or_default(),
            destination_ref: options.destination_ref.unwrap_or_default(),
            staging_ref: options.staging_ref.unwrap_or_default(),
            candidate_oid: options.candidate_oid.unwrap_or_default(),
        };
        let resp = self.inner.clone().begin_execution(req).await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let execution_id = inner
            .execution_id
            .ok_or_else(|| ClientError::InvalidResponse("missing execution id".to_string()))?;
        let preparation_operation_id = inner.preparation_operation_id.ok_or_else(|| {
            ClientError::InvalidResponse("missing preparation operation id".to_string())
        })?;
        Ok((
            execution_id.into(),
            preparation_operation_id.into(),
            inner.resolved_manifest_digest,
            inner.required_step_ids,
        ))
    }

    async fn get_execution(
        &self,
        execution_id: OperationId,
    ) -> Result<ExecutionState, ClientError> {
        let req = forge_flowd_proto_grpc::pb::GetExecutionRequest {
            execution_id: Some(execution_id.into()),
        };
        let resp = self
            .within_control_deadline(async {
                Ok(self
                    .inner
                    .clone()
                    .get_execution(self.control_request(req))
                    .await?)
            })
            .await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let state = inner
            .state
            .ok_or_else(|| ClientError::InvalidResponse("missing execution state".to_string()))?;
        Ok(state.into())
    }

    async fn cancel_execution(
        &self,
        execution_id: OperationId,
    ) -> Result<CancelResult, ClientError> {
        let req = forge_flowd_proto_grpc::pb::CancelExecutionRequest {
            execution_id: Some(execution_id.into()),
        };
        let resp = self
            .within_control_deadline(async {
                Ok(self
                    .inner
                    .clone()
                    .cancel_execution(self.control_request(req))
                    .await?)
            })
            .await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let result = inner
            .result
            .ok_or_else(|| ClientError::InvalidResponse("missing cancel result".to_string()))?;
        Ok(result.into())
    }

    async fn create_child_session(
        &self,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: Option<SessionConstraints>,
        may_delegate: bool,
        duration_seconds: u64,
        one_action_request_digest: Option<String>,
    ) -> Result<(SessionInfo, String, BearerToken), ClientError> {
        let req = forge_flowd_proto_grpc::pb::CreateChildSessionRequest {
            actions,
            project_id: project_id.unwrap_or_default(),
            constraints: constraints.map(|c| c.into()),
            may_delegate,
            duration_seconds,
            one_action_request_digest: one_action_request_digest.unwrap_or_default(),
        };
        let resp = self
            .within_control_deadline(async {
                Ok(self
                    .inner
                    .clone()
                    .create_child_session(self.control_request(req))
                    .await?)
            })
            .await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let session = inner
            .session
            .ok_or_else(|| ClientError::InvalidResponse("missing session info".to_string()))?;
        Ok((
            session.into(),
            inner.credential_id,
            BearerToken::new(inner.bearer_token),
        ))
    }

    async fn rotate_credential(
        &self,
        overlap_seconds: u64,
    ) -> Result<(String, String, BearerToken, u64), ClientError> {
        let req = forge_flowd_proto_grpc::pb::RotateCredentialRequest { overlap_seconds };
        let resp = self
            .within_control_deadline(async {
                Ok(self
                    .inner
                    .clone()
                    .rotate_credential(self.control_request(req))
                    .await?)
            })
            .await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        Ok((
            inner.session_id,
            inner.new_credential_id,
            BearerToken::new(inner.new_bearer_token),
            inner.old_credential_expires_at,
        ))
    }

    async fn revoke_session(
        &self,
        session_id: String,
        emergency: bool,
    ) -> Result<(String, u64, u32), ClientError> {
        let req = forge_flowd_proto_grpc::pb::RevokeSessionRequest {
            session_id,
            emergency,
        };
        let resp = self
            .within_control_deadline(async {
                Ok(self
                    .inner
                    .clone()
                    .revoke_session(self.control_request(req))
                    .await?)
            })
            .await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        Ok((inner.session_id, inner.revoked_at, inner.descendant_count))
    }

    async fn close(&self) -> Result<(), ClientError> {
        Ok(())
    }
}

/// Administrative client trait for controller enrollment and revocation.
#[async_trait::async_trait]
pub trait FlowdAdminClient: Send + Sync {
    /// Enroll a new controller.
    #[allow(clippy::too_many_arguments)]
    async fn enroll_controller(
        &self,
        requested_session_id: String,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: Option<SessionConstraints>,
        may_delegate: bool,
        duration_seconds: u64,
        absolute_duration_seconds: u64,
    ) -> Result<(SessionInfo, String, BearerToken), ClientError>;

    /// Revoke a session and all its descendants.
    async fn revoke_session(
        &self,
        session_id: String,
        emergency: bool,
    ) -> Result<(String, u64, u32), ClientError>;

    /// Close the admin client.
    async fn close(&self) -> Result<(), ClientError>;
}

/// Production gRPC administrative client implementing FlowdAdminClient.
#[derive(Clone)]
pub struct GrpcFlowdAdminClient {
    inner: forge_flowd_proto_grpc::pb::flowd_admin_client::FlowdAdminClient<
        tonic::service::interceptor::InterceptedService<
            redirect_guard::RedirectGuard<tonic::transport::Channel>,
            AuthInterceptor,
        >,
    >,
}

impl GrpcFlowdAdminClient {
    /// Construct a GrpcFlowdAdminClient from an existing Channel and optional BearerToken.
    pub fn new(channel: tonic::transport::Channel, bearer_token: Option<BearerToken>) -> Self {
        let interceptor = AuthInterceptor {
            token: bearer_token,
        };
        let inner =
            forge_flowd_proto_grpc::pb::flowd_admin_client::FlowdAdminClient::with_interceptor(
                redirect_guard::RedirectGuard::new(channel),
                interceptor,
            );
        Self { inner }
    }

    /// Establish a connection to the administrative surface using
    /// server-authenticated TLS, under the same `control_plane:` connect and
    /// TLS budgets as [`GrpcFlowdClient::connect`] (`connect_channel`).
    pub async fn connect(config: &FlowdClientConfig) -> Result<Self, ClientError> {
        Self::connect_with_budgets(config, &ControlPlaneBudgets::default()).await
    }

    /// [`GrpcFlowdAdminClient::connect`] under an explicit `control_plane:` block.
    pub async fn connect_with_budgets(
        config: &FlowdClientConfig,
        budgets: &ControlPlaneBudgets,
    ) -> Result<Self, ClientError> {
        let channel = connect_channel(config, budgets).await?;
        Ok(Self::new(channel, config.bearer_token.clone()))
    }
}

#[async_trait::async_trait]
impl FlowdAdminClient for GrpcFlowdAdminClient {
    #[allow(clippy::too_many_arguments)]
    async fn enroll_controller(
        &self,
        requested_session_id: String,
        actions: Vec<String>,
        project_id: Option<String>,
        constraints: Option<SessionConstraints>,
        may_delegate: bool,
        duration_seconds: u64,
        absolute_duration_seconds: u64,
    ) -> Result<(SessionInfo, String, BearerToken), ClientError> {
        let req = forge_flowd_proto_grpc::pb::EnrollControllerRequest {
            requested_session_id,
            actions,
            project_id: project_id.unwrap_or_default(),
            constraints: constraints.map(|c| c.into()),
            may_delegate,
            duration_seconds,
            absolute_duration_seconds,
        };
        let resp = self.inner.clone().enroll_controller(req).await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        let session = inner
            .session
            .ok_or_else(|| ClientError::InvalidResponse("missing session info".to_string()))?;
        Ok((
            session.into(),
            inner.credential_id,
            BearerToken::new(inner.bearer_token),
        ))
    }

    async fn revoke_session(
        &self,
        session_id: String,
        emergency: bool,
    ) -> Result<(String, u64, u32), ClientError> {
        let req = forge_flowd_proto_grpc::pb::RevokeSessionRequest {
            session_id,
            emergency,
        };
        let resp = self.inner.clone().revoke_session(req).await?;
        let inner = resp.into_inner();
        if let Some(err) = inner.error {
            return Err(ClientError::Protocol(err.into()));
        }
        Ok((inner.session_id, inner.revoked_at, inner.descendant_count))
    }

    async fn close(&self) -> Result<(), ClientError> {
        Ok(())
    }
}

/// Transport trait — abstracts the underlying RPC mechanism (prototype).
pub trait Transport: Send + Sync {
    type Connection: AsyncRead + AsyncWrite + Send + Unpin + 'static;

    /// Establish a new connection.
    fn connect(
        &self,
        config: &FlowdClientConfig,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Connection, ClientError>> + Send>>;

    /// Send a request and receive a response (unary).
    fn unary(
        &self,
        conn: &mut Self::Connection,
        request: Request,
    ) -> Pin<Box<dyn Future<Output = Result<Response, ClientError>> + Send>>;

    /// Send a request and receive a stream of responses (server streaming).
    #[allow(clippy::type_complexity)]
    fn server_stream(
        &self,
        conn: &mut Self::Connection,
        request: Request,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Pin<
                            Box<
                                dyn tokio_stream::Stream<
                                        Item = Result<
                                            forge_flowd_protocol::OperationEvent,
                                            ClientError,
                                        >,
                                    > + Send,
                            >,
                        >,
                        ClientError,
                    >,
                > + Send,
        >,
    >;
}

/// Build a TLS client config for server authentication (one-way TLS).
///
/// Loads trusted server CA root certificates from PEM.
/// The client presents no certificate; caller authentication is performed
/// via bearer capability credentials over RPC metadata/headers.
pub fn build_tls_config(ca_cert_pem: &[u8]) -> Result<RustlsClientConfig, ClientError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ca = rustls_pemfile::certs(&mut std::io::Cursor::new(ca_cert_pem))?;
    let mut root_store = RootCertStore::empty();
    for c in ca {
        root_store.add(CertificateDer::from(c))?;
    }

    let config = RustlsClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();

    Ok(config)
}

/// Build a one-way TLS client config from raw DER anchors (used by
/// [`trust::TrustStore::tls_config`]). An invalid anchor is an error, never
/// skipped.
pub(crate) fn build_tls_config_from_der(
    anchors: impl IntoIterator<Item = Vec<u8>>,
) -> Result<RustlsClientConfig, ClientError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut root_store = RootCertStore::empty();
    for der in anchors {
        root_store.add(CertificateDer::from(der))?;
    }
    Ok(RustlsClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth())
}

/// Build a TLS client config for mutual authentication (legacy prototype).
pub fn build_mtls_config(
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
    ca_cert_pem: &[u8],
) -> Result<RustlsClientConfig, ClientError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = rustls_pemfile::certs(&mut std::io::Cursor::new(client_cert_pem))?
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let key = rustls_pemfile::pkcs8_private_keys(&mut std::io::Cursor::new(client_key_pem))?
        .into_iter()
        .next()
        .ok_or_else(|| ClientError::Tls("no private key found".to_string()))?;
    let key = PrivateKeyDer::Pkcs8(key.into());
    let ca = rustls_pemfile::certs(&mut std::io::Cursor::new(ca_cert_pem))?;

    let mut root_store = RootCertStore::empty();
    for c in ca {
        root_store.add(CertificateDer::from(c))?;
    }

    let config = RustlsClientConfig::builder()
        .with_root_certificates(root_store)
        .with_client_auth_cert(cert, key)?;

    Ok(config)
}

/// A simple request/response codec for framed JSON over TLS/TCP.
pub mod json_codec {
    use super::*;
    use bytes::{Buf, BufMut};
    use tokio_util::codec::{Decoder, Encoder, Framed};

    const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

    #[derive(Debug)]
    pub struct JsonFrameCodec;

    impl Encoder<Request> for JsonFrameCodec {
        type Error = ClientError;

        fn encode(&mut self, item: Request, dst: &mut bytes::BytesMut) -> Result<(), Self::Error> {
            let json = serde_json::to_vec(&item)?;
            if json.len() > MAX_FRAME_BYTES {
                return Err(ClientError::Protocol(ProtocolError::MessageTooLarge(
                    format!(
                        "request frame {} bytes exceeds {} limit",
                        json.len(),
                        MAX_FRAME_BYTES
                    ),
                )));
            }
            dst.put_u32(json.len() as u32);
            dst.extend_from_slice(&json);
            Ok(())
        }
    }

    impl Decoder for JsonFrameCodec {
        type Item = Response;
        type Error = ClientError;

        fn decode(&mut self, src: &mut bytes::BytesMut) -> Result<Option<Self::Item>, Self::Error> {
            if src.len() < 4 {
                return Ok(None);
            }
            let len = u32::from_be_bytes([src[0], src[1], src[2], src[3]]) as usize;
            if len > MAX_FRAME_BYTES {
                return Err(ClientError::Protocol(ProtocolError::MessageTooLarge(
                    format!(
                        "response frame {} bytes exceeds {} limit",
                        len, MAX_FRAME_BYTES
                    ),
                )));
            }
            if src.len() < 4 + len {
                return Ok(None);
            }
            let json = &src[4..4 + len];
            let resp = serde_json::from_slice(json)?;
            src.advance(4 + len);
            Ok(Some(resp))
        }
    }

    pub type JsonFramed<T> = Framed<T, JsonFrameCodec>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_default_constructs() {
        let config = FlowdClientConfig::default();
        assert_eq!(config.endpoint.installation, "installation-42");
        assert_eq!(config.request_timeout.as_secs(), 30);
        assert!(config.bearer_token.is_none());
        assert!(config.ca_cert_pem.is_none());
    }

    #[test]
    fn build_tls_config_constructs() {
        let result = build_tls_config(b"not a cert");
        assert!(result.is_ok());
    }

    #[test]
    fn build_mtls_config_requires_valid_pem() {
        let result = build_mtls_config(b"not a cert", b"not a key", b"not a ca");
        assert!(result.is_err());
    }

    /// `control-plane-budgets`: a client built without an explicit block
    /// enforces the spec's defaults.
    #[tokio::test]
    async fn client_defaults_to_the_spec_budgets() {
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let client = GrpcFlowdClient::new_with_installation(channel, None, None);
        assert_eq!(client.control_plane, ControlPlaneBudgets::default());
    }

    /// `control_plane.tls_handshake_timeout_secs`: a peer that accepts TCP
    /// but never speaks TLS is given up on by key once connect + handshake
    /// budgets elapse, long before the 30 s channel ceiling.
    #[tokio::test]
    async fn tls_handshake_timeout_is_enforced_by_name() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                if let Ok((socket, _)) = listener.accept().await {
                    held.push(socket);
                }
            }
        });
        let config = FlowdClientConfig::new(forge_flowd_protocol::Endpoint {
            address: format!("https://{addr}"),
            ..forge_flowd_protocol::Endpoint::loopback("", addr.port())
        });
        let budgets = ControlPlaneBudgets {
            control_rpc_deadline_secs: 3,
            connect_timeout_secs: 1,
            tls_handshake_timeout_secs: 1,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let err = match GrpcFlowdClient::connect_with_budgets(&config, &budgets).await {
            Err(err) => err,
            Ok(_) => panic!("a peer that never speaks TLS must not connect"),
        };
        hold.abort();
        match err {
            ClientError::BudgetExceeded(msg) => assert!(
                msg.starts_with("control_plane.tls_handshake_timeout_secs"),
                "{msg}"
            ),
            other => panic!("expected the named TLS budget refusal, got {other:?}"),
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    /// `control_plane.control_rpc_deadline_secs`, client side: a control
    /// call that never answers is abandoned by key.
    #[tokio::test]
    async fn client_control_deadline_is_enforced_by_name() {
        let endpoint = tonic::transport::Endpoint::from_static("http://127.0.0.1:1");
        let channel = endpoint.connect_lazy();
        let client = GrpcFlowdClient::new_with_installation(channel, None, None)
            .with_control_plane_budgets(ControlPlaneBudgets {
                control_rpc_deadline_secs: 1,
                ..Default::default()
            });
        let err = client
            .within_control_deadline(std::future::pending::<Result<(), ClientError>>())
            .await
            .unwrap_err();
        match err {
            ClientError::BudgetExceeded(msg) => assert!(
                msg.starts_with("control_plane.control_rpc_deadline_secs"),
                "{msg}"
            ),
            other => panic!("expected the named deadline refusal, got {other:?}"),
        }
        let request = client.control_request(forge_flowd_proto_grpc::pb::GetServerInfoRequest {});
        assert!(request.metadata().get("grpc-timeout").is_some());
    }

    /// tonic's bare `Timeout expired` is never surfaced as is: outside a
    /// control call it names the transport deadline, and inside one it
    /// names `control_plane.control_rpc_deadline_secs`
    /// (`flowd-cancel-rpc-times-out-under-load`).
    #[tokio::test]
    async fn tonic_timeout_expired_names_the_deadline_that_fired() {
        let bare = || ClientError::from(tonic::Status::cancelled("Timeout expired"));
        match bare() {
            ClientError::BudgetExceeded(msg) => {
                assert!(msg.starts_with(TRANSPORT_DEADLINE), "{msg}")
            }
            other => panic!("expected the named transport deadline, got {other:?}"),
        }
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let client = GrpcFlowdClient::new_with_installation(channel, None, None);
        let err = client
            .within_control_deadline(async { Err::<(), _>(bare()) })
            .await
            .unwrap_err();
        match err {
            ClientError::BudgetExceeded(msg) => assert!(
                msg.starts_with("control_plane.control_rpc_deadline_secs exceeded"),
                "{msg}"
            ),
            other => panic!("expected the named control deadline, got {other:?}"),
        }
        // A cancel the server meant stays a cancel.
        assert!(matches!(
            ClientError::from(tonic::Status::cancelled("cancelled by operator")),
            ClientError::Protocol(ProtocolError::Cancelled(_))
        ));
    }

    /// The server's named deadline keeps its key on the way through the
    /// status mapping; a bare deadline still becomes `Timeout`.
    #[test]
    fn named_server_deadline_keeps_its_key() {
        let named = tonic::Status::deadline_exceeded(
            "control_plane.control_rpc_deadline_secs exceeded: control RPC did not complete",
        );
        assert!(matches!(
            ClientError::from(named),
            ClientError::BudgetExceeded(msg) if msg.starts_with("control_plane.")
        ));
        let bare = tonic::Status::deadline_exceeded("deadline");
        assert!(matches!(ClientError::from(bare), ClientError::Timeout));
    }
}
