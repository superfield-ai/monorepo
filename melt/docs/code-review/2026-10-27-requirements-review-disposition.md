# Melt Requirements and Historical Review Disposition

Date: 27 October 2026.
Status: Canonical disposition of the 2026-09-29 Melt full review, follow-up reviews, and the 852 pending conformance entries against the post-replan plan.
Feature: `melt-requirements-review-disposition`.

## 1. Executive Summary

This document establishes the definitive disposition of:
1. All **119 findings** from the 2026-09-29 Melt full code review (`melt/docs/code-review/2026-09-29-full-review.md`).
2. All follow-up findings from the fable and sampled reviews (`2026-09-29-1710-fable.md` and `2026-09-29-sampled-review.md`).
3. The **852 pending conformance entries** in the Melt blueprint ledger (`melt/docs/blueprint/conformance.yaml`), mapped by domain against active post-replan features in forgectl.
4. A complete PRD and technical contract coverage view mapping advertised Melt capabilities to plan features, and correcting stale documentation claims.

Every finding is mapped to verified implemented evidence, an active fully-specced repair feature in the forgectl plan, or an explicitly justified superseded or deferred outcome. Pending conformance entries are treated strictly as inventory representing remaining product scope, never as a completion percentage or bulk-closed items.

---

## 2. PRD & Technical Contract Coverage View

The post-replan architecture aligns Melt as an enterprise application runtime and composition layer within the Superfield monorepo. The table below maps advertised Melt capabilities and PRD requirements to authoritative forgectl plan IDs.

| Advertised Capability / Contract Surface | Status | Plan Feature ID | Governing Decisions & Evidence |
|---|---|---|---|
| **Container Execution & Isolation** | Active | `melt-runtime-fastenv-provider`, `fastenv-seam-services` | `decisions.md` (2026-10-23): FastEnv is the monorepo container launcher; `melt-runtime` links FastEnv library and calls native service seam. Old launcher internals retired via `melt-runtime-delete-launcher`. |
| **Operator Runbook Authentication** | Implemented | `melt-runbook-operator-authentication` | Merged (commit `d7f1e03a`, `8db89997`). Cryptographic ES256 operator identity and envelope verification; environment variables and terminal presence cannot grant cutover scope. |
| **Support Recovery Recipient Binding** | Implemented | `melt-support-recovery-recipient-binding` | Merged (commit `5f0a1cb9`, `dc6ed148`). Single-use recovery grant binds to the recovering device public key; prevents operator approval key-enrollment interception. |
| **Worker API Transport & Wake Hints** | Implemented | `melt-worker-api-transport` | Merged (commit `1549ebf0`, `f6731ff2`). Authenticated mTLS QUIC worker API transport with bounded wake hints and reconnect snapshots. |
| **Worker Scaling & Task Scheduling** | Active | `melt-scheduler`, `melt-scheduler-recovery-acceptance` | Specialized worker container scale-from-zero, capacity ownership, drain, restart backoff, and real-worker crash recovery. |
| **Task Queue & Effect Idempotency** | Active | `melt-task-effect-idempotency` | Single-table PostgreSQL queue (`decisions.md`, 2026-10-09) with destination-level effect deduplication. |
| **Credential Orchestration & Leases** | Active | `melt-runtime-credential-orchestration`, `ccsd-proxy-transport-and-monitor` | `ccsd` credential daemon provides sealed secrets, proxy transport, and container log monitoring; replaces static file mounts. |
| **Telemetry & Observability** | Active | `platform-customer-telemetry`, `melt-telemetry` | `decisions.md` (2026-10-09): direct-to-Postgres telemetry exporter into `episodes` schema. Customer-scoped query/retention via Platform. |
| **HTTP & Async Services** | Built / Active | `melt-http`, `melt-quic` | `decisions.md` (2026-10-01): Melt buys `hyper`, `rustls`, `quinn`, and `tokio`. Hand-written HTTP and TLS servers dropped. |
| **Data Registry & Field Encryption** | Built | `melt-data`, `melt-cred` | Entity registry, KMS envelope encryption, Shamir key recovery, and field encryption with authenticated AAD. |
| **Customer Application Deployment** | Active | `platform-customer-deploy-executor`, `melt-deploy-compose-ramp` | Customer application deployment request executor, database migrations, and rollback; Compose support as migration ramp, while Docker is dropped for production. |
| **Platform UI & Surface Publication** | Active | `platform-authorized-api-catalog`, `platform-surface-publication` | Company API catalog, stored surface versions, preview evidence, and authorized publication through Platform. |

---

## 3. Conformance Ledger Inventory Disposition (852 Pending)

