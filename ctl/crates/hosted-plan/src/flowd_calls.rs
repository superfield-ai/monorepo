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
use std::sync::Mutex;

use forge_core::attempt_proof::{AttemptSaid, LandingKeys};
use forge_core::hosted_plan::{
    HostedPlanCall, HostedPlanError, HostedPlanReply, HostedPlanUnsupported,
};
use forge_flowd_client::{ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient};
use forge_flowd_protocol::{BearerToken, Endpoint, GateFlowPin, OperationId, ProtocolError};

/// Where flowd is, and what this program shows it.
pub struct FlowdCalls {
    config: FlowdClientConfig,
    /// The file with this program's session token. With `child`, the token of the parent that only delegates.
    credential: PathBuf,
    child: Option<ChildSession>,
    landing: Option<LandingRuns>,
}

// Plan: forge prototype plan, owner decision 21 (23 December 2026): a project that Platform starts by itself is
//       connected to the deployment's flowd with no operator step, and flowd keeps the projects apart.
// Intent: every such program holds the same enrolled credential. A call made with it could name any project.
// Approach: with `--flowd-parent-credential` the enrolled session only delegates. Before its first flowd call the
//           program asks for a child bound to its own project (`forge_ci::project_sessions`), and makes every
//           call under it. A child that flowd no longer knows is replaced once, and the call is made again.
// Status: implemented, compile only, untested. Off without the flag: the session in `--flowd-credential` is used.
struct ChildSession {
    /// The project of this program, `--project`. flowd binds the child to it.
    project: String,
    /// The child's token, in memory alone. `None` until the first flowd call.
    token: Mutex<Option<BearerToken>>,
}

/// The actions the child holds: register and list workflows, read an attempt, and ask which flowd answers.
pub const CHILD_ACTIONS: [&str; 3] = ["operation.read", "server.info", "workflow.register"];

/// The stable name of the refusal when `--landing-workflow-file` names no workflow yet.
pub const NO_LANDING_WORKFLOW: &str = "landing_workflow_not_chosen";

/// Where the landing workflow's version is read.
enum LandingWorkflow {
    /// `--landing-workflow`: the operator's choice for the life of the program.
    Named(String),
    /// `--landing-workflow-file`: read at each use, so the choice can be made and changed while the program runs.
    File(PathBuf),
}

