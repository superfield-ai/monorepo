//! The framework's own tables: the property graph, large content in chunks, the schema version, the data-move
//! journal, the runbook records and events, and the audit outbox.
//!
//! These are the first part of every application's master seed (`seed`). Every statement is
//! `CREATE ... IF NOT EXISTS`. There is no `ALTER` and no backfill here (DATA-X-010). A change to one
//! of these tables is a change to the seed program in `seed.rs`, with a bump of the seed version.
//!
//! The app database holds a fixed property graph. New entity types are rows in `entity_types`,
//! not new tables (DATA-P-003). Ledgers, checkpoints, and nonces may be relational tables of their own.

use melt_pg::{Connection, PgError};

/// Statements for the app database, in dependency order.
pub const APP_DDL: &[&str] = &[
    // The registry: one row per entity type. `schema` is JSON Schema. `sensitive` lists property
    // names that are field-encrypted with `kms_key_id`.
    "CREATE TABLE IF NOT EXISTS entity_types (
        type        TEXT PRIMARY KEY,
        schema      JSONB NOT NULL,
        sensitive   TEXT[] NOT NULL DEFAULT '{}',
        kms_key_id  TEXT,
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        CONSTRAINT sensitive_needs_key CHECK (cardinality(sensitive) = 0 OR kms_key_id IS NOT NULL)
    )",
    "CREATE TABLE IF NOT EXISTS entities (
        id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
        type        TEXT NOT NULL REFERENCES entity_types (type),
        properties  JSONB NOT NULL DEFAULT '{}',
        tenant_id   UUID,
        version     INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS entities_type_tenant ON entities (type, tenant_id)",
    "CREATE TABLE IF NOT EXISTS relations (
        id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
        source_id   UUID NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
        target_id   UUID NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
        type        TEXT NOT NULL,
        properties  JSONB NOT NULL DEFAULT '{}',
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS relations_source_type ON relations (source_id, type)",
    "CREATE INDEX IF NOT EXISTS relations_target_type ON relations (target_id, type)",
    // Large content of an entity, in encrypted chunks (`registry::content`, docs/design/data.md). One manifest row per
    // content and one row per chunk, written in one transaction with the entity. `envelope` is the chunk sealed with
    // the type's KMS key. The manifest is not trusted: every chunk authenticates the size and the count itself.
    "CREATE TABLE IF NOT EXISTS entity_content (
        content_id  UUID PRIMARY KEY,
        entity_id   UUID NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
        name        TEXT NOT NULL,
        size        BIGINT NOT NULL CHECK (size >= 0),
        chunks      INTEGER NOT NULL CHECK (chunks >= 1),
        created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        UNIQUE (entity_id, name)
    )",
    "CREATE TABLE IF NOT EXISTS entity_content_chunks (
        content_id  UUID NOT NULL REFERENCES entity_content (content_id) ON DELETE CASCADE,
        idx         INTEGER NOT NULL CHECK (idx >= 0),
        envelope    TEXT NOT NULL,
        PRIMARY KEY (content_id, idx)
    )",
    // The schema version this database was seeded at. One row, written by the seed in the same
    // transaction as the schema (`seed::apply`).
    "CREATE TABLE IF NOT EXISTS schema_meta (
        id          BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
        version     INTEGER NOT NULL
    )",
    // The roles the schema file has granted to (`converge`). A grant is removed only from one of these, so a grant
    // made outside the file to any other role stays.
    "CREATE TABLE IF NOT EXISTS schema_grantees (
        role        TEXT PRIMARY KEY
    )",
    // The journal of background data moves (`moves`). One row per move, advanced in the same
    // transaction as each batch, so a crash leaves the journal and the data in agreement.
    "CREATE TABLE IF NOT EXISTS data_moves (
        id              TEXT PRIMARY KEY,
        schema_version  INTEGER NOT NULL,
        state           TEXT NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('pending', 'running', 'done', 'failed')),
        cursor          TEXT,
        rows_done       BIGINT NOT NULL DEFAULT 0 CHECK (rows_done >= 0),
        batches         INTEGER NOT NULL DEFAULT 0 CHECK (batches >= 0),
        error           TEXT,
        started_at      TIMESTAMPTZ,
        updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    // Runbook receipts and attestations (`melt-runbook::pg`, docs/design/runbooks.md). Every melt app upgrades
    // through a runbook, so these are framework tables. `sealed` is the record sealed with the KMS, bound to its
    // kind, runbook, digest, and step. It is the only column the engine trusts. The others copy it for queries.
    "CREATE TABLE IF NOT EXISTS runbook_records (
        kind        TEXT NOT NULL CHECK (kind IN ('completion', 'attestation')),
        runbook     TEXT NOT NULL,
        digest      TEXT NOT NULL,
        step        TEXT NOT NULL,
        sealed      TEXT NOT NULL,
        created_at  BIGINT NOT NULL,
        expires_at  BIGINT,
        node        TEXT NOT NULL,
        who         TEXT,
        written_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        PRIMARY KEY (kind, runbook, digest, step)
    )",
    // The runbook audit record: one row per event, exactly as the engine wrote it. The same events also go to
    // `episodes.logs`, where they are scrubbed telemetry and age out with retention. This table keeps them.
    "CREATE TABLE IF NOT EXISTS runbook_events (
        id          BIGSERIAL PRIMARY KEY,
        ts          BIGINT NOT NULL,
        event       TEXT NOT NULL,
        runbook     TEXT NOT NULL,
        digest      TEXT NOT NULL,
        step        TEXT NOT NULL,
        outcome     TEXT,
        body        JSONB NOT NULL,
        written_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS runbook_events_run ON runbook_events (runbook, digest, id)",
    // Audit entries staged in a caller's transaction (`audit::AuditLog::stage`, docs/design/data.md). A row exists
    // only if the write it records committed. `AuditLog::drain_outbox` moves it to the audit database and deletes it.
    // `key` makes that move exactly once. The columns mirror `audit_log`, and `justification` is already sealed.
    "CREATE TABLE IF NOT EXISTS audit_outbox (
        id             BIGSERIAL PRIMARY KEY,
        key            UUID NOT NULL UNIQUE DEFAULT gen_random_uuid(),
        at             TIMESTAMPTZ NOT NULL DEFAULT now(),
        action         TEXT NOT NULL,
        actor_id       TEXT NOT NULL,
        actor_kind     TEXT NOT NULL CHECK (actor_kind IN ('user', 'agent', 'worker', 'system')),
        on_behalf_of   TEXT,
        resource_type  TEXT NOT NULL,
        resource_id    TEXT NOT NULL,
        result         TEXT NOT NULL CHECK (result IN ('allowed', 'denied')),
        justification  TEXT,
        detail         JSONB
    )",
];

/// Apply the framework tables to the app database, without a version record.
/// Applications use `seed::apply`, which adds their own tables and records the version. `admin` must be connected to that database as the admin role.
pub fn apply_app(admin: &mut Connection) -> Result<(), PgError> {
    for sql in APP_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_two_is_idempotent_and_never_alters() {
        for sql in APP_DDL {
            let upper = sql.to_uppercase();
            assert!(upper.contains("IF NOT EXISTS"), "not idempotent: {sql}");
            assert!(
                !upper.contains("ALTER "),
                "ALTER belongs in layer three: {sql}"
            );
            assert!(
                !upper.contains("DROP "),
                "DROP belongs in layer three: {sql}"
            );
            assert!(
                !upper.contains("UPDATE ") && !upper.contains("INSERT "),
                "backfill belongs in layer three: {sql}"
            );
        }
    }
}
