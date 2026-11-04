# Melt consumer review: carbonext-infra

Date: 4 November 2026.
Reviewer: Claude (Opus 5.5), from the carbonext-infra session.
Base: monorepo trunk `fe81d5d1`.
Consumer: `silex-ai/carbonext-infra`, a downstream Melt app outside the monorepo.

## 1. Scope

carbonext-infra is the backend for a small legal document review product. It is built to exercise the whole Superfield stack:

- Scheduled collection of documents from an outside HTTP API.
- Scheduled evaluation with the Claude API.
- A review workflow behind two role-based views.

Its design is in `docs/prd.md` and `docs/architecture.md` of that repo. That design states which capabilities it expects Melt to provide.

This review records only what concerns Melt and its sibling products:

- Where Melt's docs promise more than the code does.
- What a downstream app needs that Melt does not offer.
- Where Melt's own plan conflicts with the blueprint.

carbonext's product requirements are not part of this review.

Method: read `melt/README.md`, `melt/docs/plan.md`, `melt/docs/architecture.md`, `melt/docs/decisions.md`, `melt/docs/deps.md`, the `melt/docs/design/` files for deploy, scheduler, new, http, ui, and runtime, `melt/crates/melt-cli/src/new.rs` and `doctor.rs`, `melt/crates/melt-auth/src/lib.rs`, the blueprint rules cited below, and the sibling consumer `demos/melt-demo-ops-dash`. No code was run.

## 2. Findings

Each finding names its evidence and the plan feature that tracks it. Findings 1 to 16 were filed from carbonext's findings list on 4 November 2026. Findings 17 and 18 are new in this review.

### 2.1 Docs that promise more than the code does

A consumer that writes its design from Melt's docs will claim these as given. Each one needs either the capability or a correction to the docs.

| # | Promise | Evidence | Feature |
| --- | --- | --- | --- |
| 1 | fastenv is the container provider. | `melt/docs/design/deploy.md`, "Native deployment client" and "Native default gate": the legacy launcher is the default. `provider: fastenv` cannot map `jobs`, `secrets`, `user`, `ports`, or `layout`. The gate refuses. Whether the default moves is an open owner decision (`melt/README.md`). | `melt-native-provider-typical-app-profile` |
| 2 | Credentials are leased at use time (principle 4, `melt/docs/decisions.md` 2026-10-09 "melt-cred is the KMS"). | `melt/docs/architecture.md` crate table: leases and the local socket are pending. `melt deploy` mounts secrets as files. | `melt-cred-leases-and-local-socket` |
| 3 | A failed release rolls back. | `melt/docs/design/deploy.md`, "Limits": rollback restores images and configuration, not schema or volume data. A snapshot before migration (M9) is not built. | `melt-deploy-snapshot-before-migration` |
| 4 | Workloads are isolated. | `melt/docs/design/deploy.md`, "Limits" and "One run" step 4: services share the host network. There is no per-container network policy (DEPLOY-C-030, ENV-C-007, WORKER-C-006 pending). A replaced service stops first, so every deploy has an outage. | `melt-deploy-bridge-network-and-rolling-replace` |
| 5 | Workers start on demand and stop when idle (`melt/docs/decisions.md` 2026-10-23). | `melt/docs/design/scheduler.md`: the controller is library wiring only. No command, `melt deploy`, or binary calls it. `scheduler_wiring::wire` refuses the legacy launcher, which is the default. | `melt-deploy-worker-scaling` |
| 6 | Consumers pin a Melt release. | `melt/docs/design/new.md`, "Pinning": no melt release tag exists. `DEFAULT_MELT_REV` pins a trunk commit. | `melt-release-tags-and-changelog` |
| 7 | One host is enough. | `melt/docs/design/deploy.md`, "Limits": one host only (ENV-C-021). No stated direction for more. | `melt-deploy-multi-host-direction` |
| 8 | The docs agree with each other. | `melt/README.md` says `examples/web-reference` uses "melt-auth sessions", but `melt-auth/src/lib.rs` says cookies and passkeys are not built. `melt/docs/architecture.md` calls `melt-runtime`'s launcher "the only runtime Melt targets", against the 2026-10-23 decision. `melt/docs/plan.md` says "a reference implementation, not a framework", while consumers scaffold from it with `melt new`. | `melt-docs-reconcile-auth-runtime-framework` |

### 2.2 What a downstream app needs that Melt does not offer

