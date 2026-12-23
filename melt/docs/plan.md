# melt plan

This plan and the [README](../README.md) set Melt's direction. Only [decisions.md](decisions.md) changes it. Each change there names the owner's decision and its date.

## Premise

Agents make software cheap to write. That changes what a dependency costs. A vendor library used to save months. Now it costs more than it saves: a large manifest, someone else's release schedule, someone else's security surface, someone else's opinions.

Agents also change when software runs. Cloud software becomes pervasive background compute: agentic systems that start, stop, and loop on their own, all day. Melt and Superfield rely on that compute starting fast and stopping cleanly. They are designed to spend as little hardware, energy, and storage as the work needs. Idle work holds no running process. A cold start is cheap enough to pay often. Images and workspaces share their layers on disk (owner decision, 23 October 2026, in `docs/decisions.md`).

melt is a reference implementation that apps build on. `melt new` writes an app that links melt's crates as libraries at a pinned release tag ([design/new.md](design/new.md)). The app keeps its own code (`docs/decisions.md`, 2026-11-04). A melt app owns its whole stack. It keeps protocols and drops vendors.

## Rules

1. Melt may depend on Superfield libraries and utilities, which share one Cargo workspace with it (owner decision, 9 October 2026, in `docs/decisions.md`). Each allowed link is listed in `scripts/product-deps.toml`, and `scripts/check-product-deps.py` fails on any other. Where no library fits, Melt speaks the sibling's protocol (OCI, OTLP, W3C Trace Context) and rewrites the slice it needs inside melt. When Platform, as customer, finds that a sibling cannot do what its README claims, the finding is filed as a feature under that product's group in the monorepo plan. There are no pull requests. A change to melt and a sibling together is one feature and one merge. Melt never copies a stub from a sibling and never absorbs a sibling's product. See `docs/engineering-strategy.md`, section 3.
2. Keep protocols, drop vendors. A protocol is small, stable, and written down. A vendor is a moving product. OTLP stays. Datadog goes. The OCI image format stays. The Docker daemon goes. Melt never requires it. An operator may still choose Docker as `melt-runtime`'s provider, for testing, debugging, and as an on-ramp and off-ramp that keeps users free of lock-in. Production runs on the in-house runtime, which fuses telemetry and credentials into the container (owner decision, 23 October 2026).
3. Every dependency in `Cargo.lock` has a one-line reason in `docs/deps.md`. The reason names the step of the buy-versus-build procedure in `docs/engineering-strategy.md` section 3 that decides it. A crate with no reason goes through the procedure. It keeps a line or is removed (`docs/decisions.md`, 2026-10-10).
4. Compatibility means speaking the protocol, not linking the product. `melt-runtime` runs OCI images. `melt-cred` imports Vault and Bitwarden export formats. Neither links the vendor.
5. Each subsystem melt builds must be small enough for one agent to rewrite from its design doc in one day. A subsystem that fails this test gets split. This is a design-size rule for what melt builds. It is never a reason to refuse a library. The buy-versus-build procedure decides that (`docs/decisions.md`, 2026-10-10).
6. Named exceptions only. melt never rewrites the Linux kernel, Chromium, TLS, or cryptographic primitives. Each exception is listed in `docs/deps.md` with its reason.

## What melt replaces

| Concern | Vendor dropped | Protocol kept | Pattern source | melt crate |
|---|---|---|---|---|
| Container runtime | Docker, Kubernetes | OCI image spec, OCI runtime spec | fastenv | `melt-runtime` |
| Secrets | HashiCorp Vault, Bitwarden | export formats for import only | ccsd design docs | `melt-cred` |
| Telemetry | Datadog, Grafana, OTel Collector | OTLP, W3C Trace Context, semantic conventions | anomaly | `melt-telemetry` |
| Synthetic monitoring | Checkly, Pingdom | HTTP, Chrome DevTools Protocol | wham `cdp-runner` | `anomaly::probe`, in the `anomaly` Superfield library that melt links |
| Database client | sqlx, Diesel, SeaORM | Postgres wire protocol, through a bought client (`docs/decisions.md`, 2026-10-10) | none | `melt-pg` |
| Task queue | Redis, RabbitMQ, SQS | none, one Postgres table | blueprint task-queue and worker rules | `melt-queue`, `melt-worker` |
| Data layer | ORMs, hosted KMS SDKs | JSON Schema, AES-GCM envelope | blueprint data rules | `melt-data`, `melt-cred` |
| Authentication | Auth0, Clerk, jsonwebtoken | WebAuthn, JWT with pinned ES256 | blueprint auth rules | `melt-auth` |
| ETL | Airbyte, Fivetran | Source adapter trait; HTTP API, Microsoft Graph and CSV adapters | blueprint etl rules | `melt-etl` |
| Agent graphs | LangGraph, Temporal | the shared flow driver | `forge-flow-model` and `forge-flow` | `melt-flow` |
| HTTP server and client | axum, actix, reqwest | HTTP/1.1, HTTP/2 | none, melt buys `hyper` and `hyper-util`'s client and writes the layers above | `melt-http` |
| Model inference client | Anthropic SDK, OpenAI SDK | HTTP and JSON through `melt-http`, behind a provider-neutral `Provider` trait | none; rig-core's codec is a provisional exception behind a feature (`docs/decisions.md`, 2026-11-04) | `melt-inference` |
| Web pages and server-driven UI | none, wham is the starting point | HTTP, HTML, WebAssembly, a melt UI wire format | wham as the exemplar wasm renderer | `melt-ui`, `examples/wham-demo` |

