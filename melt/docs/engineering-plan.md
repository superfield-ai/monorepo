# melt engineering plan

This plan maps Blueprint rules to Melt work. It never changes Melt's direction. The [README](../README.md) and [plan.md](plan.md) set the direction, and only [decisions.md](decisions.md) changes it. When a Blueprint rule conflicts with that direction, this plan records the conflict as a deviation that waits for an owner decision.

melt is the reference implementation of an enterprise application built the superfield way. Users build their own apps on melt and follow the [superfield blueprint](../../blueprint). This plan covers every feature melt needs so that a user's app passes the blueprint by default.

Source of truth for the rules: `../../blueprint/rules/` (the `blueprint/` directory at the repository root, imported as a subtree on 23 October 2026), read at commit `2bca19f` (2026-06-11) of the archived standalone repository. 1372 rules in 14 domains, plus Rust implementation notes under `rules/implementations/rs/`.

## 1. Stance toward the blueprint

The blueprint has two layers. The domain blueprints (`rules/blueprints/*.yaml`) state threats, principles, patterns, and checklists. The Rust implementation files (`rules/implementations/rs/*.yaml`) describe one way to satisfy them, and they name Leptos, Tailwind, Axum, Tokio, and sqlx.

melt's stance:

1. melt satisfies every domain blueprint rule, or records a deviation with a reason.
2. melt is a second Rust implementation. It does not adopt the `rs/*.yaml` files where they name a vendor. It keeps its own rule-to-code mapping in this repo.
3. Where a domain rule and an `rs` rule conflict, the domain rule wins.
4. melt does not send changes to the blueprint. Conflicts inside the blueprint are listed in section 8 with the reading melt chose.

The mapping lives in `docs/blueprint/conformance.yaml`. One entry per rule. Each entry says how melt handles it (detailed inventory and post-replan disposition of pending entries is documented in [code-review/2026-10-27-requirements-review-disposition.md](code-review/2026-10-27-requirements-review-disposition.md)):

| Status | Meaning |
|---|---|
| `framework` | a melt crate provides it, with a named test |
| `scaffold` | `melt new` generates it into the app |
| `lint` | `melt check` enforces it on app code or CI config |
| `app` | only the app author can do it. melt provides a template or a checklist item |
| `deviation` | melt does it differently. The reason is in the entry |
| `n/a` | rule about a stack melt does not use, or about the blueprint itself |

`melt check` fails if any rule lacks an entry. This is the first lint melt ships.

## 2. Where the blueprint meets Melt's direction

This section does not change Melt's direction. Each item below points to its entry in `docs/decisions.md`, or it is a recorded deviation that waits for an owner decision.

**melt-runtime is the runtime, and `melt deploy` is the deploy step.** The owner decided this on 9 October 2026 (`docs/decisions.md`, 2026-10-09). Melt does not target Kubernetes. It emits no cluster manifests and links no cluster client. The blueprint's ENV and DEPLOY domains assume a cluster with its own secrets, network policy, and scheduled jobs. melt meets each of those rules with a melt-runtime equivalent: a read-only secret mount per workload, a network policy per container, health gates, and one-shot and scheduled jobs that `melt deploy` starts. The same OCI images run for development, tests, workers, probes, and production. Until the launcher exists, those rules stay pending in the ledger. The next steps are `melt-oci-launcher`, melt-runtime's own OCI launcher, and then `melt-manifests-deploy`, which builds `melt deploy` on it.

**PostgreSQL is a named exception.** The owner decided this on 9 October 2026 (`docs/decisions.md`, 2026-10-09). Blueprint rules that rest on it: the property graph (DATA-P-004), the task queue (TQ-A-001), telemetry (OBS-P-002), audit, journal, flags, and the ETL journal. Work: `melt-pg` speaks the Postgres wire protocol, and `melt-runtime` gives tests a throwaway server.

**melt-cred is the KMS.** The owner decided this on 9 October 2026 (`docs/decisions.md`, 2026-10-09). Blueprint rules: DATA-P-007 makes a KMS a hard dependency, and DATA-C-007 forbids keys in env vars. The `rs` files put keys in env vars anyway (section 8). Work: envelope encryption, key versions, rotation, leases, and audit in `melt-cred`, served over a local socket.

**melt-telemetry is the direct-to-Postgres exporter.** The owner decided this on 9 October 2026 (`docs/decisions.md`, 2026-10-09). Blueprint rules: OBS-P-003 forbids collectors and hosted ingest. Work: spans and logs go into the `episodes` schema over the app's own pool. Probes stay external and write to the same schema over the API.

**melt-queue is the single-table Postgres queue.** The owner decided this on 9 October 2026 (`docs/decisions.md`, 2026-10-09). Blueprint rule: TQ-A-001. Work: atomic claim with `UPDATE ... RETURNING`, bounded retries, dead rows kept, LISTEN/NOTIFY only in the API, fan-out over SSE, polling as the source of truth.

**Melt buys well-known utilities.** The owner decided this on 9 October 2026 (`docs/decisions.md`, 2026-10-09). melt never rewrites TLS or cryptographic primitives (`docs/plan.md` rule 6). Well-known utilities, such as `zeroize`, `base64`, `getrandom`, `pbkdf2`, and `blahaj`, are bought and never rewritten. `docs/deps.md` lists each crate with its reason.

## 3. Crates

Every crate is standard library only except where `docs/deps.md` lists an exception. Each crate has a `docs/design/<name>.md` that one agent can rewrite the crate from in a day.

The **Home** column names the sibling product whose concern the crate covers. The home product is the pattern source. melt writes the slice it needs and links the sibling only where `scripts/product-deps.toml` allows it. `melt` means the crate has no sibling and stays in melt. Section 3a lists the sub-parts of mixed crates.

