# Data: registry writes on a caller's transaction, and the audit outbox

Status: built in feature `melt-data-registry-in-caller-tx`. Crate: `melt-data`.

This note covers how the entity registry joins a caller's transaction, and how the audit record of such a write stays true. The registry itself, field encryption, and the audit log are described in the crate's module docs. The audit-first rule is the decision "there is no unaudited registry" of 29 September 2026 in `docs/decisions.md`.

## Rule

An app often writes its own row and an entity in one step. A document row points at its encrypted content entity, for example. Both must commit together or not at all. So the registry runs on the caller's transaction.

Every registry access is audited. A write's audit record is durable if and only if the write commits. A read's audit record is durable whether or not the caller commits, because the read happened either way.

## The API

- `Registry::create` and `Registry::get` take a connection from the registry's own pool. Each commits on its own.
- `Registry::create_in_tx` and `Registry::get_in_tx` take a `melt_pg::Transaction` the caller holds. The transaction must be on the app database, as the app role. The caller commits or rolls back.
- Each pair shares one body (`create_on`, `get_on`). The body runs its statements through a small trait that both a pooled connection and a transaction implement. The only difference between the forms is where a write's audit entry goes.

## Where the audit entry goes

The audit log lives in a separate database, written by `audit_w`, which can only insert. One transaction cannot span two databases. So a write on a caller's transaction cannot write its audit row in that transaction.

- **Pooled write.** The entry goes straight to the audit database before the write, as before. If it cannot be written, the write is refused.
- **Write on a caller's transaction.** The entry is staged in the `audit_outbox` table of the app database, in the caller's transaction, before the entity row is written. It commits with the write. A rollback removes it with the write. If it cannot be staged, the write is refused, and the caller's transaction has failed.
- **Read, either form.** The entry goes straight to the audit database before any property is fetched. A rollback does not remove it.

## The outbox

`audit_outbox` is a framework table in `melt_data::schema::APP_DDL`, so every seeded app database has it. Its columns mirror `audit_log`, plus a `key` UUID and the time the entry was staged.

- The justification is sealed with the audit key before it is staged, under the same context as a direct entry. The app database never holds it in the clear.
- `AuditLog::drain_outbox`, or `Registry::drain_audit_outbox`, moves staged entries to `audit_log`. Each batch is one transaction on the app database. It locks up to 500 rows with `FOR UPDATE SKIP LOCKED`, inserts each into `audit_log`, and deletes them. Drains may run at the same time.
- `audit_log.outbox_key` holds the staged row's key and is unique. The insert uses `ON CONFLICT DO NOTHING` with no conflict target. Postgres asks for SELECT on a named target, and `audit_w` has only INSERT. A drain that crashes after the audit insert and before its delete leaves the rows staged. The retry writes nothing twice.
- `audit_log.at` keeps the time the entry was staged, not the time it was drained.

## Staging with no audit key

`AuditStager` stages an entry in `audit_outbox` on the caller's transaction, with no audit pool and no audit key. It writes the same row as `AuditLog::stage`, through the same insert. A drain by any `AuditLog` delivers it.

- Use it when the caller holds only the app role's settings, such as an operator command. The API server's drain delivers the entry.
- It refuses an entry that carries a justification with `AuditError::UnsealedJustification`, and stages nothing. It has no key to seal one, and the app database never holds a justification in the clear.
- Use `AuditLog::stage` instead when the entry has a justification, or when the caller already holds an `AuditLog`.
- It needs no new grant: the app role already inserts into `audit_outbox`.

## Who drains

The app drains. Call `Registry::drain_audit_outbox` after a transaction that used `create_in_tx` commits, and on a timer, so an entry left by a crash still arrives. A staged entry is already durable. Draining only delivers it to the audit database.

## Limits

- Until it is drained, a staged entry is as protected as the write it records. The app role can delete outbox rows, because the drain must. Once drained, the entry sits in the insert-only audit database.
- A role granted per table (`Access::Tables`) needs `audit_outbox` in its grants to use `create_in_tx`.
- `update`, `register_type`, and `reencrypt_stale` have no transaction form yet.

## Tests

`crates/melt-data/tests/registry_in_tx.rs` runs on real Postgres.

- Commit: an app row and an encrypted entity in one transaction. After the commit both are visible, one entry is staged, and one drain delivers exactly one audit row with an opening justification. A second drain moves nothing.
- Rollback: an injected fault after both writes. No app row, no entity, no staged entry, and no audit row.
- Read: `get_in_tx` sees the caller's uncommitted entity, and its read entry stays after a rollback.
- Defeat run: with `create_in_tx` writing its entry straight to the audit database, the rollback test fails, because an audit row of a write that never committed exists.

`crates/melt-data/tests/audit.rs` covers `AuditStager` on real Postgres: a committed entry drains once with every field unchanged, a rollback leaves no outbox row, and a justification is refused with no row written.
