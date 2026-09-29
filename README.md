# melt

A reference implementation of a business application that owns its whole stack, in Rust.

**Status, 29 September 2026:** M0 done. M1 started: `melt-pg` talks to Postgres 16 (SCRAM-SHA-256, parameterized queries, LISTEN/NOTIFY). `melt-core` and `melt-cli` (`new`, `check`) work. The conformance ledger lists all 1372 blueprint rules, 1122 still pending. Other crates are empty shells.

## Why

Agents make software cheap to write. A vendor dependency now costs more than it saves. melt keeps protocols (OCI, OTLP, W3C Trace Context, HTTP/1.1) and drops vendors (Docker, Vault, Datadog, Redis, axum). Sibling superfield repos such as [fastenv](../fastenv), [ccsd](../ccsd), and [ctl](../ctl) are read as patterns and rewritten here, never linked and never sent pull requests.

## Crates

| Concern | Vendor dropped | melt crate |
|---|---|---|
| Container runtime | Docker, Kubernetes | `melt-runtime` |
| Secrets | HashiCorp Vault, Bitwarden | `melt-cred` |
| Telemetry | Datadog, Grafana, OTel Collector | `melt-telemetry` |
| External probes | Checkly, Pingdom | `melt-probe` |
| Task queue and workers | Redis, RabbitMQ, SQS | `melt-queue`, `melt-worker` |
| HTTP | axum, reqwest | `melt-http` |
| Agent graphs | LangGraph, Temporal | `melt-flow` |
| Web pages and server-driven UI | none, wham is the starting point | `melt-ui`, with [wham](../wham) as the exemplar wasm renderer in `examples/wham-demo` |

## Docs

- [Architecture](docs/architecture.md): principles, pattern sources, crates.
- [Engineering plan](docs/engineering-plan.md): every crate, every milestone, and how melt satisfies the superfield blueprint.
- [Engineering handbook](docs/engineering-handbook.md): coding rules and bad patterns.
- [Plan](docs/plan.md): premise, rules, and the vendor replacement table.
- [Dependencies](docs/deps.md): the budget and the named exceptions.