| Crate | Home | Blueprint domains | What it provides |
|---|---|---|---|
| `melt-core` | melt | ARCH | service trait, config loaded from env with fail-fast on missing keys, lifecycle, typed errors, redacting `Debug` wrapper for PII types, `ActorType`, `Capability`, `AuditEntry`, `AnalyticsEvent`, `TokenPayload` with all four credential kinds |
| `melt-pg` | melt | DATA | thin blocking layer over the bought `postgres-protocol` codec, three pools for three roles, parameterized queries only, LISTEN/NOTIFY, COPY for bulk, TLS through `rustls` |
| `melt-data` | melt | DATA, PRUNE | property graph (`entities`, `relations`, `entity_types`), JSON Schema validation, field encryption envelope with key versions, audit-first reads, append-only business journal with compensation and replay, session pseudonyms, analytics pipeline to the second store, differential privacy budgets, retention engine, three-layer migrator (init job, idempotent DDL, versioned expand-then-contract runner), `feature_flags` with flip job and request-time cache |
| `melt-cred` | ccsd | DATA, AUTH, WORKER | KMS: envelope encryption, per-type keys, rotation, DEK cache of 5 minutes or less in memory only, leases, revocation, audit log, Shamir M-of-N for privileged keys, import from Vault and Bitwarden export formats |
| `melt-lease` | ccsd | WORKER | the client half of the melt-cred lease socket: wire types and `LeaseClient`, so a worker leases without linking melt-cred |
| `melt-auth` | melt, ccsd | AUTH, WORKER | WebAuthn passkeys (registration, assertion, time-bound challenges), ES256 JWT with pinned algorithm, HttpOnly cookies, durable `jti` revocation checked on every request, refresh rotation, agent tokens with scopes and 24 hour cap, delegated single-use task-scoped tokens, twin credentials, dual attribution, recovery via passphrase plus second factor, rate limits and progressive delay, `RequireScope` and `Public` route markers |
| `melt-http` | melt, anomaly | ARCH, DEPLOY, AUTH | HTTP/1.1 server and client, layered middleware (trace id, auth, rate limit, request span), `/health/live`, `/health/ready`, `/health/deep`, browser error intake endpoint, SSE, typed JSON contracts shared with clients, versioned agent routes |
| `melt-queue` | melt | TASK-QUEUE | `task_queue` table and indexes, status machine with CHECK constraint, atomic claim, idempotency keys, payload denylist, priority then FIFO, stale-claim sweep with audit, NOTIFY per agent type, SSE fan-out with heartbeat, cron and webhook dispatch through the create endpoint |
| `melt-worker` | melt, ccsd | WORKER | poll loop over SSE with heartbeat fallback, claim and submit through the API only, semaphore-bounded concurrency, `JoinSet` supervision, array-form process spawn, graceful drain on SIGTERM, audit through the API with hashes not plaintext, startup refusal if any DB env var is set, twin mode |
| `melt-telemetry` | anomaly | OBS, DEPLOY | tracing facade, one process-wide subscriber, OTLP-shaped span and log rows into `episodes.spans` and `episodes.logs`, buffered exporter with interval, size, and shutdown flush, disable guard, analysis cursor with error clusters, latency outliers, and orphan calls, deduplicated `uniques` summary, structured JSON stdout |
| `melt-probe` (no such crate exists; this lives in `anomaly::probe`, see `docs/plan.md`) | anomaly | OBS, TEST, UX | external executables in their own container: API call, HTTP check, Chromium journey over the DevTools Protocol. Screenshot capture, ARIA snapshot, DOM measurement for UX gates, W3C trace root linked to app spans |
| `melt-etl` | melt | ETL, IMAP-ETL | source adapter trait, journal (`load`, `commit`, `history`) with strictly increasing cursor per epoch, run ledger, batch manifest, item lineage, overlap window, poison policy with quarantine, reconciliation levels, budgets, IMAP adapter with UID cursors and UIDVALIDITY epochs |
| `melt-inference` | melt | ARCH, OBS | provider-neutral model client on `melt-http`: a `Provider` codec trait, single calls and Message Batches, a reserve-then-settle spend cap in integer micro-units, quote grounding, a citations mode, a sealed-file key source over `melt-cred`, and one span per call (`docs/design/inference.md`) |
| `melt-ui` | melt, wham, anomaly | UX, ARCH | server-driven UI model and wire format, HTML renderer, design tokens, baseline grid, progressive disclosure component, agent presence and action log views, admin surface kit, UX governance artifact schemas and the five gates, `ux-conformance-report.json` and `spec-conformance-report.json`, view directory layout with build-time spec binding |
| `melt-runtime` | fastenv | ENV, TEST, WORKER | OCI image launcher with namespaces, cgroups, overlay filesystem, a read-only secret mount per workload, network policy per container, health gates, one-shot and scheduled jobs, ephemeral Postgres for tests on a random port with teardown on drop, distroless image assembly |
| `melt-runbook` | ctl | DEPLOY, PROCESS, DATA | validator for runbooks (which are valid workctl flows), the `melt runbook step` and `gate` commands workctl calls (check and receipt semantics, operator gates, run-time promotion check, eager rollback), receipt and attestation store, audit events, restricted YAML parser. Full design in `docs/design/runbooks.md` |
| `melt-flow` | ctl | none directly | agent graph runner speaking the flowd wire protocol so workctl can drive it. Steps run in `melt-runtime`, get credentials from `melt-cred`, emit spans to `melt-telemetry` |
| `melt-test` | melt | TEST | conformance suites for every crate, golden fixture recorder writing files under `tests/fixtures/`, HTTP interception at the `melt-http` client layer, replay and recovery harness, twin lifecycle harness, adversarial PII log tests, property test helpers |
| `melt-cli` | melt, ctl, blueprint | PROCESS, ENV, DEPLOY, PRUNE | `melt new`, `melt doctor`, `melt check`, `melt migrate`, `melt deploy`, `melt prune report`, `melt conformance`, `melt runbook` (validate, preview, run, attest, status, emit), `melt new-upgrade`. Generates the repo layout, CI workflows, rulesets, hooks, PR template, PRD stub, workflow YAML, and the deploy spec that `melt deploy` runs on `melt-runtime` |

### 3a. Sub-parts of mixed crates by home

Mixed crates keep a module boundary at each line below, so each slice stays easy to read against its home product.

| Home | Sub-parts |
|---|---|
| ccsd | `melt-auth::delegated`, `melt-auth::worker_token`, `melt-auth::twin`, `melt-auth::attribution`. `melt-worker::secrets` (delivery that never touches argv or env). |
| anomaly | `melt-http::browser_errors` (intake endpoint). `melt-ui::measure` (ARIA snapshot, bounding boxes, density counts, spacing, screenshots, render sanity, all run through `melt-probe`). `melt-data::usage_signals` (the report behind `melt prune report`). |
| fastenv | `melt-data::twin` (digital twin provisioning and teardown), which calls `melt-runtime`. |
| ctl | `melt-runbook` (runbooks are workctl flows. workctl schedules them and flowd confines each step). `melt-cli::doctor`, `melt-cli::workflow` (workflow YAML, rulesets, the five PR workflows, `next-prompt.md`), `melt-cli::orchestrate`. |
| blueprint | `melt-cli::check` (section 7 lints), `melt-cli::conformance` (the `conformance.yaml` schema and report), `melt-cli::new` (the scaffold layout in section 6). |
| wham | `melt-ui::semantic` (the semantic tree both renderers expose), the wham adapter in `examples/wham-demo`. |

### 3b. What that means for the sibling repos

- ccsd, anomaly, and fastenv are each thinner today than what melt needs. melt never absorbs a sibling's whole product and never copies a sibling's stub. A gap in a sibling is filed as a feature in that sibling's plan group. This follows the owner decision that melt may depend on Superfield libraries and utilities (`docs/decisions.md`, 2026-10-09).
- anomaly is its own crate in this repository (`anomaly/crates/anomaly`). `melt-telemetry` is now a thin adapter that imports it, and the `melt-probe` code lives in `anomaly::probe`. `melt-probe` no longer exists. The link is allowed: melt may depend on Superfield libraries and utilities, by owner decision on 9 October 2026 (`docs/decisions.md`, 2026-10-09), and `scripts/product-deps.toml` lists `anomaly`.
- ctl already has flowd and workctl. `melt-flow` speaks their protocol and stays compatible. The process parts of `melt-cli` restate forgectl's job in melt's shape.
- blueprint stays the spec. `melt-cli check` is the enforcement tool it lacks.
- wham is imported, not rewritten, by `examples/wham-demo`, which sits outside the workspace.

Milestones by home: M12 is ctl work. M2 and the credential half of M4 are ccsd work. M3 and M6 are anomaly work. The local half of M9 is fastenv work. M10 is ctl work. M0, M1, M5, M8, and most of M7 and M9 are melt's alone.

Examples:

- `examples/enterprise-app`: the reference app. Passes every checklist item that is `framework` or `scaffold`. Has one user role, one admin surface, one agent capability, one worker type, one ETL source, one probe, one pruned feature.
- `examples/agent-graph`: linear, fan-out, and human-approval graphs through `melt-flow`.
- `examples/wham-demo`: the same server-driven page in the HTML renderer and in wham.
- `crates/melt-etl/tests/imap_greenmail.rs`: the IMAP adapter against a local IMAP server in a container.

## 4. Milestones

Each milestone ends with its design docs written, its conformance entries filled, and its example passing in CI. Milestones are sized so one agent finishes one in about a week. Each heading names its home in brackets.

### M0: conformance ledger and core [melt, blueprint]

- `docs/blueprint/conformance.yaml` with all 1372 rules entered. Most start as `pending`.
- `melt check` fails on any `pending` entry once M0 closes. Until then it reports the count.
- `melt-core` with config, errors, lifecycle, and the shared domain types the `rs` files put in `crates/core`.
- `melt-cli new` generates the layout: `crates/{server,web,core,db,worker}`, `tests/{integration,e2e,smoke,fixtures}`, `docs/{prd.md,architecture.md,dependencies.md}`, `.superfield/`, `.github/workflows/`, `rust-toolchain.toml`.
- Exit: `melt new demo && cd demo && melt check` runs and prints the pending count.

### M1: Postgres and data [melt]

