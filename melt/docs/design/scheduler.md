# Scheduler: worker registration, activity and drain

Status: the worker half is built by `melt-worker-registration-drain`, 25 October 2026. The effect identity is added by `melt-task-effect-idempotency`. The authenticated mutual-TLS QUIC worker API and wake transport are built by `melt-worker-api-transport`. The controller half is built as a library by `melt-scheduler`: `crates/melt-runtime/src/scheduler_controller.rs`. The launcher and queue adapters and one runnable loop are built by `melt-scheduler-launcher-and-queue-adapters` as library wiring in `melt-cli` (below). `melt deploy` calls them for a native spec whose services set `scale` (feature `melt-deploy-worker-scaling`, `deploy.md` "Worker scaling"). No `Runtime` calls them. This document owns the worker API contract and the controller contract below. The webhook and database-event adapters are built as a library by `melt-scheduler-event-sources`: `crates/melt-runtime/src/event_sources.rs` (see "Event sources"). Recurring schedules are `cron_schedules` rows fired by a sweep inside the API server, built by `melt-queue-schedule-sweep`, 4 November 2026: `crates/melt-queue/src/schedules.rs` (see "Recurring schedules"). The schedule event source is retired. Deployment configuration belongs in `deploy.md`: `scale` and `drain_grace` are built there, event sources are not. `melt deploy` has no schedule syntax. Chapter 6 of `docs/technical/runtime-architecture/06-scheduler.md` keeps the design rationale.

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

Seams. `QueueApi` and `Launcher` are traits in `melt-runtime`. Their implementations over `melt-queue` and the fastenv native provider are built by `melt-scheduler-launcher-and-queue-adapters` ("The launcher and queue adapters, as implemented" below). Independent real-container recovery acceptance is still `melt-scheduler-recovery-acceptance`.

Evidence in `crates/melt-runtime/tests/scheduler_controller.rs` (advisory): min 0 then scale and become ready, queue flood bounded by max, unobserved queue is not empty, lost notification recovered by polling, slow start not started twice and timed out into backoff that a wake cannot bypass, crash backoff doubling and degraded at three and a scheduler restart that keeps the backoff, stable reset, failed and unknown launches, unwritable state adds no capacity, idle drain with a claim race and exact-incarnation stop and `min`, forced drain after the grace, stale activity not idle, restart adopting the snapshot, overlapping controllers fenced, and separate budgets. Defeat runs: `counting_only_running_replicas_exceeds_max_and_the_real_counting_holds_it` and `removing_controller_fencing_exceeds_max_and_the_real_fence_holds_it` show live incarnations above max with the protection removed and at most max with it in place. Not run: the real-container scenarios of the test plan (min 0 with enqueue and reconnect, overlapping controllers, slow starts, queue flood, idle drain, worker crash and scheduler restart on real containers).

## The launcher and queue adapters, as implemented

Feature `melt-scheduler-launcher-and-queue-adapters`. Code: `crates/melt-runtime/src/scheduler_launcher.rs` (the `Launcher`), `crates/melt-cli/src/scheduler_wiring.rs` (the `QueueApi`, `wire` and `run_loop`), the controller reads in `crates/melt-queue/src/api.rs` and `QuicControllerClient` in `crates/melt-worker/src/transport.rs`. Tests: `crates/melt-runtime/tests/scheduler_launcher.rs` and the unit tests of `scheduler_wiring.rs`.

Decision (owner decisions recorded here, derived from `docs/decisions.md` 2026-10-09 and the 2026-10-23 entry that rejected a new crate for the scheduler). The `QueueApi` adapter and the loop live in `melt-cli`, the crate that already links `melt-runtime`, `melt-worker` and `fastenv` and owns the deployment wiring (`native_deploy`). `melt-runtime` cannot depend on `melt-queue` because `melt-queue` dev-depends on `melt-runtime`. `melt-worker` stays free of the launcher and of any database. No crate is added. `melt-queue` is a dev-dependency of `melt-cli`, used only by the tests that run the real registry. The `Launcher` needs only `melt-runtime` and `fastenv`, so it lives in `melt-runtime`.

The scheduler holds no database credentials. It reads the registry through the API server, so the server gained three controller reads beside `worker.drain` and `worker.finish`: `scheduler.pending`, `scheduler.workers` and `scheduler.idle`. They run `Queue::pending_count`, `list_workers` and `idle_workers`. The caller must be an enrolled `ControllerBinding` of the request's tenant (`403 forbidden_caller` or `tenant_mismatch` otherwise). A type with no registered view is refused (`400 invalid`) and the adapter reads that as unobserved, never as zero pending.

Launcher (`NativeLauncher`, over any `fastenv::backend::Backend`):

