//! The calls flowd answers: a project's workflow versions, what flowd predicted about reuse, and the attempt that
//! tested a candidate.

// Plan: flowd-workflow-registration-by-call and flowd-reuse-receipt (forge plan §4.2, §4.6, §5 ctl)
// Intent: Platform links no ctl crate and speaks no gRPC, so it asks the hosted plan program for flowd's calls.
// Approach: each call opens one connection to flowd's v2 listener, under the one session an operator enrolled for this
//           program. The credential is read again each time, so a rotated one is taken up. flowd decides everything.
//           This side holds no policy and keeps no answer.
// Status: implemented, compile only, untested. Off without `forgectl-hosted-plan --flowd`. flowd refuses too, until
//         its `policy.yaml` has a `workflow_registration` or a `check_reuse` entry for the project.
use std::future::Future;
use std::path::{Path, PathBuf};

use forge_core::attempt_proof::{AttemptSaid, LandingKeys};
use forge_core::hosted_plan::{
    HostedPlanCall, HostedPlanError, HostedPlanReply, HostedPlanUnsupported,
};
use forge_flowd_client::{ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient};
use forge_flowd_protocol::{BearerToken, Endpoint, GateFlowPin, OperationId, ProtocolError};

/// Where flowd is, and what this program shows it.
pub struct FlowdCalls {
    config: FlowdClientConfig,
    credential: PathBuf,
    landing: Option<LandingRuns>,
}

// Plan: ctl-serial-queue-for-hosted-plan (forge plan §4.5, §4.9 step 7; `forge_core::attempt_proof`)
// Intent: the attempt that made a candidate green for the hosted service is the one that admits it here.
// Approach: the operator names, on this side, the workflow trunk needs and the receipt keys to trust. The hosted service
//           may only say which attempt to read. flowd shows an attempt to the session that began it, and to a session its
//           policy names under `attempt_readers`. That entry for this program's own session is the smaller right: with the
//           action `operation.read` it reads the attempt and resolves the workflow, and begins nothing. Without
//           one the operator gives this program the credential of the session that began the attempt, which can also run.
// Status: implemented, compile only, untested. Off without `--landing-workflow`.
struct LandingRuns {
    /// The version's name, `sha256:` and 64 hex characters.
    workflow: String,
    keys: LandingKeys,
    credential: PathBuf,
}

impl FlowdCalls {
    /// The flowd at `address`. `trust` holds the certificate it is trusted by, and `credential` this program's session
    /// token. Both files have to be there now.
    pub fn new(
        address: &str,
        installation: &str,
        trust: &str,
        credential: &str,
        tls_domain: Option<String>,
    ) -> Result<FlowdCalls, String> {
        if !address.starts_with("https://") {
            return Err(format!(
                "--flowd {address} is not an https:// url: the credential goes over TLS alone"
            ));
        }
        if installation.trim().is_empty() {
            return Err("--flowd-installation is empty, so any flowd would be believed".into());
        }
        let pem = std::fs::read(trust).map_err(|e| format!("--flowd-trust {trust}: {e}"))?;
        let config = FlowdClientConfig {
            endpoint: Endpoint {
                address: address.to_string(),
                installation: installation.to_string(),
                trust: trust.to_string(),
                session: credential.to_string(),
            },
            ca_cert_pem: Some(pem),
            tls_domain,
            ..FlowdClientConfig::default()
        };
        // Before the program moves into the checkout.
        let credential = std::path::absolute(credential)
            .map_err(|e| format!("--flowd-credential {credential}: {e}"))?;
        token_in(&credential)?;
        Ok(FlowdCalls {
            config,
            credential,
            landing: None,
        })
    }

    /// Admit a candidate on a protected attempt of `workflow`, too. `keys` are the receipt keys, as
    /// `<key_id>:<64 hex>` with commas. `closed_account_key` is the id of the one key whose closed-account install counts
    /// as well. `credential` holds the token of the session that begins those attempts. Without it this program's own is
    /// used.
    pub fn with_landing_runs(
        mut self,
        workflow: &str,
        keys: &str,
        closed_account_key: Option<&str>,
        prototype_unprotected_key: Option<&str>,
        credential: Option<&str>,
    ) -> Result<FlowdCalls, String> {
        if !GateFlowPin::digest_is_sha256(workflow) {
            return Err(format!(
                "--landing-workflow {workflow} is not `sha256:` and 64 lowercase hex"
            ));
        }
        let mut keys =
            LandingKeys::parse(keys).map_err(|why| format!("--landing-receipt-keys: {why}"))?;
        if let Some(id) = closed_account_key {
            keys = keys
                .with_closed_account(id)
                .map_err(|why| format!("--landing-closed-account-key: {why}"))?;
        }
        // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14): off unless the operator names the key.
        if let Some(id) = prototype_unprotected_key {
            keys = keys
                .with_prototype_only_unprotected(id)
                .map_err(|why| format!("--prototype-only-landing-unprotected-key: {why}"))?;
        }
        let credential = match credential {
            None => self.credential.clone(),
            Some(file) => std::path::absolute(file)
                .map_err(|e| format!("--flowd-runs-credential {file}: {e}"))?,
        };
        token_in(&credential)?;
        self.landing = Some(LandingRuns {
            workflow: workflow.to_string(),
            keys,
            credential,
        });
        Ok(self)
    }