- `melt-pg`: a thin blocking layer over the bought `postgres-protocol` codec (`docs/design/pg.md`). Startup, SCRAM-SHA-256 auth through the codec, simple and extended query, LISTEN/NOTIFY, COPY, TLS.
- `melt-runtime` ephemeral Postgres so `melt-test` can run real database tests from day one.
- `melt-data` graph tables, registry, JSON Schema validation, the three-layer migrator, roles `app_rw`, `analytics_w`, `audit_w`, audit-first reads.
- Exit: DATA-C-001 through DATA-C-005, DATA-C-008, DATA-C-009, DATA-C-013, DATA-C-022 pass in `examples/enterprise-app`.

### M2: credentials and encryption [ccsd]

- `melt-cred` as the KMS with a local socket, envelope format `keyVersion ‖ nonce ‖ ciphertext+tag`, per-type keys, rotation task, Shamir splits.
- `melt-data` field encryption through `melt-cred`, separate audit key, blind index helper.
- Exit: DATA-C-006, DATA-C-007, DATA-C-016, DATA-C-024 pass. A secret never appears in argv, env, or a log.

### M3: HTTP, telemetry, and health [melt, anomaly]

- `melt-http` server, client, middleware layers, health endpoints, browser error intake, SSE.
- `melt-telemetry` subscriber, exporter to `episodes`, disable guard, `uniques` summary, trace id from request header to response header to DB query tag.
- Exit: OBS-C-002 through OBS-C-005 and DEPLOY-C-005 through DEPLOY-C-010, DEPLOY-C-021 pass. One trace spans browser, API, and DB.

### M4: authentication [melt, ccsd]

- `melt-auth` passkeys, ES256 JWT, cookies, revocation, refresh rotation, agent tokens, delegated tokens, twin credentials, dual attribution, rate limits, recovery.
- Route markers so a handler without `RequireScope` or `Public` fails to compile.
- Exit: AUTH-C-001 through AUTH-C-015, AUTH-C-018, AUTH-C-022 through AUTH-C-026, AUTH-C-028, AUTH-C-032 pass.

### M5: queue and workers [melt]

- `melt-queue` table, claim, sweep, NOTIFY, SSE, dispatch endpoint, idempotency, payload denylist.
- `melt-worker` loop, delegated token use, spawn helper, audit, drain, DB env var refusal, distroless image via `melt-runtime`.
- Exit: TQ-C-001 through TQ-C-008 and WORKER-C-001 through WORKER-C-005, WORKER-C-007, WORKER-C-008, WORKER-C-013 through WORKER-C-016, WORKER-C-018, WORKER-C-021, WORKER-C-022 pass. Two replicas under load produce zero duplicate executions.

### M6: probes and testing [anomaly, melt]

- `melt-probe` API, HTTP, and Chromium kinds. The Chromium driver follows wham's `cdp-runner` pattern.
- `melt-test` fixture recorder, HTTP interception, replay and recovery harness, twin harness, adversarial PII suite.
- `melt-cli new` emits one CI workflow per suite plus a separate quality gate. Local and CI commands are identical.
- Exit: TEST-C-001 through TEST-C-012, TEST-C-018, TEST-C-019, TEST-C-022, TEST-C-025, TEST-C-027 pass. DATA-C-012 and DATA-C-034 pass.

### M7: server-driven UI [melt, wham, anomaly]

- `melt-ui` model, wire format, HTML renderer, design tokens, grid, disclosure, agent presence and action log, admin kit.
- UX governance schemas, the five gates, both conformance reports, view directory layout, build-time spec binding.
- UX checks that need a browser run through `melt-probe`: ARIA snapshot, bounding boxes per breakpoint, density counts, spacing on grid, screenshot baselines, render sanity.
- `examples/wham-demo` adapter to wham's form model. wham gets the same semantic tree the HTML renderer exposes, so the same gates run on both.
- Exit: UX-C-002, UX-C-004 through UX-C-007, UX-C-012, UX-C-013, UX-C-015, UX-C-017, UX-C-019 through UX-C-021, UX-C-023 through UX-C-031, UX-C-037 through UX-C-051 pass on the reference app.

### M8: ETL [melt]

- `melt-etl` journal, ledger, manifest, lineage, overlap, poison policy, reconciliation, budgets.
- IMAP adapter integration tests in `crates/melt-etl/tests/imap_greenmail.rs` against a containerized IMAP server.
- Exit: ETL-C-001 through ETL-C-010 and IMAP-C-001 through IMAP-C-011 pass.

### M9: deploy, environment, prune [melt, fastenv]

- `melt deploy` on `melt-runtime`: migration job, wait, rollout order (migrations, frontend, worker, static), health gates, eager rollback to a prior digest, audit record, labeled snapshot before migration, `deployments.jsonl`. Built. The labeled snapshot and `melt deploy restore` are built for the legacy launcher on Postgres by `melt-deploy-snapshot-before-migration` (`docs/design/deploy.md`, "Snapshot before a migration").
- `melt deploy` starts the containers on `melt-runtime` with a secret mount per workload, probes, and one-shot jobs. A network policy that blocks workers from the database and scheduled jobs are not built. `init-host` is a Rust binary that never passes the mnemonic to a child.
- `melt-data` flags flip job, notice component in `melt-ui`, `melt prune report` from analytics.
- Exit: DEPLOY-C-001 through DEPLOY-C-013, DEPLOY-C-016, DEPLOY-C-018 through DEPLOY-C-021, DEPLOY-C-025 through DEPLOY-C-027, DEPLOY-C-030 through DEPLOY-C-035, DEPLOY-C-041, DEPLOY-C-042, DEPLOY-C-046, ENV-C-005, ENV-C-006, ENV-C-014 through ENV-C-019, ENV-C-026 through ENV-C-028, PRUNE-C-001 through PRUNE-C-006 pass.

### M10: process and agent graphs [ctl]

- `melt-cli doctor` checks tools, hooks, workflows, ruleset with `bypass_actors: []`, and pre-registered check names.
- `melt-cli new` writes the workflow YAML, PR template with `Depends-on`, the five PR workflows, the PRD stub, and the interview questionnaire.
- `melt-flow` runner speaking the flowd protocol. `examples/agent-graph` runs on it, driven by workctl.
- Exit: PROCESS-C-003 through PROCESS-C-006, PROCESS-C-020 through PROCESS-C-024, PROCESS-C-028 through PROCESS-C-031 pass. Each graph example runs end to end.

### M11: close the ledger [melt, blueprint]

- Every rule has a non-`pending` status. Every `deviation` has a reason. Every `app` entry has a template or checklist line in the generated repo.
- `melt check` runs in CI on melt itself and on `examples/enterprise-app`.
- Exit: `melt conformance` prints zero pending and the reference app is green on all suites.

### M12: runbooks and safe upgrades [ctl, melt]

Design: `docs/design/runbooks.md`. Pattern source: `~/robotmoney/devops`. Rule: every upgrade passes an ordered preflight on ci, then stage, then prod, and a later environment cannot start without the earlier one's receipt for the same image digest.

- `melt-runbook`: restricted YAML parser, `melt runbook validate`, the fixed step catalog, and parse-time refusals for skipped environments, literal prod hosts, and inline secrets.
- Runbooks are valid workctl flows. workctl schedules them and routes steps to nodes by `env:` label. flowd confines each step. No change to ctl.
- `melt runbook step` and `gate`: `check` and `receipt` semantics through `MELT_*` step env, operator gates that park with exit code 75, run-time promotion check.
- Receipts bound to `(runbook, step, digest, depends_on hash)` with TTL and artifact checks.
- `rollback:eager` guard after `execute:migrate`, verified by a deliberate failure in the stage rehearsal.
- `melt runbook` commands and `melt new-upgrade`. Nodes for ci, stage, and prod register with workctl under `env:` labels.
- `melt new` emits `runbooks/` with the exemplar and a doc-drift test.
- CI workflow runs the ci environment on every release candidate. The three ci receipts join the required checks.
- Exit: DEPLOY-C-013, DEPLOY-C-016, DEPLOY-C-029, DEPLOY-C-033, DEPLOY-C-034, DEPLOY-C-037, DEPLOY-C-045, DEPLOY-C-046, DEPLOY-P-016, DEPLOY-P-017, DEPLOY-P-021 pass. `examples/enterprise-app` runs a full ci to stage to prod upgrade against local `melt-runtime` hosts, and a forced postflight failure rolls back to the prior digest.

