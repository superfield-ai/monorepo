# melt-queue and melt-worker

Paths are relative to `/drive2/home/lucas/superfield/melt`.

Note on the prior review's line numbers: for these two crates they are correct. Every cited line was checked against the file and matches to within one or two lines.

## Prior findings verdicts

| id | verdict | real file:line | evidence |
|---|---|---|---|
| worker-1 | CONFIRMED | `crates/melt-worker/src/worker.rs:311-324` | `submitting(..).and_then(complete)` and then `Err(_) => { audit(.., "submit_failed"); Processed::LostClaim }`. Transient and Rejected are not told apart and nothing is retried. |
| worker-2 | CONFIRMED | `crates/melt-worker/src/spawn.rs:12-27, 74-87` | `refuse_shells` compares only the base name with the `SHELLS` list. `env`, `xargs`, `nohup`, `timeout`, `rbash`, `mksh` are not in the list. |
| worker-3 | CONFIRMED | `crates/melt-worker/src/worker.rs:221-250` | Task threads are detached `std::thread::spawn`. `run` only stops waiting at the deadline. The thread keeps heartbeating and calls `submitting` and `complete` later. True only while the process stays alive. The test at `tests/worker.rs:403-432` reads the status once at return. |
| worker-4 | CONFIRMED | `crates/melt-worker/src/worker.rs:290-299` | `let _ = api.audit(..)` in the closure. The audit call comes after `complete` returned. |
| worker-5 | CONFIRMED | `crates/melt-worker/src/worker.rs:263-265` | `if api.start(..).is_err() { return Processed::LostClaim; }` with no `fail` call. |
| worker-6 | CONFIRMED | `crates/melt-queue/src/lib.rs:430` | `error.chars().take(2000).collect()` keeps NUL. The value is a bound parameter, so Postgres rejects it. The worker calls `let _ = api.fail(..)` at `worker.rs:307, 327, 332`. |
| worker-7 | CONFIRMED | `crates/melt-queue/src/lib.rs:116` | `PAYLOAD_DENYLIST.contains(&k.to_ascii_lowercase().as_str())` is a whole-key match. The comment at line 70 says so. |
| worker-8 | CONFIRMED | `crates/melt-worker/src/config.rs:52-53`, `crates/melt-worker/src/worker.rs:237` | Both values are taken with `require` and no format check. The `run` loop treats `Err(Transient)` and `Err(Rejected)` like an empty queue. |
| worker-9 | CONFIRMED | `crates/melt-worker/src/spawn.rs:141` | `Instant::now() + limits.timeout` uses the panicking `Add`. `Limits.timeout` is a public field with no bound. |
| worker-10 | CONFIRMED | `crates/melt-worker/src/spawn.rs:258-263` | The child is `true`. It exits at once, so a blocking write in the caller would get `EPIPE` and return too. The test cannot fail if the thread is removed. |
| worker-11 | CONFIRMED | `crates/melt-worker/tests/no_database.rs:7-15` | `rest.find("\n[")` ends the section at the next table header. `[dependencies.x]` and `[target.*.dependencies]` are never read. |
| sampled: idempotency key unique across types | CONFIRMED | `crates/melt-queue/src/lib.rs:32, 289, 296` | `idempotency_key TEXT NOT NULL UNIQUE`, `on conflict (idempotency_key)`, and the lookup filters on the key alone. |
| sampled: timeout does not bound a child that leaves pipes open | CONFIRMED | `crates/melt-worker/src/spawn.rs:145-154` | Only `child.kill()` is called. `out.join()` and `err.join()` have no deadline. |
| sampled: `refuse_shells` matches only the base name | CONFIRMED | `crates/melt-worker/src/spawn.rs:78-85` | Same defect as worker-2. |
| sampled: sweep audits before a guarded update | CONFIRMED | `crates/melt-queue/src/lib.rs:460-493` | `audit.record` runs at 461-477. The guarded update runs at 479-486. `dead` comes from the select at 453. |

Totals: 15 confirmed, 0 wrong, 0 unclear.

## New findings

```
ID: new-worker-1
File: crates/melt-worker/src/worker.rs:268-288
Severity: medium
Kind: correctness
Problem: The heartbeat thread extends the claim for as long as the handler has not returned, and nothing bounds handler run time, so a hung handler holds its task and its permit forever.
Failure scenario: A handler blocks on a socket with no timeout. The heartbeat thread keeps calling `api.heartbeat` every `claim_secs / 3`. The claim never expires, so `Queue::sweep` never sees the row (`claim_expires_at < now()` is false). The task stays `running` for the life of the process. With `max_concurrent` hung tasks the worker claims nothing more and reports no error.
Suggested fix: Add a per-task maximum run time to `WorkerConfig` and stop heartbeating once it passes, so the sweep can take the task back.
Confidence: verified-by-reading
```

