//! Client for the flowd execution-attempt protocol (`ctl/docs/flowd-transports.md` 8.1, 11.1, 11.6).
//!
//! `GrpcFlowdPeer` is the wire client: gRPC over HTTP/2 with the messages generated from `proto/flowd.proto`
//! (`pb`, tonic and prost), one-way server TLS, and an opaque bearer token in transport metadata. It sends a step
//! reference and a digest pin and nothing else: no commands, environment, secrets, capabilities, mounts, limits or
//! workspace ("Zero Caller-Asserted Scope"). Flowd resolves the rest from its own plan and policy. The client compares
//! what flowd resolved with the pin and cancels the attempt on any difference. Every effectful call carries a
//! caller-generated idempotency key. A lost reply is an unknown outcome and is never retried blindly.
//! `FlowdPeer` is the seam the adapter runs on, so tests can use an in-process peer. No ctl crate is linked.
use crate::pb::flowd_client::FlowdClient;
use crate::pb::{
    BeginExecutionRequest, CancelExecutionRequest, CancellationResult, ExecutionSpec,
    GetExecutionRequest, OperationId, ProtocolError, ProtocolErrorCode, SubmitRunRequest,
};
use crate::runner::{StepExecutor, StepOutcome, StepRequest};
use std::collections::BTreeMap;
use std::sync::Mutex;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};

/// What a graph step names. Flowd resolves everything else. `workflow_digest` is an expected value to compare,
/// never a fact flowd copies. `step_id` must be one of the steps flowd requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestPin {
    pub project_id: String,
    pub workflow_digest: String,
    pub source_oid: String,
    pub execution_profile: String,
    pub step_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    pub execution_id: String,
    pub resolved_manifest_digest: String,
    pub required_step_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub exit_code: i32,
    pub attempt_terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    /// Flowd refused, was busy-for-good, or the outcome is unknown. Not retried.
    Refused(String),
    /// The request was never admitted (flowd busy or unreachable). Safe to retry with a new attempt.
    Unreachable(String),
}

pub trait FlowdPeer: Sync {
    fn begin_execution(&self, pin: &ManifestPin, idempotency_key: &str)
        -> Result<Begun, PeerError>;
    fn submit_step(
        &self,
        execution_id: &str,
        step_id: &str,
        idempotency_key: &str,
    ) -> Result<StepResult, PeerError>;
    fn cancel_execution(&self, execution_id: &str) -> Result<(), PeerError>;
}

/// How to reach flowd. TLS is one-way: trust comes from the one authority given as PEM, no system roots.
pub struct FlowdEndpoint {
    pub uri: String,
    pub ca_pem: Option<Vec<u8>>,
    pub domain: Option<String>,
}

/// The wire client. The bearer token never appears in `Debug` output.
pub struct GrpcFlowdPeer {
    rt: tokio::runtime::Runtime,
    client: FlowdClient<Channel>,
    bearer: String,
}

impl std::fmt::Debug for GrpcFlowdPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GrpcFlowdPeer { bearer: [REDACTED] }")
    }
}

fn code_of(e: &ProtocolError) -> ProtocolErrorCode {
    ProtocolErrorCode::try_from(e.code).unwrap_or(ProtocolErrorCode::ProtocolErrorUnspecified)
}

/// A refused admission never ran. Busy and unavailable are safe to try again. Everything else, including an
/// unknown outcome, ends the step.
fn protocol_error(e: &ProtocolError) -> PeerError {
    let m = format!("{:?}: {}", code_of(e), e.message);
    match code_of(e) {
        ProtocolErrorCode::ResourceExhausted | ProtocolErrorCode::Unavailable => {
            PeerError::Unreachable(m)
        }
        _ => PeerError::Refused(m),
    }
}