## 5. Order

```text
M0 -> M1 -> M2 -> M4
M0 -> M1 -> M3
M1, M3 -> M5
M1, M3 -> M6
M3, M4, M6 -> M7
M1 -> M8
M3, M5, M6 -> M9
M6, M9 -> M10
M9, M10 -> M12
all -> M11
```

After M1 and M3, up to four agents can work in parallel on M4, M5, M6, and M8.

## 6. What `melt new` generates

The generated app is blueprint-compliant before its author writes a line.

- Cargo workspace with `crates/{server,web,core,db,worker}`. `crates/web` builds for `wasm32` only. `crates/server` is native only. Shared types live in `crates/core`. Server code cannot be imported by the web crate. The build fails if it is.
- `docs/prd.md` stub with the interview questionnaire, `docs/architecture.md` generated from the tree, `docs/dependencies.md` with a line per crate.
- `tests/{unit,integration,e2e,smoke,fixtures}` with failing stubs.
- `.github/workflows/`: `quality-gate`, `test-unit`, `test-integration`, `test-e2e`, `test-property`, `test-coverage`, `pr-checklist`, `pr-depends-on`, `pr-issue-checklist`, `pr-conflicts`, `pr-single-issue`, `fixture-refresh`, `release`, `rollout-demo`, `rollout-stage`, `rollout-prod` (manual only).
- `ruleset.json` with all twelve checks and `bypass_actors: []`.
- `.superfield/` with the workflow YAML, hooks, and `next-prompt.md` ignored by git.
- `runbooks/{initialization,deployment}.yaml`, `runbooks/upgrades/` with the exemplar, and `docs/runbooks/upgrade.md` with a `step` block per step id.
- A deploy spec for `melt deploy`: three containers, network policy, a secret mount per workload, probes, and scheduled jobs.
- `Dockerfile` per deployable, multi-stage to distroless, static binary, no shell.
- `rust-toolchain.toml` pinned, `Cargo.lock` committed.
- A first migration for the graph tables, `episodes`, `task_queue`, `feature_flags`, `schema_migrations`, and the auth entity types.

## 7. What `melt check` lints

Each lint names the rules it enforces in `conformance.yaml`.

- No `pending` conformance entries.
- Every dependency in `Cargo.lock` has a line in `docs/dependencies.md`.
- No `println!` or `eprintln!` outside tests.
- No `unwrap()` or `expect()` outside tests.
- No `Command::new("sh").arg("-c")`.
- No DB crate dependency in the worker crate. No DB env var names in the worker's deploy spec.
- No `#[derive(Debug)]` on types marked PII. Use the redacting wrapper.
- No `format!` into SQL. Parameterized queries only.
- No `ALTER TABLE` in startup code.
- No tokens in browser storage code paths.
- No mock crates. No `mockall`. No fixtures in env vars. Fixtures younger than 30 days.
- No image with `/bin/sh`. No build tools in runtime images.
- Every route handler carries `RequireScope` or `Public`.
- Every view directory has its `*.view.json`, `*.state-matrix.json`, and last conformance reports.
- Specs contain no framework, component, library, or CSS names.
- Every `DORMANT_BY_DESIGN` block parses and was reviewed within six months.
- Every migration has all five compatibility boxes checked.
- CI workflows for tests only run tests. Local and CI commands match.
- Ruleset has twelve checks and no bypass actors.
- Runbook files parse. Prose docs and runbook steps name the same step ids.
- No `.env` files. Config documented in `docs/`.

## 8. Blueprint conflicts and the reading melt chose

| Conflict | Sources | melt's reading |
|---|---|---|
| Workers must not touch the DB, yet `rs` files give workers a SELECT-only pool | WORKER-P-001, TQ-X-006 vs IMPL-TQ-RS-001, IMPL-WORKER-RS-002 | Workers never touch the DB. Discovery is SSE from the API. |
| Nine required checks vs twelve | PROCESS-P-009 vs PROCESS-D-011 | Twelve. The extra three exist as rules of their own. |
| Layout `/apps`, `/packages` vs `/crates` | ARCH-A-001 vs IMPL-ARCH-RS-011 | Resolved in Blueprint on 13 October 2026. ARCH-A-001 names roles. IMPL-ARCH-RS-011 fixes the paths. `/crates` follows the rule with no deviation. |
| `/health` vs `/health/{live,ready,deep}` | DEPLOY-C-009, ENV-C-005 vs IMPL-DEPLOY-RS-021..023 | Three endpoints. `/health` redirects to `/health/live` and reports `RELEASE_TAG`. |
| Keys in env vars | DATA-C-007 vs IMPL-DATA-RS-027, -034, -038 | No keys in env. `melt-cred` serves them over a socket. |
| Passwords for client-side key derivation vs the sign-in password | DATA-D-015 vs AUTH-P-001 | Derive from the recovery passphrase or a WebAuthn PRF extension. Never from the sign-in password. Since the owner decision of 7 November 2026 (`docs/decisions.md`, 2026-11-07), passwords are the primary credential, passkeys are optional, and administrators issue every password (AUTH-P-001). |
| OTel crates required by name | OBS-P-001, OBS-C-001 | Deviation. melt emits OTLP-shaped rows from its own types. The intent, OTLP as the only standard with no vendor SDK, holds. |
| Leptos, Tailwind, Axum, Tokio, sqlx named | IMPL-ARCH-RS-003..010, -018 | `n/a`. These describe another implementation. melt's equivalents are `melt-ui`, `melt-http`, `melt-pg`. |
| Playwright and axe-core for browser checks | UX-C-017, UX-C-026, IMPL-TEST-RS-002 | Deviation. `melt-probe` drives Chromium over CDP. axe rules that matter are reimplemented against the ARIA snapshot. Listed per rule. |
| `TokenKind` has two variants, AUTH-P-004 needs four | IMPL-AUTH-RS-023 vs AUTH-P-004 | Four: User, Agent, Worker, Delegated, plus Twin as a scope on any of them. |
| `uniques.log` file vs no unrotated log files | IMPL-DEPLOY-RS-008 vs DEPLOY-X-003 | `uniques` summary goes to stdout as structured JSON on an interval and into `episodes`. No file. |
| Runbooks through workctl | robotmoney found workctl's flow schema has no check, receipt, or actor, and rejects unknown keys | Runbooks are valid workctl flows with no extra keys. The extra semantics live in the `melt runbook step` and `gate` commands the steps call, configured through `env`. |
| Workflow YAML location | IMPL-PROCESS-RS-002 vs IMPL-SCAFFOLD-RS-007 | `.superfield/workflow.yaml`. |
| `feature_flags` state enum lacks `archived` | PRUNE-D-003 vs PRUNE-C-006 | Four states: `enabled`, `deprecated_notice`, `disabled`, `archived`. |
| Migrations specified as TypeScript files | DATA-D-014 | Rust migration modules with `id`, `pre_check`, `up`, `post_check`, and the five-box header in a doc comment. |
| Coverage gated at 99 percent vs measured but not gated | state-machine-rs vs TEST-C-022 | Measured and visible. Gating is an app decision, generated as off. |

## 9. Risks

- `melt-pg` is the largest single rewrite and everything sits on it. It lands first and gets the most test time.
- WebAuthn attestation parsing is intricate. melt supports attestation `none` and `packed` only at first, which covers platform authenticators.
- The UX domain has 118 rules and needs a semantic tree from both renderers. wham's accessibility mirror is the hook for its side. If that mirror lacks bounding boxes, gates on the wham renderer degrade to warnings until wham exposes them.
- Differential privacy and Shamir splitting are small in code and large in consequence. Both get property tests and a written review before M11.
- The process domain assumes an orchestrator. melt ships `melt-cli` for scaffold and doctor. The orchestrator loop itself stays in `melt-flow` driven by workctl, and is the last thing built.

## 10. Progress

