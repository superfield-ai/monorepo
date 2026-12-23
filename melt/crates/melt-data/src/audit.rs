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
//!
//! A write made on a caller's transaction in the app database cannot share a transaction with this separate
//! database. Its entry is staged instead: [`AuditLog::stage`] writes it to the `audit_outbox` table of the app
//! database, in the caller's transaction, so it commits or rolls back with the write. [`AuditLog::drain_outbox`]
//! moves committed entries to `audit_log` exactly once, keyed by the outbox row's key (`docs/design/data.md`).
//!
//! A caller that holds neither the audit pool nor the audit key, such as an operator command run with only the app
//! role's settings, stages through [`AuditStager`]. It writes the same outbox row. It refuses an entry with a
//! justification, because it has no key to seal one.

use melt_core::AuditEntry;
use melt_cred::kms::{Kms, KmsError};
use melt_pg::{Connection, PgError, Pool, Rows, Transaction};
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
    // The key of the `audit_outbox` row an entry was drained from. Null for an entry written directly. Unique, so a
    // drain that is retried after a crash cannot write one staged entry twice.
    "ALTER TABLE audit_log ADD COLUMN IF NOT EXISTS outbox_key UUID",
    "CREATE UNIQUE INDEX IF NOT EXISTS audit_log_outbox_key ON audit_log (outbox_key) WHERE outbox_key IS NOT NULL",
];

/// One statement runner over a plain connection or an open transaction, so one body serves both.
pub(crate) trait Exec {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError>;
}

impl Exec for Connection {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError> {
        self.query(sql, params)
    }
}

impl Exec for Transaction<'_> {
    fn run(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Rows, PgError> {
        self.query(sql, params)
    }
}

/// The most staged entries one drain moves in one transaction.
const DRAIN_BATCH: usize = 500;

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
    /// An [`AuditStager`] was given an entry with a justification. It holds no audit key, so staging it would store
    /// the justification unsealed. Nothing was staged.
    UnsealedJustification,
}

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuditError::Pg(e) => write!(f, "audit store: {e}"),
            AuditError::Kms(e) => write!(f, "audit key: {e}"),
            AuditError::UnsealedJustification => write!(
                f,
                "the entry carries a justification, which would be stored unsealed: this stager holds no audit key, so nothing was staged"
            ),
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

/// The one direct insert. Its parameters are in [`log_params`] order.
const INSERT_LOG: &str = "insert into audit_log (action, actor_id, actor_kind, resource_type, resource_id, result, justification, on_behalf_of, detail) values ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb)";

fn log_params<'a>(
    e: &'a AuditEntry,
    sealed: Option<&'a str>,
    detail: Option<&'a str>,
) -> [Option<&'a str>; 9] {
    [
        Some(&e.action),
        Some(&e.actor_id),
        Some(e.actor_kind.as_str()),
        Some(&e.resource_type),
        Some(&e.resource_id),
        Some(e.result.as_str()),
        sealed,
        e.on_behalf_of.as_deref(),
        detail,
    ]
}

/// The one outbox insert. `sealed` is the justification already sealed with the audit key, or `None`.
fn insert_outbox<X: Exec + ?Sized>(
    x: &mut X,
    e: &AuditEntry,
    sealed: Option<&str>,
    detail: Option<&serde_json::Value>,
) -> Result<(), AuditError> {
    let detail = detail.map(serde_json::Value::to_string);
    x.run(
        "insert into audit_outbox (action, actor_id, actor_kind, resource_type, resource_id, result, justification, on_behalf_of, detail) values ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb)",
        &[Some(&e.action), Some(&e.actor_id), Some(e.actor_kind.as_str()), Some(&e.resource_type), Some(&e.resource_id), Some(e.result.as_str()), sealed, e.on_behalf_of.as_deref(), detail.as_deref()],
    )?;
    Ok(())
}

/// Stages audit entries in `audit_outbox` with no audit pool and no audit key. For a caller that holds only the app
/// role, such as an operator command. The entry reaches `audit_log` when an [`AuditLog`] next drains the outbox.
/// Use [`AuditLog::stage`] when the entry has a justification: this handle refuses one, since it cannot seal it.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditStager;

impl AuditStager {
    pub fn new() -> AuditStager {
        AuditStager
    }