- One replica is one provider service, named `<service>-r<seq>` from the replica ID. The reservation is the authority, not the name.
- `start` runs `create`, `prepare` (the provider allocates the incarnation) and `activate` of that exact incarnation. Request IDs derive from the session, the replica, the epoch and the step, so a retry resends the same request. It refuses to start unless the authority still holds the epoch the replica was reserved under (`fenced`). It never starts over a process already under the name: that is `Unknown`, and `lookup` adopts it. A provider error that may have applied is `Unknown` and the capacity stays held. A refusal before any effect is `Failed`.
- `lookup` returns `Known(None)` only when the provider answered and holds no service or no live incarnation under the name. A snapshot that fails is `Unknown`. An incarnation found is adopted by that incarnation.
- `liveness` and `stop` resolve an incarnation to its replica only through the authority's record. An incarnation the authority does not bind is refused. If the name now holds another incarnation than the bound one, `stop` refuses and stops nothing.
- Orphan reconciliation, `reconcile_orphans`, runs before each tick in `run_loop`. It reads every view the provider lists under a held replica's name, not the first (finding closed by `melt-scheduler-real-recovery-run`: a first-view read missed a process listed after the bound one, or beside a dead bound one). A live process under a reserved, unbound replica's name is `Adoptable` (adopted by `lookup`, never stopped) when it is the only one, and `Unobserved` when several run, because adopting one would be a guess. A live process under a bound replica's name that the authority does not bind is `Reported` (default) or `Stopped` by its exact incarnation (`OrphanPolicy::Stop`). An unreadable name is `Unobserved`. Every finding is returned. `lookup` is `Unknown` when several incarnations run under one name. `liveness` and `stop` use the view of the bound incarnation itself. Names that match no held replica cannot be enumerated, because the provider snapshot is per scope: that is unsupported.
- The launcher sets `MELT_WORKER_ID` (the replica ID) and `MELT_AGENT_TYPE` in the job. A template that sets either, or `MELT_INCARNATION_ID`, is refused when the launcher is built.

Queue adapter (`QuicQueueApi`, over `QuicControllerClient`): one adapter serves one agent type of one tenant, and another type is refused by name without a call. A transport failure is `Unavailable`. An operation the server does not offer (`404 unsupported_op`) is `ApiError::Unsupported` and reads as unobserved. Report ages arrive in whole seconds and are read as the upper bound of the second. `idle_after` rounds up and `stale_after` rounds down, so the adapter can only list fewer idle workers. The oldest pending task's age is not offered, so `queue_to_work` is not observed.

Loop (`wire`, `run_loop`, `run_scaled`): `run_scaled` wires every scaled service of a spec before any loop runs, so one refusal starts none, then runs one `run_loop` per service until stopped. `melt deploy` hands it `ProductionDeps`. `wire` builds the `Scheduler` over `FastenvController`, `QuicQueueApi` and `NativeLauncher`. It accepts only `Selection::Native`. `Selection::Legacy` is refused and nothing is called, so the legacy launcher stays the default with no implicit switch and no fallback. `run_loop` reconciles orphans, then ticks, until stopped.

| Operation                                              | State                                      | Refusal or limit                                                                                                         |
| ------------------------------------------------------ | ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------ |
| Launcher start, stop, adopt by incarnation             | Built, advisory (provider double)          | Stale epoch: `fenced`. Unbound incarnation: refused. Name holds another incarnation: stop refused                         |
| Orphan adopt, stop or report                           | Built, advisory (double and real processes) | Reads every view under a held replica's name. Other names cannot be enumerated: unsupported                              |
| `QueueApi` pending, workers, idle, drain, finish       | Built, tested over mTLS QUIC               | Real registry on Postgres, host run only. Unregistered type: unobserved. Other agent type: refused by name              |
| Oldest pending task age                                | Unsupported                                | `queue_to_work` is not observed                                                                                          |
| Delivering `MELT_INCARNATION_ID` to a native job       | Built in the contract, advisory (doubles); declared by the real server, not run there | The provider allocates the incarnation at `prepare`. Every replica spec asks for it with `incarnation_env: MELT_INCARNATION_ID`, and a provider that declares `Capabilities::incarnation_env` hands it over. The real version 1 server declares it where its launcher is `NsHold`, which delivers the job's environment (feature `fastenv-server-delivers-job-env-and-files`). Under a launcher that does not, a start is refused by name (`incarnation-env`), never started as a worker that cannot register. No replica ran on the real server |
| Image tree and volume data inside the job              | Unsupported                                | Not mounted by the provider (`fastenv-launcher-job-root-and-volume-mounts`). A service that needs them stays refused      |
| Real scheduler, API and Worker on a real provider      | Partly run, advisory (host processes)      | Ran on real processes, a real Postgres queue and a process-backed provider ("Real recovery run"). No native container ran |
| Native default                                         | Not offered                                | `Selection::Legacy` is refused by `wire`. Whether the default ever switches stays an owner decision                     |

Deploy wiring evidence (feature `melt-deploy-worker-scaling`, advisory): `melt_deploy_with_scale_raises_replicas_to_max_on_backlog_and_lowers_them_to_min_when_idle` and `a_drain_with_a_live_claim_is_not_forced_before_drain_grace_and_is_forced_after_it` run `native_deploy::run_scaled` from a parsed spec over the production authority constructor, the stub API server and the provider double. Defeat run: `defeat_run_without_the_drain_grace_wait_a_live_claim_is_abandoned_early` turns the grace off (`Defeat::NoDrainGrace`) and the grace assertion fails. `launcher_stop_names_the_exact_incarnation_during_drain` in `scheduler_launcher.rs`.

Evidence is advisory. `scheduler_launcher.rs` runs the real `Reservations` authority against a stateful provider double. The `scheduler_wiring.rs` tests run the real adapter, client, server transport and authority against a stub API server and the same kind of double. One test, `the_adapter_reads_and_drains_the_real_registry_over_authenticated_quic`, runs the real `melt-queue` registry on Postgres over a real `WorkerApiServer`. Where the Postgres harness cannot start it prints `PREREQUISITE SKIPPED` and passes, which is a skip and not evidence. `MELT_REQUIRE_REAL_QUEUE=1` makes that a failure. Defeat runs: `defeat_run_acting_by_service_name_stops_the_wrong_incarnation` shows the process the authority never bound is the one stopped when the launcher acts by service name, and `a_stale_epoch_starts_nothing_and_the_defeat_run_shows_it_would` with `defeat_run_without_the_epoch_fence_a_second_epoch_runs_two_processes_for_one_slot` show a stale authority starting a process when the epoch fence is removed.