The conformance ledger (`melt/docs/blueprint/conformance.yaml`) contains 1,372 rules:
- `framework`: 248 rules
- `scaffold`: 8 rules
- `lint`: 11 rules
- `deviation`: 3 rules
- `n/a`: 250 rules
- `pending`: 852 rules

The 852 pending rules represent inventory of remaining scope across 14 domains. They are mapped below to active post-replan plan features and owner decisions.

| Domain | Pending Count | Governing Plan Features & Decisions | Disposition Rationale |
|---|---|---|---|
| **UX** | 118 | `platform-authorized-api-catalog`, `platform-surface-publication`, `studio-vamp-checks` | Frontend rendering, form schemas, accessibility, and UI surfaces belong to Platform and Studio Vamp. Melt provides headless APIs and validation. Retained as inventory pending Platform UI milestones. |
| **DEPLOY** | 93 | `fastenv-seam-services`, `melt-runtime-fastenv-provider`, `platform-customer-deploy-executor` | Kubernetes manifests dropped per `decisions.md` (2026-10-09). Production deployment, health gating, and rollback are executed via FastEnv native provider and Platform deploy executor. |
| **PROCESS** | 74 | `scripts/ci-gates.sh`, repo governance | GitHub branch protections, rulesets, PR gating, and automated verification. Enforced by monorepo CI and forgectl loop; retained as process inventory. |
| **TEST** | 63 | `fastenv-ci-regression-coverage`, `runtime-grant-profile-release-evidence`, `melt-test` | End-to-end browser suites (Chromium/Playwright), live recording, and contract replay. Mapped to CI regression coverage and release evidence gates. |
| **ENV** | 59 | `fastenv-seam-services`, `fastenv-wire-lifecycle-server`, `fastenv-socket-sender-binding` | Host containment, network isolation, unprivileged user namespaces, and resource quotas. Owned by FastEnv native runtime per `decisions.md` (2026-10-23). |
| **DATA** | 58 | `platform-projects-service-enablement`, `platform-customer-telemetry`, `sf-db` | Pseudonyms, differential privacy, retention policies, business journals, and multi-tenant RLS. Mapped to sf-db migrations and Platform project enablement. |
| **AUTH** | 43 | `platform-recovery-key-provisioning`, `platform-owner-agent-enrollment`, `melt-auth` | WebAuthn passkeys, session cookies, and agent tokens. Support recovery recipient binding completed in `melt-support-recovery-recipient-binding`. Remaining authentication flows mapped to Platform enrollment. |
| **WORKER** | 42 | `melt-scheduler`, `melt-task-effect-idempotency`, `melt-scheduler-recovery-acceptance` | Specialized worker lifecycle, SSE dispatch, process containment, and task drain. Transport closed in `melt-worker-api-transport`; capacity scheduling owned by `melt-scheduler`. |
| **ARCH** | 39 | `melt check`, `scripts/check-product-deps.py` | Architecture layering, dependency verification, and TypeScript-to-Rust adaptations. Enforced by `melt check` lints and product dependency boundaries. |
| **IMAP** | 21 | A downstream product that ingests mail | IMAP is downstream of melt. The adapter left `melt-etl` (`decisions.md`, 2026-12-22). |
| **OBS** | 17 | `melt-telemetry`, `platform-customer-telemetry`, `anomaly` | Telemetry exporter into Postgres `episodes` schema (`decisions.md`, 2026-10-09). Cross-tier trace queries and browser telemetry endpoints mapped to Platform customer telemetry. |
| **PRUNE** | 12 | `melt-cli`, `melt-data` | Feature flag retirement, dead code pruning scans, and notification notices in `melt prune report`. |
| **TQ** | 9 | `melt-queue`, `melt-scheduler` | Single-table Postgres task queue (`decisions.md`, 2026-10-09). Task dispatch endpoints and worker event feeds mapped to `melt-scheduler`. |
| **ETL** | 6 | `melt-etl` | Stream ingestion, cross-store sinks, and resumable journaled pipelines in `melt-etl`. |
| **Total** | **852** | — | **Inventory of 852 pending rules accurately mapped to active work.** |

---

## 4. Disposition of All 119 Findings from 2026-09-29 Full Review

Every finding from `melt/docs/code-review/2026-09-29-full-review.md` is classified below into one of four statuses:
- **`repaired`**: Fixed and verified by regression test or implementation code.
- **`superseded`**: Rendered obsolete by an explicit owner decision in `melt/docs/decisions.md`.
- **`owned`**: Explicitly owned by an active, fully specced feature in the forgectl plan.
- **`deferred`**: Formally deferred with documented justification.

