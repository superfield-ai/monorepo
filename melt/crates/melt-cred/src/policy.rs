//! Credential policy and scoping under CCSD policy rules (ccsd ADR 0004, ADR 0008).
//!
//! A credential issued under CCSD policy is bound to:
//! 1. A principal: who holds the credential (e.g. `app:<app_id>`).
//! 2. A resource scope: what resource the credential may access (e.g. `<host>:<port>/<db>`).
//! 3. Permitted actions: what actions are authorized (e.g. `connect`, `select`, `insert`, `update`, `delete`).
//! 4. A secret tier and delivery mode: Tier 1 brokered/managed credential.
//!
//! Access checks enforce least-privilege scoping: a credential cannot be used for resources outside its scope.

use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretTier {
    /// Development/sandbox tier.
    Tier0,
    /// Production bounded/brokered tier under ADR 0004/0008.
    Tier1,
    /// Multi-party quorum tier.
    Tier2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    /// Injected via managed broker.
    Brokered,
    /// Mounted as a protected file (e.g. /run/secrets).
    File,
    /// Directly issued to the application runtime.
    Direct,
}

/// A policy specification under CCSD policy rules (ADR 0004, ADR 0008).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcsdPolicy {
    /// Identity of the principal, e.g. "app:my-app".
    pub principal: String,
    /// Logical resource descriptor, e.g. "127.0.0.1:<port>/app_my_app". A label, not a connection string.
    pub resource: String,
    /// Name of the scoped database or sub-resource.
    pub allowed_database: String,
    /// Authorized actions, e.g. ["connect", "select", "insert", "update", "delete"].
    pub allowed_actions: Vec<String>,
    /// Secret tier.
    pub tier: SecretTier,
    /// How the credential is delivered.
    pub delivery_mode: DeliveryMode,
    /// Maximum lifetime or lease duration, if bounded.
    pub max_lifetime: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyViolation {
    ScopeMismatch {
        expected_resource: String,
        attempted_resource: String,
    },
    DatabaseMismatch {
        expected_database: String,
        attempted_database: String,
    },
    ActionNotPermitted {
        action: String,
    },
}

impl fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PolicyViolation::ScopeMismatch {
                expected_resource,
                attempted_resource,
            } => {
                write!(
                    f,
                    "access denied by CCSD policy: expected resource {expected_resource}, got {attempted_resource}"
                )
            }
            PolicyViolation::DatabaseMismatch {
                expected_database,
                attempted_database,
            } => {
                write!(
                    f,
                    "access denied by CCSD policy: credential is scoped to database {expected_database}, cannot reach {attempted_database}"
                )
            }
            PolicyViolation::ActionNotPermitted { action } => {
                write!(f, "action '{action}' not permitted under CCSD policy")
            }
        }
    }
}

impl std::error::Error for PolicyViolation {}

impl CcsdPolicy {
    /// Construct a CCSD policy scoping access exclusively to the given app database.
    pub fn for_app_database(app_id: &str, host: &str, port: u16, database: &str) -> Self {
        Self {
            principal: format!("app:{app_id}"),
            resource: format!("{host}:{port}/{database}"),
            allowed_database: database.to_string(),
            allowed_actions: vec![
                "connect".into(),
                "select".into(),
                "insert".into(),
                "update".into(),
                "delete".into(),
            ],
            tier: SecretTier::Tier1,
            delivery_mode: DeliveryMode::Direct,
            max_lifetime: None,
        }
    }

    /// Check whether a database name and action are permitted by this policy.
    pub fn check(&self, target_db: &str, action: &str) -> Result<(), PolicyViolation> {
        if self.allowed_database != target_db {
            return Err(PolicyViolation::DatabaseMismatch {
                expected_database: self.allowed_database.clone(),
                attempted_database: target_db.to_string(),
            });
        }
        if !self
            .allowed_actions
            .iter()
            .any(|a| a.eq_ignore_ascii_case(action))
        {
            return Err(PolicyViolation::ActionNotPermitted {
                action: action.to_string(),
            });
        }
        Ok(())
    }
}

/// A random password suitable for database credentials, generated using OS randomness via `getrandom`.
pub fn random_password() -> Result<String, String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| e.to_string())?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A port label only. These tests never connect, so any port serves.
    const TEST_PORT: u16 = 49152;

    #[test]
    fn policy_permits_matching_database_and_allowed_actions() {
        let policy = CcsdPolicy::for_app_database("my-app", "127.0.0.1", TEST_PORT, "app_my_app");
        assert!(policy.check("app_my_app", "connect").is_ok());
        assert!(policy.check("app_my_app", "select").is_ok());
        assert!(policy.check("app_my_app", "insert").is_ok());
        assert!(policy.check("app_my_app", "update").is_ok());
        assert!(policy.check("app_my_app", "delete").is_ok());
    }

    #[test]
    fn policy_refuses_different_database() {
        let policy = CcsdPolicy::for_app_database("app-a", "127.0.0.1", TEST_PORT, "app_a");
        let err = policy.check("app_b", "connect").unwrap_err();
        assert!(matches!(
            err,
            PolicyViolation::DatabaseMismatch {
                expected_database,
                attempted_database,
            } if expected_database == "app_a" && attempted_database == "app_b"
        ));
    }

    #[test]
    fn policy_refuses_unauthorized_action() {
        let policy = CcsdPolicy::for_app_database("app-a", "127.0.0.1", TEST_PORT, "app_a");
        let err = policy.check("app_a", "drop_table").unwrap_err();
        assert!(
            matches!(err, PolicyViolation::ActionNotPermitted { action } if action == "drop_table")
        );
    }

    #[test]
    fn random_password_produces_32_hex_chars() {
        let pw1 = random_password().unwrap();
        let pw2 = random_password().unwrap();
        assert_eq!(pw1.len(), 32);
        assert_eq!(pw2.len(), 32);
        assert_ne!(pw1, pw2);
    }
}
