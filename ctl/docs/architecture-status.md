# Architecture status after the Astra review

Updated 2026-09-17 from the Astra review in [`docs/code-reivew/20260917-134455-astra/`](code-reivew/20260917-134455-astra/). Not re-checked since: where this page and `forgectl show-plan` or the code disagree, the plan and the code win (the rule [`prd.md`](prd.md) states).

This page is the implementation status overlay for the architecture documents. The design documents describe the intended contract; this page records which boundaries are currently proven in code and which remain migration work. A merged ledger feature or a passing library test is not, by itself, proof that the installed daemon enforces the contract.

## Ownership that remains in force

`forgectl` owns plan facts, dependencies, claims, readiness and candidate preparation. `workctl` owns agent invocation, vendor routing, flow orchestration and recovery. `flowd` owns authenticated admission, execution, evidence and protected effects. `forge-sandbox` owns confinement mechanics. A future pure flow-model crate should own shared transition semantics; it must not depend on persistence, processes or vendors.

The first unattended production profile is one protected Linux executor. Clients may be portable before executors are. A worker-controlled host, same-user developer install, or plan-paired node produces advisory evidence only and cannot satisfy a protected gate.

## Proven gaps that govern delivery

### Admission is not yet atomic enough

The current gRPC durable service checks idempotency under a read lock and later admits under a write lock. It writes operation, idempotency and one-action state as separate records. Concurrent identical submissions can therefore create more than one operation; a local probe produced 10 operations from 32 simultaneous requests with the same key. Directory-sync errors are also ignored in the atomic-file helper.

The v2 correction is one canonical admission record under the authority mutation lock. Idempotency, current authority, one-action consumption and reservation are rechecked and committed together; secondary indexes are rebuilt from that record. A failed final directory sync enters recovery-required mode and does not start the effect.

### Execution cancellation and recovery are incomplete

`workctl`'s outer timeout stops waiting for a thread but does not terminate the process group or container it started. A stale attempt can therefore continue touching a worktree while a later dispatch becomes eligible. A durable execution identity, labeled runtime, confirmed termination and cause-based parking are required before unattended claims are made.

### Flow transitions still have two behavioral owners

The public `forge-flow` executor rejects a routed loop back to a completed step, while the persisted `forge-core` path accepts it. In scheduled mode, skipping a conditional step can end the flow before a newly unblocked `always()` cleanup step runs. These paths must share one transition implementation and recompute readiness after every skip.

### The installed daemon is not the v2 service yet

The v2 library handlers still emit canned output and success responses, while the daemon startup path serves the existing v1 socket. v2 work is therefore a migration target, not a production guarantee. Production qualification requires a real installed service, TLS, authority-resolved manifests and source, confined execution, durable recovery, signed evidence and an exact-candidate conditional ref update.

### Flow definitions need immutable execution binding

Persisted executions currently identify a flow but resolve prompts from the current registered definition. A live rewrite can change an execution in flight. Starting an execution must pin the flow format version and content digest, including nested flow references.

## Delivery order

1. Repair canonical admission and durable recovery boundaries.
2. Implement authority-owned sequential attempts and provenance.
3. Add independent runtime supervision, signed receipts and protected conditional pushes.
4. Migrate `forge-ci` and `forgectl` to the served v2 client, then qualify portable clients against the protected Linux executor.
5. Retire UID-derived authority only after qualification; do not downgrade silently after an authentication failure.
6. Treat DAG jobs, semantic group migration, multi-node grant fan-out and `contextctl` as later capabilities with explicit schemas and evidence policies.

## Evidence standard

The required host gates are:

```sh
env -u FORGECTL_AGENT cargo test --workspace
env -u FORGECTL_AGENT cargo clippy --workspace --all-targets -- -D warnings
env -u FORGECTL_AGENT cargo fmt --all -- --check
```

Those gates establish repository health only. Before a production claim, run fault tests for concurrent admission, crash recovery, cancellation, output limits, secret scrubbing, runtime supervision, candidate substitution, moved trunk and protected push. Record uncertainty as `Unknown`; never turn a lost response or sent kill signal into success.
