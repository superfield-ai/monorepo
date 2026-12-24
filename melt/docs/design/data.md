# Data: registry writes on a caller's transaction, the audit outbox, and large content in chunks

Status: built in feature `melt-data-registry-in-caller-tx`. Crate: `melt-data`.

This note covers how the entity registry joins a caller's transaction, and how the audit record of such a write stays true. "Large content in chunks" at the end covers content too large to hold at once (feature `melt-chunked-encrypted-content-store`). The registry itself, field encryption, and the audit log are described in the crate's module docs. The audit-first rule is the decision "there is no unaudited registry" of 29 September 2026 in `docs/decisions.md`.

## Rule

An app often writes its own row and an entity in one step. A document row points at its encrypted content entity, for example. Both must commit together or not at all. So the registry runs on the caller's transaction.

Every registry access is audited. A write's audit record is durable if and only if the write commits. A read's audit record is durable whether or not the caller commits, because the read happened either way.

## The API

- `Registry::create` and `Registry::get` take a connection from the registry's own pool. Each commits on its own.
- `Registry::create_in_tx` and `Registry::get_in_tx` take a `melt_pg::Transaction` the caller holds. The transaction must be on the app database, as the app role. The caller commits or rolls back.
- Each pair shares one body (`create_on`, `get_on`). The body runs its statements through a small trait that both a pooled connection and a transaction implement. The only difference between the forms is where a write's audit entry goes.
- `Registry::get_many` and `Registry::get_many_in_tx` read many entities in one call. "Reading many entities" covers them.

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

## Data moves that write entities

A data move (`melt_data::moves`) may seal existing plaintext rows as encrypted entities. Each batch must be atomic: its entities, their staged audit entries, and its journal update commit together or not at all.

- A `TxMove<C>` is a move whose step gets the batch's `melt_pg::Transaction` and a caller context `&C`, such as a `Registry`. The step calls `Registry::create_in_tx` on that transaction. `run_tx_batch` and `run_tx_until_done` run it.
- The runner opens the batch with `Connection::transaction`. It writes the journal row, runs the step, and advances the journal, all on that one transaction. A step that fails, or a statement in it that fails, rolls back the batch's entities, their staged entries, and the journal update. The failure is then recorded in `data_moves` on its own, as for any move.
- A `DataMove` is unchanged. Its step is a plain function that gets the connection, so a `const` move still works. Its runner still opens the batch's transaction by hand, because its step needs the connection itself.
- A move's role holds only what it is granted. `migration_role_sql_for` takes `MoveGrants`, named per move: `select, update`, `select`, `insert`, and sequence `usage`. `MoveGrants::REGISTRY_CREATE` is what `create_in_tx` needs: read `entity_types`, insert into `entities` and `audit_outbox`, and draw from `audit_outbox_id_seq`. The move adds its own tables in `update`. Nothing grants `delete`, a read of `entities`, or a schema change. `migration_role_sql` is the same with only `update` tables.
- The app drains the staged entries after the move, as after any `create_in_tx`.

## Limits

- Until it is drained, a staged entry is as protected as the write it records. The app role can delete outbox rows, because the drain must. Once drained, the entry sits in the insert-only audit database.
- A role granted per table (`Access::Tables`) needs `audit_outbox` in its grants to use `create_in_tx`.
- `update`, `register_type`, `reencrypt_stale`, and `create_with_content` have no form on a caller's transaction yet.

## Tests

`crates/melt-data/tests/registry_in_tx.rs` runs on real Postgres.

- Commit: an app row and an encrypted entity in one transaction. After the commit both are visible, one entry is staged, and one drain delivers exactly one audit row with an opening justification. A second drain moves nothing.
- Rollback: an injected fault after both writes. No app row, no entity, no staged entry, and no audit row.
- Read: `get_in_tx` sees the caller's uncommitted entity, and its read entry stays after a rollback.
- Defeat run: with `create_in_tx` writing its entry straight to the audit database, the rollback test fails, because an audit row of a write that never committed exists.

