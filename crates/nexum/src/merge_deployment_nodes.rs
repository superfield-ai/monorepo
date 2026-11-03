//! Offline data move: merge duplicate deployment nodes in `nexum.entities`.
//!
//! The seed (`seed/schema.sql`) is schema only. It aborts the rollout when two `deployment` entities share a
//! `(workspace_id, deployment_id)`, and it names this move (plan feature `nexum-merge-duplicate-deployment-nodes`).
//! The Database migration policy in `docs/engineering-strategy.md` requires a data move to be offline, journaled,
//! resumable, idempotent per batch, bounded by keyset batches, and run by a scoped, short-lived migration role.
//! No migration worker existed for nexum, so this is the smallest runner that meets the policy. It is a library
//! only. No binary or deploy wires it in.
//!
//! * **Keyset batches.** A batch takes at most `batch_size` duplicate groups after the journal cursor, ordered by
//!   `(workspace_id, deployment_id)`. There is no offset.
//! * **Surviving node.** The oldest node of the group (`created_at`, then `id`). Every other node is an extra.
//! * **Repoint, then delete.** `nexum.relations` rows (either end) and `nexum.corpus_access` rows on an extra
//!   move to the survivor, then the extras are deleted. A relation never points at a deleted node.
//! * **Journal.** One row in `nexum.data_moves` holds state, cursor, and counts. It advances in the same
//!   transaction as the batch, so a crash leaves journal and data in agreement.
//! * **Idempotent.** A group with one node is never selected, so a repeated batch changes nothing.
//! * **Role.** [`migration_role_sql`] creates a login role that expires, with only the rights the move needs.

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// The journal id of this move.
pub const MOVE_ID: &str = "001_merge_duplicate_deployment_nodes";

/// Largest allowed batch, in duplicate groups.
pub const MAX_BATCH: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub enum MoveError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("invalid data move: {0}")]
    Invalid(String),
}

/// A journal row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub state: String,
    pub cursor: Option<String>,
    pub groups_done: i64,
    pub nodes_removed: i64,
    pub relations_repointed: i64,
    pub batches: i32,
}

/// The journal table. It is created by the administrator before the move runs, because the migration role
/// holds no DDL rights. The call is idempotent.
pub async fn prepare_journal(pool: &PgPool) -> Result<(), MoveError> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS nexum.data_moves (
            id                  TEXT        PRIMARY KEY,
            state               TEXT        NOT NULL DEFAULT 'pending'
                                CHECK (state IN ('pending', 'running', 'done')),
            cursor              TEXT,
            groups_done         BIGINT      NOT NULL DEFAULT 0,
            nodes_removed       BIGINT      NOT NULL DEFAULT 0,
            relations_repointed BIGINT      NOT NULL DEFAULT 0,
            batches             INTEGER     NOT NULL DEFAULT 0,
            updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// SQL an administrator runs to create the scoped, short-lived migration role. The role can log in until
/// `valid_for_minutes` from now. It can read entities and delete them, repoint relations and corpus access,
/// and write its journal row. It can do nothing else. `role` must be lowercase letters, digits, and underscores.
pub fn migration_role_sql(
    role: &str,
    password: &str,
    valid_for_minutes: u32,
) -> Result<String, MoveError> {
    let ok = !role.is_empty()
        && !role.starts_with(|c: char| c.is_ascii_digit())
        && role
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !ok {
        return Err(MoveError::Invalid(format!("bad role name {role:?}")));
    }
    if valid_for_minutes == 0 || valid_for_minutes > 24 * 60 {
        return Err(MoveError::Invalid(
            "a migration role lives from 1 minute to 24 hours".into(),
        ));
    }
    if password.contains("$mig$") {
        return Err(MoveError::Invalid("password may not contain $mig$".into()));
    }
    let pw = password.replace('\'', "''");
    Ok(format!(
        "DO $mig$ BEGIN
            EXECUTE format('CREATE ROLE {role} LOGIN PASSWORD %L VALID UNTIL %L NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT',
                           '{pw}', (now() + interval '{valid_for_minutes} minutes')::text);
         END $mig$;
         GRANT USAGE ON SCHEMA nexum TO {role};
         GRANT SELECT, DELETE ON nexum.entities TO {role};
         GRANT SELECT, DELETE ON nexum.corpus_access TO {role};
         GRANT INSERT ON nexum.corpus_access TO {role};
         GRANT SELECT ON nexum.relations TO {role};
         GRANT UPDATE (source_id, target_id) ON nexum.relations TO {role};
         GRANT SELECT, INSERT, UPDATE ON nexum.data_moves TO {role};"
    ))
}

/// The journal row, if the move has started.
pub async fn progress(pool: &PgPool) -> Result<Option<Progress>, MoveError> {
    let row: Option<(String, Option<String>, i64, i64, i64, i32)> = sqlx::query_as(
        "SELECT state, cursor, groups_done, nodes_removed, relations_repointed, batches \
         FROM nexum.data_moves WHERE id = $1",
    )
    .bind(MOVE_ID)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Progress {
        state: r.0,
        cursor: r.1,
        groups_done: r.2,
        nodes_removed: r.3,
        relations_repointed: r.4,
        batches: r.5,
    }))
}

