//! `forgectl run-ci` as a flowd v2 execution attempt
//! (`forgectl-run-ci-uses-v2-execution-attempts`).
//!
//! flowd signs a receipt only for a v2 attempt: `BeginExecution` on a project
//! registered under `projects:` in `policy.yaml`, then one `SubmitStep` per
//! manifest step. The v1 `run_step` path records `receipt: null`, so no
//! installed flowd could sign a `run-ci` result.
//!
//! [`run_v2_attempt`] drives one attempt to its end and returns the receipt
//! flowd signed for it, exactly as flowd's `GetExecution` reported it. Nothing
//! here signs, and nothing here trusts the receipt: `check-merge-ready`
//! verifies it (`forge_core::executor_trust::verify`) against the result's
//! sha, the project policy and the install profile.
//!
//! Which steps run is flowd's decision, never the caller's: the manifest is
//! resolved from the registered project, and the step ids come back from
//! `BeginExecution`. A project whose gate is judged on the step named `ci`
//! must register a gate workflow with a step of that id.
//!
//! The transport rule is [`v2_listener_configured`]: a node that names a v2
//! endpoint runs the attempt there, and a failure to reach it is an error that
//! names the endpoint. It never falls back to `run_step`, since
//! `FallbackPolicy` forbids an implicit downgrade from an external authority.
//! Only a node that names no v2 endpoint keeps the v1 path.

use forge_flowd_client::{
    BeginExecutionOptions, ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient,
};
use forge_flowd_protocol::{BearerToken, ExecutionReceipt, ExecutionSpec, ProtocolError};

/// Whether this node names a flowd v2 listener. `flowd.endpoint` set by any
/// layer is a listener; the built-in default is not, and a node that names
/// only `flowd.socket` is a v1 node (`Config::is_flowd_v1`).
pub fn v2_listener_configured(config: &forge_core::config::Config) -> bool {
    config.flowd_endpoint.is_set()
}

/// The client configuration the node's `flowd.*` keys describe: endpoint,
/// trust anchor, TLS domain and the bearer credential. The same reading
/// `forgectl`'s gate commands use.
pub fn client_config(config: &forge_core::config::Config) -> FlowdClientConfig {
    let mut client = FlowdClientConfig {
        endpoint: config.flowd_endpoint_spec(),
        ..FlowdClientConfig::default()
    };
    if let Some(domain) = &config.flowd_tls_domain.value {
        client.tls_domain = Some(domain.clone());
    }
    if let Some(trust_file) = &config.flowd_trust_file.value {
        if let Ok(pem) = std::fs::read(trust_file) {
            client.ca_cert_pem = Some(pem);
        }
    }
    if let Some(token) = &config.flowd_token.value {
        client.bearer_token = Some(BearerToken::new(token));
    } else if let Some(cred_file) = &config.flowd_credential_file.value {
        if let Ok(token) = std::fs::read_to_string(cred_file) {
            client.bearer_token = Some(BearerToken::new(token.trim()));
        }
    }
    client
}

/// One attempt: the project flowd has registered and the commit to test.
pub struct V2AttemptRequest<'a> {
    pub client_config: &'a FlowdClientConfig,
    /// The project id flowd registered (`projects:` in its policy).
    pub project: &'a str,
    /// The commit flowd fetches and tests.
    pub source_oid: &'a str,
}

/// What the attempt did, for the run's record.
#[derive(Debug, Clone)]
pub struct V2Attempt {
    /// Every manifest step ran and the attempt ended `succeeded`.
    pub green: bool,
    /// The attempt was lost (transport failure, or ended without a verdict)
    /// rather than decided. A lost attempt is never green.
    pub interrupted: bool,
    pub exit_code: Option<i32>,
    /// A human-readable account of the attempt, for the run's output.
    pub log: String,
    pub execution_id: String,
    pub manifest_digest: String,
    pub status: String,
    /// The receipt flowd signed for this attempt. `None` when the attempt did
    /// not succeed, when flowd holds no receipt key, or when the receipt does
    /// not parse. It is `None` rather than a receipt for any other commit.
    pub receipt: Option<ExecutionReceipt>,
}

/// Drive one v2 attempt to its end. `Err` only when no attempt began: flowd
/// was unreachable, the project is not registered, or flowd was busy (the
/// message then starts `capacity busy (waiting)`, as `run-ci`'s own busy
/// refusal does).
pub fn run_v2_attempt(request: &V2AttemptRequest<'_>) -> Result<V2Attempt, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to initialize tokio runtime: {e}"))?;
    rt.block_on(drive(request))
}