```
ID: new-worker-2
File: crates/melt-worker/src/worker.rs:274-282
Severity: medium
Kind: correctness
Problem: A transient heartbeat error resets `last` and waits a full interval before the next try, so two transient errors in a row let the claim expire.
Failure scenario: `claim_secs` is 30, so beats are due at 10, 20, and 30 seconds. The API returns a 503 at 10 and at 20. The next beat at 30 reaches the queue at or after `claim_expires_at`, and the queue answers `InvalidTransition`. The worker marks the claim lost and drops a finished result. The sweep requeues the task and it runs again. Twenty seconds of API trouble is enough.
Suggested fix: On a transient error retry after a short delay instead of setting `last = Instant::now()`.
Confidence: verified-by-reading
```

```
ID: new-worker-3
File: crates/melt-worker/src/worker.rs:307-309, 326-335 (trait at 62-63)
Severity: low
Kind: coherence
Problem: `Api::fail` returns `()` while `Queue::fail` returns whether the task died, and the worker ignores the result, so the report and the audit record state an outcome the queue did not reach.
Failure scenario: A task on its last attempt returns `Outcome::Retry`. The queue moves it to `dead`. The worker counts `retried` and audits `status=retry`. `Report.dead_by_worker` stays 0. In the other direction, `Outcome::Terminal` with a transient `fail` error is counted as `Dead` and audited `dead`, while the row stays `running` and the sweep later requeues it.
Suggested fix: Make `Api::fail` return the dead flag, and pick the report counter and the audit status from the result of the call.
Confidence: verified-by-reading
```

```
ID: new-worker-4
File: crates/melt-worker/src/spawn.rs:124, 317
Severity: low
Kind: coherence
Problem: After `env_clear()` a bare program name is searched on the C library's default path, not on the parent's `PATH` as the test message at line 317 says.
Failure scenario: A worker calls `spawn::run("mytool", ..)` with an empty `env`, and `mytool` is in `/usr/local/bin` or `/app/bin`. The call fails with `NotFound` though the same name runs from the worker's own shell. Reproduced with a scratch program in `/drive2/home/lucas/tmp/review/scratch/queue/pathtest`: inherit gives exit 0, `env_clear` gives `NotFound`, `env_clear` plus `PATH` gives exit 0. `melt-runbook` avoids it by passing `PATH` (`crates/melt-runbook/src/engine.rs:245-247`).
Suggested fix: Require an absolute program path or state the default-path rule in the module doc, and correct the test message.
Confidence: reproduced
```

```
ID: new-worker-5
File: crates/melt-worker/src/spawn.rs:143
Severity: low
Kind: correctness
Problem: A `try_wait` error returns through `?` without killing or reaping the child and without joining the reader threads.
Failure scenario: `try_wait` fails once. `run` returns `SpawnError::Io`. The child keeps running with no timeout, the two reader threads and the stdin writer stay alive, and the caller believes the run ended.
Suggested fix: On a `try_wait` error call `kill` and `wait` before returning the error.
Confidence: verified-by-reading
```

```
ID: new-queue-1
File: crates/melt-queue/src/lib.rs:34
Severity: low
Kind: coherence
Problem: The status CHECK allows `failed`, but no code path ever writes it and the conformance note for the state machine (TQ-D-002) lists six states without it.
Failure scenario: An operator or a later migration sets a row to `failed`. The database accepts it. No claim, sweep, dead count, or partial index covers that status, so the row is never retried, never swept, and never counted by the dead alert.
Suggested fix: Remove `failed` from the CHECK, or give it a defined meaning and cover it in `sweep` and `dead_counts`.
Confidence: verified-by-reading
```

```
ID: new-queue-2
File: crates/melt-queue/src/lib.rs:244-247, 435, 482, 567-574
Severity: low
Kind: correctness
Problem: `backoff_secs` is used by nothing except its own unit test, while the real backoff is a separate SQL expression written twice in `fail` and `sweep`.
Failure scenario: Someone changes the cap or the base in `backoff_secs` and the test `backoff_doubles_and_is_capped` still passes. The queue keeps the old schedule, because only `least(power(2, attempts), 900)` in SQL decides it. The cap of 900 seconds has no test on the SQL path: the integration test checks only 2 and 4 seconds.
Suggested fix: Compute the delay in Rust with `backoff_secs` and pass it as a parameter, or delete the function and test the SQL cap.
Confidence: verified-by-reading
```

