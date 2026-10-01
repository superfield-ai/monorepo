//! Who is acting, and what a capability requires. Blueprint: UX-A-001, IMPL-UX-RS-002.

/// The kinds of actor melt serves. Match exhaustively so a new kind is a compile error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActorType {
    EndUser,
    Admin,
    Agent,
}

/// One thing the service can do, and who may do it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability {
    pub id: String,
    pub allowed_actors: Vec<ActorType>,
    pub required_scopes: Vec<String>,
}

impl Capability {
    /// True if `actor` is allowed and `scopes` covers every required scope.
    pub fn permits(&self, actor: ActorType, scopes: &[String]) -> bool {
        self.allowed_actors.contains(&actor)
            && self.required_scopes.iter().all(|r| scopes.contains(r))
    }
}

/// Who is acting on a record, for the audit log. Blueprint: IMPL-DATA-RS-025.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorKind {
    User,
    Agent,
    /// A queue worker acting under a delegated token.
    Worker,
    System,
}

impl ActorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ActorKind::User => "user",
            ActorKind::Agent => "agent",
            ActorKind::Worker => "worker",
            ActorKind::System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditResult {
    Allowed,
    Denied,
}

impl AuditResult {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditResult::Allowed => "allowed",
            AuditResult::Denied => "denied",
        }
    }
}

/// One audit record. `justification` may be sensitive, so the audit store encrypts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub action: String,
    pub actor_id: String,
    pub actor_kind: ActorKind,
    pub resource_type: String,
    pub resource_id: String,
    pub result: AuditResult,
    pub justification: Option<String>,
    /// Dual attribution (AUTH-D-004): when a worker acts for a person, `actor_*` is the worker and this is the person.
    pub on_behalf_of: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap() -> Capability {
        Capability {
            id: "report.read".into(),
            allowed_actors: vec![ActorType::Admin, ActorType::Agent],
            required_scopes: vec!["report:read".into()],
        }
    }

    #[test]
    fn permits_needs_actor_and_scope() {
        let scopes = vec!["report:read".to_string()];
        assert!(cap().permits(ActorType::Agent, &scopes));
        assert!(!cap().permits(ActorType::EndUser, &scopes));
        assert!(!cap().permits(ActorType::Agent, &[]));
    }
}
