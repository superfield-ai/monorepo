# melt

A reference implementation of a business application that owns its whole stack, in Rust.

**Status, 28 October 2026:** M0 is complete and later milestones are in progress. The conformance ledger (`docs/blueprint/conformance.yaml`) lists 1,372 blueprint rules: 248 framework, 8 scaffold, 11 lint, 3 deviation, 250 not applicable, and 852 pending. `melt-pg`, `melt-cred`, `melt-auth`, `melt-data`, `melt-queue`, `melt-worker`, `melt-etl`, `melt-telemetry`, `melt-runbook`, `melt-runtime`, and `melt-cli` have working implementations; `melt-http` serves HTTP on hyper and rustls, `melt-quic` carries internal calls over QUIC with mutual TLS; `melt-ui` has a wire model, validator, and HTML renderer; `melt-flow` is the product worker host that runs a product's versioned flow as one queue task on the shared flow driver (`melt/crates/melt-flow/src/lib.rs:1`). The crate table in [architecture](docs/architecture.md) holds the per-crate status. See the [engineering plan](docs/engineering-plan.md) for milestone scope.

**Native provider default, 31 October 2026:** the legacy launcher is still the default. `melt native-default-gate` is the check in front of any change. It refuses today, and whether the default ever moves is an open owner decision ([deploy](docs/design/deploy.md), "Native default gate").

## Why

Agents make software cheap to write. A vendor dependency now costs more than it saves. melt keeps protocols (OCI, OTLP, W3C Trace Context, HTTP/1.1) and drops vendors (Docker, Vault, Datadog, Redis, axum). Sibling Superfield products such as [fastenv](../crates/fastenv), [ccsd](../ccsd), [anomaly](../anomaly), and [wham](../wham) live in the same monorepo as melt. Melt may depend on Superfield libraries and utilities. Each allowed link is listed in `scripts/product-deps.toml`. Where no library fits, melt speaks the sibling's protocol and rewrites the slice it needs. A gap in a sibling is filed as a feature in the sibling's plan group, not worked around in melt and not sent as a pull request. See the [strategy](../docs/engineering-strategy.md).

## Crates

| Concern | Vendor dropped | melt crate |
|---|---|---|
| Container runtime | Docker, Kubernetes | `melt-runtime` |
| Secrets | HashiCorp Vault, Bitwarden | `melt-cred` |
| Telemetry | Datadog, Grafana, OTel Collector | `melt-telemetry` |
| External probes | Checkly, Pingdom | `anomaly::probe`, in the `anomaly` Superfield library that melt links |
| Task queue and workers | Redis, RabbitMQ, SQS | `melt-queue`, `melt-worker` |
| HTTP | axum, reqwest | `melt-http` |
| Agent graphs | LangGraph, Temporal | `melt-flow` |
| Web pages and server-driven UI | none, wham is the starting point | `melt-ui`, with [wham](../wham) as the exemplar wasm renderer in `examples/wham-demo` |

**Reference web UI, 2 November 2026:** [`examples/web-reference`](examples/web-reference) is the reference web UI. It is a plain HTML and Alpine.js bundle built to the Blueprint WEB rules and served by `melt-http`. It signs users in through `melt_auth::session`, the browser session cookie `melt-auth` provides (a signed user token in an HttpOnly, Secure, SameSite=Strict cookie, revocation checked on every request), and builds no token or cookie of its own. It also makes a `melt-cred` outside call, serves a Chord surface from `studio/chord-client-js` that Vamp checks, and sends browser and server telemetry to the `anomaly` store. Go-to-market demos start from it ([strategy](../docs/engineering-strategy.md)).

## Docs

This README and the [plan](docs/plan.md) set Melt's direction. Only [decisions](docs/decisions.md) changes it. Each change there names the owner's decision and its date. Every other document follows these.

- [Architecture](docs/architecture.md): principles, pattern sources, crates.
- [Engineering plan](docs/engineering-plan.md): every crate, every milestone, and how melt satisfies the superfield blueprint.
- [Engineering handbook](docs/engineering-handbook.md): coding rules and bad patterns.
- [Plan](docs/plan.md): premise, rules, and the vendor replacement table.
- [Dependencies](docs/deps.md): the budget and the named exceptions.
- [Decisions](docs/decisions.md): owner decisions that change direction, and engineering choices inside it.