impl LandingWorkflow {
    /// The version to hold an attempt to, now. Owner decision 21 (23 December 2026). Compile only, untested.
    fn now(&self) -> Result<String, HostedPlanError> {
        let file = match self {
            LandingWorkflow::Named(version) => return Ok(version.clone()),
            LandingWorkflow::File(file) => file,
        };
        let refuse = |why: String| {
            let said = format!(
                "the project has chosen no landing workflow: {}: {why}",
                file.display()
            );
            Err(HostedPlanError::refused(NO_LANDING_WORKFLOW, said))
        };
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return refuse("the file is not there".into())
            }
            Err(e) => return refuse(e.to_string()),
        };
        let version = text.strip_suffix('\n').unwrap_or(&text);
        if version.is_empty() {
            return refuse("the file is empty".into());
        }
        if !GateFlowPin::digest_is_sha256(version) {
            return refuse("it does not hold `sha256:` and 64 lowercase hex".into());
        }
        Ok(version.to_string())
    }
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
    workflow: LandingWorkflow,
    keys: LandingKeys,
    /// `--flowd-runs-credential`. `None` reads the attempt under this program's own session.
    credential: Option<PathBuf>,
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
            child: None,
            landing: None,
        })
    }

    /// As [`FlowdCalls::new`], but `parent_credential` holds the token of a session that may delegate, and every
    /// call for `project` is made under a child of it that flowd bound to `project`. The child is asked for at the
    /// first call, so the program starts while flowd is down. Owner decision 21 (23 December 2026). Compile only,
    /// untested.
    pub fn with_parent(
        address: &str,
        installation: &str,
        trust: &str,
        parent_credential: &str,
        tls_domain: Option<String>,
        project: &str,
    ) -> Result<FlowdCalls, String> {
        let mut calls =
            FlowdCalls::new(address, installation, trust, parent_credential, tls_domain)?;
        calls.child = Some(ChildSession {
            project: project.to_string(),
            token: Mutex::new(None),
        });
        Ok(calls)
    }

    /// Admit a candidate on a protected attempt of `workflow`, too. `keys` are the receipt keys, as
    /// `<key_id>:<64 hex>` with commas. `closed_account_key` is the id of the one key whose closed-account install counts
    /// as well. `credential` holds the token of the session that begins those attempts. Without it this program's own is
    /// used.
    pub fn with_landing_runs(
        self,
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
        let workflow = LandingWorkflow::Named(workflow.to_string());
        self.with_landing(
            workflow,
            keys,
            closed_account_key,
            prototype_unprotected_key,
            credential,
        )
    }

    /// As [`FlowdCalls::with_landing_runs`], but the workflow's version is read from `file` at each use. A file that
    /// is missing or empty means that the project has chosen no landing workflow yet: a call that names an attempt is
    /// then refused as [`NO_LANDING_WORKFLOW`]. Owner decision 21 (23 December 2026). Compile only, untested.
    pub fn with_landing_runs_from_file(
        self,
        file: &str,
        keys: &str,
        closed_account_key: Option<&str>,
        prototype_unprotected_key: Option<&str>,
        credential: Option<&str>,
    ) -> Result<FlowdCalls, String> {
        // Before the program moves into the checkout.
        let file = std::path::absolute(file)
            .map_err(|e| format!("--landing-workflow-file {file}: {e}"))?;
        self.with_landing(
            LandingWorkflow::File(file),
            keys,
            closed_account_key,
            prototype_unprotected_key,
            credential,
        )
    }

    fn with_landing(
        mut self,
        workflow: LandingWorkflow,
        keys: &str,
        closed_account_key: Option<&str>,
        prototype_unprotected_key: Option<&str>,
        credential: Option<&str>,
    ) -> Result<FlowdCalls, String> {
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
        // Without one the attempt is read under this program's own session, whose file `new` already read.
        let credential = match credential {
            None => None,
            Some(file) => {
                let file = std::path::absolute(file)
                    .map_err(|e| format!("--flowd-runs-credential {file}: {e}"))?;
                token_in(&file)?;
                Some(file)
            }
        };
        self.landing = Some(LandingRuns {
            workflow,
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
        // Read before flowd is asked: without a chosen workflow there is nothing to hold the attempt to.
        let workflow = landing.workflow.now()?;
        let said = |fresh: bool| {
            let workflow = workflow.as_str();
            async move {
                let own = self.connect_own(fresh).await?;
                let server = own.get_server_info().await.map_err(refusal)?;
                let asked = own.resolve_workflow(project, workflow, source_oid);
                let resolved = asked.await.map_err(refusal)?;
                let state = match &landing.credential {
                    Some(file) => {
                        let runs = self.connect(file).await?;
                        runs.get_execution(execution).await.map_err(refusal)?
                    }
                    None => own.get_execution(execution).await.map_err(refusal)?,
                };
                Ok(AttemptSaid {
                    server,
                    resolved,
                    state,
                })
            }
        };
        on_this_thread(async {
            match said(false).await {
                Err(lost) if self.child_lost(&lost) => said(true).await,
                answer => answer,
            }
        })
    }

    async fn connect(&self, credential: &Path) -> Result<GrpcFlowdClient, HostedPlanError> {
        self.connect_as(token_in(credential).map_err(unsent)?).await
    }

    async fn connect_as(&self, token: BearerToken) -> Result<GrpcFlowdClient, HostedPlanError> {
        let mut config = self.config.clone();
        config.bearer_token = Some(token);
        // Under a child session a control call gets the longer time of `project_sessions::CONTROL_CALL_SECONDS`.
        let connected = match &self.child {
            Some(_) => {
                let budgets = forge_ci::project_sessions::control_budgets();
                GrpcFlowdClient::connect_with_budgets(&config, &budgets).await
            }
            None => GrpcFlowdClient::connect(&config).await,
        };
        connected.map_err(|e| unsent(format!("flowd at {}: {e}", config.endpoint.address)))
    }

    /// A connection under this program's own session: the one in `--flowd-credential`, or the child of the parent
    /// in `--flowd-parent-credential`. `fresh` asks for a new child, after flowd refused the one held. The parent's
    /// token is shown to flowd only to make a child. Owner decision 21 (23 December 2026). Compile only, untested.
    async fn connect_own(&self, fresh: bool) -> Result<GrpcFlowdClient, HostedPlanError> {
        let Some(child) = &self.child else {
            return self.connect(&self.credential).await;
        };
        let held = match fresh {
            true => None,
            false => child.token.lock().unwrap().clone(),
        };
        let token = match held {
            Some(token) => token,
            None => {
                let mut parent = self.config.clone();
                parent.bearer_token = Some(token_in(&self.credential).map_err(unsent)?);
                let made = forge_ci::project_sessions::child_token(
                    &parent,
                    &child.project,
                    &CHILD_ACTIONS,
                );
                let token = made.await.map_err(|e| match e {
                    // flowd answered: the parent may not delegate, or not this much, or not so often.
                    ClientError::Protocol(_) => refusal(e),
                    // Nothing was asked for the caller yet, so a repeat is the whole fix.
                    other => unsent(format!("flowd child session: {other}")),
                })?;
                *child.token.lock().unwrap() = Some(token.clone());
                token
            }
        };
        self.connect_as(token).await
    }

    /// Whether `error` is flowd refusing the child session as unknown, expired or revoked. Never without a child.
    fn child_lost(&self, error: &HostedPlanError) -> bool {
        self.child.is_some()
            && match error {
                HostedPlanError::Forbidden { code, detail } => {
                    *code == "flowd_session_refused"
                        || forge_ci::project_sessions::denial_says_session_lost(detail)
                }
                _ => false,
            }
    }

    /// Ask flowd. The caller is on a thread that may block.
    pub(crate) fn serve(
        &self,
        project: &str,
        call: &HostedPlanCall,
    ) -> Result<HostedPlanReply, HostedPlanError> {
        on_this_thread(async {
            let client = self.connect_own(false).await?;
            match ask(&client, project, call).await {
                // A refused session did nothing, so the call is made once more under a new child.
                Err(lost) if self.child_lost(&lost) => {
                    let client = self.connect_own(true).await?;
                    ask(&client, project, call).await
                }
                answer => answer,
            }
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
        // What the step runtime never gives a step keeps its stable name on the way to the agent
        // (`forge_sandbox::fastenv_exec::refused`): a secret, a Docker API, a network.
        ProtocolError::InvalidRequest(detail) => {
            match forge_sandbox::fastenv_exec::refused::name_of(&detail) {
                Some(code) => HostedPlanError::Refused {
                    code,
                    detail: detail[code.len() + 1..].trim_start().to_string(),
                    retryable: false,
                },
                None => HostedPlanError::Invalid(detail),
            }
        }
        ProtocolError::UnsupportedProtocol(_) => HostedPlanUnsupported::FlowdLacksCall.into(),
        ProtocolError::ResourceExhausted(detail) => HostedPlanError::Refused {
            code: "flowd_limit_reached",
            detail,
            retryable: true,
        },
        other => HostedPlanError::FlowdFailed(other.to_string()),
    }
}
