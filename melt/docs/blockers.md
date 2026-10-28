# Blockers

Nothing blocks the loop. Open owner decisions are listed here. The loop keeps working around them.

## Decided 30 September 2026: buy versus build for HTTP and the async runtime

The owner decided that melt does not rewrite HTTP, QUIC, or TLS. The record is in `docs/decisions.md` under 2026-10-01.

- `melt-http` is built on `hyper` with `rustls`, with a thin router and middleware written in melt. The hand-written HTTP/1.1 server is dropped.
- Internal calls use QUIC over `quinn` with `rustls`.
- The async runtime is `tokio`. Blocking crates keep their thread pools behind a bridge until each is moved.
- TLS for `melt-pg` is built with `rustls`. TLS for `melt-http` uses it too.

The work was tracked as the `melt-http-hyper` and `melt-quic` features in the monorepo plan. Both are merged (October 2026); `melt-http` and `melt-quic` are built, see the crate table in `docs/architecture.md`.

Already built, kept, and open to review:

- `melt-pg`. It is now a thin layer over the bought `postgres-protocol` codec (`docs/decisions.md`, 2026-10-10). sqlx stays out under step 6.
- `melt-data::jsonschema` (fail-closed validator for a fixed keyword subset). The blueprint says buy the `jsonschema` crate, which supports `pattern` and `$ref`. The subset validator refuses what it cannot enforce, which is a deliberate safety property. Revisit if schemas need `pattern` or `$ref`.

What the loop did before the decision: M2 (`melt-cred` on the exception crates), M4 (`melt-auth`), M5 queue logic, M8 ETL, and the layer-three migrator. It skips anything that needs the HTTP or runtime decision.

## Runbook operator identity
Resolved (`melt-runbook-operator-authentication`, 2026-10-27, finding cli-15):
Operator identity and target-bound approvals are authenticated cryptographically using ES256 `melt-auth` User tokens and signed `ApprovalClaims` envelopes verified against the keyfile authority (`OperatorVerifier`). Environment variables (`MELT_OPERATOR_SCOPES`) and terminal presence (`stdin.is_terminal()`) cannot grant operator identity or cutover scope. Verifying proofs uses the KMS keyfile (`MELT_KEYFILE`) and `melt_auth::token::Verifier` directly without requiring an HTTP server layer.

## State of the loop on 2026-09-29

The autonomous loop has built every slice that needs no owner decision and most of the buildable ones. What is left is listed with its cause in `docs/blueprint/triage.md`. The three decisions that unblock the most work are the HTTP layer, the async runtime, and which Node and TypeScript rules are `n/a`. Until they are made, further loop iterations would be picking the smallest leftovers (TLS, IDLE, CronJobs, lints) and not the milestones.
