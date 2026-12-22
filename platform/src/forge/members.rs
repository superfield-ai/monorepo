//! Who a forge caller is, and what kind of caller may change anything (forge plan decisions 6 and 10).

use uuid::Uuid;

use super::{Component, ForgeError, ProjectRef, Unsupported};

// Plan: platform-forge-project-reader-role (forge plan §4.4 "Roles", §4.8 "Gap"; decisions 6 and 10)
// Intent: a team member is an enrolled agent or a human in a paired browser. An agent commands. A browser reads,
//         with no exception.
// Approach: every forge command takes a `Command`, and only `Command::new` makes one, so the rule is one function
//           and not a habit. A browser reads a project with a `ReaderGrant`, whose one maker is the forge
//           configuration (`config::ForgeConfig::browser_role`). `billing` never implies it.
// Status: implemented, compile only, untested. `src/forge_worker.rs` makes a `Member` from the principal the edge
//         authenticated, after it checks in the database that a browser is still paired. The grants are a list in the
//         configuration file. No table holds them, and no API adds or removes one.
/// Proof that the operator granted one browser the reader role on one project. Only the forge configuration makes
/// one, and no other crate can.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderGrant {
    project: Uuid,
}

impl ReaderGrant {
    pub(super) fn new(project: Uuid) -> ReaderGrant {
        ReaderGrant { project }
    }
}

/// A browser's role. Neither one can command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserRole {
    Billing,
    ProjectReader(ReaderGrant),
}

/// A team member, as a forge seam is told about them. Never authority by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Member {
    Agent { agent_id: Uuid, tenant: Uuid },
    Browser { tenant: Uuid, role: BrowserRole },
}

impl Member {
    pub fn tenant(&self) -> Uuid {
        match self {
            Member::Agent { tenant, .. } | Member::Browser { tenant, .. } => *tenant,
        }
    }
}

/// One command from one agent. Its key is the request's `Idempotency-Key`, so a repeat is the same command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    agent_id: Uuid,
    tenant: Uuid,
    key: String,
}

impl Command {
    /// The one way to make a command. A browser is refused, whatever its role (owner decision 6).
    pub fn new(member: &Member, key: &str) -> Result<Command, ForgeError> {
        let Member::Agent { agent_id, tenant } = *member else {
            return Err(Unsupported::new(
                "forge_browser_is_read_only",
                Component::Platform,
                "decision 6: humans read, agents act",
            )
            .into());
        };
        let well_formed = (1..=128).contains(&key.len())
            && key.as_bytes()[0].is_ascii_alphanumeric()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !well_formed {
            return Err(ForgeError::failed(
                "forge_invalid_idempotency_key",
                format!("{key:?}"),
            ));
        }
        Ok(Command {
            agent_id,
            tenant,
            key: key.to_string(),
        })
    }

    pub fn agent_id(&self) -> Uuid {
        self.agent_id
    }

    pub fn tenant(&self) -> Uuid {
        self.tenant
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

/// Whether `member` may read the rows of `project`. An agent may read its own tenant's. A browser needs a grant for
/// exactly this project.
pub fn require_project_reader(member: &Member, project: &ProjectRef) -> Result<(), ForgeError> {
    let granted = match member {
        Member::Agent { .. } => true,
        Member::Browser { role, .. } => match role {
            BrowserRole::Billing => false,
            BrowserRole::ProjectReader(grant) => grant.project == project.project,
        },
    };
    if granted && member.tenant() == project.tenant {
        Ok(())
    } else {
        Err(ForgeError::failed(
            "forge_not_a_project_reader",
            "this caller may not read the project",
        ))
    }
}

// Plan: platform-forge-queue-actor-and-billing (forge plan §4.3 "Choice, from canon"; working default 3)
// Intent: the queue files a run for a candidate, and no agent session stands behind that request.
// Approach: the queue files as the system actor `system:forge-queue`. In a serial queue each candidate belongs to
//           one ticket, so the usage row names the agent that entered that ticket. The tenant pays, since a tenant
//           has one balance. Every usage row then still names an agent (`platform/docs/billing.md`).
// Status: implemented, compile only, untested. The filed request stores the entering agent as its agent, so the
//         ledger's own path bills the tenant and names that agent (`src/requests.rs`, `record_completion_usage`).
//         `src/billing.rs`, `audit_queue_filing`, records the system actor. `src/forge_queue.rs` files the runs, and only
//         for a project whose configuration has `runs_queue`.
/// The system actor a queue run is filed by. It is not a member and holds no session.
pub const FORGE_QUEUE_ACTOR: &str = "system:forge-queue";

/// Who a queue run names: the actor that files it, the agent its usage row names, and the tenant that pays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueFiling {
    pub tenant: Uuid,
    /// The agent that entered the ticket under test.
    pub entered_by: Uuid,
}

impl QueueFiling {
    pub fn filed_by(&self) -> &'static str {
        FORGE_QUEUE_ACTOR
    }
}

/// Whether a queue run names a tenant to bill and an agent for the usage row. The database check, that the agent is a
/// live agent of that tenant, is `src/billing.rs`, `audit_queue_filing`.
pub fn require_queue_run_billing(filing: &QueueFiling) -> Result<(), ForgeError> {
    if filing.tenant.is_nil() || filing.entered_by.is_nil() {
        return Err(ForgeError::failed(
            "forge_queue_run_names_nobody",
            format!(
                "{} files a run for a tenant and an agent",
                filing.filed_by()
            ),
        ));
    }
    Ok(())
}

/// How every idempotency key of a queue run starts. A member's own request may not use it.
pub const QUEUE_KEY_PREFIX: &str = "system:forge-queue:";

/// The idempotency key of the queue's run of one workflow on one candidate, so a retry files no second run and bills
/// no second unit. `workflow_digest` is `sha256:` and 64 hex digits.
pub fn queue_run_key(candidate_oid: &str, workflow_digest: &str) -> Result<String, ForgeError> {
    let hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let digest = workflow_digest.strip_prefix("sha256:").unwrap_or("");
    if !matches!(candidate_oid.len(), 40 | 64) || !hex(candidate_oid) {
        return Err(ForgeError::failed("forge_invalid_candidate", candidate_oid));
    }
    if digest.len() != 64 || !hex(digest) {
        return Err(ForgeError::failed(
            "forge_invalid_workflow_digest",
            workflow_digest,
        ));
    }
    // A request's key holds at most 128 characters. 40 hex digits of the digest still name one workflow.
    Ok(format!(
        "{QUEUE_KEY_PREFIX}{candidate_oid}:{}",
        &digest[..40]
    ))
}