```
ID: new-queue-3
File: crates/melt-queue/src/lib.rs:53-58
Severity: low
Kind: coherence
Problem: The trigger notifies on every return to `pending`, including a requeue whose `run_after` is in the future, and nothing notifies when the backoff ends.
Failure scenario: `fail` requeues a task with a 900 second backoff. The listener hears the notification at once and claims, and `claim` returns `None` because `run_after > now()`. When the task becomes runnable no notification is sent. A consumer that relies on the notification for wake-up waits for the next poll, and the module doc at line 14 describes the notification only for an inserted pending task.
Suggested fix: State in the doc that a requeue notification is early, or skip the notify when `NEW.run_after > now()`.
Confidence: verified-by-reading
```

```
ID: new-queue-4
File: crates/melt-queue/src/lib.rs:371-375, 407, 437 and crates/melt-queue/src/views.rs:87
Severity: low
Kind: correctness
Problem: A task id or token that is not a UUID fails the `$1::uuid` cast and comes back as `QueueError::Pg`, not `Invalid` or `InvalidTransition`.
Failure scenario: The API server passes a client-supplied id `abc` to `task_view` or `heartbeat`. Postgres raises 22P02. The adapter pattern in `tests/worker.rs:33-38` maps every error except `InvalidTransition` to `ApiError::Transient`, so a permanently bad input looks retryable, and the worker's heartbeat loop ignores it.
Suggested fix: Validate the UUID shape in Rust before the query and return `QueueError::Invalid`.
Confidence: verified-by-reading
```

```
ID: new-queue-5
File: crates/melt-queue/src/lib.rs:274-278 (DDL at 32)
Severity: low
Kind: coherence
Problem: The Rust check counts bytes with `len()` while the table CHECK counts characters with `length()`, and the error message says characters.
Failure scenario: A key of 100 characters in a three-byte script is 300 bytes. `enqueue` refuses it with "idempotency key must be 1 to 256 characters", though the table would accept it and the message is false for that input.
Suggested fix: Use `chars().count()` in the Rust check, or change the table and the message to bytes.
Confidence: verified-by-reading
```

## Checked and found sound

- Claim SQL: single `UPDATE ... WHERE id = (SELECT ... FOR UPDATE SKIP LOCKED LIMIT 1) AND status = 'pending'`, ordered by priority and then `created_at`, and the partial index matches.
- Clock source: every expiry and backoff comparison uses the database `now()`. The worker uses its own clock only to pace heartbeats.
- Backoff arithmetic: `attempts` is raised at claim, so the first retry waits 2 seconds, which matches `backoff_secs(1)`.
- `views.rs` SQL against the table: all ten view columns exist in `task_queue`, and the columns read by `task_view` and `pending_count` are all in the view.
- Status names and field meanings: the worker's `Task` and the queue's `Claimed` agree field for field.
- Process spawn: readers drain past the cap, so a full pipe cannot deadlock the child. The child is reaped on the timeout path.

## Files read

- crates/melt-queue/Cargo.toml
- crates/melt-queue/src/lib.rs
- crates/melt-queue/src/views.rs
- crates/melt-queue/tests/queue.rs
- crates/melt-worker/Cargo.toml
- crates/melt-worker/src/lib.rs
- crates/melt-worker/src/config.rs
- crates/melt-worker/src/worker.rs
- crates/melt-worker/src/spawn.rs
- crates/melt-worker/tests/worker.rs
- crates/melt-worker/tests/no_database.rs
- docs/code-review/2026-09-29-full-review.md (queue and worker section)
- docs/code-review/2026-09-29-sampled-review.md
- docs/decisions.md (queue, worker, and view entries)
- docs/engineering-plan.md (queue and worker entries)
- docs/architecture.md (crate list entries)
- docs/blueprint/conformance.yaml (TQ, WORKER, IMPL-TQ-RS, IMPL-WORKER-RS entries)
- crates/melt-core/src/config.rs (`require`, `parse_or`, `forbid`)
- crates/melt-pg/src/conn.rs (`Rows::affected`, NUL check)
- crates/melt-runbook/src/engine.rs (spawn call site)
- crates/melt-cli/src/runbook_run.rs (`Limits` call site)