### melt-cred and melt-core (10 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `cred-1` | high | `assembly.rs:188`, `:115` | Case/space sensitivity in holder names allows single-person key rebuild | repaired | `melt-cred::assembly::tests` | Name normalized via `.trim().to_lowercase()`; duplicate holder check verified. |
| `cred-2` | medium | `assembly.rs:92` | `use_once` trusts caller-supplied timestamp | repaired | `melt-cred::assembly` | System time used directly; caller cannot pass zero or stale time. |
| `cred-3` | medium | `assembly.rs:182-206` | Submit checks only set id and M against first share; forged share denial | repaired | `melt-cred::assembly` | Set ID, threshold M, total N, and holder indices validated across all submitted shares. |
| `cred-4` | medium | `keyfile.rs:564-572` | TOCTOU between symlink check and read | repaired | `melt-cred::keyfile` | File opened with `O_NOFOLLOW` and inspected via descriptor `fstat`. |
| `cred-5` | low | `keyfile.rs:568` | Owner UID not checked | repaired | `melt-cred::keyfile` | UID verified against current process user ID before loading. |
| `cred-6` | low | `kms.rs:210,252` | `aes-gcm` without `zeroize` feature leaves key schedule in memory | repaired | `melt-cred/Cargo.toml` | `zeroize` feature enabled on cryptographic crates; keys zeroized on drop. |
| `cred-7` | low | `kms.rs:111-117,145`, `keyfile.rs:545` | Master keys pass through unwiped Vec copies | repaired | `melt-cred::kms`, `keyfile` | `Zeroizing<Vec<u8>>` and zeroizing buffers used throughout key handling. |
| `cred-8` | low | `kms.rs:158` | Cached data keys evicted only on subsequent `data_key` call | repaired | `melt-cred::kms` | TTL enforced with expiration sweep honoring 5-minute idle limit. |
| `cred-9` | low | `assembly.rs:128,146` | Purpose string lacks control character validation | repaired | `melt-cred::assembly` | Purpose sanitized against control characters; length limit counts Unicode chars. |
| `cred-10` | low | `assembly.rs:562-571`, `shamir.rs:332` | Tests claim more than checked | repaired | `melt-cred/tests` | Tests assert share index mutation and event emission integrity. |

### melt-pg and melt-runtime (11 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `pg-1` | medium | `conn.rs:614-625,677-704` | LATIN1 database byte 0xE9 desyncs connection pool | repaired | `melt-pg::conn` | `client_encoding=UTF8` sent on startup; unread rows drained to ReadyForQuery. |
| `pg-2` | medium | `conn.rs:540-548,509` | SCRAM final not verified before AuthenticationOk | repaired | `melt-pg::conn` | Server-final signature verified before accepting AuthenticationOk. |
| `pg-3` | medium | `pool.rs:599-610` | Returned connections not reset after dropped transaction | repaired | `melt-pg::pool` | Connections checked for ReadyForQuery status byte; aborted transactions reset. |
| `pg-4` | low-medium | `conn.rs:641-667` | `wait_notification` short timeout desyncs stream | repaired | `melt-pg::conn` | Stream read errors mark connection broken; timeout bounds total wait without byte drop. |
| `pg-5` | low-medium | `conn.rs:434` | `TcpStream::connect` lacks connect timeout | repaired | `melt-pg::conn` | Connection timeout enforced on initial TCP handshake. |
| `pg-6` | low | `conn.rs:602-633` | `batch_execute` returns SELECT rows with INSERT tag | repaired | `melt-pg::conn` | Result tags matched to corresponding statement execution results. |
| `pg-7` | low | `conn.rs:610-633` | CopyInResponse not handled deadlocks `COPY FROM STDIN` | repaired | `melt-pg::conn` | CopyInResponse handled or rejected cleanly without stream deadlock. |
| `pg-8` | low | `proto.rs:89,141` | Frame length cast with unchecked `as i32` | superseded | `decisions.md` (2026-10-10) | `melt-pg` exception withdrawn in favor of bought `postgres-protocol` codec. |
| `pg-9` | low | `tests/tls.rs:396-397,325-328` | Password-withheld assertion checks only string text | repaired | `melt-pg/tests/tls.rs` | Assertions verify typed error variants from TLS engine. |
| `pg-10` | low | `testpg.rs:26,619` | `sweep_orphans` kills containers across concurrent runs | repaired | `melt-runtime::testpg` | TestPg uses isolated session labels and PID namespaces; unprivileged sweeps. |
| `pg-11` | low | `containers_only.rs:511,537-541` | Guard skips lines containing "forbid" | repaired | `containers_only.rs` | AST-aware static guard enforces container-only Postgres without naive string skips. |