`crates/melt-data/tests/moves_registry.rs` covers a move that seals rows as entities, on real Postgres.

- Every row gets one entity and one drained audit entry. A second run creates none.
- A step that fails after creating entities leaves no entity, no staged entry, and a journal in state `failed`.
- The role from `migration_role_sql_for` with `REGISTRY_CREATE` runs the move. A role with no registry grant is refused by Postgres, and nothing is written.
- Defeat run: with the step committed on its own transaction outside the batch's, the failure test finds orphan entities.

`crates/melt-data/tests/audit.rs` covers `AuditStager` on real Postgres: a committed entry drains once with every field unchanged, a rollback leaves no outbox row, and a justification is refused with no row written.

## The schema migration

Built in feature `melt-schema-migration-converges-by-catalog-compare`. Code: `crates/melt-data/src/converge/`. The rule is "Database migration policy" in `docs/engineering-strategy.md`.

**The schema file** (`db/schema.json`) holds `version`, `include` and `statements`. A statement is a `CREATE` of a table, index, view, function, procedure, trigger or sequence, or a `GRANT` on one of them. Validation refuses `ALTER`, `DROP`, data statements, `CONCURRENTLY`, and every other object kind, before any connection. Names are unqualified. An application that uses a crate's tables names that crate in `include`, such as `melt-auth/recovery` or `melt-auth/support-recovery`. The agent, twin, challenge, flag, usage and ETL tables have no include name, so an application that uses them writes their `CREATE` statements in its file. A table the file omits is removed while it holds no data.

**A run** is one transaction under the advisory lock. It builds the wanted schema (the framework tables, the includes, the file) in the scratch schema `melt_wanted_schema`, reads the Postgres catalog of the scratch and of the live schema, runs the difference against the live schema, drops the scratch schema and records the version. Postgres parses the file. A failed or killed run rolls back, so no scratch schema remains. A converged database gets no statement. A deadlock or a serialization failure runs the whole transaction again, up to 5 attempts, with pauses of 200, 400, 800 and 1600 ms.

**What it compares:** tables, columns (type, collation, nullability, default, identity, generated), constraints, indexes, triggers, functions, views, sequences and grants. It compares only objects the connected admin role owns in its current schema, and nothing an extension owns. It refuses a file that writes outside that schema, or that makes a partitioned or unlogged table, storage parameters, inheritance, row level security, a type, a rule or a policy.

**What it never does.** It does not change a column's type, collation, identity or generation expression. It does not drop a table or column that holds data. It does not fail over a rule the rows do not meet: the new column stays nullable, and a changed constraint or index keeps its old definition. Each of these is one line of the report.

**What it removes.** A constraint, index or trigger the file does not name on a table it does name, and a view or function it does not name. A table or column it does not name, when empty. A sequence it does not name is left, because its value is state.

**Grants.** A grant is removed only from a role the file grants to now or granted to before (`schema_grantees`), and never below the database's default privileges for that role. So the grants `melt init-host` and a move's migration role make to other roles stay. A role that both the file and a per-table grant outside it name keeps only what the file says.

**The report.** `melt migrate schema` prints a `left:` line for each thing it left. `melt migrate status` runs the comparison without a statement against the live schema, prints `pending:` lines for what a run would try and the `left:` lines, and rolls back. A rule other than `NOT NULL` that the rows do not meet shows there as pending.

**Old names.** For one release `melt migrate seed` runs `schema`, and `db/seed.json` is read when `db/schema.json` is absent. Both print a warning. A file with `ALTER` statements or drop objects is refused: the object belongs in its `CREATE`.

Tests, on real Postgres, in `crates/melt-data/tests/converge.rs`. The released schemas it starts from are in `tests/fixtures/released_schemas.json`, written from the DDL constants of each `melt/v*` tag.

## The compiled statement program and a redeploy with live services

