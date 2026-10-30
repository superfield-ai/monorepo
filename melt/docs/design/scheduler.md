# Scheduler: worker registration, activity and drain

Status: the worker half is built by `melt-worker-registration-drain`, 25 October 2026. The effect identity is added by `melt-task-effect-idempotency`. The authenticated mutual-TLS QUIC worker API and wake transport are built by `melt-worker-api-transport`. The controller half is built as a library by `melt-scheduler`: `crates/melt-runtime/src/scheduler_controller.rs`. It is not wired into `melt deploy`, `Runtime` or any binary, and no timer or process calls `Scheduler::tick` yet. This document owns the worker API contract and the controller contract below. The schedule, webhook and database-event adapters are built as a library by `melt-scheduler-event-sources`: `crates/melt-runtime/src/event_sources.rs` (see "Event sources"). Deployment configuration (`scale`, `drain_grace`, and event sources) belongs in `deploy.md` and is not built. Chapter 6 of `docs/technical/runtime-architecture/06-scheduler.md` keeps the design rationale.

Code: `crates/melt-queue/src/registry.rs`, `crates/melt-queue/src/api.rs`, `Queue::claim_as` in `crates/melt-queue/src/lib.rs`, `crates/melt-worker/src/worker.rs`, `crates/melt-worker/src/transport.rs`, and `crates/melt-quic/src/blocking.rs`. Tests: `crates/melt-runtime/tests/scheduler_controller.rs` (controller), `crates/melt-queue/tests/queue.rs`, `crates/melt-worker/tests/registered.rs`, `crates/melt-worker/tests/worker.rs`, `crates/melt-worker/tests/effects.rs`, `crates/melt-worker/tests/transport.rs`.

Evidence for every claim below is advisory: a developer host with the rootless Postgres of `melt-runtime::testpg`. No protected profile has run these tests. The controller tests drive the real `fastenv::reservations::Reservations` authority with a fixture queue API and a fixture launcher. They are developer-host evidence, and no real container, Postgres queue or protected profile has run the controller.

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

## The controller

Code: `crates/melt-runtime/src/scheduler_controller.rs`. One `Scheduler` scales one worker type of one deployment. Each `tick` is one reconcile pass. The caller owns the timer.

Authority. FastEnv owns epochs, the replica ceiling and the ancestry budget (`fastenv::reservations`). The scheduler reaches it through the `ControllerClient` trait. `FastenvController` is the one implementation, a client of `Reservations`. The scheduler keeps no second store of epochs or capacity. It persists only `RestartState` (`scheduler-<agent_type>.json`, written atomically): the failure count, the earliest next start, the degraded flag, first-seen times, drain start times and replicas whose cleanup is in flight. It grants no capacity. A file that does not parse is an error and is never reset.

One tick, in order:

1. **Lease.** Acquire a fresh epoch, or renew every `renew_every_ms` (default 5 s). `controller-held` means standby. A stale epoch, an expired lease or a restart-expired lease means the epoch is lost: nothing is done under it, and the scheduler tries one fresh acquisition. A successor's live lease makes it standby and it mutates nothing. An epoch refused in the middle of a tick ends that tick (`TickReport::fenced`). A successor adopts the snapshot of every replica the authority holds.
2. **Observe.** Replica snapshot from the authority, queue depth and worker registry from the queue API. A snapshot or queue read that fails is `unknown`. Unknown queue depth justifies `min` and nothing more. It is never read as empty. Every unknown is returned in `TickReport::observations`.
3. **Reconcile each replica.** A `prepared` replica with no incarnation asks the provider (`Launcher::lookup`): an incarnation is adopted by that incarnation, proof of none releases after the launch budget, and anything else holds the capacity. A `starting` replica becomes `running` only on fresh authenticated `accepting` activity. A dead incarnation, or one slower than `ready_budget`, is stopped and released, and counts as a failure. A `running` replica whose incarnation is gone is a crash. A worker that reports `draining` moves its replica to `draining`.
4. **Drain.** A draining replica gets `finish_drain` without force. A live claim means wait, and nothing is stopped under it. After `drain_grace` the drain is forced and the abandoned claims are returned in `TickReport::forced`. Their effects are not known undone.
5. **Idle drain.** Only workers that `idle_workers` lists (authenticated, fresh, no claims, idle for `idle_after`) are drained, never below `min`. `begin_drain` is atomic against a claim in flight and runs before the replica is marked `draining`. A stale or silent worker is unknown and is never drained.
6. **Cleanup.** Stop the exact incarnation the authority bound, then `release_replica`. The authority frees capacity only after it reconciles cleanup against its journal. A stop that fails, or a release that waits, keeps the capacity held. A scale-down is never counted as a crash.
7. **Scale up.** `replicas_to_start`: missing slots from pending tasks minus free supply, where supply includes `prepared` and `starting` replicas, rounded up by `slots_per_replica`, raised to `min`, and bounded by room under `max`. Room counts every held state: prepared, starting, running, draining, uncertain and unreleased. A running-only count is the defeat run. The authority checks the ceiling again, and the smaller ceiling binds. A start that fails releases its reservation and counts as a failure. A start with an unknown outcome holds its capacity until the provider can answer.