impl GrpcFlowdPeer {
    pub fn connect(ep: &FlowdEndpoint, bearer: String) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let mut endpoint = Endpoint::from_shared(ep.uri.clone()).map_err(|e| e.to_string())?;
        if ep.uri.starts_with("https://") {
            let (Some(ca), Some(domain)) = (&ep.ca_pem, &ep.domain) else {
                return Err("https needs a CA in PEM and a domain: no system roots".into());
            };
            let tls = ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(ca))
                .domain_name(domain.clone());
            endpoint = endpoint.tls_config(tls).map_err(|e| e.to_string())?;
        }
        let client = rt.block_on(async { FlowdClient::new(endpoint.connect_lazy()) });
        Ok(Self { rt, client, bearer })
    }

    fn req<T>(&self, msg: T) -> Result<tonic::Request<T>, PeerError> {
        let mut r = tonic::Request::new(msg);
        let v = format!("Bearer {}", self.bearer)
            .parse()
            .map_err(|_| PeerError::Refused("bearer token is not valid metadata".into()))?;
        r.metadata_mut().insert("authorization", v);
        Ok(r)
    }

    pub fn get_execution_status(&self, execution_id: &str) -> Result<String, PeerError> {
        let mut c = self.client.clone();
        let r = self.req(GetExecutionRequest {
            execution_id: Some(OperationId {
                value: execution_id.into(),
            }),
        })?;
        let resp = self
            .rt
            .block_on(c.get_execution(r))
            .map_err(|s| PeerError::Refused(s.to_string()))?
            .into_inner();
        match (resp.error, resp.state) {
            (Some(e), _) => Err(protocol_error(&e)),
            (None, Some(st)) => Ok(st.status),
            _ => Err(PeerError::Refused("empty GetExecution reply".into())),
        }
    }
}

impl FlowdPeer for GrpcFlowdPeer {
    fn begin_execution(&self, pin: &ManifestPin, key: &str) -> Result<Begun, PeerError> {
        let mut c = self.client.clone();
        // A step reference and a digest pin only. Every other field of the spec stays at its default.
        let spec = ExecutionSpec {
            project_id: pin.project_id.clone(),
            workflow_digest: pin.workflow_digest.clone(),
            source_oid: pin.source_oid.clone(),
            execution_profile: pin.execution_profile.clone(),
            ..Default::default()
        };
        let r = self.req(BeginExecutionRequest {
            spec: Some(spec),
            idempotency_key: key.into(),
            ..Default::default()
        })?;
        match self.rt.block_on(c.begin_execution(r)) {
            Ok(resp) => {
                let resp = resp.into_inner();
                if let Some(e) = resp.error {
                    return Err(protocol_error(&e));
                }
                Ok(Begun {
                    execution_id: resp
                        .execution_id
                        .map(|o| o.value)
                        .ok_or_else(|| PeerError::Refused("no execution id".into()))?,
                    resolved_manifest_digest: resp.resolved_manifest_digest,
                    required_step_ids: resp.required_step_ids,
                })
            }
            Err(s) if s.code() == tonic::Code::Unavailable => {
                Err(PeerError::Unreachable(s.to_string()))
            }
            Err(s) => Err(PeerError::Refused(s.to_string())),
        }
    }

    fn submit_step(
        &self,
        execution_id: &str,
        step_id: &str,
        key: &str,
    ) -> Result<StepResult, PeerError> {
        let mut c = self.client.clone();
        let r = self.req(SubmitRunRequest {
            spec: None,
            idempotency_key: key.into(),
            execution_id: Some(OperationId {
                value: execution_id.into(),
            }),
            step_id: step_id.into(),
        })?;
        // A transport failure after the request left is an unknown outcome: no blind retry, reconcile by hand.
        let resp = self
            .rt
            .block_on(c.submit_run(r))
            .map_err(|s| PeerError::Refused(format!("unknown outcome, not retried: {s}")))?
            .into_inner();
        if let Some(e) = resp.error {
            return Err(match code_of(&e) {
                ProtocolErrorCode::ExecutionFailed => {
                    PeerError::Refused(format!("execution failed: {}", e.message))
                }
                _ => protocol_error(&e),
            });
        }
        Ok(StepResult {
            exit_code: resp.step_exit_code,
            attempt_terminal: resp.attempt_terminal,
        })
    }