| # | Need | Evidence | Feature |
| --- | --- | --- | --- |
| 9 | `melt new` and `melt doctor` support forgectl CI with no GitHub Actions. | `new.rs` writes 13 files under `.github/workflows/`, a ruleset, and a PR template. `doctor.rs` fails without them. Consumers that use forgectl delete them. `melt-demo-ops-dash` adds a CI step that fails if any workflow file exists. | `melt-new-forgectl-ci-mode` |
| 10 | `melt new` has a backend-only layout and can adopt an existing repo. | `new.rs` always writes `crates/web` (wasm32). It refuses a directory that exists. It would also overwrite `docs/prd.md` and `docs/architecture.md`. | `melt-new-backend-only-and-adopt` |
| 11 | `melt new` writes a starter deploy spec. | `new.rs` header: the deploy spec "arrives in M9". `deploy.md`, "Operator order for a new host", is a three-step manual order. | `melt-new-deploy-spec-scaffold` |
| 12 | Browser sign-in for a Melt API behind a same-origin `/api` route. | `melt-auth/src/lib.rs`: passkeys and cookies are not built. `http.md`: `cookie_roles` is unsigned and "is not authentication". | `melt-auth-browser-session-login` |
| 13 | A model inference client with no vendor SDK. | Plan rule 2 drops vendor SDKs. `platform/docs/architecture.md`: Platform wrote its own thin layer over `ureq`. A second consumer would write it again. carbonext needs Messages and Message Batches, structured outputs, document input, quote grounding, token and cost accounting, and spend reservation against a cap. | `melt-inference-client` |
| 14 | An HTTP API source for `melt-etl`. | `melt/docs/architecture.md`: `melt-etl` has IMAP and CSV sources only. carbonext pulls from a paged HTTP API. It needs the cursor, source epoch check (ETL-P-004), overlap window (ETL-D-005), quarantine (ETL-D-006), run ledger (ETL-D-002), and durable-before-advance (ETL-P-001). | `melt-etl-http-api-source` |
| 15 | Scheduled work for a downstream app. | `deploy.md`, "Limits": event-source adapters exist as a library, but nothing configures or runs them. See finding 18: the filed feature takes the wrong shape. | `melt-deploy-scheduled-tasks` |
| 16 | A consumer feature can depend on a monorepo feature. | `forgectl add-dependency` links features of one plan only. A consumer records an upstream blocker as free text, which `next` and the merge gate ignore. Filed in the `ctl` plan. See `ctl/docs/code-reviews/2026-11-04-carbonext-external-dependency.md`. | `forgectl-external-plan-dependency` |
| 17 | A worker hands a large payload to the API server. | Workers are API-only and never reach Postgres (TQ-X-006, the `worker` crate in `new.rs`). A task result is a row in the one queue table. carbonext's ingest worker downloads documents of up to 20 MB that the API server must store. Any app whose worker produces a file has this need. Want: a bounded, streamed hand-off through the queue API, tied to the task's claim token, with an app-supplied handler. | none filed |

### 2.3 Melt's plan against the blueprint

| # | Conflict | Evidence | Feature |
| --- | --- | --- | --- |
| 18 | Scheduled tasks are planned as `melt deploy` configuration. The blueprint forbids that shape. | `deploy.md`, "Limits", and `scheduler.md`, "Deployment configuration (`scale`, `drain_grace`, and event sources) belongs in `deploy.md`". Filed as `melt-deploy-scheduled-tasks`: "melt deploy wires scheduled tasks onto melt-queue". The blueprint says a schedule is a row a person writes through the API on their own session. A sweep inside the API server fires it, with that person as `created_by` (TQ-P-006). A trigger with its own identity, a deploy-level or OS cron, or an in-process timer in every replica is an antipattern (TQ-X-007). A double fire is stopped by a window idempotency key (TQ-D-008). | Re-spec `melt-deploy-scheduled-tasks` as a `melt-queue` schedule sweep: schedule rows, a sweep in the app's API server, `created_by` on each fired task, and a window idempotency key. `melt deploy` creates no schedule. Worker scaling (finding 5) stays in deploy. |

## 3. Recommendations

1. Re-spec `melt-deploy-scheduled-tasks` before anyone builds it (finding 18). As filed, a consumer that follows Melt breaks TQ-P-006 and TQ-X-007, and each consumer would record the same deviation.
2. File finding 17 in the `melt` group.
3. Until the features in 2.1 merge, mark each promise in `melt/README.md` and `melt/docs/architecture.md` as planned. `melt-docs-reconcile-auth-runtime-framework` is the natural home.
4. Add a short consumer guide to `melt/docs/`. It should say what a downstream app gets today, what it must not assume, and how it records upstream blockers. `melt-demo-ops-dash/docs/architecture.md`, section 8, is a working example of that record.

## 4. Not covered

- No code was run. Every claim cites a document or source line at `fe81d5d1`.
- fastenv, anomaly, and ccsd were read only where Melt's docs point to them.
- The blueprint was read rule by rule for the rules cited here, not in full.
