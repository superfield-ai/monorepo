# Superfield — Architecture

Technical and implementation details for the Superfield appliance substrate. Product scope lives in [`prd.md`](./prd.md); the software required for the vision is derived from first principles in [`technical-requirements.md`](./technical-requirements.md); test strategy lives in [`testing.md`](./testing.md).

> **Removed, 2 November 2026.** The `sf-*` appliance crates and the `superfield` binary are deleted (`sf-remove-appliance-crates`). The sections that described only them (the master seed and schema layout, the change lifecycle and policy engine, the daemon, the gardening loop, the HTTP routes, the CLI, and Milestone 1) are dropped. They remain in git history. `nexum`, Sharp and fastenv are not deprecated. See "The `sf-*` appliance crates are deprecated, 2 November 2026" in [engineering-strategy.md](./engineering-strategy.md) section 3.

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

<!-- SCOUT(docs-reconcile-canonical-documents-with-code) DOC: the paragraph below cites the current loader's fail-open fallback and `forge.validation_runs` under the Gardening Loop Engine; both were removed with the appliance crates on 2 November 2026. Correct it to what runs today. -->

**Governance decision (ratified 2026-07-02, red-team review R-03).** The Blueprint is governed as a **versioned, fail-closed rule set held in the brain**: a missing or unparseable rule graph is a boot failure (fail-closed, like the policy engine), and per-change conformance verdicts are recorded in `forge.validation_runs`. The current loader does not yet meet this bar — its fail-open fallback is a documented defect (see §BlueprintRules under the Gardening Loop Engine).

## Nexum — Company Knowledge Graph

> Nexum is excluded from default builds and tests by the owner decision of 14 November 2026. It stays a workspace member and its code stays. No gate mode builds, lints or tests it. Ask for it by name: `cargo test -p nexum` and `cargo clippy -p nexum --all-targets -- -D warnings`. An open feature adds `workspace_id` to `EdgeSemanticOptions` (`crates/nexum/src/query.rs`, `nexum-edge-semantic-search-workspace-filter`).

[`crates/nexum`](../crates/nexum) is the unified operational store for all company knowledge: product vision, requirements, source code, issues, behavioral traces, errors, and the causal links among them — under one schema and one clock. Agents are first-class writers: they record observations, candidate corrections, and outcomes directly into the graph. It is not a log or a warehouse — it is the shared ground truth that every agent, human, and service reasons against without crossing a system boundary.

Nexum is distinct from the Blueprint: where the Blueprint defines the rules agents follow (the versioned rule set held in the brain), Nexum is the live company brain they reason against. The Blueprint tells an agent _how_ to build; Nexum tells it _what_ to build and _what is currently true_.

### How a test gets a database

nexum's tests run under plain `cargo test -p nexum`, offline, as an unprivileged user, on a developer host (`nexum-architecture-and-test-harness`). No CI gate runs them. They split by need:

- **Unit tests** need no database and no weights.
- **Database tests** get Postgres from melt testpg, through `nexum::testdb` (`crates/nexum/src/testdb.rs`, owned by nexum), and nowhere else. The cluster runs `PGVECTOR_IMAGE` (`melt/crates/melt-runtime/src/testpg.rs`): Postgres 16 with pgvector, pinned by digest, because the seed creates the `vector` extension. It runs as a plain process of the test's user, or as a container under root. Where a lane has no egress, the image comes from the node registry, which serves it by digest as `pgvector/pgvector:pg16` (`.forgectl.yaml`, `ci.oci_registry`). A pull by tag is refused there, and testpg refuses a reference without a digest anywhere.
  - `testdb::seeded()` hands each test its own database. The harness applies nexum's own test schema (`crates/nexum/seed/schema.sql`: `public.workspaces`, `forge.runtime_signals`, and the `nexum` schema) once per test binary into a template, and every database is a copy, so no test replays the seed or sees another's rows. The appliance master seed stays the production schema. The test seed has no row level security, because the tests connect as the cluster superuser. The test `seed_has_the_nexum_tables` fails when a table nexum uses is missing from it.
- **Embedding tests** read the governed weights from `NEXUM_MODEL_DIR` (see "Model weights" below). The CI image does not carry them: a hand run installs them with `scripts/fetch-embed-weights.sh`. A missing file or a wrong digest fails the test by name.