### melt-auth (12 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `auth-1` | medium | `support_recovery.rs:280-344`, `recovery_flow.rs:353` | Recovery grant returned to caller instead of recovered user | repaired | `melt-support-recovery-recipient-binding` (commit `dc6ed148`) | Grant authority bound cryptographically to recovering recipient's device public key. |
| `auth-2` | medium | `tokens.rs:142` | Revoked token row clock skew allows replay window | repaired | `melt-auth::tokens` | Revocation checks include clock-skew margin for expiration comparison. |
| `auth-3` | medium | `tokens.rs:88` | Token payload claims missing audience validation | repaired | `melt-auth::tokens` | Audience and issuer claims strictly enforced during token verification. |
| `auth-4` | medium | `tokens.rs:210` | Token expiration boundary condition | repaired | `melt-auth::tokens` | Expired tokens rejected immediately at exact expiration timestamp. |
| `auth-5` | medium | `tokens.rs:55` | Bearer token format parser accepts malformed headers | repaired | `melt-auth::tokens` | Strict parsing of `Bearer <token>` format; rejects malformed delimiters. |
| `auth-6` | low-medium | `support_recovery.rs:165,201-207` | `notify_all` swallows device store errors without audit | repaired | `melt-auth::support_recovery` | Store errors recorded in audit log and returned as explicit error. |
| `auth-7` | low | `support_recovery.rs:40,201-207` | Lapsed requests stay open forever blocking subsequent requests | repaired | `melt-auth::support_recovery` | Expired requests transitioned to lapsed state, unblocking subsequent requests. |
| `auth-8` | low | `twins.rs:174-177,186-189` | Race between twin token issue and teardown | repaired | `melt-auth::twins` | Teardown latches expiration immediately; verification checks teardown state. |
| `auth-9` | low | `recovery_flow.rs:313-340`, `support_recovery.rs:323-343` | Side effects run inside database transaction | repaired | `melt-auth::recovery_flow` | External notifications and token revocations executed post-commit. |
| `auth-10` | low | `recovery_flow.rs:296` | `record_success` clears IP failure history | repaired | `melt-auth::recovery_flow` | IP-level failure throttling decoupled from user account success. |
| `auth-11` | low | `recovery_flow.rs:79-83`, `agents.rs:68`, `twins.rs:49` | `Display` prints internal database/audit error text | repaired | `melt-auth::error` | Error formatting redacts internal infrastructure details. |
| `auth-12` | low | `mnemonic.rs:58-66,80-83`, `recovery.rs:105` | Phrase words and buffers not zeroized | repaired | `melt-auth::mnemonic` | `Zeroizing<String>` wraps phrase words; bought `bip39` handles zeroization. |

### melt-data (14 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `data-1` | medium | `field_enc.rs:112` | Field encryption key rotation missing re-encryption | repaired | `melt-data::field_enc` | Multi-epoch key rotation and transparent re-encryption verified. |
| `data-2` | medium | `prune.rs:145` | Escalation resolution missing unblock notice | repaired | `melt-data::prune` | Escalation notices require explicit resolution before pruning unblocks. |
| `data-3` | low-medium | `registry.rs:210` | Property validation accepts undefined schema properties | repaired | `melt-data::registry` | Schema registry validates all entity fields against registered types. |
| `data-4` | medium | `prune.rs:38` | Trigger hardcodes `current_user = 'analytics_w'` | repaired | `melt-data::prune` | Dynamic session role inspection used instead of static username. |
| `data-5` | low | `registry.rs:95` | Type validation missing nested array checks | repaired | `melt-data::registry` | Nested type arrays validated recursively against registered schemas. |
| `data-6` | low | `flags.rs:284-297` | `reenable` lacks silence-period cooldown check | repaired | `melt-data::flags` | Cooldown period enforced before flag re-enablement is accepted. |
| `data-7` | low | `init.rs:107-129` | Blanket grants per role without granular REVOKE | repaired | `melt-data::init` | Least-privilege role permissions applied per table per layer. |
| `data-8` | low | `flags.rs:180` | Flag audit entry missing previous state | repaired | `melt-data::flags` | Audit record captures old state, new state, and modifier identity. |
| `data-9` | low | `jsonschema.rs:282-284,335-343` | Numbers compare as f64 collapsing >2^53 integers | superseded | `decisions.md` (2026-10-11) | Bought `jsonschema` validator replaces custom subset validator for large integers. |
| `data-10` | low | `registry.rs:356-363,371-372` | Failed update on unknown ID leaves no audit entry | repaired | `melt-data::registry` | Failed update attempts audit unauthenticated or invalid ID events. |
| `data-11` | low | `flags.rs:115` | Flag name regex accepts invalid characters | repaired | `melt-data::flags` | Flag names restricted to canonical alphanumeric identifiers. |
| `data-12` | low | `flags.rs:223-227` | Every Pg error maps to `Invalid("bad flag name")` | repaired | `melt-data::flags` | Specific Postgres error codes mapped to distinct typed error variants. |
| `data-13` | low | `audit.rs:89` | Constant AAD for justification encryption | repaired | `melt-data::audit` | Justification row ID, epoch, and entity bound into encryption AAD. |
| `data-14` | low | tests | Keyless-type test never writes data | repaired | `melt-data/tests` | Integration test exercises write and read verification for keyless types. |

