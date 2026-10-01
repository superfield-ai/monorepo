# Code review, 2026-09-29

Scope: a sampled read of about 2,500 of the 44,000 lines added since the first push. It covered the Shamir code, the auth token code, the task queue, the worker and its spawner, and part of the rate limiter. The CLI, ETL, telemetry, Postgres protocol, runbook, and data layers were not reviewed, so this is not a clean bill for them.

WIP remediation tracking for the findings in this document is maintained in the checklist at the end of `docs/code-review/2026-09-29-full-review.md`; unchecked items remain open.

Status when reviewed: open. The remediation checklist in the full review tracks subsequent fixes.

## Medium

### Queue idempotency key is unique across all agent types
`crates/melt-queue/src/lib.rs:32`. `idempotency_key` is `UNIQUE` on its own. If agent type B enqueues key K after agent type A used it, the insert conflicts and the call returns A's task with `created: false`. B's task is never created, and B gets another type's task id back.
Fix: make the key unique per agent type, or per agent type and job type, and put the same columns in the conflict target and the lookup.

### The worker's timeout does not bound a child that leaves the pipes open
`crates/melt-worker/src/spawn.rs:153`. On timeout only the direct child is killed. The reader threads for stdout and stderr are then joined. A grandchild, or a daemonized process, that still holds the pipe keeps the join waiting forever. The same wait follows a normal exit. The timeout the spawner promises is not enforced.
Fix: run the child in its own process group and kill the group, or bound the join with a deadline and abandon the readers.

### The rate limiter can be reset by a flood of new keys
`crates/melt-auth/src/ratelimit.rs:81` and `:197`. When the table is full, each new key evicts the oldest entry by scanning every key under the mutex. That is O(n) per request, up to 100,000 entries. A flood of new keys, for example many account names sent from spoofed addresses, evicts a victim's bucket or failure count, which resets their throttle and bypasses brute-force protection.
Fix: evict in constant time (an ordered structure or a clock hand), and never evict a key that is currently penalised before keys that are not.

## Low

### `refuse_shells` matches only the program's base name
`crates/melt-worker/src/spawn.rs:82`. `env sh -c ...`, `xargs`, `find -exec`, and `python -c` all run a shell or an interpreter without being refused. The guarantee that a worker never runs a shell holds only for a trusted program name.
Fix: accept only programs from an allowlist, or state in the module that the program name must come from trusted configuration.

### The queue sweep audits before a guarded update
`crates/melt-queue/src/lib.rs`, `sweep`. The audit entry is written first, then the update runs with a guard. If the task completes or heartbeats in between, the update changes no row and the log keeps an entry for a requeue or a dead event that did not happen. The `dead` label also comes from the earlier read.
Fix: run the update first inside a transaction, read what it changed with `RETURNING`, and audit that. Or write the audit entry in the same transaction.

### The rate limiter's clock can move backwards
`crates/melt-auth/src/ratelimit.rs:97`. `b.last = now` takes an earlier `Instant` when the caller passes one. The next call with a normal time then sees a large elapsed time and refills tokens. The existing test covers a single backwards call and not the refill after it.
Fix: keep the later of the two times, and add a test that a backwards call followed by a normal one adds no tokens.

### Key normalisation can exceed its length cap
`crates/melt-auth/src/ratelimit.rs:24`. `normalize_key` truncates to 256 characters and then lowercases. Some characters, such as `İ`, become longer when lowercased, so a key can pass 256 characters.
Fix: lowercase first, then truncate, and count bytes.

## Order of work

1. The queue idempotency key, because it silently drops work.
2. The spawn timeout, because it is a promised guarantee that does not hold.
3. The rate limiter eviction and clock, because they weaken brute-force protection.
4. The remaining low findings.
5. Review the unreviewed layers. The ones that hold secrets or accept outside input come first: the Postgres protocol client, the IMAP client, the runbook engine, and the recovery flows.
