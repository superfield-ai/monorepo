//! The audit log: written before the access it records (DATA-P-008, DATA-D-010, IMPL-DATA-RS-021..025).
//!
//! Callers write the entry first and proceed only if the write succeeds. If the audit store is down,
//! the access is denied. Entries go through the `audit_w` role, which can insert and nothing else, into
//! a separate database. The justification is encrypted with its own key id, so a reader of the audit
//! table learns who touched what and when, but not the free-text reason without the audit key.
//!
//! An entry may also carry `detail`: structured facts about the access that are not secret, such as the
//! refs a Git push changed. It is stored as JSON, in the clear, so an auditor can query it. Secret text
//! belongs in the justification, which is sealed.

use melt_core::AuditEntry;
use melt_cred::kms::{Kms, KmsError};
use melt_pg::{PgError, Pool};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// The KMS key id for audit justifications. Separate from every entity type key (IMPL-DATA-RS-023).
pub const AUDIT_KEY_ID: &str = "melt-audit";

/// Layer two for the audit database. Run as the admin. `audit_w` gets INSERT only, by default privileges.
pub const AUDIT_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS audit_log (
        id             BIGSERIAL PRIMARY KEY,
        at             TIMESTAMPTZ NOT NULL DEFAULT now(),
        action         TEXT NOT NULL,
        actor_id       TEXT NOT NULL,
        actor_kind     TEXT NOT NULL CHECK (actor_kind IN ('user', 'agent', 'worker', 'system')),
        on_behalf_of   TEXT,
        resource_type  TEXT NOT NULL,
        resource_id    TEXT NOT NULL,
        result         TEXT NOT NULL CHECK (result IN ('allowed', 'denied')),
        justification  TEXT
    )",
    // Structured facts that are not secret. Null when the caller has none.
    "ALTER TABLE audit_log ADD COLUMN IF NOT EXISTS detail JSONB",
];

pub fn apply_audit(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in AUDIT_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

#[derive(Debug)]
pub enum AuditError {
    Pg(PgError),
    Kms(KmsError),
}

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuditError::Pg(e) => write!(f, "audit store: {e}"),
            AuditError::Kms(e) => write!(f, "audit key: {e}"),
        }
    }
}

impl std::error::Error for AuditError {}

impl From<PgError> for AuditError {
    fn from(e: PgError) -> Self {
        AuditError::Pg(e)
    }
}

impl From<KmsError> for AuditError {
    fn from(e: KmsError) -> Self {
        AuditError::Kms(e)
    }
}

/// The authenticated context for a sealed justification. Each part carries its length, so two different rows cannot
/// produce the same context by moving a separator.
fn justification_context(
    action: &str,
    actor_id: &str,
    resource_type: &str,
    resource_id: &str,
) -> String {
    let part = |s: &str| format!("{}:{s}", s.len());
    format!(
        "audit/justification|{}|{}|{}|{}",
        part(action),
        part(actor_id),
        part(resource_type),
        part(resource_id)
    )
}

pub struct AuditLog {
    pool: Pool,
    kms: Arc<Kms>,
    wait: Duration,
}

impl AuditLog {
    /// `pool` connects as `audit_w` to the audit database.
    pub fn new(pool: Pool, kms: Arc<Kms>) -> AuditLog {
        AuditLog {
            pool,
            kms,
            wait: Duration::from_secs(5),
        }
    }

    /// Write one entry, synchronously. No batching, so the entry exists before the caller proceeds.
    pub fn record(&self, e: &AuditEntry) -> Result<(), AuditError> {
        self.record_with_detail(e, None)
    }

    /// Write one entry with structured detail, as [`AuditLog::record`] does. The detail is stored in the
    /// clear, so it must hold nothing secret.
    pub fn record_with_detail(
        &self,
        e: &AuditEntry,
        detail: Option<&serde_json::Value>,
    ) -> Result<(), AuditError> {
        let justification = match &e.justification {
            Some(j) => Some(self.kms.encrypt(
                AUDIT_KEY_ID,
                &justification_context(&e.action, &e.actor_id, &e.resource_type, &e.resource_id),
                j.as_bytes(),
            )?),
            None => None,
        };
        let detail = detail.map(serde_json::Value::to_string);
        let mut c = self.pool.get(self.wait)?;
        c.query(
            "insert into audit_log (action, actor_id, actor_kind, resource_type, resource_id, result, justification, on_behalf_of, detail) values ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb)",
            &[Some(&e.action), Some(&e.actor_id), Some(e.actor_kind.as_str()), Some(&e.resource_type), Some(&e.resource_id), Some(e.result.as_str()), justification.as_deref(), e.on_behalf_of.as_deref(), detail.as_deref()],
        )?;
        Ok(())
    }

    /// Open a stored justification. For the operators who hold the audit key. The row's `action`, `actor_id`,
    /// `resource_type`, and `resource_id` are part of what was sealed, so a justification copied onto another row
    /// does not open.
    pub fn open_justification(
        &self,
        envelope: &str,
        action: &str,
        actor_id: &str,
        resource_type: &str,
        resource_id: &str,
    ) -> Result<String, KmsError> {
        let plain = self.kms.decrypt(
            AUDIT_KEY_ID,
            &justification_context(action, actor_id, resource_type, resource_id),
            envelope,
        )?;
        String::from_utf8(plain.to_vec()).map_err(|_| KmsError::DecryptFailed)
    }
}