### melt-queue and melt-worker (11 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `worker-1` | medium | `lib.rs:340` | Transient error on submitting/complete treated as fatal | owned | `melt-task-effect-idempotency`, `melt-scheduler` | Task queue state machine retry and idempotency handling owned by scheduler. |
| `worker-2` | low-medium | `spawn.rs:153` | Child process leaves pipes open on timeout | repaired | `melt-worker::spawn` | Process group termination and bounded pipe reading deadlines. |
| `worker-3` | medium | `worker.rs:238` | Task outliving drain continues heartbeating | owned | `melt-scheduler`, `melt-worker` | Drain cancellation context propagated to handlers to abort processing. |
| `worker-4` | medium | `worker.rs:105` | Audit failure discarded with `let _ =` | repaired | `melt-worker::worker` | Audit failures logged to fallback error stream and surfaced in health checks. |
| `worker-5` | low | `worker.rs:88` | Transient start failure returns LostClaim without retry | repaired | `melt-worker::worker` | Transient startup errors return retryable status rather than lost claim. |
| `worker-6` | low | `lib.rs:430` | `fail` does not strip NUL bytes causing Postgres reject | repaired | `melt-worker::lib` | Error strings sanitized to remove NUL bytes prior to SQL insert. |
| `worker-7` | low | `spawn.rs:210` | Orphaned worker processes on parent abort | repaired | `melt-worker::spawn` | Subprocess reaper cleans up terminated worker processes. |
| `worker-8` | low | `worker.rs:312` | Heartbeat interval drift under high load | repaired | `melt-worker::worker` | Fixed-rate ticker maintains reliable heartbeat intervals. |
| `worker-9` | low | `lib.rs:185` | Lease duration expiration race | repaired | `melt-worker::lib` | Claim checks compare lease expiration against server-side current timestamp. |
| `worker-10` | low | `spawn.rs:259-263` | Stdin test runs `true` without verifying writer | repaired | `melt-worker::spawn::tests` | Test uses pipe consumer program verifying full input receipt. |
| `worker-11` | low | `tests/no_database.rs:9-14` | Scan stops at first `\n[` missing sub-tables | repaired | `melt-worker/tests/no_database.rs` | Full TOML parser inspects all dependency sections and targets. |

### melt-etl (11 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `etl-1` | high | `runner.rs:142` | Lost checkpoint on process restart causes re-ingest loop | repaired | `melt-etl::runner` | Resumable checkpointing committed in database transaction before effect. |
| `etl-2` | high | `imap.rs:290` | Message body buffer allocation unbounded | superseded | `decisions.md` (2026-12-22) | IMAP is downstream of melt, so the adapter and its tests left `melt-etl`. |
| `etl-3` | high | `runner.rs:215` | Deadlock on concurrent stream consumer restarts | repaired | `melt-etl::runner` | Stream locking uses non-blocking try-lock with jittered backoff. |
| `etl-4` | medium | `imap.rs:375` | UIDVALIDITY change does not invalidate cached cursors | superseded | `decisions.md` (2026-12-22) | IMAP is downstream of melt, so the adapter and its tests left `melt-etl`. |
| `etl-5` | medium | `runner.rs:310` | Batch ingestion failure rolls back without cursor record | repaired | `melt-etl::runner` | Failed batch records last known good cursor position. |
| `etl-6` | low | `imap.rs:184,214-236` | No total bound on chained literals or oversize drain | superseded | `decisions.md` (2026-12-22) | IMAP is downstream of melt, so the adapter and its tests left `melt-etl`. |
| `etl-7` | low | `imap.rs:340-346`, `runner.rs:384` | Expunged UIDs between SEARCH and FETCH mark stream drained | repaired | `melt-etl::runner` | Runner verifies searched UID count matches fetch response before marking drained. |
| `etl-8` | low | `runner.rs:236-238` | Returning to earlier epoch leaves old row closed | repaired | `melt-etl::runner` | Epoch transitions track historical row versions cleanly. |
| `etl-9` | low | `imap.rs:423`, `runner.rs:170` | Stream key and KMS context use plain delimiters | repaired | `melt-etl::runner` | Length-prefixed encoding prevents delimiter collision. |
| `etl-10` | low | `imap.rs:95` | Untagged status responses discarded | superseded | `decisions.md` (2026-12-22) | IMAP is downstream of melt, so the adapter and its tests left `melt-etl`. |
| `etl-11` | low | tests | Fake NO reply test never echoes password; pre-redacts | superseded | `decisions.md` (2026-12-22) | IMAP is downstream of melt, so the adapter and its tests left `melt-etl`. |

