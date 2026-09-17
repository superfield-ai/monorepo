# Durable admission, lifecycle and evidence

## One durable admission boundary

Keep the selected file-per-object storage. Atomic replacement of several independent files does not make their combined update atomic. Current admission writes operation and idempotency files separately (`crates/flowd-proto-grpc/src/durable.rs`); the write helper also ignores parent-directory sync failure (`durable/types.rs`). Those facts demand crash-boundary tests, not an assumption of transactional behavior.

Use one canonical admission record containing operation/attempt ID, installation/session/key, method, intent digest, consumed one-action reference, policy generation, reserved resources, runtime name and absolute deadline. The idempotency and reservation tables are reconstructible indexes of committed records. Consume one-action authority by the admitted record under the single authority mutation lock; reconstruct consumption before serving after restart. A second process must be excluded by a lifetime store lock, not just by binding a socket that could differ between invocations.

Under that lock, recheck the idempotency tuple and method/digest before creating an operation, then revalidate current session ancestry, policy and one-action availability. An earlier unlocked lookup is only an optimization. Publish the committed record to all in-memory indexes before releasing the lock. This closes the concurrent-identical-submission race as well as the crash boundary.

Write a unique temporary file, sync contents, rename on the same filesystem, sync the directory, then acknowledge and schedule the effect. Propagate sync errors. If rename succeeds but final sync fails, enter recovery-required mode: do not issue the effect or accept a competing retry until the ambiguous commit is reconciled. Session revocation and admission share the mutation lock/policy generation. Never allow a post-revocation admission through a stale check. Filesystem-specific durability is qualified on the executor platform; [Rust documents platform differences in rename](https://doc.rust-lang.org/nightly/std/fs/fn.rename.html).

## Attempt state machine

`Preparing → Ready → Running(step N) → Ready(next) → Finalizing → Succeeded`.

Failure/cancel/deadline moves to `Stopping → Failed|Cancelled|TimedOut` only after runtime termination and required cleanup are confirmed. An uncertain runtime enters `Reconciling`, then `Unknown` if no conclusion can be established. Neither uncertainty state releases the reservation or produces passing evidence. A failed step ends the complete attempt; retry starts a fresh attempt and workspace.

One sequential attempt holds one slot and a private shared workspace through preparation, step gaps, execution and cleanup. Admission either reserves atomically or returns Busy. A capacity peek is advisory and cannot authorize a claim or execution. Client slot files cease to own v2 capacity.

Persist deterministic runtime names before create/start, label resources by attempt, and reconcile those names on restart. Never blindly restart an operation whose start outcome is uncertain: even a test can have external effects.

## Disconnect, cancellation and watchdog

After durable admission, loss of the RPC does not cancel the run. Recover through idempotency lookup and authorized status/watch. This follows the amended v2 contract and corrects the earlier suggestion that disconnect itself should kill a run. Explicit cancellation requests termination; its acknowledgment is not proof of termination. [gRPC cancellation](https://grpc.io/docs/guides/cancellation/) and [deadlines](https://grpc.io/docs/guides/deadlines/) require application handling for spawned work.

Use an independent authority-owned watchdog service on Linux. Before starting any container or builder, register attempt ID, runtime identity and immutable maximum deadline; receive an armed acknowledgment. Lease renewal can shorten or extend only within the admitted horizon and requires fresh authorization. The workload cannot renew it. Proposed healthy-host target: detect lease expiry within 1 s, allow 5 s graceful shutdown, force termination, and confirm absence within a further 5 s. If the host/runtime cannot confirm, retain capacity and mark the executor degraded; do not promise a hard bound during kernel/runtime failure. Watchdog startup reconciles records independently of flowd startup.

## Evidence and protected push

Issue a receipt only after successful finalization. Sign domain-separated canonical payload binding project, candidate object, expected trunk, attempt, full manifest, ordered required results, platform/profile, policy and issuer key. Different attempts' successful steps cannot be assembled into a pass.

Test the exact candidate object to be pushed. Immediately before pushing, verify current trust and policy, receipt freshness, candidate ancestry, destination and expected old ref. Persist the intent and issue a conditional update. If trunk moved, construct and test a new candidate. If the reply is lost, inspect the destination; uncertainty is a reported state, not permission to retry a different effect. Existing worker-readable signing keys only provide attribution.

## Parking and observability

workctl persists a parked record: feature/execution, typed reason, causal fingerprint, last attempt, retry policy and evidence link. Busy/unavailable gets bounded jittered backoff; policy denial waits for a relevant policy/grant revision; invalid specification waits for a spec revision; spin waits for changed inputs or operator intervention. A periodic bounded probe handles missed notifications. Never retry a permanently unchanged refusal in a tight loop.

`workctl status` reads plan and execution state to show worker, feature, step, elapsed time, remaining budget, parked reason and recovery condition. flowd only exposes authorized records for its operations. CLI status must label stale/unreachable data, and display Unknown separately from failure. No daemon is added for presentation.

## Required tests

Inject crashes before/after every admission persistence boundary, runtime create/start, finalization and push. Restart and prove no duplicate execution, one reservation per live attempt, one-action non-reuse and retry recovery. Exercise concurrent cancel/revoke/submit; disk full, malformed durable records, failed directory sync, slow watchers, split secret chunks, watchdog death and runtime unavailability. Test rebase/trunk movement, receipt substitution and mixed-attempt results. Record both fault and recovered outcome.

Source: [execution and lifecycle specification](../../flowd-transports.md#7-execution-integrity-and-container-boundaries).
