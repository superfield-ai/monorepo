# Scheduler: worker registration, activity and drain

Status: the worker half is built by `melt-worker-registration-drain`, 25 October 2026. The controller half (fenced epochs, reservations, scale decisions, restart budgets) is not built. This document owns the worker API contract. The controller contract stays in `docs/technical/runtime-architecture/06-scheduler.md` until the controller is built, then moves here. Deployment configuration (`scale`, `drain_grace`) belongs in `deploy.md` and is not built.

Code: `crates/melt-queue/src/registry.rs`, `Queue::claim_as` in `crates/melt-queue/src/lib.rs`, and `crates/melt-worker/src/worker.rs`. Tests: `crates/melt-queue/tests/queue.rs`, `crates/melt-worker/tests/registered.rs`, `crates/melt-worker/tests/worker.rs`.

Evidence for every claim below is advisory: a developer host with the rootless Postgres of `melt-runtime::testpg`. No protected profile has run these tests.

## What the queue API owns

The API server is the only process that talks to Postgres. Workers never receive database credentials. Three things live in the API:

- `worker_registry`, one row per worker ID. It holds the immutable incarnation ID, the agent type, the state (`starting`, `accepting`, `draining`, `stopped`), the slot count, the last reported free slots and claim IDs, the activity sequence, and when the worker last reported.
- The claim gate. `Queue::claim_as` takes `FOR SHARE` on the worker's row inside the transaction that claims. `Queue::begin_drain` updates that row. The two cannot interleave: a drain waits for a claim in flight and lists its task, and a claim that starts after the drain sees `draining` and is refused with `NotAccepting`.
- Reconciliation. Every activity report is compared with the queue's own live claims for that worker. The answer names claims the worker reported that the queue does not show, and live claims the report omitted.

## Worker contract

1. **Register.** `register_worker(agent_type, worker_id, incarnation, slots)`. The worker ID is the replica ID the scheduler allocated. A second incarnation under a registered worker ID is refused, and so is any registration of a stopped worker. Repeating the same registration is a no-op.
2. **Open the gate.** The first `report_activity` with state `accepting` moves `starting` to `accepting`. The worker sends it before its first claim. Sequence numbers start at 1 and must strictly rise. A replayed, reordered, wrong-incarnation or unknown-worker report is refused.
3. **Claim.** `claim_as(agent_type, worker_id, Some(incarnation), secs)`. A registered worker ID must present its incarnation and be `accepting`. `claim(...)` without an incarnation serves only a worker ID that was never registered, which keeps the polling worker working. It refuses a registered one.
4. **Report.** About every `MELT_REPORT_MS` (default 5000): state, claim IDs, free slots, sequence. A report may move a worker to `draining` and never back. The worker reports `draining` on `SIGTERM`, so the gate closes without a scheduler call.
5. **Drain.** The scheduler calls `begin_drain(worker_id, incarnation)` only for a worker whose authenticated activity stayed idle for `idle_after` (`idle_workers`). The answer lists every live claim, including one that raced the request. The worker learns of the drain from its next report acknowledgment or from a refused claim, claims nothing more, and finishes what it holds.
6. **Finish.** `finish_drain(worker_id, incarnation, forced)`. Without `forced` it is refused while the worker holds a live claim. With `forced`, the grace has expired: live claims get an expiry in the past so the sweep requeues them, and the call returns their IDs. The claim token then rejects the old worker's late result. The call does not say the effects of those tasks were undone. They may have happened, and a retry must reuse the application idempotency key.

`idle_workers(agent_type, idle_after, stale_after)` lists a worker only when it is `accepting`, has reported within `stale_after`, reported no claims, has no live claim in the queue, and has been idle for `idle_after`. A silent worker is unknown, never idle. Queue depth and CPU use are not inputs.

## Wake delivery

A wake is a hint to claim and never authority to execute. `authorize_wake(agent_type, worker_id, incarnation)` returns the `LISTEN` channel (`task_queue_<type>`) only to a registered worker of that type that is `starting` or `accepting`. A draining, stopped, foreign or unknown worker gets none. The wake transport itself (a stream through the API server) is not built. `Api::wait_wake` is the worker's side of it, and an API without it returns `Unsupported`, which the worker records as `wake_unavailable` and keeps polling.

The worker polls on its own timer (`MELT_POLL_MS`) whether or not a wake stream is up. A hint shortens the wait. A reconnect of the stream after an error triggers one fresh claim attempt, so a notification lost during the outage cannot strand a task.

## Cancellation and abandoned work

A handler may implement `Handler::handle_cancellable` to receive a `Cancel`. It is requested when the worker loses a claim (the heartbeat is rejected) and when the drain grace expires. Cancellation is a request. A handler that ignores it keeps running, and one that stops does not undo an effect it already caused.

At the end of the grace the worker's `Report` names the live claims as `abandoned_claims`. They stay live until `finish_drain(forced)` or lease expiry hands them to the sweep. Token-guarded transitions are unchanged.

## Capability and refusal matrix

| Operation                                   | State                                    | Refusal                                                                               |
| ------------------------------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------- |
| Registration bound to one incarnation       | Built, tested on Postgres                | `NotAccepting`: other incarnation, other type, stopped                                |
| Authenticated activity report, reconcile    | Built, tested on Postgres                | `NotAccepting`: stale sequence, wrong incarnation, unknown worker                     |
| Authentication of the report's caller       | Not built: the API transport is not here | The embedding API server must authenticate the caller before calling `melt-queue`     |
| Atomic drain gate                           | Built, tested on Postgres                | `NotAccepting` on a claim after the acknowledgment                                    |
| Graceful and forced `finish_drain`          | Built, tested on Postgres                | Graceful: `NotAccepting` while claims are live                                        |
| Idle detection from reports                 | Built (`idle_workers`)                   | A stale or silent worker is not idle                                                  |
| Wake authorization                          | Built (`authorize_wake`)                 | `NotAccepting` for a draining, stopped, foreign or unknown worker                     |
| Wake transport through the API              | Not built                                | `Api::wait_wake` returns `Unsupported`. The worker polls                              |
| Handler cancellation context                | Built                                    | A handler that does not implement it is never cancelled, only abandoned               |
| Controller epochs, reservations, scale-down | Not built                                | Owned by fastenv leases and `melt-scheduler`. Nothing here claims them                |
| Restart budget and backoff                  | Not built                                | Same                                                                                  |
| Exactly-once effects                        | Not offered                              | Tokens and heartbeats fence queue state only. Effect stores must dedupe by idempotency key |

## Open decisions

- Sibling placement of worker containers versus native nested scopes is an open owner decision (`docs/decisions.md`, 2026-10-23). This contract does not depend on either answer. The registry sees a worker ID and an incarnation, not a container.
- The registered worker configuration is `MELT_INCARNATION_ID` (absent means the polling worker, with no registration) and `MELT_REPORT_MS`. How the scheduler injects them is part of the unbuilt controller and belongs to `deploy.md` when it exists.