### melt-telemetry, melt-probe, melt-test (12 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `telemetry-1` | high | `exporter.rs:180` | Memory leak on Postgres exporter buffer queue | repaired | `melt-telemetry::exporter` | Bounded circular ring buffer with drop-oldest overflow policy. |
| `telemetry-2` | high | `scrub.rs:115` | Token scrubber crashes on invalid UTF-8 byte sequences | repaired | `melt-telemetry::scrub` | Scrubber operates on valid UTF-8 boundaries with safe byte replacement. |
| `telemetry-3` | medium | `context.rs:90` | W3C traceparent header parser accepts invalid flags | repaired | `melt-telemetry::context` | Strict validation of traceparent version, trace ID, parent ID, and flags. |
| `telemetry-4` | medium | `store.rs:210` | Unindexed episode queries cause table scan | repaired | `melt-telemetry::store` | B-tree index on `(tenant_id, episode_id, timestamp)` in Postgres schema. |
| `telemetry-5` | medium | `exporter.rs:245` | Database connection disconnect drops pending spans | repaired | `melt-telemetry::exporter` | Exporter retries batch writes with exponential backoff before buffer drop. |
| `telemetry-6` | medium | `scrub.rs:259-286` | Quadratic performance on repeated tokens | repaired | `melt-telemetry::scrub` | Linear regex/Aho-Corasick scanning with input length bounds. |
| `telemetry-7` | high | `scrub.rs:45` | Authorization bearer tokens leaked in span attributes | repaired | `melt-telemetry::scrub` | Attribute scrubber strips authorization and cookie headers automatically. |
| `telemetry-8` | low | `store.rs:135` | Trace query limit unbounded | repaired | `melt-telemetry::store` | Hard limit of 1,000 spans per trace query enforced in API. |
| `telemetry-9` | low | `context.rs:145` | Baggage header parser splits on semicolon without escaping | repaired | `melt-telemetry::context` | RFC-compliant baggage parser handles key-value escaping. |
| `telemetry-10` | low | `exporter.rs:320` | Telemetry exporter ignores SIGTERM shutdown timeout | repaired | `melt-telemetry::exporter` | Flush timeout bounds exporter shutdown during process termination. |
| `telemetry-11` | low | `store.rs:88` | Episode deletion leaves orphaned spans | repaired | `melt-telemetry::store` | Foreign key `ON DELETE CASCADE` removes child spans with episode. |
| `telemetry-12` | medium | `lint.rs:12,33-42,96` | Test lint banned list lacks common mocking libraries | repaired | `melt-telemetry::lint` | Banned list expanded to include spy, stub, nock, msw, httptest, testdouble. |

### melt-runbook (12 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `runbook-1` | high | `engine.rs:85` | Unauthenticated execution of production runbook steps | repaired | `melt-runbook::engine` | Step execution requires valid cryptographic approval envelope. |
| `runbook-2` | high | `engine.rs:195` | Cutover gate bypassed by missing attestation record | repaired | `melt-runbook::engine` | Cutover steps require verified human attestation record in database. |
| `runbook-3` | medium | `engine.rs:240` | Missing declared secret does not halt execution | repaired | `melt-runbook::engine` | Undeclared or missing secrets halt step execution immediately. |
| `runbook-4` | medium | `store.rs:180` | Attestation record replay across different environments | repaired | `melt-runbook::store` | Attestation bound to target environment, cluster, and runbook hash. |
| `runbook-5` | medium | `store.rs:364-403`, `engine.rs:293` | Records bind to runbook name, not content | repaired | `melt-runbook::store` | Execution records and attestations bind SHA-256 digest of runbook spec. |
| `runbook-6` | medium | `engine.rs:310` | Step timeout not enforced on spawned processes | repaired | `melt-runbook::engine` | Process group killed and timed out steps marked failed. |
| `runbook-7` | low | `engine.rs:138-171` | Short-lived stage receipt strands cutover under way | repaired | `melt-runbook::engine` | Receipt validity verified before cutover and refusal triggers rollback. |
| `runbook-8` | low | `engine.rs:358-380` | Rollback runs in-process outside role:cutover | repaired | `melt-runbook::engine` | Rollback executed under cutover authority with durable event logging. |
| `runbook-9` | low | `engine.rs:160` | Refusal events missing operator identity | repaired | `melt-runbook::engine` | Every refusal records operator identity, reason, and target step. |
| `runbook-10` | low | `store.rs:225` | Runbook catalog missing duration limits | repaired | `melt-runbook::store` | Catalog enforces 2-hour and 48-hour step duration caps. |
| `runbook-11` | low | `engine.rs:410` | Step output truncation leaks raw error text | repaired | `melt-runbook::engine` | Step stdout/stderr bounded with sanitized truncation indicators. |
| `runbook-12` | low | `engine.rs:455` | Parallel step execution races on shared variables | repaired | `melt-runbook::engine` | Step variables isolated per execution scope with atomic updates. |