No test reads `DATABASE_URL`, no test is `#[ignore]`d, and no test starts a container with the Docker CLI or publishes a host port. A cluster that cannot start, a seed that fails, or missing weights fail the test, never skip it. `python3 scripts/check-db-test-harness.py` enforces this. No gate mode runs it, so run it by hand when nexum's tests change. This replaces `ci/nexum-db-tests.sh`, which started a trust-auth superuser Postgres on a published host port from a floating tag.

## AGE graph extension

The Apache AGE graph shim (`nexum/db/migrations/0001_age_shim.sql`) that previously required a second Postgres process on `:5433` has been removed. Graph traversal now runs on the primary Postgres instance using recursive CTEs over the `nexum.links` table.

**Decision:** Recursive CTEs over `nexum.links` rather than AGE-in-instance.

Apache AGE requires a patched Postgres build; the standard `postgres:16` image used throughout this stack does not ship it. Recursive CTEs over `nexum.links` deliver equivalent multi-hop traversal on any stock Postgres 14+ instance with no patched binary, no compose service, and no second port. AGE-in-instance remains the long-term option if Cypher query volume demands it, but recursive CTEs satisfy current parity and close the architectural gap.

The `crates/nexum/src/query.rs` module provides `graph_search` (a recursive CTE
over `nexum.links`) and the hybrid search that composes it. Integration tests in
`crates/nexum/tests/` verify multi-hop traversal against the testpg Postgres
instance.

## Storage by component

Stated once here. Each component's own document owns the detail.

| Component | Where it stores state                                                                                                   | Owning document                                                                                  |
| --------- | ----------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| Nexum     | Postgres, schema `nexum`, with pgvector (`crates/nexum/Cargo.toml` takes `sqlx-postgres`).                              | This document, "Governed Embedding Standard".                                                    |
| Sharp     | Git objects and refs, written through gitoxide. Sharp has no schema, no `sqlx`, and no vector columns.                  | [`crates/sharp/docs/git-backed-design.md`](../crates/sharp/docs/git-backed-design.md) section 14 |
| Blueprint | Rule files and the compiled graph at `blueprint/rules/graph.yaml`, in this repository.                                  | [`blueprint/docs/`](../blueprint/docs)                                                           |
| fastenv   | No Postgres dependency (`crates/fastenv/Cargo.toml`). Its workspace and deployment state are described in its own note. | [`crates/fastenv/docs/migration-note.md`](../crates/fastenv/docs/migration-note.md)              |

The `sf-*` crates and their master seed are removed (2 November 2026), so `nexum` is the only Postgres schema the appliance code creates. An older database may keep retired `sharp` tables (git-backed-design section 14).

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
- A single vector space keeps every vector store comparable without coordinate-system translation. Sharp holds no vectors: its episodes are git refs, not rows (see "Storage by component").

Rejected alternatives:

| Option                                     | Why rejected                                                                                                                                           |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| OpenAI `text-embedding-3-small` (1536-dim) | External API dependency; breaks the one-binary constraint; costs per embedding; dimension mismatch with existing Nexum data requiring a full re-embed. |
| OpenAI `text-embedding-ada-002` (1536-dim) | Same objections as above.                                                                                                                              |
| A larger local model (768+ dim)            | Re-embedding all existing Nexum corpora; larger index; no demonstrated retrieval gain for code/document block workloads.                               |

### Model weights

Nexum makes no network call to embed. It does not download weights at runtime. `hf-hub` is not a dependency.

**Where the weights come from.** The weights are three files: `config.json`, `tokenizer.json`, and `model.safetensors`. They come from `sentence-transformers/all-MiniLM-L6-v2` at the revision in `models/embedding.lock`. `scripts/fetch-embed-weights.sh <dir>` installs them. This script is the only install path. Operators and developers run it once per host. The CI image no longer fetches the weights and sets no `NEXUM_MODEL_DIR` (14 November 2026). The download happens at install time, never at runtime and never in a test.

**How nexum finds them.** The `NEXUM_MODEL_DIR` environment variable names the directory. `Embedder::new()` reads the three files from it. An unset variable is an error. A missing file is an error. There is no fallback to the network.