    /// The keys a landing attempt's receipt may be signed with. `None` when a candidate is admitted by the run ledger
    /// alone.
    pub(crate) fn landing_keys(&self) -> Option<&LandingKeys> {
        self.landing.as_ref().map(|landing| &landing.keys)
    }

    /// What flowd says of the attempt `execution` and of the landing workflow at `source_oid`. Nothing is judged here.
    pub(crate) fn attempt(
        &self,
        project: &str,
        source_oid: &str,
        execution: OperationId,
    ) -> Result<AttemptSaid, HostedPlanError> {
        let landing = self
            .landing
            .as_ref()
            .ok_or(HostedPlanUnsupported::FlowdNotConfigured)?;
        on_this_thread(async {
            let own = self.connect(&self.credential).await?;
            let server = own.get_server_info().await.map_err(refusal)?;
            let asked = own.resolve_workflow(project, &landing.workflow, source_oid);
            let resolved = asked.await.map_err(refusal)?;
            let runs = self.connect(&landing.credential).await?;
            let state = runs.get_execution(execution).await.map_err(refusal)?;
            Ok(AttemptSaid {
                server,
                resolved,
                state,
            })
        })
    }

    async fn connect(&self, credential: &Path) -> Result<GrpcFlowdClient, HostedPlanError> {
        let mut config = self.config.clone();
        config.bearer_token = Some(token_in(credential).map_err(unsent)?);
        GrpcFlowdClient::connect(&config)
            .await
            .map_err(|e| unsent(format!("flowd at {}: {e}", config.endpoint.address)))
    }

    /// Ask flowd. The caller is on a thread that may block.
    pub(crate) fn serve(
        &self,
        project: &str,
        call: &HostedPlanCall,
    ) -> Result<HostedPlanReply, HostedPlanError> {
        on_this_thread(async {
            let client = self.connect(&self.credential).await?;
            ask(&client, project, call).await
        })
    }
}

/// The session token in `file`.
fn token_in(file: &Path) -> Result<BearerToken, String> {
    let named = |why: String| format!("the flowd credential {}: {why}", file.display());
    let text = std::fs::read_to_string(file).map_err(|e| named(e.to_string()))?;
    match text.trim() {
        "" => Err(named("the file is empty".into())),
        token => Ok(BearerToken::new(token)),
    }
}

/// Nothing reached flowd, or nothing came back from a call that only reads.
fn unsent(detail: String) -> HostedPlanError {
    HostedPlanError::Refused {
        code: "flowd_unreachable",
        detail,
        retryable: true,
    }
}

fn on_this_thread<T>(
    work: impl Future<Output = Result<T, HostedPlanError>>,
) -> Result<T, HostedPlanError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| unsent(format!("tokio runtime: {e}")))?
        .block_on(work)
}

async fn ask(
    flowd: &dyn FlowdClient,
    project: &str,
    call: &HostedPlanCall,
) -> Result<HostedPlanReply, HostedPlanError> {
    let reply = match call {
        HostedPlanCall::RegisterWorkflow { flow, file, member } => {
            let asked = flowd.register_workflow(project, flow, file.as_bytes());
            let workflow = asked.await.map_err(refusal)?;
            // flowd records the session, which is this program's own. The member is known here alone.
            eprintln!(
                "forgectl-hosted-plan: {member} registered workflow {} as {}",
                workflow.flow.name, workflow.flow.digest
            );
            HostedPlanReply::Workflow { workflow }
        }
        HostedPlanCall::ResolveWorkflow {
            version,
            source_oid,
        } => {
            let asked = flowd.resolve_workflow(project, version, source_oid);
            HostedPlanReply::ResolvedWorkflow {
                resolved: asked.await.map_err(refusal)?,
            }
        }
        HostedPlanCall::ListWorkflows {} => {
            let listed = flowd.list_workflows(project).await.map_err(refusal)?;
            HostedPlanReply::Workflows {
                workflows: listed.workflows,
                more: listed.more,
            }
        }
        HostedPlanCall::ReadReusePredictions {} => HostedPlanReply::ReusePredictions {
            predictions: flowd.reuse_predictions(project).await.map_err(refusal)?,
        },
        _ => return Err(HostedPlanError::Invalid("the call is not for flowd".into())),
    };
    Ok(reply)
}

/// flowd's refusal in this contract's words. What is not a plain refusal leaves the outcome unknown.
fn refusal(error: ClientError) -> HostedPlanError {
    let ClientError::Protocol(why) = error else {
        return HostedPlanError::FlowdFailed(error.to_string());
    };
    match why {
        ProtocolError::PolicyDenied(detail) => HostedPlanError::Forbidden {
            code: "flowd_policy_denied",
            detail,
        },
        ProtocolError::Unauthenticated(_) | ProtocolError::WrongIdentity { .. } => {
            HostedPlanError::Forbidden {
                code: "flowd_session_refused",
                detail: why.to_string(),
            }
        }
        ProtocolError::InvalidRequest(detail) => HostedPlanError::Invalid(detail),
        ProtocolError::UnsupportedProtocol(_) => HostedPlanUnsupported::FlowdLacksCall.into(),
        ProtocolError::ResourceExhausted(detail) => HostedPlanError::Refused {
            code: "flowd_limit_reached",
            detail,
            retryable: true,
        },
        other => HostedPlanError::FlowdFailed(other.to_string()),
    }
}