Restart backoff. Failed starts, start timeouts and crashes count against a persisted, type-level budget. The delay doubles from 1 s to a 5 minute cap with up to 25% jitter. Three successive failures set `degraded`. A wake, a new task or a scheduler restart cannot bypass the backoff. The count resets only after a worker stays ready for `stable_after`. If the state cannot be written, no capacity is added.

Budgets. `Budgets { launch_ms, ready_ms, queue_to_work_ms }` are three separate fields. `launch` is reservation to the provider returning an incarnation. `ready` is first seen to fresh `accepting` activity. `queue_to_work` is observed as the age of the oldest pending task, which is a proxy: it is not the time to the first useful work. They are proposed SLOs to validate, not measured results. `TickReport::budgets` reports each and flags each overrun separately.

Polling and wakes. `Scheduler::wake` only makes `due()` true. `due()` is also true once `reconcile_interval_ms` has passed, so a lost notification delays work by at most that interval.

Triggers. The controller scales only from the queue (`TriggerConfig::Queue`). `TriggerConfig::Event` is still refused by `check` and by `Scheduler::new` before any side effect, on purpose: an event never reaches the controller. The event-source adapters enqueue tasks, and the controller then sees them as pending work (see "Event sources").

Seams not built. `QueueApi` has no implementation over `melt-queue`'s registry and the authenticated QUIC transport: `melt-runtime` cannot depend on `melt-queue` because `melt-queue` already dev-depends on `melt-runtime`, so that adapter belongs to the crate that wires the scheduler to a deployment. `Launcher` has no implementation over the fastenv provider: it belongs to `melt-runtime-fastenv-provider`. Both are proposals here. Independent real-container recovery acceptance is `melt-scheduler-recovery-acceptance`.

Evidence in `crates/melt-runtime/tests/scheduler_controller.rs` (advisory): min 0 then scale and become ready, queue flood bounded by max, unobserved queue is not empty, lost notification recovered by polling, slow start not started twice and timed out into backoff that a wake cannot bypass, crash backoff doubling and degraded at three and a scheduler restart that keeps the backoff, stable reset, failed and unknown launches, unwritable state adds no capacity, idle drain with a claim race and exact-incarnation stop and `min`, forced drain after the grace, stale activity not idle, restart adopting the snapshot, overlapping controllers fenced, and separate budgets. Defeat runs: `counting_only_running_replicas_exceeds_max_and_the_real_counting_holds_it` and `removing_controller_fencing_exceeds_max_and_the_real_fence_holds_it` show live incarnations above max with the protection removed and at most max with it in place. Not run: the real-container scenarios of the test plan (min 0 with enqueue and reconnect, overlapping controllers, slow starts, queue flood, idle drain, worker crash and scheduler restart on real containers).

## Event sources

Code: `crates/melt-runtime/src/event_sources.rs`. Tests: `crates/melt-runtime/tests/event_sources.rs` (fixture queue, advisory) and `crates/melt-queue/tests/event_sources.rs` (the real `melt-queue` on Postgres, advisory). Evidence is developer-host only. No webhook listener, timer, database listener or protected profile exists or ran. The caller owns the clock, the listener and the timer, and `melt deploy` does not wire any of them.

An adapter never starts a worker. It enqueues one task per durable source key through `EnqueueApi`, the application enqueue API. The controller scales from the queue as before. The `melt-queue` implementation of `EnqueueApi` is the one in the `melt-queue` test: `melt-runtime` cannot hold it, for the same dependency cycle as `QueueApi`.

Source identity and idempotency. The queue deduplicates on `(agent_type, idempotency_key)`. Every key is built from the source ID and the event's own identity: `schedule:<source>:<unix instant>`, `webhook:<source>:<delivery id>`, `dbevent:<source>:<sequence>`. Restart, a retried delivery, a replayed feed and a cursor write that failed after the enqueue therefore queue nothing twice. Cursors (`source-<id>.json`, written atomically, never reset when unreadable, never reused across kinds) bound the work per pass. They are not the dedupe authority. A payload holds opaque IDs only (the queue refuses data-like keys, and a body hash was refused by it): a webhook body is never copied.

