# 6. The scheduler

## Queue semantics and ownership

`melt-queue` remains the source of pending tasks. Cron, webhook, or database-event adapters enqueue with application idempotency keys. The scheduler manages worker capacity; workers claim through the queue API and never receive database credentials. Queue claim tokens protect queue state transitions. Task execution is at least once: handlers must deduplicate external effects or use transactions at the effect destination. A fencing generation helps only if the destination verifies it.

Today's worker polls its claim API. `melt_queue::listen` is used by the API server; it does not make the worker event-driven automatically. The new design adds an authenticated, scoped wake stream through that API, with a poll fallback. A wake is a hint to claim, not authority to execute. Reconnect performs a fresh state query before relying on new notifications.

## Configuration

```yaml
workers:
  - name: render
    image: acme/render@sha256:<64 hex>
    agent_type: render
    scale:
      min: 0
      max: 4
      idle_after: 120s
      reconcile_interval: 1s
      launch_budget: 500ms
      ready_budget: 2s
      queue_to_work_budget: 3s
      drain_grace: 30s
    limits: { memory_bytes: 536870912, cpus: 2.0, pids: 256 }
```

These budgets are proposed SLOs to validate, not measured results. The built readiness wait and its default are in `melt/docs/design/scheduler.md`, "The readiness wait". Queue recovery polling is independent of idle timeout. `min: 0` releases worker processes after drain and cleanup; the shared scheduler, API, and database still consume resources. `min: 1` requests a warm worker when cold latency is unacceptable.

## One fenced controller

fastenv owns an expiring controller lease per `(principal, deployment)`. `acquire_controller` allocates a monotonically increasing epoch, and renewal defaults to every 5 seconds for a 15-second lease. Every scheduler mutation carries that epoch. `reserve_replica` atomically validates the epoch, current deployment generation, worker-type `max`, and aggregate budget, and allocates a replica ID. Prepared, starting, running, draining, and stopping replicas all consume capacity until cleanup is acknowledged. Delegating a grant does not reset these counts.

There is one active scheduler per deployment. A successor obtains a new epoch after expiry and adopts the scoped snapshot; the daemon rejects the previous epoch even if the old process resumes. A daemon restart conservatively expires controller leases while preserving reservations and incarnation records. Already running workers continue using queue leases, but no stale controller may scale or redeploy. A new controller must account for every live or uncertain reservation before allocating another.

The Docker/local adapter must provide the same controller contract for any scheduler profile it advertises. A local lock alone is insufficient when multiple roots can address the same deployment.

## Capacity, idle, and drain

Each worker registers an incarnation-bound worker ID with the API. Its authenticated activity reports include the lifecycle state (`starting`, `accepting`, `draining`), current claim IDs, available concurrency slots, and monotonic activity sequence. The API reconciles reports with its authoritative claims. The runtime does not infer idle from queue depth or CPU use. Missing/stale activity means unknown, which prevents idle termination; queue lease expiry and explicit recovery handle abandoned work.

1. **Observe:** query pending eligible tasks and worker capacity on startup, wake, and each reconciliation interval. Already reserved starts count as capacity. Query failures do not imply an empty queue.
2. **Reserve and start:** reserve only enough replicas to supply the estimated missing slots, within `max` and the domain budget. Create/prepare/activate through chapter 4. Application readiness and registration must succeed before counting usable capacity. Preparation or startup timeout triggers cleanup before the reservation is released.
3. **Drain:** select a replica whose authenticated activity has remained idle for `idle_after`, then atomically mark that worker as draining in the queue API. The claim endpoint refuses new claims for that worker from that point. The drain acknowledgment reports claims already acquired, including a claim that raced the drain request.
4. **Stop:** wait for zero active claims and worker acknowledgment, then stop the exact incarnation. If work arrives during drain, another accepting replica can claim it, or capacity is started after reservations allow. If the configured grace expires, terminate and record abandoned claims as eligible for queue recovery; do not label their effects undone.
5. **Retry:** failed starts and worker crashes consume a persisted type-level restart budget. Backoff doubles from 1 second to a 5-minute cap with jitter. Three successive failures mark the type degraded. New queue wakes cannot bypass the backoff. Successful readiness and a configured stable interval reset the failure count. Intentional scale-down exits do not count as crashes.

The per-worker drain gate and its registration/heartbeat APIs are new work. They are prerequisites for safe scale-to-zero and are not implied by today's `SIGTERM` handler. Termination uses the smaller of admitted runtime grace and configured worker drain policy; both are recorded so forced termination is visible.

## Effects and claim loss

A worker stops accepting new tasks immediately on lost authorization and requests cancellation of its active handlers on claim loss. Existing handler interfaces need an explicit cancellation context; arbitrary external effects still cannot be rolled back by cancellation. A handler may have committed its effect before losing the completion acknowledgment. Retrying such a task is expected and must reuse its application idempotency key.

The queue API records completion only under the current claim token. An effect store that supports transactional fencing receives a generation as well as the idempotency key and rejects stale attempts itself. Tests must independently prove queue transition safety and effect deduplication. No scheduler feature may claim exactly-once effects based only on tokens or heartbeats.

## Recovery and measurements

On restart the scheduler acquires a new epoch, gets a snapshot plus event cursor, correlates immutable replica IDs with API worker registrations, and resumes from actual state. Unknown starts are reconciled rather than repeated. A lost event stream triggers snapshot reconciliation. A deployment deletion drains workers and waits for cleanup before relinquishing its resources.

Measure launch, readiness, and enqueue-to-first-useful-work separately. `launch_budget` covers the native launch segment when available; `ready_budget` includes preparation, binding, initialization and readiness; queue-to-work includes detection and worker claim delay. A hot worker costs memory, API traffic, runtime sampling, and any relay/monitor processes. Chapter 11 measures those costs and reports the existing polling worker as the baseline.

## Canonical destination

`melt/docs/design/scheduler.md` will own this controller and worker-API contract, with configuration in `deploy.md`. Queue idempotency and claim semantics remain in the queue's own contract. Runtime controller epochs fence capacity changes, while queue tokens fence task-state updates; neither replaces the other.
