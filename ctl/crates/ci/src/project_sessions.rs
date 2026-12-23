//! One flowd session per project, made from a parent session that may delegate.
//!
//! flowd binds a child session to one project at `CreateChildSession`, and refuses that child every call that
//! names another project. A program that serves many projects, or one project of many, acts under such a child
//! and never shows flowd its parent's token for a project call. flowd's `hosted_projects` rule
//! (`forge_flowd::hosted_projects`) then lets the child register for and read exactly its own project.

// Plan: forge prototype plan, owner decision 21 (23 December 2026): a project that Platform starts by itself is
//       connected to the deployment's flowd with no operator step, and flowd keeps the projects apart.
// Intent: `forgectl-hosted-plan` and `flowd_platform_executor` hold one enrolled credential for every project. A
//         call made with it could name any project.
// Approach: the enrolled session only delegates. Each project gets a child bound to it, with the few actions the
//           program needs, held in memory. A child that flowd no longer knows is replaced by a new one.
// Status: implemented, compile only, untested. Off unless a program is started with its flag for it.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use forge_flowd_client::{
    ClientError, ControlPlaneBudgets, FlowdClient, FlowdClientConfig, GrpcFlowdClient,
};
use forge_flowd_protocol::{BearerToken, ProtocolError};

/// How long a child session is asked to live. flowd ends it with its parent when that is sooner.
pub const CHILD_SECONDS: u64 = 365 * 24 * 60 * 60;

/// How long one control call of a per-project client may take: making the child, and every call the child makes
/// that is not a step, such as the begin of an attempt.
///
/// The default is five seconds. On the development host's demo, at a load of 47 and with its disk saturated, a
/// child session call and the begin of an attempt each took longer (23 December 2026). The begin was then ended
/// half way, and its repeat answered `execution not found`. flowd's own
/// `control_plane.control_rpc_deadline_secs` must allow as much, or flowd ends the call first.
pub const CONTROL_CALL_SECONDS: u64 = 60;

/// The budgets of a per-project client: the defaults, with [`CONTROL_CALL_SECONDS`] for one control call.
pub fn control_budgets() -> ControlPlaneBudgets {
    ControlPlaneBudgets {
        control_rpc_deadline_secs: CONTROL_CALL_SECONDS,
        ..ControlPlaneBudgets::default()
    }
}

/// Whether flowd's answer says the session shown is unknown, expired or revoked, so a new child may be accepted.
/// flowd answers an unknown credential as unauthenticated, and an expired or revoked session as a denial that says
/// so (`flowd-authority`, `durable/sessions.rs`). A new child does not help when the parent itself is gone: the
/// call that makes the child is then refused, and that refusal is the answer.
pub fn session_lost(error: &ClientError) -> bool {
    match error {
        ClientError::Protocol(ProtocolError::Unauthenticated(_)) => true,
        ClientError::Protocol(ProtocolError::PolicyDenied(why)) => denial_says_session_lost(why),
        _ => false,
    }
}

/// Whether the text of a denial from flowd says that the session shown has expired or was revoked.
pub fn denial_says_session_lost(why: &str) -> bool {
    why.contains("session has been revoked")
        || why.contains("session has expired")
        || why.contains("credential version has")
}

/// Ask flowd for a child of the session in `parent`, bound to `project`, that holds `actions` and may not delegate.
pub async fn child_token(
    parent: &FlowdClientConfig,
    project: &str,
    actions: &[&str],
) -> Result<BearerToken, ClientError> {
    let budgets = control_budgets();
    let client = GrpcFlowdClient::connect_with_budgets(parent, &budgets).await?;
    let actions = actions.iter().map(|a| a.to_string()).collect();
    let made = client.create_child_session(
        actions,
        Some(project.to_string()),
        None,
        false,
        CHILD_SECONDS,
        None,
    );
    let (_, _, token) = made.await?;
    Ok(token)
}

/// One connected client per project, each under a child session of its own.
pub struct ProjectClients {
    /// Where flowd is, with the parent's token. A child's client is this with the child's token, so every other
    /// setting, such as the request timeout, is the same.
    parent: FlowdClientConfig,
    actions: Vec<&'static str>,
    clients: Mutex<HashMap<String, Arc<dyn FlowdClient>>>,
}

impl ProjectClients {
    pub fn new(parent: FlowdClientConfig, actions: &[&'static str]) -> ProjectClients {
        ProjectClients {
            parent,
            actions: actions.to_vec(),
            clients: Mutex::new(HashMap::new()),
        }
    }

    /// The client of `project`. `lost` is a client that flowd just refused as [`session_lost`]: it is replaced,
    /// unless another caller already did so.
    pub async fn client(
        &self,
        project: &str,
        lost: Option<&Arc<dyn FlowdClient>>,
    ) -> Result<Arc<dyn FlowdClient>, ClientError> {
        let held = |clients: &HashMap<String, Arc<dyn FlowdClient>>| {
            clients
                .get(project)
                .filter(|held| !lost.is_some_and(|lost| Arc::ptr_eq(held, lost)))
                .cloned()
        };
        if let Some(client) = held(&self.clients.lock().unwrap()) {
            return Ok(client);
        }
        // The lock is not held over the calls. Two callers may each make a child: the first one stored is kept.
        let mut config = self.parent.clone();
        config.bearer_token = Some(child_token(&self.parent, project, &self.actions).await?);
        let fresh: Arc<dyn FlowdClient> =
            Arc::new(GrpcFlowdClient::connect_with_budgets(&config, &control_budgets()).await?);
        let mut clients = self.clients.lock().unwrap();
        if let Some(client) = held(&clients) {
            return Ok(client);
        }
        clients.insert(project.to_string(), fresh.clone());
        Ok(fresh)
    }
}
