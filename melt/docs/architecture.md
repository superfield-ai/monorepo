# melt architecture (draft)

## Principles

1. Own the stack. Every concern a vendor would supply is a crate in this workspace.
2. Keep protocols, drop vendors. OCI, OTLP, W3C Trace Context, HTTP/1.1, and the Chrome DevTools Protocol stay. Products that implement them go.
3. Every executable runs in a container. No melt service, worker, or probe runs directly on the host.
4. No app holds a long-lived secret. Credentials are leased at use time and never appear in argv or environment.
5. Infra, app, client, and probes emit the same OpenTelemetry shape into one store.
6. Apps are services. Slow or retryable work goes onto a task queue. Workers consume it.
7. Each crate is small enough for one agent to rewrite from its design doc in one day.

## Pattern sources

Melt may depend on Superfield libraries and utilities that `scripts/product-deps.toml` allows (owner decision, 9 October 2026, in [decisions.md](decisions.md)). Today `scripts/product-deps.toml` allows `wham`, `anomaly`, `ccsd` (`ccsd-protocol`), and `fastenv` (owner decision, 23 October 2026, in [decisions.md](decisions.md)). For the other sources below, melt reads their designs and rewrites what it needs.

| Crate | Pattern source | What melt keeps | What melt drops |
|---|---|---|---|
| `melt-runtime` | fastenv | OCI images, per-task isolation, resource limits | Firecracker microVMs, jailer, eBPF host monitoring |
| `melt-cred` | ccsd | leases, revocation, audit, approval | multi-process guards, remote identity, out-of-band leak monitoring |
| `melt-telemetry` (adapter) | anomaly (`anomaly/crates/anomaly`, includes the probes) | OTLP, external probes | nothing: melt imports the `anomaly` crate, an allowed link |
| `melt-flow` | ctl flowd and workctl | the wire protocol, so workctl can drive melt | forgectl, the plan store, CI sweeps |
| `melt-queue`, `melt-worker` | blueprint rules | every rule as a test | rules that do not fit, listed with a reason |

## Blueprint

Users of melt follow the superfield blueprint at `../../blueprint` (the `blueprint/` directory at the repository root). The status of each rule, including pending work and deviations, is recorded in `docs/blueprint/conformance.yaml`. Where a domain rule conflicts with the blueprint's own Rust implementation notes, the domain rule wins. See [engineering-plan.md](engineering-plan.md) and the comprehensive review and conformance disposition in [code-review/2026-10-27-requirements-review-disposition.md](code-review/2026-10-27-requirements-review-disposition.md).

## Crates

The full list with blueprint domains is in the engineering plan. Current implementation status:

| Crate | Status | Implemented scope |
|---|---|---|
| `melt-core` | built | Config, redaction, lifecycle, shared domain types. |
| `melt-pg` | built | Thin blocking layer over the bought `postgres-protocol` codec ([design/pg.md](design/pg.md)). Role pools, LISTEN/NOTIFY, and TLS from a caller-supplied authority. COPY is pending. |
| `melt-data` | partial | Entity registry, field encryption, audit, the master seed and data moves, flags, and pruning signals. Journal, pseudonyms, differential privacy, and retention are pending. |
| `melt-cred` | partial | KMS envelope encryption, rotation, Shamir shares, and key files. A CCSD client links `ccsd-protocol` for the wire format, under step 7 of buy versus build. Leases, a local socket, and Vault and Bitwarden imports are pending. |
| `melt-auth` | partial | JWTs, revocation, agent and delegated tokens, recovery. Passkeys and cookies are pending. |
| `melt-http` | partial | HTTP server and client on hyper and rustls (`docs/design/http.md`). Server: router, bearer ES256 auth, rate limiting, request ids and trace context, health endpoints, streaming bodies, and TLS. A stalled client is dropped after a handshake timeout or a header read timeout, and a cap on pending connections evicts the oldest. Client: Melt buys `hyper-util`'s pooled HTTP/1.1 and HTTP/2 client over `hyper-rustls`. Melt writes only the layer above it: W3C trace context and request id propagation, a bearer token, a deadline for the whole call, a body size limit, and trust from one authority given as PEM with no system roots. reqwest is dropped: it is a large client with its own redirect, cookie, proxy, and root store policy. ureq is not used here because it blocks a thread per call, and melt-http already runs on tokio (`docs/decisions.md`, 2026-10-09). |
| `melt-quic` | built | Internal transport on quinn and rustls with mutual TLS, leaf certificate fingerprints, trace context on every stream, streaming bodies, and blocking client/server wrappers (`blocking`). |
| `melt-queue` | built | Single table Postgres task queue, with worker registration, activity reports, an atomic drain gate, and the authenticated mTLS QUIC worker API server (`api`, `docs/design/scheduler.md`). |
| `melt-worker` | built | API only worker loop, process spawning, and mutual-TLS QUIC worker and controller clients (`transport`). A worker with an incarnation ID registers, reports activity, receives bounded wake hints with reconnect snapshots, honors a drain, and passes handlers a cancellation context. |
| `melt-telemetry` | partial | Postgres is the telemetry store (owner decision, 9 October 2026, in [decisions.md](decisions.md)). Tracing facade and a direct exporter into the `episodes` schema on `melt-pg`. The cross-tier trace query (`store::trace_query`, `melt telemetry trace`) reads that schema. The dev loop collector, `melt-collector`, is the `anomaly` OTLP/HTTP receiver on `melt-pg`. It takes OTLP traces and logs from `workctl`, `flowd`, and CI containers and writes them into the same `episodes` schema, with tenant-bound tokens and bounded retention. It is not a second store. The deployment is in `docs/loop-collector.md` at the monorepo root. The probe core lives in `anomaly::probe`, not in a `melt-probe` crate. Its API, HTTP, and Chromium transports are pending. |
| `melt-etl` | built | Journaled resumable ingestion with an IMAP adapter. The IMAP client is bought (`async-imap`), plain to loopback only or implicit TLS through rustls with trust from one authority given as PEM (`docs/decisions.md`, 2026-10-09). Melt writes the adapter: UID cursors, UIDVALIDITY epochs, bounded doubling search windows, and the tagged status checks the crate leaves out. |
| `melt-ui` | partial | Wire model, validator, HTML renderer (`render_html`), and host page serving. The wham adapter is in `examples/wham-demo`. |
| `melt-runtime` | partial | OCI launcher (`docs/design/runtime.md`): images by digest from an OCI layout or a registry, every blob verified, Linux namespaces, cgroup v2 limits, an overlay root mounted read-only, a default seccomp filter, `/dev/pts`, image users resolved from the image's own passwd and group files, an HTTP or TCP health gate, replace, rollback, image collection, and adoption of running containers after a runtime restart. Bind mounts for volumes and read-only secrets are built. The rootless tier (a user namespace, a delegated cgroup subtree, overlayfs in the user namespace, the host network) starts containers as an ordinary user when the host meets its prerequisites; root is the explicit opt-in. Networking between containers (veth and per-container policy) and image assembly are pending. The test container helpers (`testpg`, `testmail`) run on this launcher with no Docker CLI. `testchild` runs one test again in a child process with its own environment, so no test changes its own. It is the only runtime Melt targets. Since the owner decision of 23 October 2026 ([decisions.md](decisions.md)), this launcher is on its way into fastenv: `LocalProvider` (`src/provider.rs`) wraps it behind `fastenv::backend::Backend` as a migration shim that supports `stop`, `snapshot`, and `logs` only, and the `Native` and `Docker` providers, the scheduler, and the deploy integration are designs with no code yet (`docs/design/runtime.md`, "Provider contract"). The `scheduler`, `provider_migration`, `launcher_retirement`, `compose_plan`, `credential_start`, and `runtime_review` modules are inert review-only proposals from the Hero Pass. |
| `melt-runbook` | built | Validation, step catalog, sealed records, and execution engine. Records and events live in Postgres through `melt-pg`, and events also go to `episodes`. A directory store stays for offline use. |
| `melt-flow` | partial | Application-owned graph runner for a first subset (acyclic `Workload`, `HumanApproval` and `Join` nodes, at most 64 nodes and 5 attempts per node). Unsupported semantics (cycles, unknown or repeated needs, duplicate ids or effect keys, one-input joins, unpinned approvals, unbounded retries) refuse with `FlowError::Refused` before any step starts. Approval needs an `ApprovalSource` grant whose action digest, artifact digest and environment equal the pinned ones, never a string. Each workload leases a credential scoped to `execution/node`, revokes it after the step, and emits spans. A journal (`MemoryJournal`, `FileJournal`) binds the execution id to the graph digest, records `Started` before the effect and `Done` after the acknowledgement, so a restart repeats no acknowledged node and the retry bound survives. Cancel is terminal, stops the children through the executor, and returns `ChildCleanupLost` if any remain. The crate links no ctl crate and needs no development daemon (a test reads `Cargo.toml`). **Evidence is advisory, fixture tier.** Tests in `crates/melt-flow/tests/flow_runtime.rs` and `examples/agent-graph` use fixture executor, broker, approval and telemetry adapters. **Runtime provider adapter (built, advisory):** `runtime::RuntimeStepExecutor` runs a step as `create`, `prepare`, `activate` and a bounded wait on the exact incarnation, through `fastenv::backend::Backend` and the shared `Capabilities::admit`. A deployment name maps to a digest-pinned `ServiceSpec`. Whatever the provider refuses stays refused and ends the step (volumes and files, because the image tree and volume data are not mounted into the native job, `ccsd-proxy`, a tag-only image, an unlisted tier or profile). An `unknown` operation is never retried. No provider is chosen here and the legacy launcher is no fallback. Tests: `tests/runtime_adapter.rs` against an in-process fake `Backend`, with a defeat run (an approval pin bypass never reaches the provider). **Flowd wire client (built, advisory):** `flowd::GrpcFlowdPeer` speaks gRPC (`tonic` and `prost`, messages generated from the excerpt `proto/flowd.proto`, committed in `src/pb`, decision 2026-10-30 in `decisions.md`) with an opaque bearer token in metadata and one-way TLS from a caller-supplied CA. `FlowdStepExecutor` sends a step reference and a digest pin only (project, expected workflow digest, source oid, profile, step id) with an idempotency key per call, and never commands, environment, secrets, capabilities, mounts, limits or workspace. It compares the resolved manifest digest and required step ids with the pin and cancels the attempt on a difference. Busy or unavailable flowd is a bounded retry. A lost `SubmitRun` reply is an unknown outcome and is not retried. Tests in `tests/flowd_wire.rs` run against an in-process tonic peer on loopback, with defeat runs (flowd resolves another manifest, flowd does not require the step, an approval pin bypass never reaches flowd). **ctl-side gap for the coordinator to file as a ctl finding:** flowd resolves a workflow from a registered project and a git `source_oid` (`ctl/docs/flowd-transports.md` 7.1). Canon names no registration path for a workflow that a Melt application graph owns, so a Melt step can only name a manifest step that already exists in a registered project's workflow. Melt does not send a step definition. The `project_id` and `source_oid` for a graph deployment come from the caller's catalog. No wire message number for attest or receipt exists in fastenv v1 (open owner decision). Credential evidence uses a fixture signer. **Not observed:** a real flowd (the carrier ran only against an in-process peer: no TLS exchange, no enrolled session, no real manifest resolution), the real native provider, the three examples through API, runtime and credential boundaries with real containers, real credential hosts, Postgres, and the scheduler, API and Worker loop (this sandbox has no Docker daemon and no grant host), and restart or cancel against real child processes. Acknowledged effect keys are deduplicated by the executor. A crash between an executor acknowledgement and its `Done` record repeats the step with the same effect key, so a real executor must honor it. |
| `melt-test` | partial | Fixture recorder, shape comparison, and test lint. Conformance and replay harnesses are pending. |
| `melt-cli` | partial | `new`, `doctor`, `check`, `migrate`, `init-host`, `prune report`, runbook commands, and `deploy` (`docs/design/deploy.md`). `melt new --ci github` (the default) writes GitHub Actions workflows, a ruleset and a pull request template under `.github/`. `melt new --ci forgectl` writes `.forgectl.yaml` and `scripts/ci-gates.sh` (build, lint, format, unit and integration, offline) and no `.github/` path. `melt doctor` treats a tree with `.forgectl.yaml` as forgectl mode: it checks that `ci.command` runs the gate script, that the script exists, is executable and runs each check, and that no `.github/workflows` file is present ([decisions.md](decisions.md), 2026-11-04). `conformance` is pending. |