## Event sources

Code: `crates/melt-runtime/src/event_sources.rs`. Tests: `crates/melt-runtime/tests/event_sources.rs` (fixture queue, advisory) and `crates/melt-queue/tests/event_sources.rs` (the real `melt-queue` on Postgres, advisory). Evidence is developer-host only. No webhook listener, database listener or protected profile exists or ran. The caller owns the clock and the listener, and `melt deploy` does not wire any of them.

An adapter never starts a worker. It enqueues one task per durable source key through `EnqueueApi`, the application enqueue API. The controller scales from the queue as before. The `melt-queue` implementation of `EnqueueApi` is the one in the `melt-queue` test: `melt-runtime` cannot hold it, for the same dependency cycle as `QueueApi`.

Source identity and idempotency. The queue deduplicates on `(agent_type, idempotency_key)`. Every key is built from the source ID and the event's own identity: `webhook:<source>:<delivery id>`, `dbevent:<source>:<sequence>`. A retried delivery, a replayed feed and a cursor write that failed after the enqueue therefore queue nothing twice. Cursors (`source-<id>.json`, written atomically, never reset when unreadable, never reused across kinds) bound the work per pass. They are not the dedupe authority. A payload holds opaque IDs only (the queue refuses data-like keys, and a body hash was refused by it): a webhook body is never copied.

Schedule: retired. The schedule kind is not an event source. `check_kind("schedule")` and `check_intent` on `TriggerIntent::Schedule` refuse it before publication with a message that names the queue schedule API (`Queue::create_schedule`). `ScheduleSource`, its per-source cursor, `MissedPolicy` and catch-up are removed. A deploy-configured schedule with a cursor directory and no `created_by` contradicts blueprint TQ-P-006 and TQ-X-007. See "Recurring schedules" below and `docs/decisions.md`, 4 November 2026.

Webhook. The sender is authenticated before anything else is spent: body size, delivery ID shape, then HMAC-SHA256 (constant-time compare) over `"<timestamp>.<delivery id>."` and the body with a shared secret of at least 16 bytes, then the timestamp must be within `tolerance_secs` of the receiver's clock, then the burst bound (`max_burst` authentic deliveries per `window_secs`), then the enqueue. An unauthenticated flood spends no burst budget. A rate-limited delivery is refused, and the sender's retry with the same delivery ID is deduplicated by the key. The burst window is in memory: a restart resets that bound only. Secrets are never printed. HMAC is built here over `sha2` (RFC 2104, RFC 4231 vectors in the tests) because the `hmac` crate in the tree (0.12, in fastenv) is on `digest` 0.10 and cannot pair with this crate's `sha2` 0.11.

Database event. The feed is a durable, ordered, gapless log read through `EventFeed::poll(after, limit)`. The source reads a feed only when its peer identity (for example a certificate fingerprint) equals the configured identity. A mismatch reads nothing. One `pump` reads at most `batch_limit` events, enqueues them in order and advances the cursor after each success. A dropped feed leaves the cursor unchanged. After reconnect the feed may replay events at or below the cursor: those are ignored and counted, and a source that lost its cursor and re-reads everything still queues nothing new. An out-of-order feed is refused. A gap in the feed is not detected.

Refusal before publication. `check_kind`, `check_intent` and `check_intents` refuse an unsupported kind, the retired schedule kind, an unauthenticated webhook or feed, and a non-numeric database cursor. They create no state. Refusal is unsupported, never a pass.

Owner decisions open and recorded: (1) The wiring of sources into `melt deploy` (config syntax, who owns the listener and secret storage) belongs to `deploy.md` and is not built. (2) A real database-event feed over Postgres (`LISTEN` plus a durable events table) and a QUIC webhook ingress are not built. The `EventFeed` trait is the seam. (3) Real-process acceptance of these sources belongs to no feature yet.

## Enqueue in the caller's transaction

Feature `melt-queue-enqueue-in-caller-tx`. `Queue::enqueue` takes its own pooled connection and commits alone. An app that writes its own rows and the tasks that work on them calls `Queue::enqueue_in(&mut tx, &task)` inside `melt_pg::Connection::transaction` instead, so the rows and the tasks commit together or roll back together. A fault between the two can no longer leave rows with no task or a task with no rows. Both calls run one private implementation (`enqueue_with` in `crates/melt-queue/src/lib.rs`): the same validation, the same payload denylist, and the same `(agent_type, idempotency_key)` dedupe. A key already enqueued earlier in the same transaction returns that task with `created: false`. The notify comes from the `task_queue_notify` trigger, which fires inside the caller's transaction. Postgres delivers a `NOTIFY` only when its transaction commits, so a rolled-back transaction leaves no task and wakes no worker. The connection is the caller's app-role connection in the API server. A worker still holds no database credentials. Evidence in `crates/melt-queue/tests/enqueue_in_tx.rs`: commit, rollback after an injected fault, and one task for a key used twice in one transaction. Defeat run: an `enqueue_in` that takes its own connection fails the rollback test.

## Recurring schedules