Built in feature `melt-data-seed-retries-a-deadlock-with-live-services`. Code: `crates/melt-data/src/seed.rs`. The rule is "Database migration policy" in `docs/engineering-strategy.md`.

`seed::apply` runs while the services of the previous release may still be up. An idempotent statement such as `ALTER TABLE t ADD COLUMN IF NOT EXISTS c` takes an ACCESS EXCLUSIVE lock even when the column exists. A service that locks the same tables in another order can deadlock with the seed, and Postgres may end the seed.

- After SQLSTATE `40P01` or `40001`, `apply` rolls back and runs the whole program again. Each attempt is the same single transaction under the same advisory lock with the same newer-version guard.
- There are at most 5 attempts. The pauses between them are 200, 400, 800, and 1600 ms.
- When the last attempt fails too, the error is `SeedError::Failed`. It names the SQLSTATE and the number of attempts, and nothing is recorded.
- Any other failure ends the call on the attempt that met it.
- Each retry writes one line to stderr with the attempt, the SQLSTATE, and the pause. It carries no statement text and no data.
- The retry does not stop services, skip a seed whose version is recorded, or cover data moves.

Tests, on real Postgres, in `crates/melt-data/tests/seed.rs`. A second connection holds one table and asks for the other once the seed waits, so Postgres ends the seed's attempt.

- One lost deadlock: `apply` succeeds, the version is recorded, and one retry line is written.
- Every attempt lost: five attempts, four retry lines, an error naming `40P01`, and `schema_meta` unchanged.
- Another SQLSTATE: one attempt, counted by a sequence. A `40001` is retried.
- Defeat run: with the bound at one attempt, the first test fails.

## Reading many entities

Built in feature `melt-data-registry-reads-many-entities-in-one-call`.

### The API

`Registry::get_many(who, ids)` uses the registry's own pool. `Registry::get_many_in_tx(tx, who, ids)` uses the caller's open transaction, so it sees uncommitted rows. Both share one body, `get_many_on`. Each returns one result for each requested position, in the order asked. A found entity is what `get` returns for that id. A missing one is `Ok(None)`.

`MAX_READ_MANY` is 1000. A caller splits a longer list. There is no tenant form. Like `get`, `get_many` does not check tenants.

### The order of one call

1. Check the input in this process. An empty list returns at once. No connection is taken.
2. Look up the type of every id in one statement. It reads `id` and `type` only.
3. Seal every entry. Send one insert for each requested position to the audit database in one `query_pipelined` call. Go on only when every insert succeeded.
4. Fetch the entities that were found, in one statement. It names only the ids whose entries say `allowed`.
5. Load the definitions of their types in one statement. Compile each schema once.
6. Open each entity.

The app database sees at most three statements, whatever the number of ids or types. When no id is found it sees one.

### Audit

The rule is Blueprint DATA-D-010, followed as written ("Many reads keep one audit transaction for each entry", `docs/decisions.md`, 2026-12-21). Each entry is saved on its own, in its own transaction. No two entries share a transaction. The inserts travel together in one round trip. All are committed before any property is fetched.

A found id gets `read`, its type, and `allowed`. An unknown id gets `read`, `unknown`, and `denied`. Every other field is what `get` writes. An id given twice gets two entries. Ids are stored in canonical lowercase form. `get` stores the text it was given, so the two differ only for a caller that passes another form. Each justification is sealed once for each entry, under that entry's resource type and id.

Entries saved one by one still show that they were read together: their times are close and the actor is the same. This design does not hide it. The server commits once for each entry. The saving is in round trips and pool checkouts.

### Refusals of the whole call

The outer result is an error and no property is returned.

- An entry cannot be sealed or written: `AuditUnavailable`. No property is fetched. A sealing failure stores no entry. A failed insert does not undo the others, so the log can show `allowed` reads that returned nothing. After a lost connection the caller cannot know which entries were stored.
- A statement on the app database fails: `Pg`. When the fetch failed, the entries stay.
- An id is not a UUID, or there are more than `MAX_READ_MANY` ids: `BadInput`, before any statement and any entry.