Schedule. Specs are `every <n>s` (aligned to the Unix epoch, 1 to 31,536,000 seconds) and `daily HH:MM` (local time in the source's offset). Cron expressions are refused. Timezone is `UTC`, `Z` or a fixed offset `+HH:MM` to 14 hours. A named zone such as `America/New_York` is refused: it needs daylight-saving rules and a timezone database, which is not a dependency (buy versus build below). A daily schedule in a named zone is therefore unsupported, not approximated. A new source starts at its registration time and never back-fills earlier instants. After downtime, the missed instants are `cursor < t <= now`. `Skip` queues only the most recent. `CatchUp { max }` queues the most recent `max` (hard cap 1000), oldest first. The rest are dropped and counted in `ScheduleRun::dropped`. The cursor then moves past every due instant. If an enqueue fails, the cursor stays and the next pass repeats the same keys.

Webhook. The sender is authenticated before anything else is spent: body size, delivery ID shape, then HMAC-SHA256 (constant-time compare) over `"<timestamp>.<delivery id>."` and the body with a shared secret of at least 16 bytes, then the timestamp must be within `tolerance_secs` of the receiver's clock, then the burst bound (`max_burst` authentic deliveries per `window_secs`), then the enqueue. An unauthenticated flood spends no burst budget. A rate-limited delivery is refused, and the sender's retry with the same delivery ID is deduplicated by the key. The burst window is in memory: a restart resets that bound only. Secrets are never printed. HMAC is built here over `sha2` (RFC 2104, RFC 4231 vectors in the tests) because the `hmac` crate in the tree (0.12, in fastenv) is on `digest` 0.10 and cannot pair with this crate's `sha2` 0.11.

Database event. The feed is a durable, ordered, gapless log read through `EventFeed::poll(after, limit)`. The source reads a feed only when its peer identity (for example a certificate fingerprint) equals the configured identity. A mismatch reads nothing. One `pump` reads at most `batch_limit` events, enqueues them in order and advances the cursor after each success. A dropped feed leaves the cursor unchanged. After reconnect the feed may replay events at or below the cursor: those are ignored and counted, and a source that lost its cursor and re-reads everything still queues nothing new. An out-of-order feed is refused. A gap in the feed is not detected.

Refusal before publication. `check_kind`, `check_intent`, `check_intents`, `parse_timezone`, `parse_spec` and `MissedPolicy::from_intent` refuse an unsupported kind, a named timezone, a cron expression, a catch-up above the cap, an unauthenticated webhook or feed, and a non-numeric database cursor. They create no state. Refusal is unsupported, never a pass.

Owner decisions open and recorded: (1) named timezones and daylight saving are unsupported until a timezone-database dependency is chosen by the buy-versus-build procedure. (2) The wiring of sources into `melt deploy` (config syntax, who owns the listener, timer and secret storage) belongs to `deploy.md` and is not built. (3) A real database-event feed over Postgres (`LISTEN` plus a durable events table) and a QUIC webhook ingress are not built. The `EventFeed` trait is the seam. (4) Real-process acceptance of these sources belongs to no feature yet.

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
| Controller epochs, reservations, scale-down | Library built (`scheduler_controller.rs`), advisory | A lost or refused epoch is never acted on. `controller-held` is standby. The ceiling counts every held state. Not wired to any binary or real queue |
| Restart budget and backoff                  | Library built, persisted, advisory       | A wake cannot bypass it. Unwritable state adds no capacity                            |
| Launch, ready and queue-to-work budgets     | Reported separately, advisory            | Proposed SLOs, not measured on real containers. Queue-to-work is the oldest pending age |
| Schedule, webhook, database-event sources   | Library built (`event_sources.rs`), advisory | Unsupported kind, named timezone, cron, unauthenticated source: refused before publication. Not wired to any timer, listener or `melt deploy` |
| Source idempotency and authentication       | Library built, advisory                  | One queued task per source key. Bad HMAC or wrong feed identity enqueues nothing        |
| Stable idempotency key and fence on `Task`  | Built, tested on Postgres                | Same key on every attempt, fence rises per claim. Only a destination that uses them is protected |
| Destination dedupe and stale-writer refusal | Fixture only (`tests/effects.rs`)        | The application owns it. A destination without key or fence compare repeats effects   |
| Exactly-once effects                        | Not offered                              | Tokens and heartbeats fence queue state only. Handlers may repeat and an old handler may keep running |

## Open decisions

- Native recursive containment is confirmed (`docs/decisions.md` 2026-10-23; `crates/fastenv/docs/prd.md`); sibling services are explicitly distinct and do not count as native nesting acceptance. The scheduler contract sees a worker ID and an incarnation, not a container placement topology.
- The registered worker configuration is `MELT_INCARNATION_ID` (absent means the polling worker, with no registration) and `MELT_REPORT_MS`. How the scheduler injects them is not built: `Launcher::start` receives the `Replica` (whose ID is the worker ID) and the provider decides. It belongs to `deploy.md` when it exists.
- Owner decision still open and recorded here: `QueueApi` and `Launcher` implementations are not built (see "The controller"). The supported scope is the controller library against the FastEnv authority.