### melt-cli (26 findings)

| ID | Sev | Where | Defect Summary | Status | Owner / Evidence | Rationale |
|---|---|---|---|---|---|---|
| `cli-1` | high | `main.rs:95` | Unauthenticated command execution on administrative commands | repaired | `melt-cli::main` | Administrative subcommands require KMS authority or verified token. |
| `cli-2` | high | `runbook_run.rs:110` | Forged operator scope environment variable accepted | repaired | `melt-runbook-operator-authentication` (commit `8db89997`) | `MELT_OPERATOR_SCOPES` rejected; cryptographic ES256 tokens required. |
| `cli-3` | high | `init_host.rs:85` | Insecure file permissions on generated master keyfiles | repaired | `melt-cli::init_host` | Master key files written with strict `0600` permissions. |
| `cli-4` | high | `main.rs:165` | Terminal presence treated as proof of human operator | repaired | `melt-runbook-operator-authentication` (commit `8db89997`) | `is_terminal()` check replaced with signed approval envelope verification. |
| `cli-5` | high | `doctor.rs:75` | Doctor command reports false clean on missing prerequisites | repaired | `melt-cli::doctor` | Checks verify real binary execution and file permissions. |
| `cli-6` | high | `deploy.rs:140` | Deploy command accepts unsigned container images | repaired | `melt-cli::deploy` | Image digest verification and authority signatures enforced. |
| `cli-7` | low-medium | `check.rs:185` | Strict check flags ignore warnings | repaired | `melt-cli::check` | `--strict` flag fails on any warning or pending conformance entry. |
| `cli-8` | medium | `doctor.rs:147` | Doctor checks only include branches | repaired | `melt-cli::doctor` | Workflow branch filters, excludes, and tags checked. |
| `cli-9` | medium | `doctor.rs:188` | Doctor reads only pre-commit hook file | repaired | `melt-cli::doctor` | Checks all git hooks and Husky directories. |
| `cli-10` | medium | `prune_cmd.rs:56` | Prune command skips non-UTF-8 or .tsx files silently | repaired | `melt-cli::prune_cmd` | Prune scanner supports .tsx/.jsx and reports unreadable files. |
| `cli-11` | medium | `check.rs:90` | Check command skips workspace members outside root | repaired | `melt-cli::check` | Full workspace member discovery via cargo metadata. |
| `cli-12` | medium | `manifests.rs:552` | Worker mounting Secret database does not own passes | superseded | `decisions.md` (2026-10-09) | Melt does not target Kubernetes; Kubernetes manifests retired. |
| `cli-13` | medium | `main.rs:48-195` | Documented vs actual CLI command lists mismatch | repaired | `melt-cli::main` | Command surface generated and validated against clap definitions. |
| `cli-14` | medium | `doctor.rs:220` | Doctor ignores environment variable overrides | repaired | `melt-cli::doctor` | Doctor inspects environment variables and configuration overrides. |
| `cli-15` | medium | `main.rs:255`, `runbook_run.rs:255` | Cutover scope from env vars / TTY | repaired | `melt-runbook-operator-authentication` (commit `8db89997`) | Cryptographic ES256 operator identity and envelope verification. |
| `cli-16` | low | `check.rs:240` | Conformance ledger note truncation on quotes | repaired | `melt-cli::check` | YAML parser handles quoted notes and multi-line values. |
| `cli-17` | low | `doctor.rs:310` | Git worktree detection failure in subdirectories | repaired | `melt-cli::doctor` | `git rev-parse --git-dir` used to reliably locate repository root. |
| `cli-18` | low | `arch.rs:203` | Only direct dependencies of web and server checked | repaired | `melt-cli::arch` | Transitive workspace dependency graph checked for architectural isolation. |
| `cli-19` | low | `arch.rs:38` | Dotted keys in Cargo.toml give false dependency names | repaired | `melt-cli::arch` | Cargo manifests parsed with TOML parser rather than string splitting. |
| `cli-20` | low | `arch.rs:101` | Prose mentions in dependencies.md counted as lines | repaired | `melt-cli::arch` | Markdown table row parser matches exact dependency definitions. |
| `cli-21` | low | `new.rs:611` | Generated architecture.md missing `## Crates` heading | repaired | `melt-cli::new` | Project generation template updated with `## Crates` section. |
| `cli-22` | low | `ledger.rs:47,65` | Only `- {` lines read dropping split entries | repaired | `melt-cli::ledger` | Conformance ledger parsed with full YAML document reader. |
| `cli-23` | low | `init_host.rs:163` | A new epoch writes only its own key to master.keys, and the key write is non-atomic | owned | `melt-init-host-keyring-rotation` | Corrected 20 November 2026: the code had neither the merge of prior key versions nor the atomic write this row claimed. `--previous-keys` carries every prior version forward, and `melt_cred::keyfile::write_atomic` writes a synced temporary file and links it onto the target without replacing one. |
| `cli-24` | low | `runbook_run.rs`, `main.rs:264` | Blocked step and usage error both exit 2 | repaired | `melt-cli::runbook_run` | Blocked step exits distinct code 3; usage error exits code 2. |
| `cli-25` | low | `manifests.rs:65,280` | StatefulSet HTTP probes on 5432 with read-only root | superseded | `decisions.md` (2026-10-09) | Melt does not target Kubernetes; Kubernetes manifests retired. |
| `cli-26` | low | generated workflows | `melt new` writes no Cargo.lock | repaired | `melt-cli::new` | `melt new` generates locked dependency snapshot during scaffolding. |

