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

Sibling repos are read, not linked. melt takes their designs and rewrites what it needs.

| Crate | Pattern source | What melt keeps | What melt drops |
|---|---|---|---|
| `melt-runtime` | fastenv | OCI images, per-task isolation, resource limits | Firecracker microVMs, jailer, eBPF host monitoring |
| `melt-cred` | ccsd | leases, revocation, audit, approval | multi-process guards, remote identity, out-of-band leak monitoring |
| `melt-telemetry`, `melt-probe` | anomaly (no repo yet) | OTLP, external probes | nothing yet, since melt writes the first version |
| `melt-flow` | ctl flowd and workctl | the wire protocol, so workctl can drive melt | forgectl, the plan store, CI sweeps |
| `melt-queue`, `melt-worker` | blueprint rules | every rule as a test | rules that do not fit, listed with a reason |

## Crates

- `melt-core`: service trait, config, lifecycle, errors. Standard library only.
- `melt-runtime`: OCI container launcher with namespaces, cgroups, overlay filesystem.
- `melt-cred`: encrypted secret store, leases, local socket, audit log. Imports Vault and Bitwarden exports.
- `melt-telemetry`: OTLP receiver, on-disk store, cross-tier trace query, and the emit layer.
- `melt-probe`: external probe executables. API call, HTTP check, Chromium journey.
- `melt-queue`: durable append-only task log.
- `melt-worker`: pull loop, retries, graceful shutdown.
- `melt-http`: HTTP/1.1 server and client.
- `melt-flow`: graph runner speaking the flowd wire protocol.
- `melt-ui`: serves web pages and server-driven UI. Owns the UI model, its wire format, an HTML renderer, and page serving on `melt-http`.

## Server-driven UI

The server builds a UI model per request and sends it over a small versioned wire format. A screen change is a Rust change and a redeploy of the server only. Renderers are interchangeable:

- HTML renderer, in `melt-ui`. Works with no wasm. The baseline every page must pass.
- wham renderer, in `examples/wham-demo`. The exemplar wasm implementation.

Both renderers emit client-tier spans to `melt-telemetry`.

## wham

wham is a sibling superfield repo at `../wham` (github.com/superfield-ai/wham). It is a GPU-rendered forms library: everything draws on a `<canvas>` through WebGL2, immediate mode, no DOM form elements, with a hidden DOM mirror for screen readers. melt imports it as the exemplar wasm renderer rather than rewriting it.

- The demo uses `ui-core` on the host and `ui-wasm` in the `wasm32` build.
- The demo holds the adapter from the melt UI model to wham's form model.
- `melt-ui` serves wham's host page and wasm file.
- wham's `cdp-runner` is a Chromium driver with three dependencies. It is a pattern source for `melt-probe` browser journeys.

## Examples

- `examples/agent-graph`: linear, fan-out, and human-approval graphs run through `melt-flow` and driven by workctl.
- `examples/wham-demo`: one server-built page rendered in HTML and in wham, with a toggle. A Chromium probe drives it.

## Open questions

- Where do probes run so they count as external: another host, another cluster, or another region?
- How does a probe definition express a multi-step browser journey?
- Which cryptographic crates are the named exceptions for `melt-cred`, and who reviews that list?
- Does `melt-runtime` need rootless mode on day one?
- Does the client tier mean browser, mobile, or CLI? wham answers browser first.
- Is the melt UI wire format JSON or a compact binary form? JSON is simpler to debug. Binary suits wasm.
- Which parts of the melt UI model can wham's form model not express? The adapter in the demo answers this.
- Does the demo depend on wham by path (`../wham`) forever, or by git tag once wham has releases?
- Which blueprint rules become tests and which are listed deviations?