Code: `crates/melt-queue/src/schedules.rs`, and `WorkerApiHandler::spawn_schedule_sweep` in `crates/melt-queue/src/api.rs`. Tests: `crates/melt-queue/tests/schedules.rs` (real Postgres through `melt_runtime::testpg`, advisory) and `deploy_creates_no_schedule` in `crates/melt-cli/tests/deploy.rs`. Blueprint rules: TQ-P-006, TQ-D-008, TQ-D-010, TQ-D-011, TQ-X-007.

A schedule is a `cron_schedules` row: `id`, `agent_type`, `job_type`, `payload_template` (opaque ids only, TQ-P-002), `cron_expr`, `timezone`, `created_by`, `enabled`, `last_fired_at`, `next_fire_at`, `created_at`. `Queue::create_schedule` writes it with the `created_by` of the authenticated user session that asked for it. An empty or blank `created_by` is refused with no row written, and the table's check refuses it too. The app's authorization policy decides who may write a schedule. This crate gives the library call an endpoint uses, and no endpoint. `Queue::set_schedule_enabled` disables or enables a row. Enabling sets `next_fire_at` to the first instant after now, so windows that passed while it was off do not fire.

The sweep. `Queue::sweep_schedules(now)` is one tick and one transaction. It locks every enabled row with `next_fire_at <= now` by `FOR UPDATE SKIP LOCKED`, at most 500 a tick. For each it inserts one `task_queue` row with the schedule's `job_type`, its `payload_template` as payload, `created_by` copied from the row, and the key `cron:<schedule_id>:<due next_fire_at in RFC 3339 UTC seconds>` (TQ-D-011). It then advances `last_fired_at` to now and `next_fire_at` to the first instant after now. Two replicas ticking together fire each window once: the row lock hands the row to one of them, and the unique `(agent_type, idempotency_key)` index rejects a second insert for the window. A failed insert or a failed advance rolls both back, so the next tick retries the same window. A stopped API fires the schedule once on return, not once per missed window. The clock is an argument, so the tests never sleep. `run_sweep_loop` and `WorkerApiHandler::spawn_schedule_sweep` tick on the wall clock every interval. They refuse a zero interval or one above an hour, and a failed tick is retried on the next one. The sweep holds no credential and stamps no platform, root or scheduler identity. `task_queue.created_by` is null for a task enqueued directly and the person's id for a scheduled task.

The database backup. A row whose `job_type` is `melt.db_backup` (`DB_BACKUP_JOB_TYPE`) fires Melt's scheduled database backup, which `melt-cli`'s backup handler runs (`docs/design/deploy.md`, "Scheduled backup").