The table grows. Any vendor product or hosted service a melt app would reach for gets a row. The buy-versus-build procedure in `docs/engineering-strategy.md` section 3 decides whether melt builds the replacement or buys a library under a layer it writes.

The HTTP row drops products, not the protocol library. Melt writes no HTTP (owner ruling of 30 September 2026, `docs/decisions.md`, 2026-10-01). Melt buys `hyper` for the server and `hyper-util`'s small pooled client, and writes only the layer above them: request ids, trace context propagation, bearer tokens, and timeouts. reqwest is dropped because it is a large client framework with its own redirect, cookie, proxy, and root store policy, which Melt would have to switch off or work around. The client choice is in `docs/decisions.md`, 2026-10-09.

## Milestones

Superseded as a schedule. The current milestone list, crate list, and blueprint conformance approach are in [engineering-plan.md](engineering-plan.md), which maps Blueprint rules to this plan's work. Three choices differ from the milestone text below: PostgreSQL is a named exception, `melt-queue` is a single-table Postgres queue, and `melt-telemetry` stores into Postgres rather than its own on-disk store. Each began on 29 September 2026 and is an owner decision of 9 October 2026 in [decisions.md](decisions.md). Postgres is the telemetry store. The probes that M3 and M7 call `melt-probe` live in `anomaly::probe`, and no `melt-probe` crate exists. The sections below are kept for the reasoning behind each crate.

Each milestone ends with a design doc that one agent can rewrite the crate from. The design doc is the product. The code proves the doc is enough.

### M0: core and dependency budget

- `melt-core`: service trait, config, lifecycle, errors. Standard library only.
- `docs/deps.md`: the budget, the exception list, and the reason for each crate present.
- Exit: `cargo tree` fits on one screen.

### M1: runtime

- Read fastenv's architecture and OCI design. Write `docs/design/runtime.md`.
- `melt-runtime` launches an OCI image with namespaces, cgroups, and an overlay filesystem. No Docker daemon. No crun.
- Amended 23 October 2026 (owner decision in `docs/decisions.md`): the launcher moves into fastenv. `melt-runtime` calls a provider, fastenv by default. Docker and Compose are an optional provider an operator chooses. Melt never needs a Docker daemon.
- Exit: a hello-service runs from an image built by any OCI tool.

### M2: credentials

- Read ccsd's PRD, architecture, and ADRs. Write `docs/design/cred.md`. Keep leases, revocation, audit, and approval. Drop everything a first app does not need.
- `melt-cred`: encrypted store on disk, expiring leases, a local socket, an audit log.
- Import from Vault KV export and Bitwarden JSON export.
- Exit: a service fetches a secret with a lease. The secret never appears in argv or environment.

### M3: telemetry and probes

anomaly is its own product in the monorepo, at `anomaly/`. Melt may depend on it as a Superfield library (owner decision, 9 October 2026, in `docs/decisions.md`). A gap in anomaly is filed as a feature in anomaly's plan group.

- Write `docs/design/telemetry.md` on the OpenTelemetry data model.
- `melt-telemetry`: an OTLP receiver over HTTP, an on-disk trace and metric store, a query for one trace across infra, app, and client tiers. Also the thin client layer every melt crate uses to emit.
- `anomaly::probe`, in the `anomaly` library (the `melt-probe` crate no longer exists): separate executables that run outside the app in their own container. Kinds: API call, HTTP check, Chromium journey over the DevTools Protocol. Each probe starts a W3C trace and links to the app's spans. Each gets credentials from `melt-cred`.
- Exit: a probe run is the root of a trace that also contains service and worker spans.

