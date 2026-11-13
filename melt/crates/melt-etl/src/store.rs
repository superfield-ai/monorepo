//! The tables behind a journaled ingest (blueprint ETL-D-001 to ETL-D-004, ETL-P-005, ETL-C-010).
//!
//! - `etl_journal`: the one committed cursor per stream, and the epoch it belongs to.
//! - `etl_journal_history`: every commit, kept.
//! - `etl_epochs`: each epoch a stream has had, closed but never deleted when the source is reset.
//! - `etl_runs`: the run ledger.
//! - `etl_manifest`: the item ids of every batch, for reconciliation.
//! - `etl_raw`: the landing table. Append only, unique on `(source_key, epoch, item_id)`, payload encrypted.
//! - `etl_quarantine`: items that could not be read, kept for an operator.
//! - `etl_token_journal`: for a token source, every committed provider token beside its commit sequence, sealed by
//!   the KMS, with a short digest. The sequence is `etl_journal.committed_pos`. Only the sequence is ever compared.
//! - `etl_token_streams`: a token source's resync generation, part of its epoch (ETL-P-004).
//!
//! The token tables are new tables, so an existing `etl_journal` row needs no data move (database migration policy).

use melt_pg::{Connection, PgError};

pub const ETL_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS etl_journal (
        source_key     TEXT PRIMARY KEY,
        epoch          TEXT NOT NULL,
        committed_pos  BIGINT NOT NULL CHECK (committed_pos >= 0),
        committed_tie  BIGINT NOT NULL CHECK (committed_tie >= 0),
        updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE TABLE IF NOT EXISTS etl_journal_history (
        id             BIGSERIAL PRIMARY KEY,
        source_key     TEXT NOT NULL,
        epoch          TEXT NOT NULL,
        committed_pos  BIGINT NOT NULL,
        committed_tie  BIGINT NOT NULL,
        run_id         UUID,
        at             TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS etl_journal_history_key ON etl_journal_history (source_key, id)",
    "CREATE TABLE IF NOT EXISTS etl_epochs (
        source_key  TEXT NOT NULL,
        epoch       TEXT NOT NULL,
        opened_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
        closed_at   TIMESTAMPTZ,
        PRIMARY KEY (source_key, epoch)
    )",
    "CREATE TABLE IF NOT EXISTS etl_runs (
        run_id       UUID PRIMARY KEY,
        source_key   TEXT NOT NULL,
        epoch        TEXT NOT NULL,
        start_pos    BIGINT NOT NULL,
        start_tie    BIGINT NOT NULL,
        end_pos      BIGINT,
        end_tie      BIGINT,
        expected     BIGINT NOT NULL DEFAULT 0,
        persisted    BIGINT NOT NULL DEFAULT 0,
        duplicates   BIGINT NOT NULL DEFAULT 0,
        quarantined  BIGINT NOT NULL DEFAULT 0,
        status       TEXT NOT NULL CHECK (status IN ('running', 'completed', 'budget', 'halted', 'failed')),
        started_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
        ended_at     TIMESTAMPTZ,
        error        TEXT
    )",
    "CREATE INDEX IF NOT EXISTS etl_runs_key ON etl_runs (source_key, started_at)",
    "CREATE TABLE IF NOT EXISTS etl_manifest (
        run_id    UUID NOT NULL,
        batch_no  INTEGER NOT NULL,
        item_count INTEGER NOT NULL,
        digest    TEXT NOT NULL,
        item_ids  TEXT[] NOT NULL,
        PRIMARY KEY (run_id, batch_no)
    )",
    "CREATE TABLE IF NOT EXISTS etl_raw (
        source_key   TEXT NOT NULL,
        epoch        TEXT NOT NULL,
        item_id      TEXT NOT NULL,
        cursor_pos   BIGINT NOT NULL,
        cursor_tie   BIGINT NOT NULL,
        run_id       UUID NOT NULL,
        ingested_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
        payload      TEXT NOT NULL,
        PRIMARY KEY (source_key, epoch, item_id)
    )",
    "CREATE INDEX IF NOT EXISTS etl_raw_cursor ON etl_raw (source_key, epoch, cursor_pos, cursor_tie)",
    "CREATE TABLE IF NOT EXISTS etl_quarantine (
        id           BIGSERIAL PRIMARY KEY,
        source_key   TEXT NOT NULL,
        epoch        TEXT NOT NULL,
        item_id      TEXT NOT NULL,
        cursor_pos   BIGINT NOT NULL,
        cursor_tie   BIGINT NOT NULL,
        run_id       UUID NOT NULL,
        reason       TEXT NOT NULL,
        raw          TEXT,
        at           TIMESTAMPTZ NOT NULL DEFAULT now(),
        reprocessed  BOOLEAN NOT NULL DEFAULT false,
        UNIQUE (source_key, epoch, item_id)
    )",
    "CREATE TABLE IF NOT EXISTS etl_token_journal (
        source_key  TEXT NOT NULL,
        epoch       TEXT NOT NULL,
        seq         BIGINT NOT NULL CHECK (seq > 0),
        token       TEXT NOT NULL,
        digest      TEXT NOT NULL,
        round_end   BOOLEAN NOT NULL,
        run_id      UUID,
        at          TIMESTAMPTZ NOT NULL DEFAULT now(),
        PRIMARY KEY (source_key, epoch, seq)
    )",
    "CREATE TABLE IF NOT EXISTS etl_token_streams (
        source_key  TEXT PRIMARY KEY,
        generation  BIGINT NOT NULL CHECK (generation >= 0),
        reason      TEXT,
        updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
];

/// Layer-two DDL. Run as the admin in the app database. The app role gets the default table privileges.
pub fn apply(admin: &mut Connection) -> Result<(), PgError> {
    for sql in ETL_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_is_idempotent_and_never_drops_or_alters() {
        for sql in ETL_DDL {
            let u = sql.to_uppercase();
            assert!(u.contains("IF NOT EXISTS"), "{sql}");
            assert!(!u.contains("DROP ") && !u.contains("ALTER "), "{sql}");
        }
    }

    #[test]
    fn the_raw_table_is_keyed_on_source_epoch_and_item() {
        let raw = ETL_DDL.iter().find(|s| s.contains("etl_raw (")).unwrap();
        assert!(
            raw.contains("PRIMARY KEY (source_key, epoch, item_id)"),
            "duplicates must be impossible by construction (ETL-P-005)"
        );
    }
}