Grammar. `cron_expr` is `every <n>s` (aligned to the Unix epoch, 1 to 31,536,000 seconds) or `daily HH:MM` (local time in the row's offset). `timezone` is `UTC`, `Z` or a fixed offset `+HH:MM` to 14 hours. This is the grammar the retired schedule source used, moved into `melt-queue` as the one library for `next_fire_at`. Real cron expressions and named zones such as `America/New_York` are refused, never approximated. A named zone needs daylight-saving rules and a timezone database, which is not a dependency.

Schema. `QUEUE_DDL` adds `cron_schedules`, its partial index on due rows, and `task_queue.created_by` by `ADD COLUMN IF NOT EXISTS`. Applying it to a database that already holds `task_queue` adds the column and keeps the rows.

Evidence is advisory: developer-host rootless Postgres. The defeat run `defeat_run_double_fires` puts a nonce in the key and drops the transaction and row lock through a hidden test hook, `Queue::defeat_schedule_exactly_once_for_test`. The two-replica and restart scenarios then leave two tasks for one window. An API server hosts the sweep by binding with `WorkerApiServer::bind_with_schedule_sweep`, which starts it and stops it when the server is dropped (feature `melt-scheduled-backup-hosting-and-native`). `run_sweep_loop_with_clock` and `spawn_schedule_sweep_with_clock` take the clock as an argument, and every real caller passes `wall_clock`. `the_hosted_sweep_fires_a_window_once_its_clock_passes_it` shows the hosted sweep fires a window only once its clock passes it.

## Recovery acceptance

Feature `melt-scheduler-recovery-acceptance`. Code: `crates/melt-runtime/tests/scheduler_recovery.rs`. Evidence class: advisory, fixture tier. The controller authority is the real `fastenv::reservations::Reservations` over a real ledger on disk. The launcher, the queue API, the queue state machine (`QueueModel`: claim token, rising fence, lease expiry and sweep, drain gate) and the effect destination (`Dest`: unique key, fence compare) are in-process fixtures. `Dest` is given the idempotency key and the fence. It is never given a queue token.

What the tests show:

- Reconciliation after controller or service death: a successor adopts the incarnation the provider launched for a dead controller's reservation and does not start a second one. A reservation nothing launched is released after the launch budget and replaced once. Replicas whose bound incarnations died while no controller ran are cleaned up by exact incarnation, and a process that came up under the same name is neither counted ready nor stopped. An unobserved queue, registry and idle list after the API dies change nothing. A predecessor's epoch is refused after the authority restarts, and capacity stays at `max`.
- Queue to effect: a lost completion after a durable effect, a resumed stale worker, a slow-ready worker (claims nothing, times out, a late old incarnation is refused), a persisted restart backoff that survives a controller and authority restart, a claim after the drain gate, and a forced drain that abandons a live claim. The destination applies the effect once and refuses the older fence in each case.
- Defeat runs. `removing_destination_deduplication_repeats_the_effect_and_the_repeat_is_detected` and the fence case in `a_resumed_stale_worker_cannot_overwrite_a_newer_claim_when_the_destination_compares_fences` run the same scenario with the destination guards off: the effect repeats or the stale write wins, and `Dest::violations` reports it, while the queue token still refuses the old claim. `adopting_by_service_name_controls_the_wrong_incarnation_and_the_exact_binding_does_not` shows a by-name adopter treating the replacement process as ready and stopping it, where the exact-incarnation binding does neither.

NOT observed at the fixture tier, and what ran later: see "Real recovery run" below. The fixture tier above is unchanged.

Findings:

- Closed by `melt-scheduler-real-recovery-run`: a process the provider starts under a bound replica's name, outside the authority, was not adopted, not stopped and not reported when the provider listed it after the bound incarnation. The launcher now reads every view (see "The launcher and queue adapters, as implemented").

## Real recovery run

Feature `melt-scheduler-real-recovery-run`. Code: `crates/melt-cli/src/scheduler_real_recovery.rs` (a test-only child of `scheduler_wiring.rs`), the launcher change in `crates/melt-runtime/src/scheduler_launcher.rs` and its tests in `crates/melt-runtime/tests/scheduler_launcher.rs`. Evidence class: ADVISORY, developer host. Owner decision of 31 October 2026 (`docs/engineering-strategy.md` section 4, "Protected proof is not required") makes advisory evidence enough to merge. Nothing here is protected evidence and none is labelled so.

Run record. Code commit under test: `6159a0c6` (documentation commits follow it and change no code). Kernel: Linux 6.8.0-146-generic x86_64. Postgres: the host's test container through `melt_runtime::testpg`, run as an ordinary user. Launcher build: no native launcher built or used. The provider was `ProcBackend` (below). Run with `MELT_REQUIRE_REAL_QUEUE=1`, which turns a missing Postgres harness into a failure. Without it each test prints `PREREQUISITE SKIPPED` and passes, which is a skip and not evidence. The six tests passed on two consecutive runs on this host.

What ran for real:

- The queue: the real `melt-queue` registry on Postgres behind a real `WorkerApiServer` on mutual-TLS QUIC.
- The controller: a real OS process (the test binary re-executed, role `controller`) running `wire` and `run_loop` over the real `Reservations` authority, the real `QuicQueueApi` and the real `NativeLauncher`. A restart is `SIGKILL` and a new process over the same on-disk ledger, controller store and scheduler state.
- The service: a real OS process (role `worker`) running the real `melt_worker::Worker` over `QuicWorkerApi`, with no database credentials. It applies the effect to a file destination, then (once, by a marker file) kills itself before it reports completion.
- The provider: `ProcBackend`, a `fastenv::backend::Backend` that starts host processes, keeps a durable per-incarnation record on disk, answers a repeated request ID from that record, and lists every incarnation under a name as its own view.

Cases:

- `a_lost_completion_after_a_durable_effect_survives_a_controller_and_service_restart_on_real_processes`: the task is enqueued, a replica starts, the service applies the effect and dies before completion, the controller is killed, a new controller process takes a later epoch, the dead replica is stopped and released, the queue sweep requeues the task, a replacement incarnation runs it, and the destination applies the effect once and deduplicates the retry. The task ends `completed` after two attempts.
- `defeat_run_without_destination_deduplication_the_repeat_is_applied_and_detected_on_the_real_path`: the same scenario with the destination guard off. The effect applies twice and the check reports the key.
- `a_process_outside_the_authority_under_a_bound_replicas_name_is_reported_by_a_successor_controller` and `..._is_stopped_by_exact_incarnation_under_the_stop_policy`: a process is started under a bound replica's name outside the authority, the controller is killed, and the successor reports it (policy report, orphan left running) or stops it by its exact incarnation (policy stop). The bound replica stays and nothing replaces it.
- `defeat_run_reading_only_the_first_view_the_orphan_is_ignored_on_the_real_path`: with `LauncherDefeat::FirstViewOnly` the orphan is neither found nor stopped. The fixture-tier equivalents are in `tests/scheduler_launcher.rs`.
- `child_process_entry` is the entry point the children run. In an ordinary run it returns at once and tests nothing.

NOT observed, so unsupported and not passed:

- Real native containers. No container, cgroup, image or fastenv server ran. `ProcBackend` never reads the image. The installed `fastenv-ns` lists `barrier map-user nest-scope` and no pinned root, and this host has no registry, so a native task image could not start.
- `MELT_INCARNATION_ID` delivered by the real native provider. `ProcBackend` declares `incarnation_env` and hands it to the process at activation. The real version 1 server declares it under `NsHold`, and fastenv's grant-host test saw `NsHold` deliver a job's env. No Melt worker ran on the real server, so a worker that registers there is unobserved. The installed `fastenv-ns` lacks `relay` and `pinned-root`.
- Credential orchestration for the service. The test issues each incarnation's certificate and enrolls its fingerprint. The Melt native provider's credential orchestration did not run.
- A real external destination. The effect lands in files, a fixture. The fence comparison at the destination was not run on this path.
- The API server and Postgres as separate restarted processes. Only the controller and the service were killed. The API server ran inside the test process.
- Protected runners, flowd, workctl and a root-installed launcher. None was used or needed.
- Process-start timing. A tick took several seconds on this host while a service process started and registered, so the lease was set to 20 s. No latency budget is claimed.

Open decisions: none new. A first-class listing of names that match no held replica remains unsupported.

## Authenticated API transport and caller binding

Workers and scheduler controllers talk to the API server over mutual-TLS QUIC (`melt-quic`, `docs/decisions.md`, 2026-10-01). Workers never receive database credentials or open Postgres connections (`WorkerConfig::from_config` refuses any database key in the environment).

`WorkerApiServer` and `WorkerApiHandler` (`crates/melt-queue/src/api.rs`) authenticate every call by the peer's leaf certificate SHA-256 fingerprint (`melt_quic::Peer::fingerprint` and `melt_quic::Identity::fingerprint`) before making any `Queue` call:

- **Worker calls** (`worker.register`, `worker.activity`, `worker.claim`, `worker.wake`, `worker.start`, `worker.heartbeat`, `worker.submitting`, `worker.complete`, `worker.fail`, `worker.audit`, `worker.payload`, `worker.payload_read`): the caller's certificate fingerprint must be enrolled as a `WorkerBinding { tenant, agent_type, worker_id, incarnation }` that matches the request scope and the current active incarnation for `worker_id`. Unenrolled peers (`401`) and requests that spoof another tenant, agent type, worker ID, or incarnation (`403`) are refused before touching `Queue`. Task-token calls (`start`, `heartbeat`, `submitting`, `complete`, `fail`) also run `Queue::verify_claim_owner` so a worker cannot advance a claim owned by another worker.
- **App ops** (any name an app registers with `WorkerApiHandler::register_app_op`): the same worker binding as above, then the agent type check and the live-claim proof. See "App ops" below.
- **Controller reads** (`scheduler.pending`, `scheduler.workers`, `scheduler.idle`): the certificate must be an enrolled `ControllerBinding` of the request's tenant. They name an agent type and no worker.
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

## Worker payload handoff

A worker holds no database credentials (WORKER-P-001, TQ-X-006), and a task row carries opaque references only (TQ-P-002). The task row has no result column, and this handoff adds none. Bytes move in two directions, each one streamed call on the worker's existing mutual-TLS QUIC connection:

- Worker to API server, `worker.payload`. A worker that makes a large file, such as a 20 MB document, hands it to the API server. The app stores it through its `PayloadSink`, and the task's `complete` call stays small.
- API server to worker, `worker.payload_read`. A worker that needs a stored file, such as a 32 MB document to evaluate, reads it from the API server. The app serves it through its `PayloadSource`. See "Reading a payload" below.

Both directions run the same caller binding, the same claim proof (`Queue::payload_claim_live`, through one helper `prove_payload_claim`), the same bound (`PayloadLimits::max_bytes`), the same stream cap and the same SHA-256 check.

The handler calls `out.put_payload(meta, reader)` (`melt_worker::PayloadOut`, from `Handler::handle_with_output`). The worker reads the reader once to hash it, then opens one streamed call on its existing mutual-TLS QUIC connection (`melt_quic::BlockingClient::call_streaming`). The body is `header_len:u32 | header JSON | bytes`. The header names the scope, the task, the claim token, the payload name, the declared length and the SHA-256.

The API server (`WorkerApiHandler::handle_payload`, `crates/melt-queue/src/api.rs`) never buffers the body. `melt_quic::BlockingServer::bind_streaming` hands it a `BodyStream`, read in chunks of at most 64 KiB (`STREAM_CHUNK`). In order:

1. The caller is bound to its enrolled worker. A certificate enrolled for another worker, tenant or agent type is refused with `403` before any claim query runs.
2. A cap on open payload streams (`PayloadLimits::max_streams`, default 8) refuses one more with `503 payload_streams_busy`.
3. A declared length over the bound (`PayloadLimits::max_bytes`, default 256 MiB) is refused with `413 payload_too_large`. No body byte is read and the sink's `begin` is never called.
4. One guarded query (`Queue::payload_claim_live`) proves the token is the live claim of this worker for this task: right token, `claimed`, `running` or `submitting`, lease not expired, and the registry incarnation when the worker has one. A wrong token, a token of an earlier attempt after the sweep requeued the task, and a completed task are refused with `409 invalid_token`.
5. A key already committed is refused with `409 payload_already_committed`, so a replay leaves the stored bytes unchanged. A second stream for a key that is still open is refused with `409 payload_in_progress`.
6. The sink's `begin` stages the upload. Each chunk is counted against the declared length and the bound. A client that sends more than it declared is stopped there: the stream is refused (`STOP_SENDING`), the upload aborts and the reply is `413`. Every `recheck_bytes` (default 1 MiB) the guarded query runs again. A claim lost mid-stream, by lease expiry or a forced drain, aborts the upload with `409 invalid_token`.
7. At the end the length and the SHA-256 must match the header, or the upload aborts with `422 payload_length_mismatch`. The guarded query runs once more, then the sink commits.

Every refusal, reset, lost connection and lost claim aborts the upload, so an abandoned claim leaves no stored bytes. The server holds one chunk per open stream, plus QUIC's own stream receive window. `WorkerApiHandler::set_payload_sink` runs the sink's `discard_uncommitted` before it installs the sink, so staging left by a crash mid-stream is removed before the server serves.

A transient failure, such as an API server restart mid-stream, makes the worker resend the whole payload from byte zero under the same live token (`PayloadRetry`: `MELT_PAYLOAD_ATTEMPTS`, default 5, and `MELT_PAYLOAD_BACKOFF_MS`, default 250, doubling to 5 s). A resend whose first send was committed but whose reply was lost gets `payload_already_committed`, which the worker returns as a receipt with `already_committed` set. A cancel ends the stream with an error, and the server stores nothing. A killed server that held a live QUIC connection is noticed by the worker only at the QUIC idle timeout (30 s), so a retry after a crash waits that long.

`melt-quic`'s buffered path is unchanged: every other operation still reads at most `DEFAULT_MAX_BODY` (16 MiB) into memory, and a larger body is refused.

`FsPayloadSink` (`crates/melt-queue/src/payload.rs`) is the reference sink used by the tests: staging files under `staging/`, committed payloads under `committed/<task>/<name>`, and a commit by hard link that refuses an existing target. An app implements `PayloadSink` for its own store. Melt does not choose where bytes live.

### Reading a payload

The handler calls `out.read_payload(meta, expected_sha256, writer)` (`melt_worker::PayloadOut`). The worker sends one small JSON request on `worker.payload_read`: the scope, the task, the claim token, the payload name and, optionally, the SHA-256 it expects. `melt-quic` serves it on the reply-streamed path (`BlockingServer::bind_routes` with `Routes::streamed_reply`, `ReplyStream` on the server, `BlockingClient::call_reading` and `ReplyReader` on the worker). Neither side holds the whole payload: both move chunks of at most 64 KiB.

The API server (`WorkerApiHandler::handle_payload_read`, `crates/melt-queue/src/api.rs`) checks, in order, before it sends any byte. Every refusal is a JSON reply:

1. The caller is bound to its enrolled worker. A certificate enrolled for another worker, tenant or agent type is refused with `403` before any claim query runs.
2. The open payload stream cap is shared with `worker.payload`: one more is refused with `503 payload_streams_busy`.
3. The claim proof runs: the token must be the live claim of this worker for this task. Another worker that names this task and its live token, a wrong token, a token of an earlier attempt and a completed task are refused with `409 invalid_token`. The source is never opened.
4. The app's `PayloadSource::open` is asked for the payload of this task under this name. The app decides which bytes a task may read. None is `404 payload_not_found`.
5. The source declares the length and SHA-256 before the first byte. A length over the bound is refused with `413 payload_too_large`, and a SHA-256 other than the one the worker expects with `422 payload_hash_mismatch`. No body byte is read from the source.

The reply is then `200` and `header_len:u32 | header JSON {name, length, sha256} | bytes`. While it streams, every byte is counted against the declared length and the bound, the bytes are hashed, and the claim is proven again every `recheck_bytes` and once after the last byte. A lost claim, a source that yields more or fewer bytes than it declared, or a SHA-256 mismatch at the end resets the stream (`RESET_REFUSED`) instead of ending it. The worker counts and hashes too, so a reset stream, a short body or a mismatch is an error. The bytes the worker wrote are the payload only when the call returns `Ok`. A read is not retried by the worker: the handler decides whether to read again into a fresh writer.

`FsPayloadSink` is also the reference `PayloadSource`: it serves `committed/<task>/<name>`. It hashes the file once to declare the SHA-256, then opens it again for the bytes, so a file changed between the two fails at the hash check.

Tests: `crates/melt-worker/tests/payload_read.rs`, on real Postgres and real mutual-TLS QUIC: a bound worker reads 32 MiB and the SHA-256 matches; refusals for no live claim, another worker, a spoofed caller, over the bound, an expected hash mismatch and a source whose bytes do not match its hash. Defeat run: with the read claim check off (`set_payload_read_claim_check(false)`) the other-worker case fails, because worker B reads worker A's bytes. Evidence is advisory: a developer host.

Not offered: resuming a partial stream from an offset (a retry restarts at byte zero), a result column or row in `task_queue`, worker-to-worker transfer, large bodies over `melt-http`, and an atomic link between the final claim check and the commit (a lease that expires between the two still commits; the task's `complete` is refused by its token).

Tests: `crates/melt-quic/tests/quic.rs` (`streamed_body_over_default_cap_reaches_handler_in_bounded_memory`), `crates/melt-queue/tests/payload_handoff.rs` and `crates/melt-worker/tests/payload_handoff.rs`, on real Postgres and real mutual-TLS QUIC. Defeat runs in the same files: with the claim re-check off (`set_payload_claim_recheck(false)`) the mid-stream expiry case fails, and with the bound check off (`set_payload_bound_check(false)`) the over-bound case fails. Evidence is advisory: a developer host.

## App ops

A database-free worker sometimes needs app state, such as an ingest cursor, an epoch or a filter, or needs the API server to commit a page in one server-side transaction. An app serves this through an app op: a buffered worker op it registers on the API server with `WorkerApiHandler::register_app_op(name, agent_types, handler)` (`crates/melt-queue/src/api.rs`). Melt owns the security. The app owns only what the handler does.

The worker sends a JSON body with its scope (`tenant`, `agent_type`, `worker_id`, `incarnation`), the `task_id` and claim `token` of the task it holds, and any app fields. The API server checks, in order, before the handler runs. Every refusal is a JSON reply:

1. The name must be registered. An unregistered name answers `404 unsupported_op`, as before.
2. The caller is bound to its enrolled worker by the same `authorize_worker_call` every built-in worker op runs. An unenrolled certificate is `401`. A certificate bound to another tenant, agent type, worker or incarnation is `403`.
3. The bound agent type must be one the op allows. Another is `403 agent_type_not_allowed`, even with a live claim.
4. The live-claim proof runs: the same `Queue::payload_claim_live` proof (through the same helper) both payload directions run. A wrong token, a completed task, or another worker naming this worker's task and token is `409 invalid_token`.

The handler then gets an `AppOpCall`: the bound `WorkerBinding` (from the certificate, never from the body), the proven task id and the whole JSON body. It returns a status and a JSON body. A scheduled task's payload is the fixed `payload_template`, so a worker that needs per-run state reads it through an app op keyed by the bound tenant and agent type.

Registration refuses a name that is a built-in op (`BUILT_IN_OPS`) or starts with a reserved prefix (`worker.`, `scheduler.`), a name that is not `[a-z][a-z0-9_.-]{0,63}`, a name already registered, and an empty or invalid agent type list. An app op is never streamed: payloads stay on `worker.payload` and `worker.payload_read`.

Chosen over a narrower ETL runner store served API-side, because app ops serve any API-only worker, not only one ETL shape.

Tests: `crates/melt-queue/tests/app_ops.rs`, on real Postgres and real mutual-TLS QUIC: a bound worker with a live claim reaches the handler with its binding, task id and body; refusals for a disallowed agent type, no live claim, another worker's claim (under its own name and under the owner's), a shadowing or invalid name at registration, and an unregistered op. Defeat run: with the caller binding off (`set_enforce_caller_binding(false)`) the wrong-worker case fails, because worker B reaches the handler as worker A. Evidence is advisory: a developer host.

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
| Controller epochs, reservations, scale-down | Library built (`scheduler_controller.rs`), advisory | A lost or refused epoch is never acted on. `controller-held` is standby. The ceiling counts every held state. Run by `melt deploy` for a scaled native service |
| Restart budget and backoff                  | Library built, persisted, advisory       | A wake cannot bypass it. Unwritable state adds no capacity                            |
| Launch, ready and queue-to-work budgets     | Reported separately, advisory            | Proposed SLOs, not measured on real containers. Queue-to-work is the oldest pending age |
| Launcher and queue adapters, one loop       | Built in `melt-cli`, run by `melt deploy` for `scale`, advisory | See "The launcher and queue adapters, as implemented". Native incarnation delivery and job root mounts are unsupported |
| Schedule, webhook, database-event sources   | Library built (`event_sources.rs`), advisory | Unsupported kind, named timezone, cron, unauthenticated source: refused before publication. Not wired to any timer, listener or `melt deploy` |
| Source idempotency and authentication       | Library built, advisory                  | One queued task per source key. Bad HMAC or wrong feed identity enqueues nothing        |
| Enqueue in the caller's transaction         | Built, tested on Postgres                | A rolled-back transaction leaves no task and no notify. Validation refusals are those of `enqueue` |
| Stable idempotency key and fence on `Task`  | Built, tested on Postgres                | Same key on every attempt, fence rises per claim. Only a destination that uses them is protected |
| Destination dedupe and stale-writer refusal | Fixture only (`tests/effects.rs`)        | The application owns it. A destination without key or fence compare repeats effects   |
| Recovery after controller or service death  | Fixture tier, advisory (`tests/scheduler_recovery.rs`) | Real containers, real Postgres queue and real-process restarts not observed: unsupported, not passed |
| Worker payload handoff (`worker.payload`)   | Built, tested over mTLS QUIC on Postgres, advisory | `413` over the bound, `409 invalid_token` for a claim not live, `409 payload_already_committed`, `422 payload_length_mismatch`, `403` for a foreign caller. Every refusal aborts the upload. No resume from an offset |
| Worker payload read (`worker.payload_read`) | Built, tested over mTLS QUIC on Postgres, advisory | `403` for a foreign caller, `409 invalid_token` for a claim not live or another worker, `404 payload_not_found`, `413` over the bound, `422 payload_hash_mismatch`, all before any byte. A lost claim or a hash or length mismatch mid-stream resets the stream |
| App ops (`register_app_op`)                 | Built, tested over mTLS QUIC on Postgres, advisory | `404 unsupported_op` unregistered, `401`/`403` for a foreign caller, `403 agent_type_not_allowed`, `409 invalid_token` for a claim not live or another worker's, all before the handler. A shadowing name is refused at registration |
| Exactly-once effects                        | Not offered                              | Tokens and heartbeats fence queue state only. Handlers may repeat and an old handler may keep running |

## Open decisions

- Native recursive containment is confirmed (`docs/decisions.md` 2026-10-23; `crates/fastenv/docs/prd.md`); sibling services are explicitly distinct and do not count as native nesting acceptance. The scheduler contract sees a worker ID and an incarnation, not a container placement topology.
- The registered worker configuration is `MELT_INCARNATION_ID` (absent means the polling worker, with no registration) and `MELT_REPORT_MS`. How the scheduler injects them is not built: `Launcher::start` receives the `Replica` (whose ID is the worker ID) and the provider decides. It belongs to `deploy.md` when it exists.
- Decided from canon on 4 November 2026 (`docs/decisions.md`, "a native deploy maps jobs and secrets, and a native worker is handed its incarnation"): a native job learns its incarnation through the version 1 spec field `incarnation_env`, which the provider fills at `prepare`. The real server's launcher now delivers a spec's environment: `NsHold` sets it, and the server declares `incarnation_env` (`docs/decisions.md`, 2026-11-04 "the native default gate reads delivery from what the provider declares"). Still open: a real-server run in which a native worker registers.