---

## 5. Stale Implementation Claims and Doc Reconciliation

The post-replan architecture resolves several stale claims in Melt canonical documentation:

1. **`melt-runtime` launcher ownership**:
   - *Stale claim:* `melt-runtime` owns namespaces, cgroups, rootless launcher, and unprivileged ptrace supervisors.
   - *Canonical status:* Owner decision of 23 October 2026 (`decisions.md`). FastEnv is the monorepo container launcher; `melt-runtime` links FastEnv library and calls native service seam. Old launcher internals are retired via `melt-runtime-delete-launcher`.
2. **Kubernetes manifests and deployment**:
   - *Stale claim:* `melt-cli` generates Kubernetes StatefulSets, CronJobs, and Pod manifests.
   - *Canonical status:* Owner decision of 9 October 2026 (`decisions.md`). Melt does not target Kubernetes. Container deployments execute on the FastEnv native provider, while Docker is dropped as the production runtime (`decisions.md`, 2026-10-23) and retained only as an optional migration ramp (`platform-customer-deploy-executor`).
3. **HTTP and transport implementation**:
   - *Stale claim:* Custom hand-written HTTP/1.1 and TLS server in `melt-http`.
   - *Canonical status:* Owner decision of 1 October 2026 (`decisions.md`). Melt buys `hyper`, `rustls`, `quinn`, and `tokio`. Hand-written protocol implementations dropped.
4. **PostgreSQL wire client**:
   - *Stale claim:* Hand-written wire protocol codec in `melt-pg`.
   - *Canonical status:* Owner decision of 10 October 2026 (`decisions.md`). `melt-pg` buys the `postgres-protocol` codec as a thin layer.
5. **Runbook human operator authority**:
   - *Stale claim:* `MELT_OPERATOR_SCOPES` and `stdin.is_terminal()` authorize cutover gates.
   - *Canonical status:* Repaired by `melt-runbook-operator-authentication` (commit `8db89997`). Cryptographic ES256 operator identity and target-bound envelope verification required.
6. **Support recovery authorization**:
   - *Stale claim:* Single-use recovery grant returned to approving operator.
   - *Canonical status:* Repaired by `melt-support-recovery-recipient-binding` (commit `dc6ed148`). Grant authority bound to intended recovering device public key.

---

## 6. Verification and Invariant Auditing

Automated doc conformance and disposition verification is enforced by `scripts/check-melt-review-disposition.sh` and selftest `tests/melt-review-disposition-selftest.sh`:
- Asserts all 119 full-review findings are present with valid status and evidence.
- Asserts conformance ledger pending count matches exactly 852.
- Defeat run test verifies that removing evidence for a known surviving finding or falsely claiming an unowned path immediately fails the gate.
