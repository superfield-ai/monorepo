# Architecture design review — Astra

Started 2026-09-17 UTC. These files are proposed engineering decisions, not changes to the authoritative feature DAG or claims that implementation is complete. The requested directory spelling `code-reivew` is intentional.

Scope: answer all architecture topics raised in this conversation: component boundaries, production flowd v2, multi-node scope, grants and revocation, CI scheduling, failures and observability, secrets/network isolation, schema evolution, group semantics, expression syntax, evaluator ownership, and context assembly. Include implementation contracts and acceptance tests, delivered in small installments.

## Corrections to the preceding answer

- gRPC is already selected, not an unresolved transport contest. See [carrier decision](../../flowd-transports-comparison.md#carrier-decision-grpc-for-production).
- The DSL adoption decisions already choose `${{ }}` interpolation and forbid mixed routed/scheduled flows; nesting is the intended composition. See [adoption decisions](../../technical/statemachine-dsl-unification.md#decisions-at-adoption). Earlier paragraphs describing these as open are stale.
- The phase-2 proposal includes CI DAG fan-out in its proposed MVP, while the live ledger still prioritizes the flowd v2 chain. A proposal's ordering is not the authoritative plan.
- An old list of risks does not establish current bugs. Later v2 specifications address several listed lifecycle risks; implementation and qualification remain distinct from deciding the desired behavior.

## Evidence and method

The starting `forgectl show-plan` reports 171/179 done and the next feature `flowd-v2-execution-attempts-provenance`; trunk is clean before these artifacts. Read the current transport specification, its amendments, the phase-2 proposal, and targeted implementation before recommending changes. Repository findings are scoped to this checkout; proposed numbers are targets until measured.

No feature is claimed: this is the requested cross-cutting design review, not implementation of the next feature. No plan ordering, gate verdict, or merge state is changed.