## Deploy

`melt-runtime` is the runtime. `melt deploy` is the deploy step. Melt does not target Kubernetes and writes no cluster manifests (owner decision, 9 October 2026, in [decisions.md](decisions.md)). `melt deploy` starts each workload as an OCI image on `melt-runtime`, with its own read-only secret mount and a health gate, rolls a failed release back, and changes nothing when run twice with the same release (`docs/design/deploy.md`, built by `melt-manifests-deploy`). A network policy per container is still pending, so the services that talk to each other share the host network.

## Server-driven UI (planned)

The server builds a UI model per request and sends it over a small versioned wire format. A screen change is a Rust change and a redeploy of the server only. Renderers are interchangeable:

- HTML renderer, `melt_ui::render_html`.
- wham renderer, `examples/wham-demo`. The adapter refuses what wham cannot draw, and the HTML view stays (`docs/design/ui.md`).

Client tier telemetry is built for the HTML renderer and for any plain HTML page (`melt-telemetry::client`, `docs/design/ui.md`, "Client telemetry"). One browser module with no build step and no vendor SDK sends page-load, navigation, API-call and uncaught-error spans as OTLP/HTTP JSON to a same-origin endpoint on the Melt app. The endpoint takes the tenant and the principal from the session, rebuilds each span from an allowlist, scrubs every text field, bounds size and rate, and forwards to the anomaly receiver. A browser API span is the parent of the server span of the same call by W3C `traceparent`. The wham renderer does not emit spans yet. **Evidence:** `tests/browser_client_telemetry.rs` in `melt-telemetry` drives a real headless Chromium against Postgres.