**How they are verified.** `models/embedding.sha256` pins each file by SHA-256. It is the one source of truth for the digests. It uses the `sha256sum` format.

- Nexum compiles the manifest into the binary. It reads each file into memory. It hashes those bytes with the `sha2` crate. It refuses a file whose digest differs. It then builds the model from the same bytes it hashed. A file cannot change between the check and the load.
- The install script checks the same manifest with `sha256sum --strict -c`. It fails if any file still differs after the fetch.

**Changing the weights.** A new revision needs a superseding decision, as the standard above says. Update the revision in `models/embedding.lock`. Replace the digests in `models/embedding.sha256`. Re-embed every corpus.

### Vector column inventory

Every vector column across all stores must match the governed standard. Current inventory:

| Component | Schema  | Table    | Column           | Declared dimension | Status                                                                                           |
| --------- | ------- | -------- | ---------------- | ------------------ | ------------------------------------------------------------------------------------------------ |
| Nexum     | `nexum` | `blocks` | `embedding`      | 384                | Conforming — HNSW cosine index live                                                              |
| Nexum     | `nexum` | `links`  | `edge_embedding` | 384                | Conforming — populated by `ai_link.rs` (`embed_edge` + INSERT); ANN search over it in `query.rs` |

When any future component adds a vector column it **must** declare `vector(384)` and reference this section.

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

The Postgres modules `repo`, `episode`, `merge_flow` and `runtime_signal` are deleted, with `sqlx` and the `postgres` feature (`crates/sharp/docs/git-backed-design.md` §14). Episodes are git refs written by `task`. The `sf-*` crates that called Sharp are removed. `crates/sharp/docs/git-backed-design.md` §10 lists the modules of the git-backed binary.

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

These are the minimum targets the Postgres instance that holds the `nexum` schema must meet to satisfy the enterprise availability requirement in the PRD. They are the starting point; stricter targets require multi-region replication and are deferred until an enterprise deployment demands them.

### Architecture

The reliability stack has three layers:

1. **Streaming replication (hot standby)** — one synchronous or near-synchronous standby replica. The primary is configured with `wal_level = replica`, `max_wal_senders ≥ 2`, and `hot_standby = on` on the standby. Replication lag is monitored via `pg_stat_replication.replay_lag`. Standby lag ≤ 30 s is the alerting threshold.

2. **WAL archiving** — `archive_mode = on`; the `archive_command` copies each completed WAL segment to durable object storage (`gs://sf-wal-archive/<env>/` in the current deployment). Combined with the daily base backup, this enables point-in-time recovery to any LSN within the retention window (target: 7 days).

3. **Daily base backup** — a `pg_basebackup` job runs against the primary and writes a consistent filesystem snapshot to durable object storage (`gs://sf-backups/<env>/YYYY-MM-DD/` in the current deployment). Scheduling the job is owned by the appliance's execution environment — no external scheduler is a required dependency.

**The `gs://` targets are the vendor's development deployment, not the appliance contract.** An appliance runs entirely within the customer's trust boundary, so its backup target must be customer-local — a second disk or a customer-pointed S3-compatible endpoint, configured in Studio. The plan of record (adopted 2026-07-02, red-team review R-23) is appliance-managed backups with an enforced health check that raises a high-severity signal when no recent backup event exists, and periodic automated restore drills as a health metric. The `superfield` daemon that was to own this is removed, so the owner of the backup job is open.

### Restore Procedure

To recover the Postgres instance to time `T`:

1. Stop traffic to the primary.
2. Start a fresh Postgres instance with an empty `PGDATA` directory.
3. Restore the most recent daily base backup into `PGDATA`.
4. Set `restore_command` in `postgresql.conf` to fetch WAL segments from the archive (`gs://sf-wal-archive/<env>/%f`).
5. Set `recovery_target_time = 'YYYY-MM-DD HH:MM:SS'` (or `recovery_target_lsn`) to pin the target.
6. Start Postgres; it replays WAL until the target is reached, then enters normal mode.
7. Verify integrity: confirm the restored database accepts connections and the expected schemas are present.
8. Restore traffic to the recovered primary.

Total elapsed time should be under the 15-minute RTO. Steps 3–5 (WAL fetch + replay) dominate; the 5-minute RPO bounds the maximum data loss.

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