fn unique_key(kind: &str, request: &V2AttemptRequest<'_>, nonce: u128) -> String {
    format!(
        "run-ci:{kind}:{}:{}:{nonce}",
        request.project, request.source_oid
    )
}

async fn drive(request: &V2AttemptRequest<'_>) -> Result<V2Attempt, String> {
    let endpoint = &request.client_config.endpoint.address;
    let client = GrpcFlowdClient::connect(request.client_config)
        .await
        .map_err(|e| {
            format!(
                "flowd v2 listener {endpoint} is unreachable: {e} \u{2014} run-ci does not fall \
                 back to the v1 socket when a v2 endpoint is configured"
            )
        })?;

    let spec = ExecutionSpec {
        project_id: request.project.to_string(),
        source_oid: request.source_oid.to_string(),
        // Everything else is flowd's to resolve. The commands, the workflow
        // digest and the profile are expectations flowd compares against the
        // manifest it resolved, never facts: leaving them empty is "no
        // expectation", and a caller's guess would be refused.
        ..ExecutionSpec::default()
    };
    // A fresh attempt every run: a key derived only from the sha would hand
    // back the first attempt for a rerun of the same commit.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        ^ u128::from(std::process::id());

    let (execution_id, _prep, manifest_digest, step_ids) = match client
        .begin_execution(
            spec.clone(),
            unique_key("begin", request, nonce),
            BeginExecutionOptions::default(),
        )
        .await
    {
        Ok(began) => began,
        Err(ClientError::Protocol(ProtocolError::ResourceExhausted(why))) => {
            return Err(format!("capacity busy (waiting): flowd v2: {why}"));
        }
        Err(e) => return Err(format!("flowd v2 begin_execution failed: {e}")),
    };

    let mut log = format!(
        "flowd v2 attempt {execution_id} on {endpoint}: manifest {manifest_digest}, steps [{}]\n",
        step_ids.join(", ")
    );
    let mut exit_code = Some(0);
    let mut ran_to_end = true;
    let mut lost = false;
    for step in &step_ids {
        let key = unique_key(&format!("step-{step}"), request, nonce);
        match client
            .submit_step(spec.clone(), key, execution_id, step.clone())
            .await
        {
            Ok(done) => {
                let code = done.exit_code;
                log.push_str(&format!("== {step} == exit {code:?}\n"));
                if code != Some(0) {
                    exit_code = code;
                    ran_to_end = false;
                    break;
                }
            }
            Err(e) => {
                log.push_str(&format!("== {step} == lost: {e}\n"));
                exit_code = None;
                ran_to_end = false;
                lost = true;
                // The attempt may still hold flowd's one slot; a cancelled
                // attempt is also invalidated for passing evidence.
                let _ = client.cancel_execution(execution_id).await;
                break;
            }
        }
    }

    let state = client.get_execution(execution_id).await;
    let (status, receipt_json) = match &state {
        Ok(s) => (s.status.clone(), s.receipt_json.clone()),
        Err(e) => {
            log.push_str(&format!("get_execution failed: {e}\n"));
            lost = true;
            ("unknown".to_string(), String::new())
        }
    };
    let green = ran_to_end && !lost && status == "succeeded";
    // A receipt is owed only to a green attempt, and only one that names the
    // commit this run tested is kept: the result is keyed by that commit.
    let receipt = if green && !receipt_json.is_empty() {
        match serde_json::from_str::<ExecutionReceipt>(&receipt_json) {
            Ok(r) if r.payload.source_oid == request.source_oid => Some(r),
            Ok(r) => {
                log.push_str(&format!(
                    "receipt names commit {}, not {}; dropped\n",
                    r.payload.source_oid, request.source_oid
                ));
                None
            }
            Err(e) => {
                log.push_str(&format!("receipt does not parse: {e}\n"));
                None
            }
        }
    } else {
        None
    };
    if green && receipt.is_none() {
        log.push_str("flowd signed no receipt for this attempt\n");
    }
    log.push_str(&format!("attempt {execution_id} status {status}\n"));
    // An attempt that ended neither green nor failed by a step (no step ever
    // failed, yet the status is not `succeeded`) was lost, not decided.
    let interrupted = lost || (ran_to_end && !green);
    Ok(V2Attempt {
        green,
        interrupted,
        exit_code: if green { Some(0) } else { exit_code },
        log,
        execution_id: execution_id.to_string(),
        manifest_digest,
        status,
        receipt,
    })
}
