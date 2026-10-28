# Scheduler: worker registration, activity and drain

Status: the worker half is built by `melt-worker-registration-drain`, 25 October 2026. The effect identity is added by `melt-task-effect-idempotency`. The authenticated mutual-TLS QUIC worker API and wake transport are built by `melt-worker-api-transport`. The controller half (fenced epochs, reservations, scale decisions, restart budgets) is not built. This document owns the worker API contract. The controller contract stays in `docs/technical/runtime-architecture/06-scheduler.md` until the controller is built, then moves here. Deployment configuration (`scale`, `drain_grace`) belongs in `deploy.md` and is not built.

Code: `crates/melt-queue/src/registry.rs`, `crates/melt-queue/src/api.rs`, `Queue::claim_as` in `crates/melt-queue/src/lib.rs`, `crates/melt-worker/src/worker.rs`, `crates/melt-worker/src/transport.rs`, and `crates/melt-quic/src/blocking.rs`. Tests: `crates/melt-queue/tests/queue.rs`, `crates/melt-worker/tests/registered.rs`, `crates/melt-worker/tests/worker.rs`, `crates/melt-worker/tests/effects.rs`, `crates/melt-worker/tests/transport.rs`.

Evidence for every claim below is advisory: a developer host with the rootless Postgres of `melt-runtime::testpg`. No protected profile has run these tests.

## What the queue API owns

The API server is the only process that talks to Postgres. Workers never receive database credentials. Three things live in the API:

- `worker_registry`, one row per worker ID. It holds the immutable incarnation ID, the agent type, the state (`starting`, `accepting`, `draining`, `stopped`), the slot count, the last reported free slots and claim IDs, the activity sequence, and when the worker last reported.
- The claim gate. `Queue::claim_as` takes `FOR SHARE` on the worker's row inside the transaction that claims. `Queue::begin_drain` updates that row. The two cannot interleave: a drain waits for a claim in flight and lists its task, and a claim that starts after the drain sees `draining` and is refused with `NotAccepting`.
- Reconciliation. Every activity report is compared with the queue's own live claims for that worker. The answer names claims the worker reported that the queue does not show, and live claims the report omitted.

## Worker contract

1. **Register.** `register_worker(agent_type, worker_id, incarnation, slots)`. The worker ID is the replica ID the scheduler allocated. A second incarnation under a registered worker ID is refused, and so is any registration of a stopped worker. Repeating the same registration is a no-op.
2. **Open the gate.** The first `report_activity` with state `accepting` moves `starting` to `accepting`. The worker sends it before its first claim. Sequence numbers start at 1 and must strictly rise. A replayed, reordered, wrong-incarnation or unknown-worker report is refused. A report lost to a transport failure may still have been applied, so the worker never resends it. It sends the next report with the next number, and the transport makes one attempt per report.
3. **Claim.** `claim_as(agent_type, worker_id, Some(incarnation), secs)`. A registered worker ID must present its incarnation and be `accepting`. `claim(...)` without an incarnation serves only a worker ID that was never registered, which keeps the polling worker working. It refuses a registered one. Over QUIC a registered claim carries a `claim_request` number that rises per incarnation. The API answers each number at most once and keeps the latest reply per incarnation in memory. A claim whose reply was lost may still have taken a task, so the worker resends it with the same number and gets that task and its token. A late copy of an older number claims nothing and is refused as `stale_claim`. The memo lives in one API server process, so a resend that reaches a different API server falls back to lease expiry and the sweep.
4. **Report.** About every `MELT_REPORT_MS` (default 5000): state, claim IDs, free slots, sequence. A report may move a worker to `draining` and never back. The worker reports `draining` on `SIGTERM`, so the gate closes without a scheduler call.
5. **Drain.** The scheduler calls `begin_drain(worker_id, incarnation)` only for a worker whose authenticated activity stayed idle for `idle_after` (`idle_workers`). The answer lists every live claim, including one that raced the request. The worker learns of the drain from its next report acknowledgment or from a refused claim, claims nothing more, and finishes what it holds.
6. **Finish.** `finish_drain(worker_id, incarnation, forced)`. Without `forced` it is refused while the worker holds a live claim. With `forced`, the grace has expired: live claims get an expiry in the past so the sweep requeues them, and the call returns their IDs. The claim token then rejects the old worker's late result. The call does not say the effects of those tasks were undone. They may have happened, and a retry must reuse the application idempotency key (see Effects and retries).