## wham

wham is a Superfield library in this monorepo at `wham/` (its standalone repository is archived). It is a GPU-rendered forms library: everything draws on a `<canvas>` through WebGL2, immediate mode, no DOM form elements, with a hidden DOM mirror for screen readers. melt imports it as the exemplar wasm renderer rather than rewriting it.

- The demo depends on `ui-core` and `ui-wasm`. Its adapter is `wham_demo::adapt` (`examples/wham-demo/src/lib.rs`), which turns a melt-ui wire message into wham's own models and refuses what wham cannot draw.
- `melt-ui` serves the host page and the wasm bundle through `melt-http` (`Assets`, `docs/design/ui.md`). It renders HTML from the wire model with `render_html`.
- wham's `cdp-runner` is a Chromium driver. It buys its protocol code: `tungstenite` for WebSocket, `ureq` for HTTP, and `base64`. It is a pattern source for `anomaly::probe` browser journeys (no `melt-probe` crate exists).

## Examples

- `examples/agent-graph`: linear, fan-out with join, and human-approval graphs on the `melt-flow` fixture adapters (advisory).
- `examples/web-reference`: the reference web UI. A static Alpine.js bundle built to the Blueprint WEB rules (`web/`, built by `tools/build.ts`) and the Melt app that serves it and its `/api` on one origin (`src/`). It uses `melt-http`, `melt-auth` sessions, a `melt-cred` envelope for one outside call, `melt-telemetry`'s browser module and endpoint, and a Chord surface from `studio/chord-client-js` that Vamp checks. Tests: `tests/web_reference.rs`, in a real headless Chromium on real Postgres. It links no wham crate.
- `examples/wham-demo`: adapts a melt-ui wire message to wham's models. One message renders in HTML and in wham, with a toggle. A headless test proves the wham scene.

## Open questions

- Where do probes run so they count as external: another host, another cluster, or another region?
- How does a probe definition express a multi-step browser journey?
- Which cryptographic crates are the named exceptions for `melt-cred`, and who reviews that list?
- Does the client tier mean browser, mobile, or CLI? Browser is built (HTML pages). Mobile, CLI and the wham canvas are not.
- Is the melt UI wire format JSON or a compact binary form? JSON is simpler to debug. Binary suits wasm.
- Which parts of the melt UI model can wham's form model not express? The adapter in the demo answers this.
- Does the demo depend on wham by path (`../wham`) forever, or by git tag once wham has releases?
- Which blueprint rules become tests and which are listed deviations?