### Failures of one entity

A bad envelope, a KMS error, a corrupt row, a type definition that does not load, or a sensitive type with no KMS is the result of that position only. An entity deleted between the lookup and the fetch is `None` with its `allowed` entry, as for `get`. An id that appears between them is `None` with its `denied` entry.

### On a caller's transaction

The entries go straight to the audit database, so they stay after a rollback. A failed app statement aborts the caller's transaction, and it then cannot commit. A refused input, a refused audit write, or one entity that does not open runs no failing statement there, so the caller can go on.

### Tests

- `crates/melt-data/src/registry/many_read_tests.rs`, in the crate because the statement runner is private, on real Postgres: the statement counts, no statement for refused input, the entries already visible to a second connection when the fetch is issued, a delete and an insert between the lookup and the fetch, and one refused entry that stops the fetch.
- `crates/melt-data/tests/audit.rs`: results and audit rows equal to `get`, one `xmin` for each row, justifications, a full list of unknown ids, the refusal before any fetch, and damaged entities.
- `crates/melt-data/tests/registry_in_tx.rs`: the uncommitted entity, the rollback, and which refusals leave the caller's transaction usable.
- Defeat run 1: with the audit write after the entity fetch, the order test (`every_entry_is_committed_before_the_first_property_is_fetched`) and `a_many_read_is_audited_before_any_property_is_fetched` fail.
- Defeat run 2: with the shared body looping over `get_on`, `the_statement_count_does_not_grow_with_the_ids_or_the_types` fails.
- Defeat run 3: with the inserts in one transaction, the `xmin` check in `many_reads_match_single_reads_in_results_and_in_audit_rows` fails.
- Defeat run 4: with `query_pipelined` waiting for each reply, the fake server test in `melt-pg` fails.

## Large content in chunks

Built in feature `melt-chunked-encrypted-content-store`. Crates: `melt-cred` (`chunk`) and `melt-data` (`registry::content`). The choice and its alternatives are the decision of 27 November 2026 in `docs/decisions.md`.

### Why

A whole value is one string in `entities.properties`. A read holds the stored row, the envelope, and the plaintext at once. A write fails once the sealed value passes Postgres's limit for one jsonb string, 268435455 bytes. A 97 MiB file held as hexadecimal text is refused with `ERROR 54000: string too long to represent as jsonb string`.

### The API

- `Registry::create_with_content` creates an entity with one content. It takes the content's name, its exact size in bytes, and a `Read` source.
- `Registry::open_content` and `Registry::open_content_in_tenant` return a `ContentReader`, or `None` for no such entity or no such content.
- `ContentReader::next_chunk` yields at most 1 MiB. The content is complete only when it returns `Ok(None)`. A caller that streams to a client must not report success before then.

The content's name must be one of the type's `sensitive` properties, so every chunk is encrypted with the type's `kms_key_id`. The entity's properties must not hold that name. A type that stores content in chunks must therefore not require that property in its JSON Schema.

### Storage

Two framework tables in `schema::APP_DDL`.

- `entity_content`: one row per content, with its entity, name, size, and chunk count. A name is unique per entity.
- `entity_content_chunks`: one row per chunk, with its index and its envelope.

Deleting the entity deletes both. An application must bump its seed version and run the seed before it runs this version of `melt-data`. Without the tables, `open_content` and `create_with_content` fail, and so does `reencrypt_stale` on a type with sensitive properties.

### Encryption

Content of `size` bytes is `max(1, ceil(size / 1 MiB))` chunks. Empty content is one empty chunk. Each chunk is one ordinary KMS envelope: AES-256-GCM, a random nonce, the key derived for the type's key id, and the key version in the header. Its authenticated context is `melt-chunk-v1|size|chunk size|index|count|content id/entity id/name`.

