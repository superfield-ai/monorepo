//! Layer two of the three schema layers: idempotent DDL and seeds (DATA-D-013, IMPL-DATA-RS-002).
//!
//! Every statement is `CREATE ... IF NOT EXISTS`. There is no `ALTER` and no backfill here (DATA-X-010).
//! Changes to an existing table belong in layer three, the versioned migrator.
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
    // Layer three records what it has applied here. The migrator inserts a row only after postCheck passes.
    "CREATE TABLE IF NOT EXISTS schema_migrations (
        id          TEXT PRIMARY KEY,
        applied_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
];

/// Apply layer two to the app database. `admin` must be connected to that database as the admin role.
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