`idle_workers(agent_type, idle_after, stale_after)` lists a worker only when it is `accepting`, has reported within `stale_after`, reported no claims, has no live claim in the queue, and has been idle for `idle_after`. A silent worker is unknown, never idle. Queue depth and CPU use are not inputs.

## Authenticated API transport and caller binding

Workers and scheduler controllers talk to the API server over mutual-TLS QUIC (`melt-quic`, `docs/decisions.md`, 2026-10-01). Workers never receive database credentials or open Postgres connections (`WorkerConfig::from_config` refuses any database key in the environment).

`WorkerApiServer` and `WorkerApiHandler` (`crates/melt-queue/src/api.rs`) authenticate every call by the peer's leaf certificate SHA-256 fingerprint (`melt_quic::Peer::fingerprint` and `melt_quic::Identity::fingerprint`) before making any `Queue` call:

- **Worker calls** (`worker.register`, `worker.activity`, `worker.claim`, `worker.wake`, `worker.start`, `worker.heartbeat`, `worker.submitting`, `worker.complete`, `worker.fail`, `worker.audit`): the caller's certificate fingerprint must be enrolled as a `WorkerBinding { tenant, agent_type, worker_id, incarnation }` that matches the request scope and the current active incarnation for `worker_id`. Unenrolled peers (`401`) and requests that spoof another tenant, agent type, worker ID, or incarnation (`403`) are refused before touching `Queue`. Task-token calls (`start`, `heartbeat`, `submitting`, `complete`, `fail`) also run `Queue::verify_claim_owner` so a worker cannot advance a claim owned by another worker.
- **Controller calls** (`worker.drain`, `worker.finish`): the caller's certificate fingerprint must be enrolled as a `ControllerBinding { tenant }` matching the target worker's tenant, and the target `(tenant, agent_type, worker_id, incarnation)` must match the enrolled `WorkerBinding` before `Queue::begin_drain` or `Queue::finish_drain` runs. A worker certificate is never allowed to drain another worker.

## Wake delivery

A wake is a hint to claim and never authority to execute. `authorize_wake(agent_type, worker_id, incarnation)` returns the `LISTEN` channel (`task_queue_<type>`) only to a registered worker of that type that is `starting` or `accepting`. A draining, stopped, foreign or unknown worker gets none.

Over the authenticated QUIC transport (`QuicWorkerApi::wait_wake` calling `worker.wake`), `WorkerApiHandler` maintains a per-worker Postgres `LISTEN` connection inside the API server process and waits in bounded slices. When a wake stream connects at `min=0` or reconnects after a transport error (`reconnect_snapshot: true` or a newly opened listener), the API server executes `Queue::has_runnable(agent_type)` immediately after `LISTEN` is active on the Postgres connection. If any runnable pending task exists, `worker.wake` returns `Wake::Hint` at once without waiting for a future notification, and the client's `wake_loop` also triggers a fresh claim check after a transient wake outage.

The worker polls on its own timer (`MELT_POLL_MS`) whether or not a wake stream is up. A hint shortens the wait. If the API does not offer `worker.wake` (`Unsupported`), the worker records `wake_unavailable` and continues polling.

## Cancellation and abandoned work

A handler may implement `Handler::handle_cancellable` to receive a `Cancel`. It is requested when the worker loses a claim (the heartbeat is rejected) and when the drain grace expires. Cancellation is a request. A handler that ignores it keeps running, and one that stops does not undo an effect it already caused.

At the end of the grace the worker's `Report` names the live claims as `abandoned_claims`. They stay live until `finish_drain(forced)` or lease expiry hands them to the sweep. The worker reports no outcome for an abandoned task, even a result its handler returns after the cancellation: `submitting`, `complete` and `fail` are never sent, and the audit status is `abandoned`. A task whose handler returned before the grace ended is not abandoned, and its outcome is reported. Token-guarded transitions are unchanged.

## Effects and retries

Execution is at least once. The queue does not offer exactly-once effects. A handler can run again after any of these: the completion never reached the queue, the claim expired while the handler ran, or a forced drain requeued the task. The old handler may still be running when its successor starts.