/// Run one batch in the caller's transaction. The caller commits. A caller that drops the transaction
/// rolls back the batch and its journal update together. Returns the journal row after the batch.
pub async fn run_batch_in(
    tx: &mut Transaction<'_, Postgres>,
    batch_size: usize,
) -> Result<Progress, MoveError> {
    if batch_size == 0 || batch_size > MAX_BATCH {
        return Err(MoveError::Invalid(format!(
            "batch size must be from 1 to {MAX_BATCH}"
        )));
    }
    sqlx::query("INSERT INTO nexum.data_moves (id) VALUES ($1) ON CONFLICT (id) DO NOTHING")
        .bind(MOVE_ID)
        .execute(&mut **tx)
        .await?;
    // Lock the journal row: two runners never interleave.
    let (state, cursor): (String, Option<String>) =
        sqlx::query_as("SELECT state, cursor FROM nexum.data_moves WHERE id = $1 FOR UPDATE")
            .bind(MOVE_ID)
            .fetch_one(&mut **tx)
            .await?;
    if state == "done" {
        return read(tx).await;
    }
    // Cursor is "<workspace uuid>|<deployment_id>". A deployment_id may contain '|', so split once.
    let (cur_ws, cur_dep) = match cursor.as_deref().and_then(|c| c.split_once('|')) {
        Some((w, d)) => (
            Some(w.parse::<Uuid>().map_err(|e| {
                MoveError::Invalid(format!("journal cursor holds a bad workspace id: {e}"))
            })?),
            Some(d.to_string()),
        ),
        None => (None, None),
    };
    let groups: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT workspace_id, properties ->> 'deployment_id' AS dep
           FROM nexum.entities
          WHERE type = 'deployment' AND workspace_id IS NOT NULL
            AND ($1::uuid IS NULL OR (workspace_id, properties ->> 'deployment_id') > ($1, $2))
          GROUP BY workspace_id, properties ->> 'deployment_id'
         HAVING count(*) > 1
          ORDER BY workspace_id, dep
          LIMIT $3",
    )
    .bind(cur_ws)
    .bind(cur_dep)
    .bind(batch_size as i64)
    .fetch_all(&mut **tx)
    .await?;

    let (mut removed, mut repointed) = (0i64, 0i64);
    for (ws, dep) in &groups {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM nexum.entities
              WHERE type = 'deployment' AND workspace_id = $1 AND properties ->> 'deployment_id' = $2
              ORDER BY created_at, id",
        )
        .bind(ws)
        .bind(dep)
        .fetch_all(&mut **tx)
        .await?;
        let Some((survivor, extras)) = ids.split_first() else {
            continue;
        };
        repointed +=
            sqlx::query("UPDATE nexum.relations SET source_id = $1 WHERE source_id = ANY($2)")
                .bind(survivor)
                .bind(extras)
                .execute(&mut **tx)
                .await?
                .rows_affected() as i64;
        repointed +=
            sqlx::query("UPDATE nexum.relations SET target_id = $1 WHERE target_id = ANY($2)")
                .bind(survivor)
                .bind(extras)
                .execute(&mut **tx)
                .await?
                .rows_affected() as i64;
        sqlx::query(
            "INSERT INTO nexum.corpus_access (entity_id, corpus_id, scopes)
             SELECT $1, corpus_id, scopes FROM nexum.corpus_access WHERE entity_id = ANY($2)
             ON CONFLICT (entity_id, corpus_id) DO NOTHING",
        )
        .bind(survivor)
        .bind(extras)
        .execute(&mut **tx)
        .await?;
        sqlx::query("DELETE FROM nexum.corpus_access WHERE entity_id = ANY($1)")
            .bind(extras)
            .execute(&mut **tx)
            .await?;
        removed += sqlx::query("DELETE FROM nexum.entities WHERE id = ANY($1)")
            .bind(extras)
            .execute(&mut **tx)
            .await?
            .rows_affected() as i64;
    }

    let (next_state, next_cursor) = if groups.len() < batch_size {
        ("done", cursor)
    } else {
        let (w, d) = groups.last().expect("a full batch is not empty");
        ("running", Some(format!("{w}|{d}")))
    };
    sqlx::query(
        "UPDATE nexum.data_moves
            SET state = $2, cursor = $3, groups_done = groups_done + $4,
                nodes_removed = nodes_removed + $5, relations_repointed = relations_repointed + $6,
                batches = batches + 1, updated_at = now()
          WHERE id = $1",
    )
    .bind(MOVE_ID)
    .bind(next_state)
    .bind(next_cursor)
    .bind(groups.len() as i64)
    .bind(removed)
    .bind(repointed)
    .execute(&mut **tx)
    .await?;
    read(tx).await
}

async fn read(tx: &mut Transaction<'_, Postgres>) -> Result<Progress, MoveError> {
    let r: (String, Option<String>, i64, i64, i64, i32) = sqlx::query_as(
        "SELECT state, cursor, groups_done, nodes_removed, relations_repointed, batches \
         FROM nexum.data_moves WHERE id = $1",
    )
    .bind(MOVE_ID)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Progress {
        state: r.0,
        cursor: r.1,
        groups_done: r.2,
        nodes_removed: r.3,
        relations_repointed: r.4,
        batches: r.5,
    })
}

/// Run one batch in its own transaction and commit it.
pub async fn run_batch(pool: &PgPool, batch_size: usize) -> Result<Progress, MoveError> {
    let mut tx = pool.begin().await?;
    let p = run_batch_in(&mut tx, batch_size).await?;
    tx.commit().await?;
    Ok(p)
}

/// Run batches until the move is done, sleeping `throttle` between them. Safe to call again after a crash.
pub async fn run_until_done(
    pool: &PgPool,
    batch_size: usize,
    throttle: std::time::Duration,
) -> Result<Progress, MoveError> {
    loop {
        let p = run_batch(pool, batch_size).await?;
        if p.state == "done" {
            return Ok(p);
        }
        tokio::time::sleep(throttle).await;
    }
}