    fn cancel_execution(&self, execution_id: &str) -> Result<(), PeerError> {
        let mut c = self.client.clone();
        let r = self.req(CancelExecutionRequest {
            execution_id: Some(OperationId {
                value: execution_id.into(),
            }),
        })?;
        let resp = self
            .rt
            .block_on(c.cancel_execution(r))
            .map_err(|s| PeerError::Refused(s.to_string()))?
            .into_inner();
        if let Some(e) = resp.error {
            return Err(protocol_error(&e));
        }
        match resp.result.map(|r| CancellationResult::try_from(r.result)) {
            Some(Ok(
                CancellationResult::Stopping
                | CancellationResult::Completed
                | CancellationResult::TooLate,
            )) => Ok(()),
            other => Err(PeerError::Refused(format!(
                "cancel not confirmed: {other:?}"
            ))),
        }
    }
}

pub struct FlowdStepExecutor<'a> {
    peer: &'a dyn FlowdPeer,
    pins: BTreeMap<String, ManifestPin>,
    open: Mutex<BTreeMap<String, Vec<String>>>,
}

impl<'a> FlowdStepExecutor<'a> {
    /// A graph deployment name maps to a pin. A name with no pin is refused.
    pub fn new(peer: &'a dyn FlowdPeer, pins: BTreeMap<String, ManifestPin>) -> Self {
        Self {
            peer,
            pins,
            open: Default::default(),
        }
    }
}

impl StepExecutor for FlowdStepExecutor<'_> {
    fn run(&self, req: &StepRequest) -> StepOutcome {
        let Some(pin) = self.pins.get(req.deployment) else {
            return StepOutcome::Fatal(format!(
                "deployment `{}` has no pinned manifest step",
                req.deployment
            ));
        };
        let key = format!("{}/{}/{}", req.execution, req.node, req.attempt);
        let begun = match self.peer.begin_execution(pin, &format!("{key}/begin")) {
            Ok(b) => b,
            Err(PeerError::Unreachable(m)) => return StepOutcome::Retryable(m),
            Err(PeerError::Refused(m)) => return StepOutcome::Fatal(m),
        };
        // The pin: flowd must have resolved exactly the workflow the graph named, and the step must be required.
        if begun.resolved_manifest_digest != pin.workflow_digest
            || !begun.required_step_ids.contains(&pin.step_id)
        {
            let _ = self.peer.cancel_execution(&begun.execution_id);
            return StepOutcome::Fatal(
                "flowd resolved a different manifest or step than the graph pinned".into(),
            );
        }
        self.open
            .lock()
            .unwrap()
            .entry(req.execution.into())
            .or_default()
            .push(begun.execution_id.clone());
        let r = self
            .peer
            .submit_step(&begun.execution_id, &pin.step_id, &format!("{key}/step"));
        match &r {
            Ok(_) => self
                .open
                .lock()
                .unwrap()
                .entry(req.execution.into())
                .or_default()
                .retain(|e| e != &begun.execution_id),
            // Refused or unknown: the attempt may still be live. Keep it listed so cancel must clean it up.
            Err(_) => {}
        }
        match r {
            Ok(StepResult { exit_code: 0, .. }) => StepOutcome::Acknowledged,
            Ok(StepResult { exit_code, .. }) => StepOutcome::Retryable(format!("exit {exit_code}")),
            Err(PeerError::Unreachable(m)) => StepOutcome::Retryable(m),
            Err(PeerError::Refused(m)) => StepOutcome::Fatal(m),
        }
    }
    fn cancel(&self, execution: &str) {
        let ids: Vec<String> = self
            .open
            .lock()
            .unwrap()
            .get(execution)
            .cloned()
            .unwrap_or_default();
        for id in ids {
            if self.peer.cancel_execution(&id).is_ok() {
                self.open
                    .lock()
                    .unwrap()
                    .entry(execution.into())
                    .or_default()
                    .retain(|e| e != &id);
            }
        }
    }
    fn active_children(&self, execution: &str) -> usize {
        self.open.lock().unwrap().get(execution).map_or(0, Vec::len)
    }
}