- M0, 29 September 2026: `docs/blueprint/conformance.yaml` holds all 1372 rules (250 TypeScript implementation rules marked `n/a`, 1122 `pending`). `melt-core` has config with fail-fast and forbidden keys, errors, lifecycle state, `ActorType` and `Capability`, and the redacting wrapper. `melt-cli` has `melt new` and `melt check [--strict]`. A generated app passes `cargo check` and `melt check`. Still open from M0: `melt-core` shared types `AuditEntry`, `AnalyticsEvent`, and `TokenPayload` wait for M1 and M4, where their fields get decided.
- M3, part three, 2 October 2026: the dev loop collector, `melt-telemetry::collector` and the `melt-collector` binary. It serves the `anomaly` OTLP/HTTP receiver on `melt-pg` with one bearer token per tenant, stamps every row with the tenant its token named (`tenant.id` in the resource and a `tenant` column on `episodes.spans` and `episodes.logs`, added idempotently), and requires a retention window between `60s` and `90d` that a prune enforces at start and on an interval. `seed`, `serve`, and `prune` subcommands, a compose service, and `docs/loop-collector.md`. The end-to-end test runs two tenants over real sockets into real Postgres and covers the authority and failure paths. `workctl` and `flowd` emitting OTLP is a `ctl` feature.
- M12, part one: `melt-runbook` model, catalog, validator, and exemplar. A runbook is a valid workctl flow. The validator refuses a runbook that skips an environment (ci, then stage, then prod), names a host, carries an inline secret, drops or reorders a catalog step, or lets a production run step skip the cutover role. Every rule has a test, and 20 mutants of the rules all die. 
- M12, part two: the runbook engine. `Engine` runs one step or gate on a node of one environment. It refuses a step when the earlier environment lacks a live record for the digest, when a needed step has not passed, or when the node is in the wrong environment. Receipts skip a command until their ttl, dependency hash, or artifacts change. Gates are attested by humans only, with the cutover scope for the production gate. A failed production step after the migration triggers the eager rollback. Records are KMS-sealed and bound to kind, runbook, digest, and step. Every step writes an audit-first event. 29 engine tests pass and 16 rule mutants all die. - M12, part three: `melt runbook validate <file>`, `melt runbook emit <name>`, and `melt new-upgrade <name>` are in `melt-cli`. `melt new` now writes `runbooks/upgrade.yaml`. - M1, part seven: TLS for `melt-pg`. `Connection::connect_tls` and `Pool::with_tls` send Postgres's SSLRequest, and on `S` wrap the socket with `rustls` (the `ring` provider). The server's certificate must chain to a `TlsConfig` built from an explicit authority in PEM and must match the host, or a name given with `with_server_name`. There are no system roots, no switch to skip verification, and no fallback: a server that answers `N` is an error. Timeouts, notifications, and 600 KB payloads work through the TLS layer. `TestPg::enable_tls` builds a private authority and a server certificate inside the container and hands back only the authority. 4 tests on real Postgres (an encrypted session, a wrong name, an impostor server, a server without TLS, pools, timeouts, notifications, and bad PEM), and every mutant dies. A test also found that `openssl req -x509` makes a self-signed certificate that rustls rightly refuses as its own anchor, so the tests use a real authority. Not built: TLS for the IMAP adapter, a client certificate, and system roots as an opt-in.
- M2, part six: Shamir key splitting, `melt-cred::shamir` and `melt-cred::assembly`. `split` makes N checksummed shares of a key (M is 2 or more, N is 3 to 255, the secret up to 4096 bytes), each naming its set, M, N, and index. `recover` refuses damaged shares before any arithmetic, refuses shares from different splits, counts a duplicate once, catches a forged duplicate, tries M-subsets of the distinct shares (up to 2000) so a bad extra share, at any index, cannot block a rebuild that M good shares can make, and checks the result against a verifier. The sharing arithmetic is the `blahaj` crate (bought, and checked in a test against a separate Python computation over the same field). `Assembly` is the session: one share per holder, a share counts once, every step is recorded first and refused if the record fails, every holder is notified, the session ends at a deadline, and the rebuilt key is handed out once with a short life through `use_once`, which consumes it. 27 tests and every mutant dies except two whose effects cannot be seen from outside (wiping the shares after a rebuild, and a duplicate early exit). AUTH-D-006 is marked and AUTH-C-019 now has two tested flows. Not built: sealing the shares to holders' devices, and wiring a privileged operation such as master key rotation to demand an assembly.
- M4, part eight: support-assisted recovery, `melt-auth::support_recovery`. An operator with `recovery:request` opens a request for a user. M distinct operators with `recovery:approve` (M is at least two) each approve once, and only after a waiting period does a single-use grant file, through the same transaction that revokes every device. The operator who opened the request and the person being recovered can never approve, and the person or any approver can cancel during the wait. Every step is audited first, every device is told when a request opens, is cancelled, or completes, and a request lapses after its window (at most 30 days). One request may be open per user. 17 Postgres tests, and all mutants die after two rounds. AUTH-C-019 is marked. AUTH-D-006 (Shamir key splitting for privileged operations) stays pending, since this is the approval form and not the cryptographic one. Not built: passkeys, cookies, and the HTTP endpoints.
- M9, part six: `melt prune report`. It reads the analytics database with a reader role (password on standard input), scans a source tree for `DORMANT_BY_DESIGN` comments in Rust, TOML, TypeScript, JavaScript, and SQL files, and prints candidates, dormant features, blocked features with their reasons, active features, and features already in the pipeline. A malformed annotation anywhere stops the report, since skipping it could list a protected feature as a candidate. Build output and hidden directories are skipped, and a tree of more than 20,000 source files is refused. 7 tests, one end to end on real Postgres, and every mutant dies. Not built: the notice component in `melt-ui`, and wiring the report into a scheduled job.\n- M0, part three: unused-dependency lint in `melt check`. A crate that declares a dependency whose name, as an identifier, appears in none of its own Rust files fails the gate. A crate that must keep one lists it under `[package.metadata.melt] unused-ok` with the reason beside it. Only the wham demo shell needed that. Names match as whole words, so `serde` is not satisfied by `serde_json`, and build output and hidden directories are not source. 5 new tests and every mutant dies after two added tests. ARCH-C-018 is marked. Not built: a transitive tree audit (ARCH-C-013) and build time measurement (C-015).
- 13 October 2026, `melt-manifests-deploy`: `melt deploy`, `melt deploy status`, and `melt deploy stop` (`docs/design/deploy.md`). A spec of jobs and services, each a digest-pinned image from an OCI layout or a registry, runs on `melt-runtime` with secrets as read-only mounts, volumes, and a health gate. The launcher gained bind mounts (`ServiceSpec::mounts`, `open_tree` and `move_mount`, so an image's link cannot send a mount to the host). A run changes only what its fingerprints say changed, so the same release twice changes nothing and a dead service is repaired. A failed health check rolls the release back to the recorded one. Platform reads `PLATFORM_TOKEN_FILE` and `PLATFORM_DB_PASSWORD_FILE`. `platform/tests/deploy.rs` deploys Platform and Postgres, runs a Git round trip, rolls back a broken release, and upgrades. 10 root tests in `melt-cli/tests/deploy.rs`, 3 mount tests in `launcher.rs`, 13 unit tests. DEPLOY-C-003 and DEPLOY-C-016 are marked. Not built: a network policy per container (so the edge and the database share the host network), scheduled jobs, the pre-migration snapshot, and a separate Git worker workload.
- 9 October 2026: the Kubernetes direction is reversed. Melt does not target Kubernetes (`docs/decisions.md`). `melt manifests emit` and `melt manifests check` are removed with their 22 tests. DEPLOY-C-003, C-016, C-030, WORKER-C-006, ENV-C-007, and ENV-C-021 go back to pending, each with the melt-runtime equivalent that will satisfy it. Parts four and five below are history. Next: `melt-oci-launcher`, then `melt-manifests-deploy` for `melt deploy`.
- M9, part five: scheduled jobs in `melt manifests`. `emit` now writes two CronJobs (`flags-flip` hourly, running the flag scheduler, and `queue-sweep` every minute, returning expired queue claims), each with its own service account and Secret, running the app image by digest with arguments `job <name>`. The database policy admits the frontend and job pods and nothing else, jobs get their own egress policy, and no Service selects a job pod. `check` holds a CronJob to the container, secret, and digest rules and adds three: `concurrencyPolicy: Forbid` so runs never overlap, a restart policy of `OnFailure` or `Never`, and a five-field schedule. Jobs have no probes, so the probe rules skip them. 24 manifest tests and every mutant dies. Not built: the app's `job` subcommand that these run (no server binary exists yet), and egress limited to vendor hosts.
- M9, part four: `melt manifests emit` and `melt manifests check`. `emit` writes Kubernetes YAML for the frontend, the worker, and the database: a namespace, a service account per workload that mounts no token, Deployments and a StatefulSet with digest-pinned images, liveness and readiness probes, a read-only root filesystem, no capabilities, non-root, resource limits, and one Secret each mounted read-only. It also writes a default-deny network policy, the database reachable from the frontend only, the worker allowed to reach only the API and DNS, and a frontend spread across nodes. It refuses a tag instead of a digest and fewer than two frontend replicas. `check` holds any manifest set to the same rules and reports each break by resource. 17 tests with one per rule, and 42 mutants all die after one round of added tests. DEPLOY-C-003, C-016, C-030, WORKER-C-006, ENV-C-007, and ENV-C-021 are marked at manifest level. Not built: CronJobs, egress limited to vendor hosts (a plain NetworkPolicy cannot name hosts), image signing, and the deploy step that checks a live cluster.
- M9, part three: `melt init-host`. One recovery phrase becomes every secret the host needs: HKDF-SHA256 over its entropy, bound to a purpose and an epoch, gives one password per database role and the KMS master key (checked against an independent Python computation). The command creates the roles and databases through `melt-data::init`, logs in as each role with its derived password before writing anything, and writes `db/<role>.password` and `kms/master.keys` with mode 0600 in a 0700 directory that must be new or empty. The admin credential is used once and never written. The phrase and password come from standard input, never argv or the environment, and the module starts no child process (a source guard checks). `--generate` makes a new phrase and shows it once, only after success. A new epoch rotates the database passwords and the key file together. 14 tests on real Postgres and 26 mutants, all dead after two rounds. ENV-C-027 and ENV-C-028 are marked. Not built: the Kubernetes Secrets and the db-init Job (ENV-C-026), and the API signing key.\n- M0, part two: architecture lints in `melt check` (and so in `scripts/verify.sh`). Every direct dependency of every workspace crate needs a line in the dependency document. Every crate directory must be named in `docs/architecture.md`, and the crate list there may name only crates that exist. The browser crate may not depend on a server, db, or worker crate, and the server crate may not depend on a browser crate. A generated app passes all three. Run on melt itself, the lints found `glob`, `serde-saphyr` (twice), and `melt-runbook` undocumented, and all four are fixed. 13 tests and every mutant dies. ARCH-C-002, C-003, C-005, C-014, C-017, and C-020 are marked. Not built: unused-dependency detection (ARCH-C-018), a transitive tree audit (C-013), build time measurement (C-015), and contract versioning (C-019).
- M6, part three: the adversarial PII suite, and the scrubber it forced. `tests/pii_adversarial.rs` drives hostile input through `tracing` events, the bridge, and `scrub_row`: error paths through Display, Debug, and boxed error chains, panic and backtrace text, span names and fields, encoded addresses (percent, double percent, JSON and HTML escapes, fullwidth at sign), JSON inside strings, names followed by values in any text shape, credential shapes with no name (JWT, key prefixes, AWS and Google keys, private key blocks), cards and SSNs in every separator and as JSON numbers, keys that are themselves personal data, sensitive key spellings, ordinary text that must survive, idempotence, and a timing flood. A Postgres test writes hostile rows and searches every text column. The scrubber changed to meet it: keys normalise (`X-Auth-Token`, `api-key`), values after sensitive names are removed in free text, header lines lose the whole value, embedded JSON is judged by its keys, cards stored as numbers are redacted, and the pattern pass is linear. Real leaks it found: an address followed by a full stop, a non-ASCII address, every encoded address, a letter that lowercases to two characters switching off a pass, a card in a JSON number, an address used as a JSON key, a quadratic slowdown on repeated `@` and dashes, and short names like `sidebar=open` being over-redacted. 20 adversarial tests plus 31 unit tests. About 90 mutants over three rounds, and every mutant that changed what could leak now dies. The survivors are equivalent forms with the same effect. DATA-C-012 and DATA-C-034 are marked.
- M6, part two: `melt-test`. Golden fixtures: `record` turns a live response into a fixture with an allowlist of headers (no credentials ever reach disk), a scrubbed body, a URL without credentials or query, and a shape taken from the raw body so redaction is not drift. `drift` names removed, retyped, and added paths and status changes. `check_dir` refuses fixtures older than 30 days (exactly 30 passes), dated in the future (300 seconds of skew allowed), damaged, misfiled, or holding data the scrubber removes. `Replay` serves them by name. `melt lint-tests` scans test code and dev-dependencies for doubles and now runs in `scripts/verify.sh`. `melt fixtures check` is the command for the fixture rules. 26 tests. 63 mutants, 8 survived or did not match the first time, and all die now. TEST-C-018 and TEST-C-025 are marked. Not built: HTTP interception (needs `melt-http`), the scheduled refresh job (C-019), and the four suite workflows beyond the generated CI. The live recording driver (C-003, 12 November 2026): `melt fixtures record <name> --url URL --credential-file PATH` (`melt_test::live`) sends one named request with the melt-http client and writes the fixture through `record`, so the header allowlist, the scrubber, and the URL rules apply. The credential comes only from the file the operator names, never from an environment variable or the command line, and a request header that carries one is refused. The driver scans the fixture and every error for the credential in plaintext, hex, and base64 forms, refuses a fixture that holds it, and withholds an error that does. Only an operator runs it: no test or CI job calls it, and it needs network access. `tests/live_recording.rs` drives it against a loopback server that echoes the credential back. Defeat run: with `authorization` on the allowlist the echo test fails, and with the driver's own scan also removed the test's scan of the written fixture fails. Not built: a melt-cred lease as the credential source. One exemption, for fixtures only (12 November 2026): `scrub_fixture` keeps a non-negative integer under a `*_tokens` key directly inside a `usage` object, such as a model reply's `usage.input_tokens` or a batch result's `result.message.usage`, so a recorded model exchange can test cost and usage. `record` and `check_dir` both use it. A string, float, negative number, object, or array there is still redacted, a card-like count is still redacted, and the anomaly scrubber's telemetry key rule is unchanged.
- M8, part two: the IMAP adapter, `melt-etl::imap`, and `melt-runtime::testmail`. A small blocking IMAP client (capability, login, `EXAMINE`, `UID SEARCH`, `UID FETCH (BODY.PEEK[])`) behind the `Source` trait: identity is UIDVALIDITY, the cursor is a UID, enumeration is bounded by the batch and UIDNEXT, messages land as raw bytes and are never parsed, a dropped connection fails the batch and the next call reconnects, and every server response is bounded (line length, literal size, count, UIDNEXT range, UIDs outside the requested range). Only plain connections to loopback are accepted until `rustls` is built. The current suite has 33 fake-server tests and 2 Greenmail tests, including one end to end from Greenmail through the runner into encrypted rows in Postgres. No application crate currently invokes `melt-etl`; the adapter is a library awaiting application wiring. 41 mutants all die after two rounds. Nine principles, eleven checks, and five design rules are marked. Not built: TLS, IDLE, a per-mailbox concurrency pool (IMAP-D-010), and the three-layer audit hook for IMAP (D-006 uses the generic reconciliation already in place).
- M10, part one: `melt doctor [dir]` and the process files in `melt new`. `melt new` now writes thirteen workflows (build, lint, format, unit, integration, e2e, coverage, checklist, depends-on, issue-checklist, conflicts, single-issue, merge queue), `.github/ruleset.json` (no bypass actors, twelve required checks, a HEADGREEN merge queue), and the pull request template. `melt doctor` reads a repo and reports each drift once by name: a missing workflow, a job whose name differs from its check, a missing `pull_request` or `merge_group` trigger, a conflicts scan not scheduled every 30 minutes, ruleset drift, a template without `Depends-on`, a hook that gates on plans, and a tracked `next-prompt.md`. It also reports placeholders (e2e and coverage) and reminds that it cannot see GitHub. 8 doctor tests, and 26 mutants all die after one round. Not built: the workflow YAML for agent states (PROCESS-C-004), the check-name registration and ruleset application against GitHub (C-022, C-024), `melt-flow`, and `examples/agent-graph`.
- M9, part two: `melt-data::prune`, the usage report. Surfaces (feature, surface, kind) are declared by the deploy. The insert-only analytics role records events with no person in them, and a synthetic event proves instrumentation without counting as use. `report` lists candidates only when every surface was observed, at least two kinds of surface exist, the window is fully observed, and nothing was used. Otherwise a feature is active, dormant (a current `DORMANT_BY_DESIGN` comment, 180 day review), in the pipeline, or blocked with a reason. 3 unit tests, 15 Postgres tests, and 25 mutants all die on the first pass. PRUNE-D-001, P-001, P-002, P-006, D-004, and C-003 are marked. PRUNE-C-001 waits for a reference app that emits events. Not built: `melt prune report` as a CLI command, the CI scan that feeds annotations, and the deprecation notice component (needs melt-ui).
- M9, part one: `melt-data::flags`. Feature flags are rows (name, state, owner, notice, scheduled disable, disabled, removal eligible, silence days). A flag is created enabled with a notice and a disable date at least 30 days later, a scheduler flips it once and starts a silence period of at least 30 days, a complaint since the disable blocks code removal, a re-enable is one update, and archiving needs the silence period over. Rows are never deleted and every change writes an append-only event in the same transaction. Only a person with `flags:write` acts. 12 Postgres tests and 23 mutants all die after two rounds. Not built: the analytics usage report (PRUNE-D-001), the dormant-by-design annotation lint, the notice component, and `melt prune report`.
- M5, part three: `melt-queue::views`. `create_type_view` makes `task_queue_view_<type>` (filtered by agent type, `security_barrier`, ten safe columns, no claim token, claimant, error, or idempotency key) and grants `SELECT` on the view only. `Queue::task_view` and `pending_count` read through it, so one type never sees another's task and a type with no view is refused as unregistered. 4 new Postgres tests, and 10 of 10 mutants die after one added test for the grant. Not built: the dispatch endpoint (needs HTTP) and SSE.
- M4, part seven: the recovery flow, `melt-auth::recovery_flow`. Shards live in Postgres. `recover` rate limits, audits the attempt first, verifies, audits the success, then one transaction spends the shard, revokes and notifies every device (through a `Devices` trait the passkey store will implement), and files a ten minute single-use grant. A failed audit or a failed device revoke leaves the shard intact and no grant. A phrase works once. A shard replaced mid-recovery is not spent by it. Unknown users cost the same as known ones. Only a person can enroll their own shard. 15 Postgres tests. 23 mutants of the flow all die after two rounds. AUTH-D-007 and AUTH-C-017 are marked. AUTH-C-016 waits for passkeys, because the grant has nothing to enroll yet. Not built: passkeys, M-of-N support recovery, and the HTTP endpoints.
- M4, part six: recovery core. `melt-auth::mnemonic` does BIP-39 (24 words, 256 bit entropy plus checksum, the standard English list pinned by SHA-256, official test vectors). `melt-auth::recovery` builds the shard: Argon2id over the phrase entropy and a second factor with a random salt, sealed with the melt-cred envelope and bound to the user id. A wrong phrase, a wrong second factor, another user, and a tampered or under-cost shard all give the same refusal. Every rule has a test and the mutants of the new code all die. AUTH-D-007 stays pending in the ledger until the storage and re-enrollment flow exist. Not built: recovery storage in Postgres, the audited recovery flow that revokes old passkeys and notifies every enrolled device, self-initiated only with M-of-N for support recovery, and passkeys.
- M6, part one: the `melt-probe` core. A probe definition is validated (name, method, http or https url with no line breaks, header injection, at most a 5 minute timeout, at least one check). A run goes through a `Transport` trait, is judged by five check kinds (status, body text, JSON pointer value, header present, latency budget), and reports a client span in tier `probe` plus an error log on failure. Each run starts a W3C trace and sends `traceparent`, so the app's spans join the probe's trace. The probe never records headers, bodies, or URL credentials and queries. A `Streak` tracker fires once when failures reach a threshold and once on recovery. Every rule has a test and 19 mutants all die. No blueprint rule maps to probes, so the ledger did not change. Not built: the HTTP transport (needs the `melt-http` decision), the Chromium journey kind, and the container image.
- M12, part four: `melt runbook step|gate|attest|status`. Context comes from `MELT_ENV`, `MELT_RUNBOOK`, `MELT_DIGEST`, `MELT_KEYFILE`, `MELT_STATE_DIR`, and optional `MELT_NODE` and `MELT_REPOS`. A missing setting is an error. Exit codes: 0 done, 1 failed, 2 blocked, 3 refused, 75 parked. Four mutants of the new code all die. Not built: verifying an operator's identity and scopes against a melt-auth token (today they come from `MELT_OPERATOR` and `MELT_OPERATOR_SCOPES`), and the events going to `episodes`.
- M12, part five, 10 October 2026: runbook state in Postgres through `melt-pg`. `melt-runbook::pg` has `PgStore` for sealed receipts and attestations in `runbook_records`, `PgEventSink` for the audit record in `runbook_events`, and `EpisodesSink`, which writes every event to `episodes.logs` with one trace id per runbook and digest. Both tables are framework tables in the master seed. `melt runbook` uses Postgres when `MELT_RUNBOOK_DB_HOST` is set and refuses an unseeded database. The file store stays for offline use. Real-Postgres tests run a runbook and read back its receipts, audit rows, and episodes rows. Defeat run: with the episodes write dropped, the test fails with 0 episodes rows against 27 audit rows.
- M8, part one: `melt-etl`. The `Source` trait (identity, fetch after a cursor, enumerate), a runner that follows the blueprint order, and Postgres tables for the journal, its history, epochs, the run ledger, batch manifests, an encrypted idempotent raw sink, and quarantine. Persist and cursor commit are one transaction. Poison items quarantine or halt. Budgets, overlap re-reads, one runner per stream, and three levels of reconciliation. 18 integration tests, one per checklist item and failure mode. Not built: the IMAP adapter and a cross-store sink. Next: the IMAP adapter (M8), probes (M6), then the UI and deploy milestones.
- M5, part two: `melt-worker`. Startup refuses any database setting, and the crate depends on no database (a guard test checks). A permit-bounded loop, a heartbeat that extends the claim and drops the result if the claim is lost, panic containment, a drain on shutdown, SHA-256-only audit records, and a process spawner that refuses shells, clears the environment, caps output, and kills on timeout. Mutation testing exposed three test defects (endless waits, an output cap hiding a leak, an untested lost-claim branch), all fixed. Not built: the HTTP client and the API server side, signal wiring, twin mode in the worker. Next: per-type views and dispatch in `melt-queue`, then ETL (M8) and probes (M6).
- M5, part one: `melt-queue`. One `task_queue` table with a status check and partial indexes, a single-statement atomic claim (`FOR UPDATE SKIP LOCKED`), idempotency keys, a personal-data denylist on payloads, exponential backoff to `dead`, a claim token that changes on every claim and is required by every step, an audited sweep, and per-type NOTIFY. 16 integration tests and 10 of 10 core mutants killed after one added test. Next: `melt-worker` (loop, drain, refusal of database settings), the per-type views, then dispatch.
- M4, part five: twin credentials and dual attribution. A `twin` claim enforced by an `Environment` at the authentication boundary (production refuses twin tokens, a twin accepts only its own, both before any store lookup), one-hour twin credentials, teardown that revokes them all, and the audit record now names the person and the worker (`on_behalf_of`, actor kind `worker`). Seven isolation mutants all killed. Next: M5 queue and worker logic (no HTTP needed for the queue table and claim), then passkeys.
- M4, part four: `melt-auth::agents`. A registry and issuance path where only a human with the registry scopes can register, rescope, disable, or mint tokens for an agent, never with scopes they do not hold. Tokens carry the agent's current scopes and last at most a day. Rescoping or disabling revokes every outstanding token at once. Each mutation is audited first. Six authorization mutants all killed. Next: twin credentials, then passkeys (WebAuthn), cookies with the HTTP layer, and recovery.
- M4, part three: `melt-auth::ratelimit`. Token buckets and a progressive delay (three free failures, then 1s doubling to a 300s cap), each keyed by client address and by account, combined in `LoginGuard`. Bounded memory, exact time-injected tests, and all mutants killed. Counters are per process, so a shared limiter stays open work. Next: the agent registry and issuance path, twin credentials, then passkeys.
- M4, part two: `melt-auth::authenticator`. A Postgres revocation table checked on every request, single-use delegated tokens consumed with an atomic insert (16 racing threads, one winner), delegated tokens bound to a task and refused as ordinary credentials, `Principal` with exact and suffix-wildcard scopes, and a denied request when the revocation store is down. Only user tokens are cached, for at most 60 seconds. Next: HTTP cookies and middleware need the HTTP decision. Independent work next: rate limits with progressive delay, agent registry and issuance path, twin credentials.
- M4, part one: `melt-auth::token`. ES256 with the algorithm fixed in code, four credential classes with lifetime caps (user 1h, agent 24h, worker 24h, delegated 15m), delegated tokens bound to a task and a principal, strict header and claim parsing, key rotation by `kid`, and one error for every failure. 15 tests, and each security check was mutation-tested. Next: revocation with a durable `jti` store and cache, then the request authenticator.
- M3, part one: `melt-telemetry` storage and export. OTLP-shaped span and log rows with validation, a PII scrubber at the sink, the `episodes` schema (spans, logs, analysis cursor) with grants that give the app role read, write, and delete but never DDL, and a buffered exporter (batch, interval, flush, and shutdown triggers, a bounded queue that drops the oldest row and counts it, retry on failure without loss, and a disable guard that builds nothing). Part two added the `tracing` bridge (`melt-telemetry::bridge`: closed spans and events become OTLP rows, a valid `traceparent` field is adopted on root spans, an error event fails its span) and W3C trace context with the SQL query tag (`melt-telemetry::trace`). No `opentelemetry` crate is used, because the rows are already OTLP-shaped. A test carries one trace id from a request header through a span and a log into Postgres, then joins them in one query. Still not built: the cross-tier trace query API, the analysis cursor logic, and the browser error endpoint (needs the HTTP decision). Next: `melt-auth` (M4).
- M2, part five (replaced on 1 October 2026 by `melt-data::seed` and `melt-data::moves`, see `docs/decisions.md`): the layer-three migrator, `melt-data::migrate`. Migrations carry an `NNN_description` id, five compatibility boxes and a rollback note (an unchecked box or missing note is refused before the database is touched), a pre-check, idempotent `up`, and a post-check. Each runs in one transaction with its record, so a failed post-check leaves nothing. It refuses a database ahead of the migrator, takes an advisory lock, and offers `pending` for the deploy agent to read. Tests on real Postgres cover ordering, retry after a fix, concurrent index builds, the lock, and an expand-then-contract example. Next: M3 telemetry (no HTTP decision needed for the store and emit layer), then M4 auth.
- M2, part four: audit-first access. `melt-data::audit` writes to the separate audit database through `audit_w` (insert only), encrypts justifications with their own key id, and applies its own layer-two DDL. `Registry` now requires an audit log and an `Accessor` on every call: the entry is written first and the access is refused if it cannot be. Tests: entries exist before data returns, a downed audit store refuses read, create, and update with nothing changed, missing-id probes leave a denied trace, and `audit_w` cannot read, edit, or erase its log. Next: layer-three migrator, then M3 without the HTTP decision (telemetry) or M4 auth.
- M2, part three: field encryption. `melt-data::registry` seals sensitive properties as `{"$enc": envelope}` before insert, using the type's `kms_key_id` with the entity id and property name as authenticated context, and opens them on read. Tests on real Postgres show no plaintext at rest, no ciphertext moved between entities or fields, plaintext written around the registry is detected, a fresh nonce per write, and `reencrypt_stale` moving rows to a rotated key while old rows stay readable. Encrypted properties are not searchable. Next: audit-first reads, then the layer-three migrator.
- M2, part two: `melt-cred::keyfile` loads master keys from a `<version>:<hex>` file and refuses symlinks and any mode that lets group or world in. `generate` creates a key file with mode 0600 from the first byte and never overwrites. Errors name the line and never echo key text. Next: field encryption in `melt-data` through the KMS.
- M2, part one: `melt-cred::kms` does envelope encryption (AES-256-GCM, HKDF per-key derivation, key version in the envelope, key id and context as authenticated data), rotation that keeps old data readable, and a data-key cache capped at five minutes and zeroized. Its known-answer vector was checked independently with Python `cryptography`. Not built yet: master keys loaded from a permission-checked file, `melt-data` field encryption using it, leases, revocation, audit, Shamir, the local socket.
- Test containers: Postgres tests run only through `melt_runtime::testpg`, the house DIY container helper. A launcher that cannot run (not root, no cgroup v2) fails the run. Guard tests forbid any host-Postgres reference and check the server is a labelled loopback-only `postgres:16` container.
- M1, part six: JSON Schema validation and the registry. `melt-data::jsonschema` is a fail-closed validator for a fixed keyword subset (a schema using anything else is refused, never ignored). `melt-data::registry` registers types and validates every create and update before insert, with optimistic-lock updates, and refuses types with sensitive properties until field encryption exists. JSON uses `serde_json`. Next: field encryption (M2), audit-first reads, the layer-three migrator.
- M1, part five: `melt-data::schema` (layer two) creates `entity_types`, `entities`, `relations`, and `schema_migrations` with `CREATE IF NOT EXISTS` only. Tests as `app_rw` on real Postgres cover foreign keys, cascade, the sensitive-needs-key check, and denied DDL. Next: JSON Schema validation and the registry API.
- M1, part four: `melt-data::init` (layer one) creates the three databases and roles, revokes PUBLIC connect, grants least rights through default privileges, and re-runs to rotate passwords. `melt-pg::escape` quotes identifiers and DDL literals. Real-Postgres tests show `audit_w` can insert and nothing else, and no role reaches another role's database. Next: layer two (graph tables), registry, validation.
- M1, part three: `melt-pg` has a blocking `Pool` (lazy open, max size, waiters wake on return, broken connections dropped) and `Pools`, which refuses two pools that share a role or database. Tested with three real roles on three databases and a cross-database login denied.
- M1, part two: `melt-runtime::testpg` starts a labelled throwaway Postgres 16 on a random port, removes it on drop, and `sweep_orphans` clears leftovers. `melt-pg` tests use it. The backend was the docker CLI until `melt-testpg-on-launcher` (12 October 2026) moved it, and `testmail`, onto `melt-runtime`'s launcher with a published loopback port and a named user (docs/decisions.md, 2026-10-12).
- M1, part one, 29 September 2026: `melt-pg` connects to Postgres 16 with SCRAM-SHA-256, checked against the RFC 7677 vector and a real server. It runs parameterized queries through the extended protocol, batch SQL, and LISTEN/NOTIFY, and it reads SQLSTATE from server errors. A connection stays usable after an error. Integration tests start a throwaway container on a random port and remove it on drop. Not done in M1 yet: TLS through `rustls`, the three role pools, `melt-runtime` launching the test container, `melt-data` (graph tables, registry, migrator, audit-first reads). SCRAM has no SASLprep, so non-ASCII passwords may fail.
- 18 October 2026, `melt-testpg-unprivileged-all-tests`: one full pass of the `ci` package list (`platform`, `melt`, `ccsd`, `anomaly`, `chord-server-rs`) as uid 1003 on the stock host: no sudo, no docker group, delegated user cgroup, load average about 2. 1195 tests passed and 35 failed. Every test that starts Postgres through `testpg` passed. All 35 failures are launcher tests that need root with `CAP_SYS_ADMIN` (`support/mod.rs:316`), not `testpg` tests: `melt-cli` `deploy` (10), `melt-runtime` `launcher` (17), `melt-runtime` `restart` (7), and `superfield-platform` `deploy` (1). They are filed as `melt-runtime-unprivileged` in the plan.
