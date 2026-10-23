# 6. The scheduler

## One input

The scheduler reads `melt-queue` and nothing else. A cron trigger, a webhook, or a websocket from an app's database is an adapter that enqueues a task. There is never a second source of truth about pending work.

This is what the owner's "listen on an application scheduler" becomes in practice. `melt-queue` already has a Postgres `LISTEN` channel per agent type, claim tokens, heartbeats, and a sweep. The scheduler adds nothing to the queue's semantics.

## The deploy spec

Per worker type:

```yaml
workers:
  - name: render
    image: sha256:...
    agent_type: render
    scale:
      min: 0 # zero is the efficiency default
      max: 4
      idle_after: 120s # stop a replica idle this long
      start_budget: 500ms
    limits: { memory_bytes: 536870912, cpus: 2.0, pids: 256 }
```

`min: 1` keeps one replica hot for a worker type that cannot pay a cold start. `min: 0` holds no process while idle.

## The loop, per worker type

1. **Listen.** `LISTEN` on the queue's channel for the agent type through `melt_queue::listen`. Also poll queue depth every `idle_after / 4`, because a `NOTIFY` is lost across a reconnect.
2. **Scale up.** On a pending task with no idle replica, and replicas below `max`, call `create` and `start` through the provider. Record a `melt.scheduler.start` span. The task waits in the queue. `melt-worker` inside the new container claims it with a token, as it does today.
3. **Scale down.** On a replica idle past `idle_after` with no pending task, `stop` it. `melt-worker` drains on `SIGTERM`. Record `melt.scheduler.idle_stop`.
4. **Crash.** On an exit with a non-zero code, restart with a backoff that doubles from one second to a five minute cap. Three failures in a row mark the worker type degraded in the release record and in telemetry. Scale-up requests for a degraded type still run, at the backoff.
5. **Budget.** On a `start_budget` miss, record it on the start span. The budget is measured against `fastenv.start.duration`, never guessed.

## What the scheduler never does

- It never hands a task to a container. Claim tokens, heartbeats, and the sweep stay the only guard against double execution. A scheduler crash cannot duplicate work.
- It never reads a secret. Workers get credentials through the fused contract (chapter 7).
- It never starts a container itself. It calls the provider.

## Where it runs

The scheduler is one task in the `melt-runtime` process that `melt deploy` leaves running. If that process dies, running workers keep running. On restart it calls `Provider::adopt`, matches containers to worker types by name, and resumes. This is the same adopt path `melt deploy status` uses today.

## Why hot containers are cheap

A replica that stays running costs its memory and its sampler, and nothing else. The queue wakes it with `NOTIFY`, so it does not poll. `idle_after` returns that memory when work stops. The first task after a stop pays `fastenv.start.duration`, which fastenv's warm-tree fork and a Rust binary keep small. The bench in chapter 11 confirms the number.

## Where this chapter's facts will live

`melt/docs/design/scheduler.md`, written by the scheduler feature. `melt/docs/design/deploy.md` gains the `workers` block.