So each of these fails to open: a chunk swapped or reordered within its content, a chunk from another content, a content moved to another entity or renamed, a chunk that was cut or changed, and a size or count rewritten in the manifest.

The reader does not trust the manifest. A count that does not fit the size is refused at the open. A missing chunk, or one that does not authenticate, is `DataError::Chunk`, which names the content, the chunk index, and the count. Nothing from that chunk or past it is yielded. Chunks before it have already been yielded: they are authentic, and the caller learns from the error that the content is incomplete. The reader does not read rows past the count. A stored envelope longer than any chunk's is refused by the query, so it is never fetched.

Nonces are random, so the bound of 2^32 envelopes per key id and key version counts every chunk: 4 PiB of content.

### The write

`create_with_content` runs one transaction on the app database. It checks the type and the properties, writes the `create` audit entry to the audit database, inserts the entity and the manifest, then reads, seals, and inserts one chunk at a time. A source that fails, ends early, or holds more than the declared size rolls everything back. The audit entry stays, as for a pooled `create` whose insert fails.

The call holds one pool connection and an open transaction for as long as the source takes. An app that accepts slow uploads should receive them first, or size its pool for them.

### The read

The audit entry is written first, as for `get`: before the manifest or any chunk is fetched. If it cannot be written, there is no reader. One stream is one `read` entry. A lookup for an entity that does not exist, or of another tenant, is audited as denied.

The reader takes a pool connection for each chunk and returns it. Content is written once, so the chunks it reads later are the ones the manifest named. If the entity is deleted during a read, the next chunk is missing and the read fails.

### Content stored whole

`open_content` on a name with no manifest reads the string property of that name, opened if it is sensitive, and yields its UTF-8 bytes in pieces of at most 1 MiB. The stored value is not changed. This read holds the whole value, as `get` does. A property that is not a string is refused. A name that is both a property and chunked content, which only `update` or a write around the registry can make, is refused.

### Rotation

`reencrypt_stale` also rewrites every chunk under an older key version, four rows at a time, with the same context. A chunk's version is read from the first bytes of its envelope. A chunk that does not open stops that type's run with `DataError::Chunk`, and no other type's. The returned count is the entities rewritten plus the chunked contents rewritten.

### When damage is caught

A read catches damage in every chunk it returns. Each chunk is opened as it is yielded, so a chunk that is missing or does not authenticate fails that read by name, as `DataError::Chunk`, at the first bad chunk. A reader that stops early, or is dropped before it returns `Ok(None)`, never opens the chunks it did not reach.

A rotation catches damage only in the chunks it re-encrypts. Its query selects the chunks whose key version is older than the current one, or whose row does not start as an envelope. A chunk already under the current key version is not opened by a rotation. Damage to such a chunk stays unseen until the content is read. A second `reencrypt_stale` run that returns `0` therefore does not show that the content is sound.

Nothing scans content at rest. There is no scrub job. To learn whether stored content is intact, read it to the end.

### Limits

- No form on a caller's transaction, and no replacing or appending content. A new version is a new entity.
- The size must be known before the write.
- No move turns content stored whole into chunks.
- A role granted per table (`Access::Tables`) needs `entity_content` and `entity_content_chunks` in its grants to write or read content, and to run `reencrypt_stale` on any type with sensitive properties.

### Tests

- `crates/melt-cred/src/chunk.rs`: counts and lengths, round trips, every kind of moved or changed chunk, and the pinned context.
- `crates/melt-data/tests/content_memory.rs`, on real Postgres: 200 MiB written from a generated stream and read back byte for byte. A counting allocator holds the reader's heap growth under 16 MiB. The same meter must see a reader that keeps its chunks.
- `crates/melt-data/tests/content.rs`, on real Postgres: swapped, reordered, foreign, missing, cut, and oversized chunks, a rewritten manifest, the audit order and its refusal, content stored whole, writes that do not finish, and rotation.
