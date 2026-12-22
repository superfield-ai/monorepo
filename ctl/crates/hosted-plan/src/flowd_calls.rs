//! The calls flowd answers: a project's workflow versions, and what flowd predicted about reuse.

// Plan: flowd-workflow-registration-by-call and flowd-reuse-receipt (forge plan §4.2, §4.6, §5 ctl)
// Intent: Platform links no ctl crate and speaks no gRPC, so it asks the hosted plan program for flowd's calls.
// Approach: each call opens one connection to flowd's v2 listener, under the one session an operator enrolled for this
//           program. The credential is read again each time, so a rotated one is taken up. flowd decides everything.
//           This side holds no policy and keeps no answer.
// Status: implemented, compile only, untested. Off without `forgectl-hosted-plan --flowd`. flowd refuses too, until
//         its `policy.yaml` has a `workflow_registration` or a `check_reuse` entry for the project.
use std::path::PathBuf;

use forge_core::hosted_plan::{
    HostedPlanCall, HostedPlanError, HostedPlanReply, HostedPlanUnsupported,
};
use forge_flowd_client::{ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient};
use forge_flowd_protocol::{BearerToken, Endpoint, ProtocolError};

/// Where flowd is, and what this program shows it.
pub struct FlowdCalls {
    config: FlowdClientConfig,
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
        let calls = FlowdCalls { config, credential };
        calls.token()?;
        Ok(calls)
    }

    fn token(&self) -> Result<BearerToken, String> {
        let named =
            |why: String| format!("--flowd-credential {}: {why}", self.credential.display());
        let text = std::fs::read_to_string(&self.credential).map_err(|e| named(e.to_string()))?;
        match text.trim() {
            "" => Err(named("the file is empty".into())),
            token => Ok(BearerToken::new(token)),
        }
    }

    /// Ask flowd. The caller is on a thread that may block.
    pub(crate) fn serve(
        &self,
        project: &str,
        call: &HostedPlanCall,
    ) -> Result<HostedPlanReply, HostedPlanError> {
        let unsent = |detail: String| HostedPlanError::Refused {
            code: "flowd_unreachable",
            detail,
            retryable: true,
        };
        let mut config = self.config.clone();
        config.bearer_token = Some(self.token().map_err(unsent)?);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| unsent(format!("tokio runtime: {e}")))?
            .block_on(async {
                let client = GrpcFlowdClient::connect(&config)
                    .await
                    .map_err(|e| unsent(format!("flowd at {}: {e}", config.endpoint.address)))?;
                ask(&client, project, call).await
            })
    }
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