    /// Stage one entry in the caller's transaction on the app database, as [`AuditLog::stage`] does. The entry is
    /// durable if and only if that transaction commits. An entry with a justification is refused with
    /// [`AuditError::UnsealedJustification`], and nothing is staged.
    pub fn stage(
        &self,
        tx: &mut Transaction<'_>,
        e: &AuditEntry,
        detail: Option<&serde_json::Value>,
    ) -> Result<(), AuditError> {
        if e.justification.is_some() {
            return Err(AuditError::UnsealedJustification);
        }
        insert_outbox(tx, e, None, detail)
    }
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
        let justification = self.seal_justification(e)?;
        let detail = detail.map(serde_json::Value::to_string);
        let mut c = self.pool.get(self.wait)?;
        c.query(
            INSERT_LOG,
            &log_params(e, justification.as_deref(), detail.as_deref()),
        )?;
        Ok(())
    }

    /// Write several entries in one round trip, each in its own transaction (DATA-D-010). Returns `Ok` only when every
    /// entry has committed. Every justification is sealed before anything is sent, so a sealing failure stores
    /// nothing. A refused insert does not undo the others.
    pub(crate) fn record_many(&self, entries: &[AuditEntry]) -> Result<(), AuditError> {
        let sealed = entries
            .iter()
            .map(|e| self.seal_justification(e))
            .collect::<Result<Vec<_>, _>>()?;
        let params: Vec<_> = entries
            .iter()
            .zip(&sealed)
            .map(|(e, sealed)| log_params(e, sealed.as_deref(), None))
            .collect();
        let mut c = self.pool.get(self.wait)?;
        for result in c.query_pipelined(INSERT_LOG, &params)? {
            result?;
        }
        Ok(())
    }

    /// Seal the justification, if any, under the row's context.
    fn seal_justification(&self, e: &AuditEntry) -> Result<Option<String>, AuditError> {
        Ok(match &e.justification {
            Some(j) => Some(self.kms.encrypt(
                AUDIT_KEY_ID,
                &justification_context(&e.action, &e.actor_id, &e.resource_type, &e.resource_id),
                j.as_bytes(),
            )?),
            None => None,
        })
    }

    /// Stage one entry in the caller's transaction on the app database. The entry is durable if and only if that
    /// transaction commits. It reaches `audit_log` when [`AuditLog::drain_outbox`] next runs. The justification is
    /// sealed before it is staged, so the app database never holds it in the clear.
    pub fn stage(
        &self,
        tx: &mut Transaction<'_>,
        e: &AuditEntry,
        detail: Option<&serde_json::Value>,
    ) -> Result<(), AuditError> {
        self.stage_on(tx, e, detail)
    }

    pub(crate) fn stage_on<X: Exec + ?Sized>(
        &self,
        x: &mut X,
        e: &AuditEntry,
        detail: Option<&serde_json::Value>,
    ) -> Result<(), AuditError> {
        let justification = self.seal_justification(e)?;
        insert_outbox(x, e, justification.as_deref(), detail)
    }

    /// Move every committed staged entry from `app` (the app database, as the app role) to `audit_log`. Returns how
    /// many entries were moved. Each batch is one transaction on the app database: its rows are locked, written to
    /// the audit database, and deleted. A crash between the two leaves the rows staged, and the retry writes nothing
    /// twice, because `audit_log.outbox_key` is unique. Rows another drain holds are skipped, so drains may overlap.
    pub fn drain_outbox(&self, app: &mut Connection) -> Result<usize, AuditError> {
        let mut moved = 0;
        loop {
            let n = app.transaction(|tx| self.drain_batch(tx))?;
            moved += n;
            if n < DRAIN_BATCH {
                return Ok(moved);
            }
        }
    }

    fn drain_batch(&self, tx: &mut Transaction<'_>) -> Result<usize, AuditError> {
        let limit = DRAIN_BATCH.to_string();
        let staged = tx.query(
            "select key::text, at::text, action, actor_id, actor_kind, resource_type, resource_id, result, justification, on_behalf_of, detail::text
             from audit_outbox order by id limit $1::int for update skip locked",
            &[Some(&limit)],
        )?;
        if staged.rows.is_empty() {
            return Ok(0);
        }
        let mut c = self.pool.get(self.wait)?;
        let mut keys = Vec::with_capacity(staged.rows.len());
        for row in &staged.rows {
            let p: Vec<Option<&str>> = row.iter().map(|v| v.as_deref()).collect();
            c.query(
                "insert into audit_log (outbox_key, at, action, actor_id, actor_kind, resource_type, resource_id, result, justification, on_behalf_of, detail)
                 values ($1::uuid, $2::timestamptz, $3, $4, $5, $6, $7, $8, $9, $10, $11::jsonb)
                 on conflict do nothing",
                &p,
            )?;
            if let Some(k) = &row[0] {
                keys.push(k.clone());
            }
        }
        let keys = format!("{{{}}}", keys.join(","));
        tx.query(
            "delete from audit_outbox where key = any($1::uuid[])",
            &[Some(&keys)],
        )?;
        Ok(staged.rows.len())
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