### M4: queue and workers

- Read blueprint's task-queue and worker rules. Write `docs/design/queue.md`.
- `melt-queue`: durable append-only log on disk, visibility timeouts, idempotency keys.
- `melt-worker`: pull loop, retries with backoff, graceful shutdown, one span per task.
- Exit: every blueprint rule is either a test or a listed deviation with a reason.

### M5: HTTP

- `melt-http`: HTTP/1.1 server and client. Enough for JSON APIs and probes. Both are thin layers on bought `hyper` and `hyper-util` (see the note under the table).
- Exit: `melt-telemetry` ingest and `anomaly::probe` HTTP checks run on it. axum and reqwest are gone from the lockfile.

### M6: agent graphs

- Read ctl's flowd protocol and workctl. Write `docs/design/flow.md`.
- `melt-flow`: the product worker host on the shared flow driver (`docs/design/flow.md`). A product runs a versioned flow as one queue task. Prompt steps go to the model through `melt-inference`, and the event log lives in the product's Postgres through the queue API. Superseded on 10 November 2026: the small graph runner that spoke the flowd wire protocol, with its examples (decision 2026-11-10 in `decisions.md`).
- Exit: `tests/host_flow.rs` runs a flow end to end against a real API server, Postgres, and the model double, and a batch step parks the task and is adopted, not resubmitted, when it wakes.

### M7: web pages and server-driven UI

melt owns the server side of the UI. `melt-ui` serves web pages and server-driven UI. wham is the exemplar wasm renderer of what `melt-ui` sends.

`melt-ui`:

- A UI model in Rust: page, form, field, table, action. Built on the server per request.
- A wire format for that model. Small, versioned, written down in `docs/design/ui.md`. Renderer-neutral.
- Two renderers of the same model. The first is server-side HTML, so a page works with no wasm at all. The second is wham, which draws the same model on a canvas in the browser.
- Page serving on `melt-http`: routes, static assets, the wham host page and wasm file.
- Client spans from both renderers to `melt-telemetry`, so the client tier is real.

wham (a Superfield library in this monorepo at `wham/`; its standalone repository is archived) is a GPU-rendered forms library: Rust plus wasm, everything drawn on a `<canvas>` through WebGL2, no DOM form elements, immediate mode, with a hidden DOM mirror for accessibility. It is imported, not rewritten, because the demo exists to show wham as the exemplar renderer. The demo depends on `ui-core` (host side) and, for the `wasm32` build only, `ui-wasm` (WebGL2 renderer, wasm-bindgen glue).

Work:

- Write `docs/design/ui.md`: the UI model, the wire format, and the renderer contract.
- `melt-ui`: model, wire format, HTML renderer, page serving.
- `examples/wham-demo`: an adapter from the melt UI model to wham's form model, so wham renders what the server sends. A toggle between the HTML renderer and the wham renderer for the same page. An `anomaly::probe` Chromium journey drives both.
- Exit: one server-built page renders in HTML and in wham from the same wire message. The probe trace reaches from browser to worker.

## Order

```text
M0 -> M1 -> M3 (probes need a container)
M0 -> M2 -> M3 (probes need credentials)
M0 -> M4
M3, M4 -> M5
M1, M2, M3, M4 -> M6
M3, M5 -> M7
```

M1, M2, and M4 can run in parallel after M0. M6 and M7 can run in parallel after M5.

## Risks

- Cryptography and TLS are never rewritten. This is not a judgment call. melt uses reviewed crates and names them in `docs/deps.md`.
- A rewrite can silently drop a guarantee the pattern source had. Each design doc lists what it dropped and why.
- `melt-http` is not a rewrite. Melt buys `hyper` and writes only the layer above it.
- wham has no server-driven mode. The adapter from the melt UI model to wham's form model may hit shapes wham cannot express. The HTML renderer keeps M7 useful if that happens.
- wham brings serde, serde_json, regex, unicode-segmentation, thiserror, and once_cell into the lockfile. Those are wham's decisions, listed in `docs/deps.md` as coming through wham.
- Chromium is a hard dependency for browser probes. It is the biggest single binary in the system and stays a named exception.
