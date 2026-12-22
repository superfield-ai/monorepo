//! Who a forge caller is, and what kind of caller may change anything (plan decisions 6 and 10).

use uuid::Uuid;

use super::{Component, Unsupported};

// Plan: docs/prototypes/forge-prototype-plan.md decisions 6 and 10; §4.4 "Roles"; §4.8 "Gap"; §5 Platform's
//       own work (a read-only project member role for a browser)
// Intent: a team member is an enrolled agent or a human in a paired browser. An agent commands. A browser
//         reads, with no exception.
// Approach: every forge command takes a `Member` and passes it through `require_agent` first, so the rule is
//           one function and not a habit. The browser's project reader role would join `pairing.rs` beside
//           `billing`, and the browser catalog would then hold project rows.
// Status: proposed scaffold; not yet implemented. A `Member` is an unverified description: the real
//         principal comes from `edge.rs` and `pairing.rs`, which this library does not link.
//         `require_project_reader` always refuses, because the role does not exist (PRD P15).
/// A browser's role. `Billing` exists today. `ProjectReader` is the new read-only role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserRole {
    Billing,
    ProjectReader,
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

/// The agent behind a command. A browser is refused, whatever its role (owner decision 6).
pub fn require_agent(member: &Member) -> Result<Uuid, Unsupported> {
    match member {
        Member::Agent { agent_id, .. } => Ok(*agent_id),
        Member::Browser { .. } => Err(Unsupported::new(
            "forge_browser_is_read_only",
            Component::Platform,
            "decision 6: humans read, agents act",
        )),
    }
}

/// Whether `member` may read project rows. An agent may. A browser is refused: no project role exists yet.
pub fn require_project_reader(member: &Member) -> Result<(), Unsupported> {
    match member {
        Member::Agent { .. } => Ok(()),
        Member::Browser { .. } => Err(Unsupported::new(
            "forge_browser_project_role_unbuilt",
            Component::Platform,
            "§5 Platform: a read-only project member role for a browser",
        )),
    }
}

// Plan: docs/prototypes/forge-prototype-plan.md §4.3 "Gap: a run with no agent behind it"; §5 Platform's own
//       work (a system actor and a billing rule for queue runs); working default 3
// Intent: the queue files a run for a candidate, and no agent session stands behind that request.
// Approach: a named system actor, as `system:deploy-executor` is for worker acts, plus a billing rule that
//           says which tenant's ledger a queue run meters on and under whose name.
// Status: proposed scaffold; not yet implemented. `require_queue_run_billing` always refuses: every usage
//         row names an agent today (`platform/docs/billing.md`), and no rule covers a run without one.
/// An actor that is not a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemActor {
    MergeQueue,
}

impl SystemActor {
    pub fn as_str(self) -> &'static str {
        match self {
            SystemActor::MergeQueue => "system:merge-queue",
        }
    }
}

/// Whether a run filed by `actor` can be metered. Always refused.
pub fn require_queue_run_billing(actor: SystemActor) -> Result<(), Unsupported> {
    Err(Unsupported::new(
        "forge_queue_run_billing_unbuilt",
        Component::Platform,
        "§5 Platform: a system actor and a billing rule for queue runs",
    )
    .because(format!("{} has no usage identity", actor.as_str())))
}
