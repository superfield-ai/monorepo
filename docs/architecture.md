# Superfield — Architecture

Technical and implementation details for the Superfield appliance substrate. Product scope lives in [`prd.md`](./prd.md); the software required for the vision is derived from first principles in [`technical-requirements.md`](./technical-requirements.md); test strategy lives in [`testing.md`](./testing.md).

> **Deprecated, 2 November 2026.** The `sf-*` crates and the `superfield` binary that this document describes are deprecated. They take no new features and will be removed. `nexum`, Sharp and fastenv are not deprecated. See "The `sf-*` appliance crates are deprecated, 2 November 2026" in [engineering-strategy.md](./engineering-strategy.md) section 3.

> **Scope.** This document covers only components that carry forward into the appliance. The GitHub-based prototype orchestrator — GitOps control plane, planning/dev/doc loop internals, CLI command internals, GitHub App auth, control webapp implementation — was scaffolding used to prove the loop. Its designs are intentionally not documented here and must not be treated as appliance architecture; GitHub is never a requirement of the appliance (see `.agents/agent-warnings.md`). Prototype internals remain in git history.

---

## Superfield Blueprint

The Superfield Blueprint is the opinionated rule set that encodes how to build software correctly: architectural constraints, security principles, design patterns, checklists, and antipatterns. The governed target is a **versioned, fail-closed rule set held in the brain** (ratified 2026-07-02, red-team review R-03 — see the Governance decision below). An earlier framing described the Blueprint as Superfield's fine-tuned dev agent model with the rules baked into its weights; that framing is superseded as the target — fine-tuning is at most a possible future _encoding_ of the ratified rule set, not the thing the appliance governs. Weights cannot be a versioned rule set whose absence is a boot failure with per-change verdicts recorded in `forge.validation_runs`.

**Current implementation (interim).** Today the Blueprint is approximated as a compiled YAML rule graph kept at `blueprint/` in this repository, imported as a git subtree with its history on 23 October 2026. The compiled graph lives at `blueprint/rules/graph.yaml` (1 231 nodes across ARCH, AUTH, DATA, TEST, DEPLOY, ENV, PROCESS, UX, WORKER), with domain bodies under `blueprint/rules/blueprints/*.yaml` and TypeScript-specific implementation rules under `blueprint/rules/implementations/ts/`.

Each node in the graph carries:

| Field         | Values                                                                              |
| ------------- | ----------------------------------------------------------------------------------- |
| `number`      | Unique rule ID, e.g. `ARCH-P-001`                                                   |
| `type`        | `threat`, `principle`, `design_pattern`, `architecture`, `checklist`, `antipattern` |
| `description` | Prose statement of the rule                                                         |
| `links`       | Typed edges to related nodes (`depends_on`, `mitigates`, `implements`, etc.)        |
| `deprecated`  | Whether the rule is still active                                                    |

**Target integration.** The Blueprint is a binding input to the validation gate: no change merges without conformance to the constraints it encodes. Advisory-only consultation is insufficient for the appliance.

**Governance decision (ratified 2026-07-02, red-team review R-03).** The Blueprint is governed as a **versioned, fail-closed rule set held in the brain**: a missing or unparseable rule graph is a boot failure (fail-closed, like the policy engine), and per-change conformance verdicts are recorded in `forge.validation_runs`. The current loader does not yet meet this bar — its fail-open fallback is a documented defect (see §BlueprintRules under the Gardening Loop Engine).

## Nexum — Company Knowledge Graph

[`crates/nexum`](../crates/nexum) is the unified operational store for all company knowledge: product vision, requirements, source code, issues, behavioral traces, errors, and the causal links among them — under one schema and one clock. Agents are first-class writers: they record observations, candidate corrections, and outcomes directly into the graph. It is not a log or a warehouse — it is the shared ground truth that every agent, human, and service reasons against without crossing a system boundary.

Nexum is distinct from the Blueprint: where the Blueprint defines the rules agents follow (the versioned rule set held in the brain), Nexum is the live company brain they reason against. The Blueprint tells an agent _how_ to build; Nexum tells it _what_ to build and _what is currently true_.

### How a test gets a database

nexum's and sf-db's tests run under plain `cargo test -p nexum` and `cargo test -p sf-db`, offline, as an unprivileged user, in the docker CI lane and on a developer host alike (`nexum-architecture-and-test-harness`). They split by need:

- **Unit tests** need no database and no weights.
- **Database tests** get Postgres from melt testpg, through `nexum::testdb` (`crates/nexum/src/testdb.rs`, owned by nexum, which links no `sf-db`), and nowhere else. sf-db's tests keep `sf_db::testdb` until sf-db is removed. The cluster runs `PGVECTOR_IMAGE` (`melt/crates/melt-runtime/src/testpg.rs`): Postgres 16 with pgvector, pinned by digest, because the seed creates the `vector` extension. It runs as a plain process of the test's user, or as a container under root. In the CI lane the image comes from the node registry, which serves it by digest as `pgvector/pgvector:pg16` (`.forgectl.yaml`, `ci.oci_registry`). A pull by tag is refused there, and testpg refuses a reference without a digest anywhere.
  - `testdb::seeded()` hands each test its own database. The harness applies nexum's own test schema (`crates/nexum/seed/schema.sql`: `public.workspaces`, `forge.runtime_signals`, and the `nexum` schema) once per test binary into a template, and every database is a copy, so no test replays the seed or sees another's rows. The appliance master seed stays the production schema. The test seed has no row level security, because the tests connect as the cluster superuser. The test `seed_has_the_nexum_tables` fails when a table nexum uses is missing from it.
  - sf-db's `testdb::Cluster` is a cluster of one test's own. A test that creates roles, or runs the seed itself, needs one: roles belong to the cluster, and two seeds in two databases of one cluster both alter `superfield_admin` and collide.
  - sf-db's `testdb::server_programs()` gives the same image's `initdb`, `pg_ctl`, `pg_basebackup`, and `psql`, for a test whose subject starts Postgres itself: the daemon's `LocalPostgresProvisioner`, and the replication test's hot standby.
- **Embedding tests** read the governed weights from `NEXUM_MODEL_DIR` (see "Model weights" below). The CI image carries them. A missing file or a wrong digest fails the test by name.

No test reads `DATABASE_URL`, no test is `#[ignore]`d, and no test starts a container with the Docker CLI or publishes a host port. A cluster that cannot start, a seed that fails, or missing weights fail the test, never skip it. `scripts/check-db-test-harness.py` enforces this in every gate mode. This replaces `ci/nexum-db-tests.sh`, which started a trust-auth superuser Postgres on a published host port from a floating tag, and sf-db's own Docker launcher.

### Page-revision schema and write contract

The `nexum.page_revisions` table is the append-only store for computed knowledge-base page content produced by the gardening loop. It lives in the `nexum` PostgreSQL schema and is created by the nexum part of the master seed, `crates/sf-db/seed/schema.sql`.

**DDL shape:**

```sql
CREATE TABLE IF NOT EXISTS nexum.page_revisions (
    id           UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id UUID        NOT NULL REFERENCES public.workspaces(id),
    page_name    TEXT        NOT NULL,
    content      TEXT        NOT NULL,
    provenance   TEXT        NOT NULL DEFAULT '',
    ingested_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Index for reading latest revision by (workspace_id, page_name).
CREATE INDEX IF NOT EXISTS page_revisions_workspace_page_idx
    ON nexum.page_revisions (workspace_id, page_name, ingested_at DESC);
```

**Write contract:** The single write entrypoint is `insert_page_revision` in `crates/sf-db/src/page_revision.rs`. Callers supply `workspace_id`, `page_name`, `content`, and `provenance`; the function inserts one row and returns `Ok(())`.

**Idempotency:** Each invocation appends a new revision row. Readers select the latest revision for a `(workspace_id, page_name)` pair by ordering on `ingested_at DESC`. Re-running the gardening step does not corrupt history — it appends a newer row that becomes the effective current revision.

**Migration prerequisite:** The `nexum.page_revisions` table must exist before `insert_page_revision` is called. The daemon's health gate applies all component migrations (including `0003_page_revisions.sql`) before sending `StartupResult::Ok`, so the table is guaranteed to exist for any in-process caller.

---

## Single-Instance Database Schema Layout

