# Blockers

Nothing blocks the loop. Open owner decisions are listed here. The loop keeps working around them.

## Decided 30 September 2026: buy versus build for HTTP and the async runtime

The owner decided that melt does not rewrite HTTP, QUIC, or TLS. The record is in `docs/decisions.md` under 2026-10-01.

- `melt-http` is built on `hyper` with `rustls`, with a thin router and middleware written in melt. The hand-written HTTP/1.1 server is dropped.
- Internal calls use QUIC over `quinn` with `rustls`.
- The async runtime is `tokio`. Blocking crates keep their thread pools behind a bridge until each is moved.
- TLS for `melt-pg` is built with `rustls`. TLS for `melt-http` uses it too.

The work is tracked as the `melt-http-hyper` and `melt-quic` features in the monorepo plan.

Already built, kept, and open to review:

- `melt-pg` (Postgres wire protocol client, replaces sqlx and tokio-postgres). Works and is tested against Postgres 16. The blueprint says buy sqlx.
- `melt-data::jsonschema` (fail-closed validator for a fixed keyword subset). The blueprint says buy the `jsonschema` crate, which supports `pattern` and `$ref`. The subset validator refuses what it cannot enforce, which is a deliberate safety property. Revisit if schemas need `pattern` or `$ref`.

What the loop did before the decision: M2 (`melt-cred` on the exception crates), M4 (`melt-auth`), M5 queue logic, M8 ETL, and the layer-three migrator. It skips anything that needs the HTTP or runtime decision.

## Runbook operator identity
The CLI takes the operator name and scopes from environment variables. Verifying them against a melt-auth token needs the HTTP layer, which waits on the `melt-http-hyper` feature.

## State of the loop on 2026-09-29

The autonomous loop has built every slice that needs no owner decision and most of the buildable ones. What is left is listed with its cause in `docs/blueprint/triage.md`. The three decisions that unblock the most work are the HTTP layer, the async runtime, and which Node and TypeScript rules are `n/a`. Until they are made, further loop iterations would be picking the smallest leftovers (TLS, IDLE, CronJobs, lints) and not the milestones.