What the API gives a handler, on every `Task`:

- `idempotency_key`: the key the caller chose at enqueue. It is the same on every attempt of the task. It is the deduplication identity for an external effect.
- `fence()`: the claim count of the task, 1 for the first. It rises on every claim and never repeats. A destination that stores the highest value it has seen can refuse a writer from an older claim.
- `token`: fences queue transitions only. It changes on every claim and carries no order. Do not send it to a destination.

What the destination must do. The queue cannot do it for the destination.

- For an effect that happens once per task, such as a payment: record the key and apply the effect in one transaction or one statement, with a unique key. A repeat finds the key and applies nothing.
- For an overwrite, such as a document: store the fence with the value and write only when the new fence is higher than the stored one. An older claim is refused.
- A destination that offers neither (no idempotency key, no compare) gets at-least-once effects. Nothing in the queue changes that.

Cancellation is a request. The handler that lost its claim may run on to the end, and the cancel flag does not undo what it already did. The queue refuses its `submitting` and `complete`, so its result is dropped. Its external effect is not.

Fixture: `crates/melt-worker/tests/effects.rs`, on Postgres. It commits an effect, drops the completion, expires and sweeps the claim, and claims again. It also resumes an old claim after its successor wrote. Each case runs with the destination guards on and again with them off. With them off the effect repeats (two rows) and the stale write wins. The queue tokens refuse the old claim in both runs. This shows that the queue tokens alone do not prevent the repeat. It does not show exactly-once behavior for any other destination. The fixture drives `melt-queue` directly. It does not run the `Worker` loop.

## Capability and refusal matrix

| Operation                                   | State                                    | Refusal                                                                               |
| ------------------------------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------- |
| Registration bound to one incarnation       | Built, tested on Postgres                | `NotAccepting`: other incarnation, other type, stopped                                |
| Authenticated activity report, reconcile    | Built, tested on Postgres                | `NotAccepting`: stale sequence, wrong incarnation, unknown worker                     |
| Authentication of the report's caller       | Built, tested over mTLS QUIC on Postgres | `401`/`403` (`Rejected`) before any `Queue` call when peer fingerprint is unenrolled or mismatches tenant, type, worker, incarnation, or claim owner |
| Atomic drain gate                           | Built, tested on Postgres                | `NotAccepting` on a claim after the acknowledgment                                    |
| Graceful and forced `finish_drain`          | Built, tested on Postgres                | Graceful: `NotAccepting` while claims are live                                        |
| Idle detection from reports                 | Built (`idle_workers`)                   | A stale or silent worker is not idle                                                  |
| Wake authorization                          | Built (`authorize_wake`)                 | `NotAccepting` for a draining, stopped, foreign or unknown worker                     |
| Wake transport through the API              | Built, tested over mTLS QUIC on Postgres | Bounded `worker.wake` wait on API-owned `LISTEN` connection, post-`LISTEN` reconnect snapshot (`Queue::has_runnable`), and independent poll fallback |
| Handler cancellation context                | Built                                    | A handler that does not implement it is never cancelled, only abandoned               |
| Controller epochs, reservations, scale-down | Not built                                | Owned by fastenv leases and `melt-scheduler`. Nothing here claims them                |
| Restart budget and backoff                  | Not built                                | Same                                                                                  |
| Stable idempotency key and fence on `Task`  | Built, tested on Postgres                | Same key on every attempt, fence rises per claim. Only a destination that uses them is protected |
| Destination dedupe and stale-writer refusal | Fixture only (`tests/effects.rs`)        | The application owns it. A destination without key or fence compare repeats effects   |
| Exactly-once effects                        | Not offered                              | Tokens and heartbeats fence queue state only. Handlers may repeat and an old handler may keep running |

## Open decisions

- Native recursive containment is confirmed (`docs/decisions.md` 2026-10-23; `crates/fastenv/docs/prd.md`); sibling services are explicitly distinct and do not count as native nesting acceptance. The scheduler contract sees a worker ID and an incarnation, not a container placement topology.
- The registered worker configuration is `MELT_INCARNATION_ID` (absent means the polling worker, with no registration) and `MELT_REPORT_MS`. How the scheduler injects them is part of the unbuilt controller and belongs to `deploy.md` when it exists.