**Decision date:** 2026-05-30
**Status:** Accepted — full ADR in `docs/adr-schema-boundary.md` (closes #427)

### Decision

All Rust components (Sharp, Nexum, auth, and any future component) share **one Postgres instance** and use **namespaced schemas** within that instance — one PostgreSQL schema per component. There is no second Postgres process and no separate database per component.

Rejected alternatives:

| Option                                                | Why rejected                                                                                                                                                                                                                               |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| One shared `public` schema, all tables flat           | Table name collisions across components (`api_keys` appears in both Sharp and Nexum auth paths); migration ownership is ambiguous; RLS policies cannot be scoped per component without prefix conventions that are error-prone to enforce. |
| Separate Postgres database per component              | Cross-component joins require `dblink` or FDW, adding a network hop and precluding atomic transactions that span component boundaries; eliminates the join advantage of a single instance.                                                 |
| Second Postgres process (Nexum's AGE shim at `:5433`) | Non-conforming with the one-binary one-instance architecture decision. The AGE graph extension must run inside the primary instance as an in-instance extension, not as a separate server.                                                 |

### Schema namespace assignment

Each component owns exactly one PostgreSQL schema. All tables, indexes, sequences, and functions for that component live in its schema. No component may create objects in another component's schema.

| PostgreSQL schema | Owner component   | Tables (current)                                                                                                                                                           |
| ----------------- | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `nexum`           | Nexum             | `corpora`, `documents`, `document_versions`, `blocks`, `version_blocks`, `links`, `entities`, `relations`, `corpus_access`, `job_queue`, `project_nodes`, `page_revisions` |
| `auth`            | Auth (shared)     | `sessions`, `oauth_tokens`, `app_installations` (to be defined during auth port)                                                                                           |
| `orchestrator`    | Orchestrator      | `gardening_cursor`                                                                                                                                                         |
| `substrate`       | sf-db             | `backups`                                                                                                                                                                  |
| `forge`           | sf-db             | `changes`, `validation_runs`, `policies`, `runtime_signals`                                                                                                                |
| `public`          | sf-db (exception) | `workspaces` — the shared tenant root every component's `workspace_id` FKs against; the single deliberate exception to the one-schema-per-component rule                   |

**Schema creation is the first step of each component's migration sequence.** Migration runners call `CREATE SCHEMA IF NOT EXISTS <component>` before any `CREATE TABLE`.

**Sharp has no schema.** Sharp's one store is git (`crates/sharp/docs/git-backed-design.md` §14), so the seed creates no `sharp` schema (schema version 4). A database seeded before then keeps its `sharp` tables and their rows untouched: the seed neither creates nor drops them. The one exception is `runtime_signals`, which sf-db owns. The seed moves an existing `sharp.runtime_signals` into `forge` with `ALTER TABLE ... SET SCHEMA`, so its rows stay in place, and keys new rows by the commit id of the deployed change. `sf_db::runtime_signal` is its writer and reader. nexum reads one signal by id through `nexum::runtime_signal::find` (`crates/nexum/src/runtime_signal.rs`), so nexum links no `sf-db` (`nexum-off-sf-db`).

### Table naming convention

Within each schema, table names are unqualified (no prefix). The schema name provides the namespace. Cross-component SQL always uses fully qualified `<schema>.<table>` references.

```sql
-- Correct: qualified reference from an orchestrator query
-- Both tables carry workspace_id as the tenant key; join on that shared column.
SELECT e.workspace_id, e.step_name, pr.page_name
FROM   orchestrator.gardening_cursor   e
JOIN   nexum.page_revisions            pr ON pr.workspace_id = e.workspace_id;

-- Wrong: bare table name from outside the owning schema
SELECT * FROM blocks;  -- which schema? ambiguous — never do this cross-component
```

### Master seed

The appliance schema is one idempotent, convergent SQL program, `crates/sf-db/seed/schema.sql`, and one declared version, `SCHEMA_VERSION` in `crates/sf-db/src/migrate.rs`. It replaces the numbered per-component migration chain. The old files remain only as a test fixture in `crates/sf-db/tests/legacy_chain`.

- **A schema change is an edit to the seed**, plus a bump of `SCHEMA_VERSION`. It is not a new numbered file. A second schema migration needs a written justification.
- **Convergent.** The seed leaves an empty database, an already seeded one, and one built by the old chain in the same schema. `crates/sf-db/tests/seed_convergence.rs` proves it by diffing schema dumps, including a database cut mid-chain, and checks that no row is lost.
- **Schema only.** The seed never reads or rewrites row data. A column added to a table that already has rows gets its value from the column default, not from an `UPDATE`. Data moves belong to a background migration worker, which is not built yet.
- **Version in source.** The seed records its version in `schema_meta` in the same transaction as the schema. A database recorded at a newer version is refused before any statement runs. `check_schema_version` lets every versioned operation refuse a mismatch.
- **Before rollout, not at startup.** `superfield migrate` applies the seed, and the daemon health gate applies it after Postgres is healthy and before the server binds. It runs in one transaction under an advisory lock, so a failure leaves nothing behind.
- **Drops only when empty.** Nothing is dropped today. A future drop must check that the column or table is empty and abort the seed if it is not.

The seed is ordered by component dependency: **`sf-db → sf-auth → nexum → orchestrator`**, with the cross-cutting workspace-isolation policies after every table they cover exists. The old workspace-id threading step is not in the seed. It ran before any component table existed, so it changed nothing, and replaying it over an existing database would have added constraints a fresh database never had. The `workspace_id` columns come from the workspace-isolation section.

### Cross-component joins and RLS scoping

**Joins are cheap because all schemas live in the same instance.** A query can join `forge.runtime_signals` to `nexum.entities` to `orchestrator.gardening_cursor` in a single statement with no network round-trip. This is the primary motivation for the single-instance architecture.

**RLS policies are scoped per schema, and the database enforces them.** The workspace-isolation policies are real: `ENABLE` + `FORCE ROW LEVEL SECURITY` with full CRUD policies across the forge/nexum/auth tables, keyed on the `app.workspace_id` session variable. They live in one place, the workspace-isolation section of the master seed `crates/sf-db/seed/schema.sql`. The acceptance test is `crates/sf-db/tests/rls_workspace_isolation_integration.rs`. Owner decision, 23 October 2026: `nexum.relations` joins the isolation list (schema version 5), so it has forced row level security like the other nexum tables. No deployment holds rows with a NULL `workspace_id`, so nothing needs backfilling.

Each component's policies apply to its own schema tables only. `acquire_with_workspace_id()` begins a transaction. It sets `app.workspace_id` and the legacy `app.current_principal_id` with `SET LOCAL` semantics. The policies fire for every query in that transaction. The settings end with the transaction. A pooled connection never carries them to the next borrower. No handler calls the helper yet. The handlers call `acquire_workspace()`, which sets only the legacy variable. An unscoped connection sees no workspace-keyed rows. There `current_setting('app.workspace_id', true)` is NULL or empty, so the policies fail closed. A `superfield_admin` BYPASSRLS role lets migrations and background jobs touch every row.

**One track.** The appliance daemon applies the policies as the workspace-isolation section of the master seed. That section sits after every RLS-scoped schema in the seed, so RLS is applied last. It also ensures the `workspace_id` column on each target table before it enables RLS. On the running self-provisioning appliance, cross-workspace reads and writes are now denied by the database (issue #710). The old TypeScript migrator track was deleted with the `packages/*` tree. It ran as a Kubernetes Job. The appliance needs no container orchestration platform (PRD §9).

#### Sample cross-component query

The query below finds the deployments behind a workspace's production crashes, with the commit each one ran (cross-component traceability — illustrates the join model under the namespaced layout):

```sql
-- Join sf-db's runtime signals to the nexum projection of the same signals.
--
-- This runs inside a single Postgres session with no FDW or dblink.
-- Both schemas live in the same database on the same instance.

SELECT
    rs.commit_id                                    AS commit_id,
    d.properties ->> 'deployment_id'                AS deployment_id,
    rs.message                                      AS crash_message,
    rs.recorded_at                                  AS recorded_at
FROM   forge.runtime_signals  rs
JOIN   nexum.entities         s  ON s.type = 'runtime_signal'
                                AND s.properties ->> 'signal_id' = rs.id::text
JOIN   nexum.relations        r  ON r.source_id = s.id AND r.type = 'observed_on'
JOIN   nexum.entities         d  ON d.id = r.target_id AND d.type = 'deployment'
WHERE  rs.workspace_id = s.workspace_id
  AND  rs.signal_kind  = 'crash'
ORDER  BY rs.recorded_at DESC;
```

This query compiles and executes correctly under the namespaced schema layout. It would require `dblink` or FDW if the components lived in separate Postgres databases.

## Change Lifecycle and Validation Gate

The Change lifecycle state machine implements PRD US13 and Constraint §9 (the validation gate). Every proposed change traverses the PRD §6 lifecycle and cannot reach `merged` without a recorded passing validation run and any policy-required approval.

**States (PRD §6):**

```text
draft → validating → awaiting-approval → merged | rejected | abandoned
```

Legal transitions (terminal states — `merged`, `rejected`, `abandoned` — have no outgoing edges):

| From                | Allowed next states                          |
| ------------------- | -------------------------------------------- |
| `draft`             | `validating`, `abandoned`                    |
| `validating`        | `awaiting-approval`, `rejected`, `abandoned` |
| `awaiting-approval` | `merged`, `rejected`, `abandoned`            |

**Storage (`forge` schema, `crates/sf-db/seed/schema.sql`):**

- `forge.changes` — one row per change, carrying its current `state`. A `CHECK` constraint pins the legal state vocabulary at the database level.
- `forge.validation_runs` — validation runs recorded against a change (`queued → running → passed | failed`, PRD §6). A `passed` run is the merge precondition.

**Module:** `crates/sf-db/src/change.rs` owns the state machine. `ChangeState::transition(next, has_passing_validation)` is pure (no database) and enforces both the legal-transition graph and the validation gate: a `* → merged` edge is rejected with `ChangeError::ValidationGate` unless a passing validation run is recorded. `transition_change` persists a transition, deriving the `has_passing_validation` flag from the `forge.validation_runs` rows so the gate cannot be bypassed at the database layer.

**Read route:** `GET /studio/changes/{id}` (`crates/sf-serve/src/routes/change.rs`, auth-required) returns a change and its current state. Change-content generation is out of scope for this state machine and tracked separately; the policy risk evaluation it once deferred now lives in the policy engine below.

### Policy engine — autonomous vs approval

The Policy entity (PRD US4 and §3 — the Owner "sets policy: what risk level may ship without human review, and what requires sign-off") owns the autonomous-versus-approval decision the change-merge gate consults. It lives in `crates/sf-db/src/policy.rs` (entity + persistence) over `forge.policies` (created by the master seed, `crates/sf-db/seed/schema.sql`).

**Lifecycle:** a policy traverses `drafted → active → revised → retired` in the database vocabulary. PRD §6 names the first state "template selected" (policy is never authored from scratch); the DB's `drafted` maps to it — a certified template selected and tuned, not yet active. The legal-transition graph (`drafted → active | retired`, `active → revised | retired`, `revised → active | retired`, `retired` terminal) is enforced by `PolicyState::can_transition_to` / `PolicyState::transition`, which are pure (no database) and unit-testable in isolation; the same vocabulary is pinned by a `CHECK` constraint in the migration. Only an `active` policy governs changes (`PolicyState::is_governing`). A partial unique index (`policies_one_active_per_workspace_idx`) allows at most one active policy per workspace.

**Risk and the merge gate (PRD Constraint §9):** `RiskLevel` is a `0..=100` score for a change's blast radius, on the same scale as a policy's `risk_threshold`. `Policy::evaluate(risk)` is pure and total: it returns `MergeDecision::Autonomous` only when the policy is governing **and** permits autonomy **and** the change's risk is at or below the threshold; otherwise `MergeDecision::RequiresApproval`. The persisted merge-gate entrypoint `evaluate_change_against_active_policy` resolves the single `active` policy for a workspace and applies the identical rule, so the two paths agree by construction and the merge path cannot auto-ship a change above the active threshold. When **no** policy is `active`, the gate is **fail-closed**: every change requires approval, so a missing policy never silently grants autonomy. A change routed to `RequiresApproval` is what drives the lifecycle into `awaiting-approval` (and, in turn, the outbound approval notification below).

### AGE graph extension

The Apache AGE graph shim (`nexum/db/migrations/0001_age_shim.sql`) that previously required a second Postgres process on `:5433` has been removed. Graph traversal now runs on the primary Postgres instance using recursive CTEs over the `nexum.links` table.

**Decision:** Recursive CTEs over `nexum.links` rather than AGE-in-instance.

Apache AGE requires a patched Postgres build; the standard `postgres:16` image used throughout this stack does not ship it. Recursive CTEs over `nexum.links` deliver equivalent multi-hop traversal on any stock Postgres 14+ instance with no patched binary, no compose service, and no second port. AGE-in-instance remains the long-term option if Cypher query volume demands it, but recursive CTEs satisfy current parity and close the architectural gap.

The `crates/nexum/src/query.rs` module provides `graph_search` (a recursive CTE
over `nexum.links`) and the hybrid search that composes it. Integration tests in
`crates/nexum/tests/` verify multi-hop traversal against the testpg Postgres
instance.

---

## Outbound Notifications — `sf-notify`

PRD §7 requires alerting a human when a change awaits approval or a runtime signal demands attention. The `crates/sf-notify` crate is that outbound seam — it owns _delivery_, not the decision of _when_ to alert. The governance/policy layer decides a change should await approval (see §Policy engine) or that a signal is worth a human's attention, then calls the `Notifier`.

**Transport seam:** `NotificationChannel` is a `Send + Sync` transport trait returning a boxed future, mirroring the established trait-seam style elsewhere in the workspace (`sf_loop::agent::AgentExecutor`, `sf_db::provisioner::PostgresProvisioner`). Two implementations ship: `WebhookChannel` (the real transport) and `InMemoryChannel` (a test double that captures every dispatched `Notification` for assertions).

**Dispatcher (`Notifier`):** turns the two product triggers into `Notification`s:

- `Notifier::notify_awaiting_approval` — **always** dispatches. Reaching `awaiting-approval` (`sf_db::change::ChangeState::AwaitingApproval`) is itself the human-in-the-loop trigger, so there is no severity gate here.
- `Notifier::notify_signal` — dispatches **only** for high-severity signals (`SignalSeverity::is_high`, i.e. `High` or `Critical`). A `Low`/`Medium` signal is dropped at the channel so a flood of routine production noise never pages a human.

**Severity is a notification-layer concept, not a signal-store column.** `SignalSeverity` lives in `sf-notify`, not on sf-db's `forge.runtime_signals` table. A caller maps whatever it knows (signal kind, payload, policy verdict) to a `SignalSeverity` and passes it in; this keeps the channel decoupled from the signal store and is the only severity judgement the channel makes — richer routing belongs in the policy engine, not here.

---

## Systems-of-Record Connector Seam — `sf-connector`

PRD US18 / §7 ("read from systems of record") requires a new Superfield app to read data the enterprise already maintains in its existing systems of record (CRM, ERP, ticketing, …) _without modifying or replacing those systems_ (a PRD §Non-Goal). The `crates/sf-connector` crate defines that seam.

**Read-only by construction.** The `Connector` trait (`Send + Sync`) exposes only read verbs — `query`, `fetch`, and the introspection helpers `source_name` / `resources`. There is deliberately **no** `insert` / `update` / `delete` / `write` / `sync` method anywhere in the trait, so the read-only guarantee is structural rather than merely documented; a `connector_seam` test asserts the trait exposes only read methods so a write-shaped addition is caught at compile/test time. Reads are on demand: an app calls `query`/`fetch` when it needs data and the seam returns the rows it read.

**Per-workspace credentials.** `ConnectorCredentials` is scoped to exactly one workspace via `workspace_id` (keyed by `workspaces.id`, the same per-tenant key used across the substrate). There is no cross-workspace or global credential variant — a credential minted for workspace A can never be presented for workspace B, because the reference connector binds the credential's `workspace_id` at construction and the seam offers no way to retarget it. `CredentialKind` is a closed schema (`ApiKey`, `BasicAuth`, `OAuthBearer`) rather than an opaque blob, so the governance layer can reason about credential types per workspace without inspecting the secret material.

**Reference connector.** `InMemoryConnector` holds an immutable in-memory `FakeSource` table set and serves reads from it; it never mutates its backing source on any call. It is the connector used by tests and by component crates that need the seam without a live external system.

---

## Governed Embedding Standard

**Decision date:** 2026-05-31
**Status:** Accepted — closes #360

### Standard

| Property       | Value                                                               |
| -------------- | ------------------------------------------------------------------- |
| **Model**      | `sentence-transformers/all-MiniLM-L6-v2`                            |
| **Dimensions** | 384                                                                 |
| **Runtime**    | Local inference via `candle` (Rust, CPU/GPU) — no external API call |
| **Distance**   | Cosine similarity                                                   |
| **Index type** | HNSW (cosine) via pgvector                                          |

All vector columns across every store **must** use 384-dimensional vectors produced by this model. No other embedding model or dimensionality is permitted without a superseding architecture decision.

### Rationale

- Nexum has shipped `blocks.embedding vector(384)` with `sentence-transformers/all-MiniLM-L6-v2` as its production embedding layer. Standardising on the existing implementation avoids a re-embedding migration.
- Local inference via candle (Rust) keeps all vector production inside the one-binary boundary. No external API key, no network call, no vendor dependency at inference time.
- 384 dimensions provide adequate semantic resolution for document-block retrieval while keeping index size and query latency low.
- A single vector space means a Sharp episode can join semantically to a Nexum block in one SQL query, without coordinate-system translation.

Rejected alternatives:

| Option                                     | Why rejected                                                                                                                                           |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| OpenAI `text-embedding-3-small` (1536-dim) | External API dependency; breaks the one-binary constraint; costs per embedding; dimension mismatch with existing Nexum data requiring a full re-embed. |
| OpenAI `text-embedding-ada-002` (1536-dim) | Same objections as above.                                                                                                                              |
| A larger local model (768+ dim)            | Re-embedding all existing Nexum corpora; larger index; no demonstrated retrieval gain for code/document block workloads.                               |

### Model weights

Nexum makes no network call to embed. It does not download weights at runtime. `hf-hub` is not a dependency.

**Where the weights come from.** The weights are three files: `config.json`, `tokenizer.json`, and `model.safetensors`. They come from `sentence-transformers/all-MiniLM-L6-v2` at the revision in `models/embedding.lock`. `scripts/fetch-embed-weights.sh <dir>` installs them. This script is the only install path. Operators and developers run it once per host. The CI job has no egress, so `ci/Dockerfile` runs the script at image build time into `/opt/embed-weights` and sets `NEXUM_MODEL_DIR` to it. The download happens at install or image build time, never at runtime and never in a test.

**How nexum finds them.** The `NEXUM_MODEL_DIR` environment variable names the directory. `Embedder::new()` reads the three files from it. An unset variable is an error. A missing file is an error. There is no fallback to the network.

**How they are verified.** `models/embedding.sha256` pins each file by SHA-256. It is the one source of truth for the digests. It uses the `sha256sum` format.

- Nexum compiles the manifest into the binary. It reads each file into memory. It hashes those bytes with the `sha2` crate. It refuses a file whose digest differs. It then builds the model from the same bytes it hashed. A file cannot change between the check and the load.
- The install script checks the same manifest with `sha256sum --strict -c`. It fails if any file still differs after the fetch.
- The CI image copies the manifest and the lockfile before it runs the script, so a digest or revision change rebuilds that layer.

**Changing the weights.** A new revision needs a superseding decision, as the standard above says. Update the revision in `models/embedding.lock`. Replace the digests in `models/embedding.sha256`. Re-embed every corpus.

### Vector column inventory

Every vector column across all stores must match the governed standard. Current inventory:

| Component | Schema  | Table    | Column           | Declared dimension | Status                                                                                           |
| --------- | ------- | -------- | ---------------- | ------------------ | ------------------------------------------------------------------------------------------------ |
| Nexum     | `nexum` | `blocks` | `embedding`      | 384                | Conforming — HNSW cosine index live                                                              |
| Nexum     | `nexum` | `links`  | `edge_embedding` | 384                | Conforming — populated by `ai_link.rs` (`embed_edge` + INSERT); ANN search over it in `query.rs` |
| Sharp     | `sharp` | —        | —                | —                  | No vector columns yet; pgvector not installed                                                    |

When Sharp or any future component adds a vector column it **must** declare `vector(384)` and reference this section.

### Adoption rule for new stores

Any migration that introduces a vector column must:

1. Declare the column as `vector(384)`.
2. Add an HNSW cosine index: `CREATE INDEX … USING hnsw (col vector_cosine_ops)`.
3. Reference the governed model in a migration comment: `-- embedding model: sentence-transformers/all-MiniLM-L6-v2, 384-dim`.

---

## Sharp — Tier-1 Rust Semantic Merge

Sharp performs semantic merge for Rust source files using **rust-analyzer** as a subprocess (analogous to how `tsserver` is orchestrated for TypeScript). This is self-hosting-critical: Sharp must semantically merge its own and the stack's Rust source under the no-non-compiling-merge guarantee.

### Components (`crates/sharp`)

| Module                   | Role                                                                                                                                                       |
| ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `git_interop`            | Git import (SHA-1 keyed store) and linear-only export                                                                                                      |
| `rust_analyzer_client`   | LSP subprocess orchestrator — spawns `rust-analyzer`, performs the initialize handshake, and exposes `get_rename_locations(file, line, col, include_decl)` |
| `cargo_check`            | Structural verification gate — runs `cargo check --message-format=json` and parses compiler errors                                                         |
| `semantic_merge`         | Tier-1 merge algorithm — rename detection, 3-way textual baseline, cargo check gate                                                                        |
| `error`                  | Shared `SharpError` type                                                                                                                                   |
| `ast_equivalence`        | AST whitespace-equivalence via tree-sitter — two Rust source strings are "AST-equal" when their canonical token streams are byte-identical                 |
| `file_rename`            | File-level rename detection via Jaccard line-set similarity — pairs deleted/added files above a similarity threshold                                       |
| `git_canonical`          | Git-canonical object encoding/decoding — the shared `<kind> <size>\0<payload>` hash format for blobs, trees, commits, and tags                             |
| `hooks`                  | Pre-merge (and general) hooks — discovers and runs executables under `.sharp/hooks/<event>/`, treats non-zero exit as a merge veto                         |
| `oracle`                 | Tier-2 oracle scoring — classifies per-path conflicts between a candidate tree and oracle branches to prefer the most downstream-compatible merge          |
| `projections`            | Continuous speculative merge projections — lazily maintains always-up-to-date Tier-1 merge results for `(repo_id, branch_ref, target_ref)` pairs           |
| `semantic_merge_ts`      | Tier-1 semantic merge for TypeScript — drives `tsserver_bridge_client` for rename detection and propagation, then applies a 3-way textual baseline         |
| `tier1`                  | Unified Tier-1 merge driver — wires classification, file-rename redirection, symbol-rename propagation, whitespace-equivalence, oracle, and hook gate      |
| `tsserver_bridge_client` | `tsserver-bridge` subprocess harness — spawns the TypeScript bridge script, communicates over newline-delimited JSON-RPC 2.0 on stdio                      |
| `workspace`              | Working-tree primitives — snapshot a directory to SHA-256 blobs/trees and materialize a tree back to disk, using git-canonical header-prefixed ids         |

The Postgres modules `repo`, `episode`, `merge_flow` and `runtime_signal` are deleted, with `sqlx` and the `postgres` feature (`crates/sharp/docs/git-backed-design.md` §14). Episodes are git refs written by `task`. Runtime signals belong to sf-db. sf-loop calls `semantic_merge_rust` directly. `crates/sharp/docs/git-backed-design.md` §10 lists the modules of the git-backed binary.

### Merge algorithm (Tier-1)

1. **Rename detection** — for each file changed on "ours" relative to base, ask rust-analyzer (via `textDocument/references`) for the rename-location set of every symbol whose identifier changed. If the same symbol is renamed on "ours" and edited on "theirs", the rename wins and all reference locations are propagated.
2. **Textual baseline** — apply a 3-way line-level merge. The rename-aware pass resolves rename-vs-edit conflicts before the textual merge runs, so the textual merge is clean for renamed symbols.
3. **Verification gate** — run `cargo check` on the merged workspace. A non-zero exit → `SharpError::MergeRefused` with structured diagnostics. No merge that fails to compile reaches storage.

### rust-analyzer subprocess protocol

rust-analyzer speaks LSP (JSON-RPC 2.0) over stdin/stdout with `Content-Length` framing. The client:

1. Spawns `rust-analyzer` with `stdin/stdout` piped.
2. Sends `initialize` with `rootUri` set to the Cargo workspace root.
3. Waits for the `initialize` response, then sends `initialized`.
4. Sends `textDocument/didOpen` for each file to analyze.
5. Sends `textDocument/references` to enumerate rename locations.
6. Sends `shutdown` + `exit` when done.

The binary is located via `PATH` first, then `rustup which rust-analyzer` as a fallback.

### Self-hosting gate

Sharp manages Superfield's own Rust source (`crates/sharp`) as its primary dogfood repository. Any merge of Sharp's own code passes through the Rust semantic merge path, exercising the no-non-compiling-merge guarantee on production source.

1. **Onboarding** — the `crates/sharp` workspace is registered as a Sharp repo via `repo::init`.
2. **Merge routing** — every merge of Sharp's own Rust source passes through `semantic_merge_rust`, which orchestrates `rust-analyzer` for rename enumeration and `cargo check` for structural verification.
3. **Episode recording** — each merge opens an episode (`episode::open`), appends a `merge_result` event (renames propagated, files merged, compile gate outcome), then finishes the episode.

#### Test coverage

| Test                                               | What it proves                                                                   | Requires                                    |
| -------------------------------------------------- | -------------------------------------------------------------------------------- | ------------------------------------------- |
| `self_hosting_gate_semantic_merge_on_sharp_source` | Rename propagation + 3-way merge resolves rename-vs-edit cleanly on Sharp source | Nothing — pure Rust, runs in CI             |
| `self_hosting_gate_compile_gate_refuses_bad_merge` | Compile gate detects and refuses a non-compiling merge output                    | `cargo` on PATH                             |
| `self_hosting_gate_with_episode`                   | Full end-to-end: VCS store + episode recording + semantic merge                  | `DATABASE_URL`, applied migrations, `cargo` |

---

## Substrate Reliability

**Decision date:** 2026-06-02
**Status:** Closed — implemented in PR #423

### Recovery Objectives

| Metric                      | Target       | Notes                                                                    |
| --------------------------- | ------------ | ------------------------------------------------------------------------ |
| **RPO** (Recovery Point)    | ≤ 5 minutes  | WAL archiving interval; last archived segment defines the recovery point |
| **RTO** (Recovery Time)     | ≤ 15 minutes | Restore from daily base backup + replay WAL to the target LSN            |
| **Standby replication lag** | ≤ 30 seconds | Streaming replication to one hot standby                                 |
| **Base backup frequency**   | Daily        | `pg_basebackup` snapshot to durable object storage                       |

These are the minimum targets the shared Postgres instance must meet to satisfy the enterprise availability requirement in the PRD. They are the starting point; stricter targets require multi-region replication and are deferred until an enterprise deployment demands them.

### Architecture

The reliability stack has three layers:

1. **Streaming replication (hot standby)** — one synchronous or near-synchronous standby replica. The primary is configured with `wal_level = replica`, `max_wal_senders ≥ 2`, and `hot_standby = on` on the standby. Replication lag is monitored via `pg_stat_replication.replay_lag`. Standby lag ≤ 30 s is the alerting threshold.

2. **WAL archiving** — `archive_mode = on`; the `archive_command` copies each completed WAL segment to durable object storage (`gs://sf-wal-archive/<env>/` in the current deployment). Combined with the daily base backup, this enables point-in-time recovery to any LSN within the retention window (target: 7 days).

3. **Daily base backup** — a `pg_basebackup` job runs against the primary and writes a consistent filesystem snapshot to durable object storage (`gs://sf-backups/<env>/YYYY-MM-DD/` in the current deployment). Scheduling the job is owned by the appliance's execution environment — no external scheduler is a required dependency.

**The `gs://` targets are the vendor's development deployment, not the appliance contract.** An appliance runs entirely within the customer's trust boundary, so its backup target must be customer-local — a second disk or a customer-pointed S3-compatible endpoint, configured in Studio. The plan of record (adopted 2026-07-02, red-team review R-23) is appliance-managed backups: the daemon's loop owns scheduling, the no-op backup seam is replaced by an enforced health check that raises a high-severity signal when no recent backup event exists, and restore becomes a one-command `superfield restore` with periodic automated restore drills as a health metric.

### Restore Procedure

To recover the shared Postgres instance to time `T`:

1. Stop traffic to the primary.
2. Start a fresh Postgres instance with an empty `PGDATA` directory.
3. Restore the most recent daily base backup into `PGDATA`.
4. Set `restore_command` in `postgresql.conf` to fetch WAL segments from the archive (`gs://sf-wal-archive/<env>/%f`).
5. Set `recovery_target_time = 'YYYY-MM-DD HH:MM:SS'` (or `recovery_target_lsn`) to pin the target.
6. Start Postgres; it replays WAL until the target is reached, then enters normal mode.
7. Verify integrity: run the standard migration health check (`cargo run -p sf-cli -- db status`) and confirm the `schema_migrations` table is intact.
8. Restore traffic to the recovered primary.

Total elapsed time should be under the 15-minute RTO. Steps 3–5 (WAL fetch + replay) dominate; the 5-minute RPO bounds the maximum data loss.

### Seam: `SubstrateBackup`

The `sf-db` crate defines [`SubstrateBackup`] (`crates/sf-db/src/backup.rs`): a trait that operations tooling implements to record backup-completion events. The no-op stub [`NoopSubstrateBackup`] satisfies the interface in tests and in components that have not yet wired a real implementation.

A real implementation will:

1. Receive a [`BackupEvent`] from the backup job runner on successful `pg_basebackup` completion.
2. Insert a row into the `substrate.backups` table.
3. Expose the latest event via [`SubstrateBackup::latest`] for health check queries.

---

## Daemon Lifecycle

The Superfield daemon is a long-running background process that owns the local Postgres instance, runs the gardening loop engine, and serves the HTTP API. The CLI auto-spawns it on first use and communicates with it over a Unix socket. All implementation lives in `crates/sf-cli/src/daemon.rs` and `crates/sf-serve/src/loop_handle.rs`.

### State directory

All daemon runtime state lives under `~/.superfield/daemon/`:

| File              | Purpose                                                                                                             |
| ----------------- | ------------------------------------------------------------------------------------------------------------------- |
| `superfield.sock` | Unix stream socket for client RPCs (created after the health gate passes)                                           |
| `daemon.lock`     | `flock(2)` file used to serialise concurrent spawn attempts (thundering-herd prevention)                            |
| `daemon.json`     | JSON record of the running daemon (`pid`, `version`, `started_at`, `socket_path`); absent when no daemon is running |
| `daemon.log`      | All daemon and agent-step output; opened before `daemonize()` and dup2'd after so nothing is lost during the fork   |

The directory is created on first access (`fs::create_dir_all`). All files are owned by the user running the CLI; no root privileges are required.

### Auto-spawn flow

When the CLI receives any subcommand **except** `status`, `logs`, and `page`, it calls `connect_or_start_daemon()`:

1. **Pre-bind startup-notify socket** — the CLI creates a one-shot Unix stream socket (`~/.superfield/daemon/startup_notify.sock` or the path in `SF_STARTUP_NOTIFY`) and begins listening before the daemon process exists.
2. **Acquire flock** — `flock(daemon.lock, LOCK_EX)` blocks until the calling process is the sole holder. This serialises concurrent invocations and prevents a thundering herd of spawns.
3. **Check `daemon.json`** — if the file exists and the version matches, the daemon is already running; release the lock and connect.
4. **Version mismatch** — if `daemon.json` exists but records a different version, send SIGTERM to the old PID, remove `daemon.json`, and fall through to spawn.
5. **Spawn** — re-execute the current binary (`current_exe()`) with `SF_START_DAEMON=1` in the environment. The child detaches (double-fork / stdin+stdout+stderr redirected to `/dev/null`) and starts the serving layer.
6. **Wait up to 30 s** — the CLI blocks on the startup-notify socket for a `StartupResult` from the daemon. A 60-second wall-clock timeout is enforced by a background thread; expiry returns `DaemonError::StartupTimeout`.

### Startup-notify handshake

After the daemon process starts, it runs the full health gate before signalling the CLI:

1. Call `PostgresProvisioner::start` — provision the appliance-local Postgres instance and wait for `pg_isready` (max 60 s). With no externally-supplied `DATABASE_URL` this is `LocalPostgresProvisioner` (`initdb` into `~/.superfield/daemon/postgres`, `pg_ctl start`, `pg_isready` poll); when `DATABASE_URL` is set the daemon honours it and uses the no-op `TestProvisioner` (no local provisioning).
2. Run the migration runner (`sf_db::run_migrations`) against the now-live instance — applies every component schema in `sf-db → sf-auth → nexum → sharp → orchestrator` order, idempotently, tracked in `schema_migrations`. The final `orchestrator` entry creates `orchestrator.gardening_cursor`, so the gardening loop's resumable cursor exists before the loop starts.
3. Write `daemon.json` atomically (write to `.json.tmp`, then `rename`).
4. Bind `superfield.sock`.
5. Send `StartupResult` over the startup-notify socket — a 4-byte little-endian length followed by a bincode-encoded payload:

| Variant                    | Meaning                                                                         |
| -------------------------- | ------------------------------------------------------------------------------- |
| `Ok { version, addr }`     | Daemon fully ready; `addr` is the path to `superfield.sock`                     |
| `AddrInUse`                | Another daemon raced to the socket; caller should re-read `daemon.json`         |
| `Err { reason, log_path }` | Startup failed; `log_path` is the absolute path to `daemon.log` for diagnostics |

The CLI decodes the result and either proceeds (`Ok`) or surfaces the error to the user (`Err`).

### Version handshake

On every connect, the client and daemon exchange their semver version strings as the first RPC. If they differ:

1. The client sends a `Shutdown` RPC to the running daemon.
2. The daemon drains the `LoopHandle` (waits for the current gardening step to commit its cursor), stops Postgres, removes `daemon.json`, and exits cleanly.
3. The client waits for the `flock` on `daemon.lock` to cycle (the old daemon released it on exit), then re-spawns with the new binary.

This ensures the client and daemon always run the same binary version with no manual intervention.

### Shutdown

`superfield daemon stop` sends SIGTERM to the daemon PID recorded in `daemon.json`. The daemon's SIGTERM handler:

1. Calls `LoopHandle::drain()` — signals the gardening loop to finish its current step and stop accepting new ones. The daemon imposes a bounded drain timeout (default 30 s) and falls back to `LoopHandle::abort()` if the loop does not drain in time.
2. Calls `PostgresProvisioner::stop()` — flushes WAL, closes connections, and stops the local Postgres instance via `pg_ctl stop`.
3. Removes `daemon.json`.
4. Exits with code 0.

The `LoopHandle` and `PostgresProvisioner` seams are defined in `crates/sf-serve/src/loop_handle.rs` and `crates/sf-db/src/provisioner.rs` respectively.

### No idle timeout

The daemon runs until it receives SIGTERM (via `superfield daemon stop`) or is killed. There is no idle-timeout or inactivity shutdown. This matches the always-on appliance model: the gardening loop runs continuously, so an idle daemon is still actively working.

### Always-on logging

`daemon.log` is opened before the `daemonize()` call and dup2'd onto stdout and stderr immediately after forking, so no output is lost during the fork. All agent-step output — including stdout/stderr from subprocess calls and any panic backtraces — is captured in this file. The `status` and `logs` subcommands read it without requiring the daemon to be running.

### Foreground / container mode

Setting `SF_NO_DAEMON=1` suppresses `daemonize()`. The CLI still re-executes the binary with `SF_START_DAEMON=1` but the child runs in-process (no fork, no detach, stdio unchanged). This is the intended mode for containers and CI where process supervision is handled externally. The startup-notify handshake still runs; the only difference is that the serving layer occupies the foreground process.

### Seam: PostgresProvisioner

`crates/sf-db/src/provisioner.rs` defines the [`PostgresProvisioner`] trait — the interface through which the daemon owns the local Postgres lifecycle without coupling the `sf-db` crate to any specific runtime.

| Method         | Contract                                                                                               |
| -------------- | ------------------------------------------------------------------------------------------------------ |
| `start`        | Ensure Postgres is running and `pg_isready` passes (max 60 s); idempotent — no-op if already running   |
| `stop`         | Stop the instance cleanly after the gardening loop has drained; idempotent — no-op if already stopped  |
| `database_url` | The `DATABASE_URL` the provisioner stood up, or `None` (then the daemon falls back to the environment) |

The real implementation, `LocalPostgresProvisioner`, stands up an appliance-local Postgres with no Docker, no root, and no network database (PRD Constraint §9 self-sufficiency): it runs `initdb` into a durable data directory (`~/.superfield/daemon/postgres`) if absent, starts the instance with `pg_ctl start` bound to `127.0.0.1` with the Unix socket directory pointed at the data dir, polls `pg_isready` until the health gate passes, and ensures the application database exists. It reports the loopback URL via `database_url`. Tests and crates that do not own provisioning — and the path where `DATABASE_URL` is supplied externally — use [`TestProvisioner`], a no-op that returns `Ok(())` and `database_url() == None`.

`LocalPostgresProvisioner` carries several robustness details worth noting: it starts the server detached with `pg_ctl -l <logfile>` and nulled stdio to avoid the pipe deadlock a foreground detached child would otherwise hit; it guards database creation with a `pg_database` lookup via `psql` (rather than `createdb`) so a fresh-cluster race does not error; and it auto-discovers the Postgres binaries via `detect_pg_bin_dir`, which finds Debian/Ubuntu versioned bin directories (`/usr/lib/postgresql/<ver>/bin`) when `initdb`/`pg_ctl` are not on `PATH`. `with_bin_dir` names another directory, and `with_env` adds variables to every Postgres program it runs without touching the daemon's own environment. Its tests use both to run the pinned pgvector image's programs from melt testpg ("How a test gets a database" above).

The daemon calls `start` during the health gate (before sending `StartupResult::Ok`) and `stop` after `LoopHandle::drain()` completes on shutdown. The boot orchestration (`provision → wait healthy → migrate → serve`) lives in `crates/superfield/src/boot.rs::health_gate`, which surfaces provisioning and migration failures as distinct `BootError` variants so a failure at either gate aborts boot non-zero without binding the HTTP server.

### Seam: LoopHandle

`crates/sf-serve/src/loop_handle.rs` defines the [`LoopHandle`] trait — the interface through which the daemon controls the gardening loop engine during graceful shutdown and version-mismatch restart. The trait lives in `sf-serve` because the HTTP layer owns the daemon lifecycle. The HTTP layer does not currently expose a drain route; draining is triggered via the daemon lifecycle (SIGTERM → drain → exit).

| Method  | Contract                                                                                                                                            |
| ------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `drain` | Signal the loop to finish its current gardening step, commit the cursor, and stop accepting new steps; resolves when the loop has stopped cleanly   |
| `abort` | Cancel any in-flight step immediately (`tokio::task::JoinHandle::abort()`); used when the daemon needs to exit without waiting for the current step |

Callers of `drain` should impose an external timeout (30 s) and fall back to `abort` if the loop does not drain in time. The trait does not enforce a timeout internally.

Tests and phase crates use [`NoopLoopHandle`] — a no-op stub that returns `Ok(())` from both methods immediately.

---

## Gardening Loop Engine

The gardening loop is the continuous background worker that keeps the workspace's knowledge base current. It cycles through nine steps in a fixed order, calling the LLM for each step. Six steps write the result as a `nexum.page_revisions` row; `IntentSpecInference` writes a `spec-delta-proposal` page revision only when runtime signals are present in sf-db's `forge.runtime_signals` (otherwise it no-ops and the cursor still advances); `ProjectGraphDerive` instead writes project-graph Feature/Issue nodes; the final step (`CodeChangeProposal`) emits a validated code-change candidate through the Sharp semantic-merge gate. After a full pass it pauses 60 seconds before repeating. A daemon crash is safe: the loop resumes from the last committed cursor step rather than restarting from the beginning.

Source: `crates/sf-loop/src/lib.rs`

### GardeningLoop::start()

```rust
pub fn start(
    pool: sqlx::PgPool,
    config: LoopConfig,
    executor: Arc<dyn AgentExecutor>,
) -> GardeningLoopHandle
```

Spawns the background Tokio task and returns a `GardeningLoopHandle`. On the running daemon path this handle is real: `crates/superfield/src/daemon_runtime.rs` (`boot_loop`) starts the loop via `GardeningLoop::start_observed`, stores the returned `Arc<dyn LoopHandle>`, and the shutdown sequence calls `drain()` (falling back to `abort()` if drain fails) before taking the appliance down — see §Seam: LoopHandle. `NoopLoopHandle` is retired on the running path and survives only as a test/phase double (#671).

`LoopConfig` is built from environment variables via `LoopConfig::from_env()`:

| Field            | Env var           | Default                                 |
| ---------------- | ----------------- | --------------------------------------- |
| `workspace_id`   | `WORKSPACE_ID`    | random UUID                             |
| `blueprint_path` | `BLUEPRINT_PATH`  | `blueprint/rules/graph.yaml`            |
| `llm_api_key`    | `SF_LLM_API_KEY`  | empty string                            |
| `llm_endpoint`   | `SF_LLM_ENDPOINT` | `https://api.anthropic.com/v1/messages` |
| `llm_model`      | `SF_LLM_MODEL`    | `claude-haiku-4-5-20251001`             |

### GardeningStep variants

Defined in `crates/sf-loop/src/steps/mod.rs` as `STEP_ORDER`:

| #   | Variant                | Cursor name             | Output page           | Description                                                                                                                                                                                                                                                                                                                                                                            |
| --- | ---------------------- | ----------------------- | --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | `StrategyResearch`     | `strategy_research`     | `strategy`            | Web research on company strategy → "strategy" page revision                                                                                                                                                                                                                                                                                                                            |
| 2   | `PrdReconcile`         | `prd_reconcile`         | `prd`                 | Reconcile PRD against strategy research → "prd" page revision                                                                                                                                                                                                                                                                                                                          |
| 3   | `TechnicalResearch`    | `technical_research`    | `technical`           | Research technical implementation options → "technical" page revision                                                                                                                                                                                                                                                                                                                  |
| 4   | `ArchitectureProposal` | `architecture_proposal` | `architecture`        | Derive architecture from PRD + technical + Blueprint rules                                                                                                                                                                                                                                                                                                                             |
| 5   | `PlanProposal`         | `plan_proposal`         | `plan`                | Derive implementation plan from architecture → "plan" page revision                                                                                                                                                                                                                                                                                                                    |
| 6   | `IntentSpecInference`  | `intent_spec_inference` | `spec-delta-proposal` | Read `forge.runtime_signals` through `sf_db::fetch_recent_runtime_signals` (sf-db owns the table; the loop links no Sharp code for it), compare actual usage to stated intent (`prd`/`plan`), and propose a spec delta → `spec-delta-proposal` page revision. No-ops (writes nothing) when there are no signals. Never auto-applied — a human confirms or corrects it (#709, PRD US6). |
| 7   | `HolisticReconcile`    | `holistic_reconcile`    | (all five)            | Re-read all five pages and propagate consistency changes                                                                                                                                                                                                                                                                                                                               |
| 8   | `ProjectGraphDerive`   | `project_graph_derive`  | (project graph)       | Derive Feature/Issue project-graph nodes from `plan`/`prd`/`strategy` knowledge → `nexum.project_nodes` via `insert_issue`/`insert_feature` (not a page revision)                                                                                                                                                                                                                      |
| 9   | `CodeChangeProposal`   | `code_change_proposal`  | (source diff)         | Select an open node, ask the agent for a source diff, and gate it through the Sharp semantic-merge + `cargo check` gate (`sharp::semantic_merge::semantic_merge_rust`, no database); a non-compiling proposal is refused and discarded, never stored (#706)                                                                                                                            |

### AgentExecutor trait

```rust
pub trait AgentExecutor: Send + Sync {
    fn run<'a>(&'a self, req: AgentRequest) -> BoxFuture<'a, Result<AgentResponse, AgentError>>;
}
```

Every step calls `AgentExecutor::run` (except `IntentSpecInference` on its no-op path, when no runtime signals exist). For the page-authoring steps the response `content` is stored as page revision content; for `ProjectGraphDerive` the `content` is parsed into Feature/Issue nodes and written to the project graph instead; for `CodeChangeProposal` the `content` is a source diff gated through the Sharp semantic-merge flow. `AgentRequest` carries a `system` prompt and a `user` prompt. `AgentResponse` returns `content` and `provenance` (metadata tag).

Two implementations are provided:

- **`LlmAgentExecutor`** — real implementation. POSTs to `SF_LLM_ENDPOINT` using `SF_LLM_API_KEY` and `SF_LLM_MODEL`. When `SF_OTEL_DISABLED=1` or the API key is empty, all outbound HTTP is skipped and a canned response is returned (safe for CI).
- **`FixtureAgentExecutor`** — deterministic test double. Returns a fixed `AgentResponse` for every call and exposes a `call_count()` counter for test assertions.

Source: `crates/sf-loop/src/agent.rs`

### First-run LLM credential

A fresh appliance ships **no** LLM credential — `SF_LLM_API_KEY` defaults to the empty string (see the `LoopConfig` table above). Without a credential the gardening loop and the studio agent (`WS /studio/ws`) silently degrade to the deterministic `FixtureAgentExecutor`: the loop gardens placeholder content and the agent answers canned echoes. Fixtures are the intended path for CI/tests **only** — never the intended first-run production state (#714).

**First-run step.** To make the appliance do real work, the operator supplies a credential before (or while) the daemon runs:

```bash
export SF_LLM_API_KEY="sk-ant-…"   # operator-supplied; never shipped with the appliance
# optional overrides:
export SF_LLM_ENDPOINT="https://api.anthropic.com/v1/messages"
export SF_LLM_MODEL="claude-haiku-4-5-20251001"
superfield daemon start
```

The appliance does **not** ship a default key and has no secrets-management backend — supplying the credential is an explicit operator action.

**Credential state.** `sf_loop::LlmCredentialState` (`Configured` / `Unconfigured`) is derived from the key via `LoopConfig::credential_state()`:

- `Configured` (non-empty key) → `superfield::daemon_runtime::build_executor` selects the real `LlmAgentExecutor` (`select_executor_kind` → `ExecutorKind::Llm`); `sf_serve::StudioAgent::is_llm_configured()` is `true`, so the studio agent POSTs to the LLM.
- `Unconfigured` (empty/whitespace key) → the deterministic `FixtureAgentExecutor` / studio fixture reply.

**Explicit boot surfacing.** On boot the daemon calls `daemon_runtime::report_credential_state`, which publishes `LlmCredentialState::boot_message()` to the orchestrator log stream (so the control panel shows the state) and, when unconfigured, prints it to stderr. The banner carries **only** the configured/unconfigured _state_ — the key value is never logged, printed, or persisted.

Source: `crates/sf-loop/src/lib.rs` (`LlmCredentialState`), `crates/superfield/src/daemon_runtime.rs` (`build_executor`, `select_executor_kind`, `report_credential_state`), `crates/sf-serve/src/agent.rs` (`StudioAgent::is_llm_configured`).

### BlueprintRules

```rust
pub fn load(path: &Path) -> Result<BlueprintRules, BlueprintError>
pub fn query(&self, keywords: &[&str]) -> String
```

`BlueprintRules::load` reads `blueprint/rules/graph.yaml` once at loop startup. The file is a YAML mapping of rule-name to rule-body. If the file is missing or unreadable, `run_loop` falls back to `BlueprintRules::empty()` (no rules) with a warning log rather than aborting. **This fail-open fallback is a documented defect** against the ratified fail-closed decision (2026-07-02, red-team review R-03): the planned remediation makes a missing or unparseable rule graph a **boot failure**, with Blueprint-conformance verdicts recorded per change in `forge.validation_runs` (see §Superfield Blueprint, Governance decision).

`query(keywords)` filters the rule mapping to entries whose key or body contains any of the given keywords. If `keywords` is empty it returns all rules. Used by the `ArchitectureProposal` step to inject relevant architectural constraints into the LLM prompt.

Source: `crates/sf-loop/src/blueprint.rs`

### Cursor resume

The loop's resumable position is stored in `orchestrator.gardening_cursor` (one row per workspace). The table is created by the orchestrator part of the master seed (`crates/sf-db/seed/schema.sql`, #762 — see §Master seed), with the schema and table names unchanged.

```rust
// Commit after a step succeeds:
commit_cursor(&pool, workspace_id, step.name()).await?;

// Load on startup to find the resume index:
let last_step: Option<String> = load_cursor(&pool, workspace_id).await?;
```

`commit_cursor` issues an `INSERT … ON CONFLICT DO UPDATE` (upsert) with the step's canonical name and a `updated_at` timestamp. `load_cursor` reads it back as `Option<String>`. On restart, the loop finds `last_step` in `STEP_ORDER` and resumes from the next index — skipping all already-completed steps in the current pass.

Source: `crates/sf-loop/src/cursor.rs`

---

## HTTP Routes

The daemon serves a single HTTP API over TCP (default bind `0.0.0.0:7000`). All source lives in `crates/sf-serve/src/routes/`. The Unix socket at `~/.superfield/daemon/superfield.sock` is used exclusively for CLI-to-daemon RPC (startup-notify and shutdown); the HTTP routes below are served over the TCP listener.

### Authentication model

An operator issues session tokens on the host with `superfield session issue <ws-id> <uid> <role>`. That command needs the database credential. It is the only verified credential the Forge has today. The HTTP API has no login path. It has no password store and no passkey ceremony. So `POST /api/auth/session` and `POST /api/auth/register` refuse every request with `403 Forbidden`. They once minted a session, or an Owner, for any caller. A real login path belongs to the planned move onto melt-auth.

The database never holds a bearer token. `auth.sessions` stores only `token_hash`, the SHA-256 of the token's 16 bytes. `sf_auth::session::hash_token` computes it with the `sha2` crate. After a row is found by its hash, the stored hash is compared again in constant time with the `subtle` crate. Schema version 3 of the master seed drops the old plaintext `token` column. It aborts while any plaintext session row remains.

Session tokens are accepted as:

- `X-Session-Token: <uuid>` request header, or
- `session` or `superfield_auth` cookie.

The auth middleware validates the token against `auth.sessions` and injects an `AuthContext` extension (workspace UUID + user UUID + role) into every request. Routes marked "Required" return `401 Unauthorized` without a valid token; routes marked "None" are unauthenticated for milestone 1 (localhost-only).

The `role` carried by the `AuthContext` is one of seven implemented roles (`owner`, `requestor`, `steerer`, `collaborator`, `agent`, `auditor`, `viewer`; the legacy `admin`/`member` names map onto `owner`/`collaborator`) — seven of PRD §3's **nine**: **Administrator** and **Partner operator (MSP/VAR)** have no auth-role mapping yet, and the PRD §7 partner fleet-management surface is unbuilt and has no route representation here (it is control-plane-only by decision — 2026-07-03 open-tensions review, D-2). On top of authentication, protected routes enforce **route-level authorization** in `sf_serve::authz`: write routes are gated by `require_write` (the read-only `auditor` and `viewer` roles receive `403 Forbidden`), and Owner-only governance routes — starting/stopping the autonomous loop — are gated by `require_owner` (every non-Owner role receives `403`). The read-only **auditor query surface** (`/studio/audit/*`, `crates/sf-serve/src/routes/auditor.rs`) is gated tighter still: it is granted to exactly `Role::Auditor` (the compliance reviewer) and `Role::Owner`, with every other role — including the read-only `viewer` and all read/write roles — denied `403` (#719). These gates run after the auth middleware and complement the per-schema RLS policies that isolate workspace data at the database.

### Route table

| Method       | Path                            | Auth                     | Handler module | Description                                                                                                                                                                                                                                                                                                                                                                           |
| ------------ | ------------------------------- | ------------------------ | -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET`        | `/health`                       | None                     | `lib`          | Unauthenticated liveness probe — returns `{"status":"ok"}` for load balancers and E2E setup                                                                                                                                                                                                                                                                                           |
| `GET`        | `/api/auth/health`              | None                     | `auth`         | Liveness probe — always returns `{"status":"ok"}`                                                                                                                                                                                                                                                                                                                                     |
| `POST`       | `/api/auth/session`             | Refused                  | `auth`         | Always `403`. The HTTP API cannot verify a credential. Sessions come from `superfield session issue`                                                                                                                                                                                                                                                                                  |
| `DELETE`     | `/api/auth/session/{token}`     | None                     | `auth`         | Revoke an existing session token (idempotent, 204)                                                                                                                                                                                                                                                                                                                                    |
| `POST`       | `/api/auth/register`            | Refused                  | `auth`         | Always `403`. It once created an Owner with no password check                                                                                                                                                                                                                                                                                                                         |
| `GET`        | `/api/status`                   | Required                 | `api`          | Authenticated liveness probe — echoes workspace/user/role                                                                                                                                                                                                                                                                                                                             |
| `GET`        | `/api/me`                       | Required                 | `api`          | Current principal identity + RLS session-variable verification                                                                                                                                                                                                                                                                                                                        |
| `GET`        | `/studio/status`                | Required                 | `studio`       | Studio mode flag + auth context (browser UI health check)                                                                                                                                                                                                                                                                                                                             |
| `GET`        | `/studio/issues`                | Required                 | `studio`       | List project-graph nodes (Issues and Features) (#672)                                                                                                                                                                                                                                                                                                                                 |
| `POST`       | `/studio/issues`                | Required                 | `studio`       | Create an Issue node and optional child Features (#672)                                                                                                                                                                                                                                                                                                                               |
| `POST`       | `/studio/issues/update`         | Required + write         | `studio`       | Update an Issue/Feature's state and/or title (#672); `require_write` → `403` for `auditor`/`viewer` (#711)                                                                                                                                                                                                                                                                            |
| `POST`       | `/studio/steer`                 | Required + write         | `studio`       | Steer/redirect work on a Feature or Issue (#672); `require_write` → `403` for `auditor`/`viewer` (#711)                                                                                                                                                                                                                                                                               |
| `POST`       | `/studio/docs`                  | Required                 | `ingest`       | Author or upload a document and run the ingest pipeline (#673)                                                                                                                                                                                                                                                                                                                        |
| `GET`        | `/studio/docs`                  | Required                 | `ingest`       | List the ingested documents for the workspace (#673)                                                                                                                                                                                                                                                                                                                                  |
| `GET`        | `/studio/docs/{file}`           | Required                 | `ingest`       | Return one document's reconstructed markdown (#673)                                                                                                                                                                                                                                                                                                                                   |
| `GET`        | `/studio/audit/decisions/{id}`  | Required + Owner/Auditor | `auditor`      | Read-only causal chain for a decision/change: `decision → error → session → user → requirement → code`, projected from the property graph via `nexum::decision_to_requirement_chain`. Gated to `Role::Auditor`/`Role::Owner`; every other role (including `viewer`) gets `403`. Sparse causal data returns `200` with a `causal: null` / `missing_hops` envelope, not an error (#719) |
| `GET`        | `/studio/cluster/events`        | Required                 | `cluster`      | SSE stream of cluster-status transitions driving the live-preview reload. A **continuous health poller** (`crates/superfield/src/daemon_runtime.rs`, #715) observes the preview workload on a bounded interval and publishes a transition only on change, so a mid-session `restarting→healthy` flip after a rebuild IS pushed in production                                          |
| `WS`         | `/studio/ws`                    | Required                 | `ws`           | Agent-chat WebSocket; per `turn`/`steer` frame streams the product agent's reply as one or more `chunk` frames terminated by a `done` frame, emitting an `error` frame on failure. Real in-process agent runtime via `StudioAgent` (#687, PR #699; scout seam #695)                                                                                                                   |
| `GET`        | `/studio/deploy/envs`           | Required                 | `deploy`       | Discovered deploy environments (#674)                                                                                                                                                                                                                                                                                                                                                 |
| `GET`        | `/studio/deploy/doctor/{env}`   | Required                 | `deploy`       | Pre-deploy readiness checks for an env (#674)                                                                                                                                                                                                                                                                                                                                         |
| `GET`/`POST` | `/studio/deploy/secrets/{env}`  | Required                 | `deploy`       | Secret-presence checks per env (`POST` re-runs the checks) (#674)                                                                                                                                                                                                                                                                                                                     |
| `GET`        | `/studio/deploy/ci`             | Required                 | `deploy`       | Recent CI deploy runs (#674)                                                                                                                                                                                                                                                                                                                                                          |
| `GET`        | `/studio/deploy/migration-log`  | Required                 | `deploy`       | SSE migration log tail (#674)                                                                                                                                                                                                                                                                                                                                                         |
| `GET`        | `/studio/deploy/rollback-log`   | Required                 | `deploy`       | SSE rollback log tail (#674)                                                                                                                                                                                                                                                                                                                                                          |
| `POST`       | `/studio/deploy/rollback/{env}` | Required                 | `deploy`       | Begin a rollback; returns a job id (#674)                                                                                                                                                                                                                                                                                                                                             |
| `GET`        | `/orchestrator/status`          | Required                 | `orchestrator` | Live daemon process status — process state, PID, uptime, and reachability (#674)                                                                                                                                                                                                                                                                                                      |
| `GET`        | `/orchestrator/logs`            | Required                 | `orchestrator` | SSE stream of live daemon log lines (#674)                                                                                                                                                                                                                                                                                                                                            |
| `POST`       | `/orchestrator/start`           | Required + Owner         | `orchestrator` | Start the loop; transitions process state to `running` (#674); `require_owner` → `403` for every non-Owner role (#711)                                                                                                                                                                                                                                                                |
| `POST`       | `/orchestrator/stop`            | Required + Owner         | `orchestrator` | Stop the loop; clears slots and drains a real `LoopHandle` if installed (#674); `require_owner` → `403` for every non-Owner role (#711)                                                                                                                                                                                                                                               |
| `GET`        | `/analytics/loops`              | Required                 | `orchestrator` | Per-loop health for the plan/dev/doc lanes. The gardening loop maps each step to a `plan`/`dev`/`doc` lane and records per-lane ticks, so all three lanes report live health (#712)                                                                                                                                                                                                   |
| `GET`        | `/analytics/slots`              | Required                 | `orchestrator` | Active work slots driving the Orchestrator cards. The gardening loop publishes a real `WorkSlot` per running step, carrying an accumulating `costUsd` field (#712)                                                                                                                                                                                                                    |
| `GET`        | `/analytics/check-runs`         | Required                 | `orchestrator` | Non-stream CI check-runs for one commit: `?sha=<sha>` returns the `{ checkRuns: [...] }` envelope (`CheckRunsResponse`) that `TurnTimeline.tsx` and `VisualDiffPanel.tsx` poll. **Producerless in v0**: the check-run producer (A7) is a separate feature, so the envelope is well-formed but `checkRuns` is always empty for now (#713)                                              |
| `GET`        | `/analytics/check-runs/stream`  | Required                 | `orchestrator` | SSE stream of CI/check-run events. The gardening loop emits a real check-run event per step completion (#712). The UI also polls the non-stream `GET /analytics/check-runs?sha=` (`TurnTimeline.tsx`, `VisualDiffPanel.tsx`), which now has a backend route (#674, #713)                                                                                                              |
| `GET`        | `/pages/project`                | None                     | `pages`        | Project management graph rendered as markdown                                                                                                                                                                                                                                                                                                                                         |
| `GET`        | `/pages/{name}`                 | None                     | `pages`        | Named knowledge-base page as markdown (`prd`, `architecture`, `plan`, `strategy`, `technical`)                                                                                                                                                                                                                                                                                        |

### Route module layout

```
crates/sf-serve/src/routes/
├── mod.rs          — module declarations and route-table doc comment
├── auth.rs         — /api/auth/* (public — session revoke; issuance and register refused with 403)
├── api.rs          — /api/* (auth required — app API)
├── studio.rs       — /studio/* (auth required — control-panel API: status, issues, steer) (#672)
├── orchestrator.rs — /orchestrator/*, /analytics/* (auth required — control + loop/slot analytics + SSE) (#674)
├── deploy.rs       — /studio/deploy/* (auth required — env/doctor/CI + rollback/migration logs) (#674)
├── cluster.rs      — /studio/cluster/* (auth required — cluster-status SSE for live preview) (#675)
├── ingest.rs       — /studio/docs* (auth required — knowledge ingest/docs API) (#673)
├── auditor.rs     — GET /studio/audit/* (auth required, Owner/Auditor only — read-only decision-trace API) (#719)
├── project.rs      — empty no-op router; the project-graph handlers it once seamed for landed in studio.rs (#672)
├── ws.rs           — WS /studio/ws (auth required — agent-chat WebSocket: chunk/done/error frames) (#687)
└── pages.rs        — /pages/* (unauthenticated for milestone 1)
```

### Notes

- **`/health` is a bare liveness probe, not a readiness check** — the handler verifies nothing beyond the process serving HTTP. Readiness comes from boot ordering rather than the route: the TCP listener binds only after the health-gated boot completes **and** the gardening loop has started (Postgres accepting connections, all migrations applied — see §Daemon Lifecycle and `boot.rs::health_gate` — plus the loop task spawned with its real `LoopHandle` installed in `AppState`: `daemon_runtime::boot_loop` runs before the bind in `run_as_daemon`, `crates/superfield/src/main.rs`). A reachable `/health` therefore implies all three gates passed at startup — the same three bullets milestone-1.md §4.5 lists, including its loop-registration bullet, which this boot order backs. It does not re-verify them per request; milestone-1.md's readiness description refers to this bind-after-boot guarantee, not to per-request checks.
- `/pages/project` uses `sf_db::fetch_project_page` — a recursive CTE traversal over `nexum.project_nodes` and `nexum.links`. All other `/pages/{name}` routes use `sf_db::fetch_page_content` against `nexum.page_revisions`.
- Authentication on `/pages/*` is explicitly deferred for milestone 1; the route is expected to be reachable only from localhost during this phase.
- The `/orchestrator/status` route returns live process state read from `crates/sf-serve/src/orchestrator_state.rs` (`OrchestratorState`) rather than hardcoded nulls; `apiReachable` is `true` whenever the handler runs (the request reached the server), so the control panel's connection indicator reflects real reachability (#674).
- **Analytics producers are wired from the gardening loop (#712).** Running with an observer, the loop publishes a real `WorkSlot` per step (with an accumulating `costUsd` derived from the agent executor's reported cost), records per-lane (`plan`/`dev`/`doc`) ticks so `/analytics/loops` reports live health on all three lanes, and emits a check-run event per step completion on `/analytics/check-runs/stream`. The cost source is the `AgentExecutor` (`LlmAgentExecutor` derives it from token usage; `FixtureAgentExecutor` returns a fixed non-zero cost). The non-stream `GET /analytics/check-runs?sha=` route remains unbacked (out of scope for #712).
- **`/studio/cluster/events` is driven by a continuous health poller (#715).** Beyond the once-at-boot seed, a bounded-interval poller (`run_cluster_status_poller` in `crates/superfield/src/daemon_runtime.rs`) observes the preview workload's health off the shared supervisor and publishes a `cluster-status` transition only when the mapped status changes, so a mid-session `restarting→healthy` flip after a rebuild is pushed to the stream and drives the control-panel `IframePanel` reload without a manual refresh.
- The `/studio/docs` ingest pipeline routes control-panel authoring into a dedicated **`web` corpus** — the canonical control-panel authoring corpus — kept separate from the CLI's `seed` corpus. The BERT embedder is loaded once per process via an `OnceCell` (`crates/sf-serve/src/routes/ingest.rs`) and shared across requests rather than reloaded per call.
- Static browser assets are served from a configurable directory (`CONTROL_ASSETS_DIR`) mounted at the root; the asset-serving layer is composed on top of the API router in `crates/sf-serve/src/lib.rs`.

---

## CLI — Command Surface

The `superfield` binary (`crates/superfield/src/main.rs`) is the single entrypoint for all CLI operations. Commands are parsed by `sf_cli::parse` (`crates/sf-cli/src/lib.rs`) and dispatched to the appropriate module.

### Subcommand reference

| Subcommand                                                | Module               | Requires daemon | Description                                                                                                                                     |
| --------------------------------------------------------- | -------------------- | --------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `superfield serve [--bind <addr>] [--session-ttl <secs>]` | `sf_serve`           | No              | Start the HTTP server in the foreground (default: `0.0.0.0:7000`)                                                                               |
| `superfield daemon stop`                                  | `sf_cli::daemon`     | Yes             | Send SIGTERM to the daemon; waits for clean exit (max 30 s)                                                                                     |
| `superfield status`                                       | `sf_cli::daemon`     | No              | Show daemon status from `daemon.json`; exits 1 if not running                                                                                   |
| `superfield logs`                                         | `sf_cli::daemon`     | No              | Tail `daemon.log`; exits 1 if daemon not running                                                                                                |
| `superfield page <name>`                                  | `sf_cli::page`       | No              | Fetch a named page from Nexum and print as markdown; exits 1 if daemon not running                                                              |
| `superfield garden <file...> [--workspace-id <uuid>]`     | `sf_cli::garden`     | Yes             | Ingest markdown files into the Nexum knowledge graph                                                                                            |
| `superfield session issue <ws-id> <uid> <role>`           | `sf_cli::operator`   | Yes             | Issue a session token (`role`: `owner`, `requestor`, `steerer`, `collaborator`, `agent`, `auditor`, `viewer`; legacy `admin`/`member` accepted) |
| `superfield episode start\|touch\|finish\|drift\|list`    | `sf_cli::agent`      | No              | Record an agent task as Sharp episode refs in a git repository (`--repo <path>` or the current directory); no database                          |
| `superfield deploy validate <config-json>`                | `sf_deploy`          | No              | Validate a deploy target config (no I/O)                                                                                                        |
| `superfield deploy ship <config-json> <path>`             | `sf_deploy`          | No              | Deploy an artifact to a target                                                                                                                  |
| `superfield deploy rollback <record-json>`                | `sf_deploy`          | No              | Roll back target to its prior version                                                                                                           |
| `superfield deploy-env <config-json> <artifact-path>`     | `sf_cli::deploy_ops` | No              | Validate config and deploy artifact to target env via pluggable transport                                                                       |
| `superfield rollback-env <record-json>`                   | `sf_cli::deploy_ops` | No              | Roll back target to prior version using a serialised deployment record                                                                          |
| `superfield doctor <config-json>`                         | `sf_cli::deploy_ops` | No              | Run preflight validation on a target config; prints errors without performing I/O                                                               |
| `superfield noop`                                         | (built-in)           | No              | Smoke-test — prints `superfield: ok` to stderr and exits with code 0                                                                            |

### Daemon auto-spawn

Commands that require the daemon (`garden`, `repo`, `session`, `episode`) call `connect_or_start_daemon()` automatically if the daemon is not running. The auto-spawn flow is described in full in the `## Daemon Lifecycle` section above.

Three commands are **no-spawn guards** — they exit with code 1 rather than auto-spawning if the daemon is not running: `status`, `logs`, and `page`.

### Environment variables

| Variable             | Default    | Description                                                                   |
| -------------------- | ---------- | ----------------------------------------------------------------------------- |
| `DATABASE_URL`       | (required) | Postgres connection string used by all DB-backed commands                     |
| `WORKSPACE_ID`       | (none)     | Default workspace UUID for `garden` commands (overridden by `--workspace-id`) |
| `SF_START_DAEMON`    | (unset)    | Set to `1` by the CLI when re-executing itself as the daemon                  |
| `SF_NO_DAEMON`       | (unset)    | Set to `1` to suppress `daemonize()` — foreground/container mode              |
| `SF_STARTUP_NOTIFY`  | (unset)    | Path to the startup-notify socket created by the parent CLI                   |
| `CONTROL_ASSETS_DIR` | (none)     | Directory of pre-built browser UI assets to serve at `/`                      |

### Known page names

The `superfield page <name>` command and the `GET /pages/{name}` route share the same registry of known names:

| Name           | Content source                                      |
| -------------- | --------------------------------------------------- |
| `prd`          | `nexum.page_revisions` for page name `prd`          |
| `architecture` | `nexum.page_revisions` for page name `architecture` |
| `plan`         | `nexum.page_revisions` for page name `plan`         |
| `strategy`     | `nexum.page_revisions` for page name `strategy`     |
| `technical`    | `nexum.page_revisions` for page name `technical`    |
| `project`      | Recursive CTE over `nexum.project_nodes` (special)  |

Source: `sf_db::KNOWN_PAGES` (`crates/sf-db/src/`) and `sf_db::fetch_project_page`.

---

## fastenv — Appliance Execution Environment

fastenv is the execution environment the whole appliance is built on. PRD §9 makes it a hard appliance constraint: every Superfield workload — the Forge, validation jobs, and delivered app instances — runs in fastenv, with **no general-purpose container orchestration** (no `kubectl`, no Docker daemon, no k3s in the target state). This section is an overview of that seam; the canonical detailed source is [`crates/fastenv/docs/architecture.md`](../crates/fastenv/docs/architecture.md), and the implementation lives in `crates/fastenv` (25+ modules including `container_runtime`, `boundary`, `deployment`, `host_control_plane`, and `doctor`).

### Workload isolation tiers

> **Approved model (owner, 14 and 23 October 2026).** fastenv core is rootless and needs no VM. The Firecracker VM is an optional `fastenv-ext-vm` tier keyed per organization, one VM per org, not per project ([`crates/fastenv/docs/ext-vm-design.md`](../crates/fastenv/docs/ext-vm-design.md)). It is unsupported today, and Platform refuses multi-org hosting until `platform-org-vm-acceptance` observes real org VMs ([`platform/docs/architecture.md`](../platform/docs/architecture.md), "Org VM acceptance"). The tiers below are the pre-redesign design that the shipped smoke path follows.

The pre-redesign fastenv is a host/control-plane plus VM system with three nested isolation tiers:

1. **Host control plane** — the physical host runs the scheduler, Firecracker supervisor, secret broker, artifact validator, and policy monitors. It never executes project code directly. Named in code by `HostControlPlane` (current CLI routes through `LocalHostControlPlane`).
2. **Org microVM (optional tier)** — in the approved model each organization gets one Firecracker microVM as its boundary, with its own guest kernel, volume, sockets and per-boot key, and no NIC. The pre-redesign design keyed it per project. A compromised org must not compromise the host or another org.
3. **Agent container** — inside the VM, agent work runs in `crun` containers with overlayfs copy-on-write workspaces, private mount/PID namespaces, and restricted capabilities, so one agent cannot corrupt another's workspace or runtime state.

The host/guest split is made explicit in code through the `boundary` module: `GuestRuntime` (workspace-engine primitives, `LocalGuestRuntime`) versus `HostControlPlane`. Trust boundaries, the filesystem layout, the policy model (network, secrets, eBPF, seccomp), and the security invariants are detailed in the canonical crate doc.

### Two execution tiers: CI inner-loop and deployment

fastenv runs workloads in two distinct tiers:

- **CI inner-loop / ephemeral-workspace tier** — short-lived agent containers forked from base snapshots (`build-base`, `fork`, `exec`, `discard`), backed by the `ContainerRuntime` trait (`CrunBackend` / `YoukiBackend`).
- **Deployment tier** (#662 / #665 / #661) — a long-lived **deployment runtime** that supervises application + Postgres workloads from a manifest, letting Superfield dogfood fastenv as its own deployment container engine with no `kubectl` and no Docker daemon (dogfooding goal tracked by issue #660).

### Deployment-tier runtime

The deployment-tier entrypoint is `fastenv up --manifest <path> [--health-gate] [--health-timeout-secs N]` (`crates/fastenv/src/main.rs`, `Commands::Up`), routed through `CommandBoundary::DeploymentTier`. It drives `deployment::ManifestSupervisor` (`crates/fastenv/src/deployment.rs`) — a trait with `apply` / `health` / `down`. The production impl, `FastenvSupervisor`:

- starts workloads in dependency order (stateful workloads such as Postgres before stateless app workloads) and stops them in reverse order on `down`;
- reports per-workload `HealthStatus` via each workload's `HealthProbe`, and with `--health-gate` blocks until every workload is `Healthy` or times out;
- is idempotent on `apply` (already-running workloads skipped) and validates the manifest before starting anything.

The host-process backend behind the supervisor is `deployment::WorkloadLauncher` (`HostProcessLauncher` in production). Launchers **must not** shell out to kubectl / k3d / docker — the deployment tier runs workloads on the fastenv backend directly. `NoopSupervisor` is retained only for dry-run / parity callers.

### FastenvManifest consumer contract

The deployment tier is driven by the **engine-agnostic `FastenvManifest`**. The Rust `deployment::FastenvManifest` is the **canonical** definition of the wire shape (ratified 2026-07-02, archive-the-prototype decision: Rust canonical, with the TS artifact generated or deleted). It is now the only definition. The TypeScript emitter that translated Kubernetes manifests into this spec was deleted with the `packages/*` tree. The supervisor reads each `Workload`'s `name`, `image`, `command`, `env`, `stateful`, and optional `health` probe. A `Workload` with `stateful: true` is the StatefulSet equivalent (Postgres), an in-process service registry plus host-local addressing replaces kube-proxy + CoreDNS, and `HealthProbe` is consumed by the `doctor` readiness surface.

### Deploy backend and doctor

**fastenv is the deploy backend** (ratified 2026-07-02, archive-the-prototype decision). There is no k3s backend. The TypeScript selector that offered one was deleted with the `packages/*` tree. A deploy runs `fastenv doctor` to provision. Then it runs `fastenv up --manifest … --health-gate` to deploy and wait for readiness. It runs no `kubectl`, `k3d`, or `docker` command (issue #660 criterion 4). `fastenv doctor` (the subcommand that shipped with Milestone 1, see below) is the host-prerequisite preflight: it verifies KVM, CPU virtualisation flags, the Firecracker and `crun` binaries, TUN/TAP, overlayfs, and kernel version before any VM lifecycle command is attempted.

---

## Milestone 1 — Headless Gardening Appliance (completed)

Milestone 1 delivered the headless binary: daemon auto-spawn, local Postgres lifecycle, seed document ingestion, knowledge base pages projection, and project management graph. All six phase issues (#489, #490, #491, #492, #493, #494) are closed. The `fastenv` doctor subcommand (#499) shipped alongside this milestone. Refer to the individual feature PRs for implementation details; architecture content for the milestone-1 seams is documented in the sections above.

**Scope qualification (red-team review R-07).** The acceptance-criteria machinery described in milestone-1.md §4.6 was delivered **as schema only**: `AcceptanceCriterion` exists as a node type in `nexum.project_nodes` but is unused and non-gating — no acceptance-criteria data is attached to Features, and nothing checks it. The closed issues above delivered the headless binary, not executable acceptance criteria; eval-design.md owns that gap.

**Note:** The `crates/sf-loop` gardening loop crate is fully implemented and tested, and the daemon-loop wiring is complete (#682). On the running daemon path, `run_as_daemon` (`crates/superfield/src/main.rs`) calls `daemon_runtime::boot_loop`, which starts the loop via `GardeningLoop::start_observed` and installs the real `Arc<dyn LoopHandle>`, retiring `NoopLoopHandle`. On `SIGTERM`, `daemon_runtime::shutdown` drains the loop (then aborts as a fallback) before taking the appliance down and stopping Postgres. See §Daemon Lifecycle and §Seam: LoopHandle for the lifecycle and ordering details.
