# A Melt monolith for enterprise agents and the teams that build them

**Design hypothesis · 23 December 2026.** An enterprise application with long-running agents may be easier to operate and safer for coding agents to change when the business rules, workflow transitions, permissions and tests ship together in one Rust program. A change that crosses these boundaries can be compiled, exercised against a real database, reviewed and rolled back as one unit. This should reduce coordination errors. It could also increase build time, release contention and the impact of a bad deployment. The experiment at the end measures both.

**Build one Rust executable, ship one OCI image and run one normal application process.** PostgreSQL is the external durable store. In `app all`, HTTP, WebSockets, the scheduler, workflow execution and ordinary tools share one address space. A handler calls a Rust function to perform a local action. It writes a durable task when work must survive a crash, wait for a person, cross an external boundary or retry independently. No permanent worker daemon, internal network hop or enclosing platform is required.

## A customer workflow

Consider a distributor that reconciles supplier invoices against purchase orders. It imports large files, asks a model to explain discrepancies, obtains human approval for high-value exceptions and records the outcome in an accounting system. An import can finish hours after the submitting browser disconnects.

1. A buyer uploads a file through a bounded stream. The API stages it privately, verifies its digest and checks the buyer's current rights. In one PostgreSQL transaction it records the import, appends an audit event and enqueues `parse_batch` with the object reference. It returns the run ID after commit. A repeated submission with the same tenant, idempotency key and input digest returns the same run. Reject reuse with different input.
2. The embedded scheduler claims a bounded range. A large spreadsheet gets a temporary, memory-limited parser process. The parent stages the parsed chunk, checks its schema and commits its digest, cursor and next task together. Partial attempts cannot publish rows. A sweeper removes abandoned objects.
3. Inside the main process, reconciliation calls the purchasing module's typed lookup function. Exact matches finish without an LLM. For mismatches the workflow supplies only permitted fields to the model. The model returns a structured explanation and a suggested action. The purchasing module validates identifiers and amounts against authoritative data. Model output has no authority to approve a payment.
4. A rule routes differences above the customer's threshold to a buyer with approval rights. The workflow records the proposed action, amount, policy version and input digest and releases its slot. An authenticated approval checks separation of duties and the current order revision, records the decision and enqueues continuation in one transaction. A changed order invalidates the approval.
5. The accounting adapter records intent and sends an idempotent request. Once confirmed, the application publishes the result and audit entry together. WebSocket subscribers receive progress hints. After reconnect they read events after their last durable sequence number.

The key design question is which boundaries must remain durable. A lookup can share a stack frame. A decision a human will make tomorrow needs a persisted state transition. Launching a second service for each module adds no recovery guarantee to either operation.

## One Rust application

```text
one application container
┌─ app all ───────────────────────────────────────────────────────────────┐
│ public Tokio runtime              background Tokio runtime             │
│ HTTP / WebSocket                  scheduler, leases, timers, workflows │
│          │                                  │                         │
│          └──────► typed application functions ◄┘                         │
│                   identity, purchasing, reconciliation, audit           │
│                     │                  │                 │             │
│              transaction ports     effect broker    attempt manager    │
└─────────────────────┼──────────────────┼─────────────────┼─────────────┘
                      ▼                  ▼                 ▼
                  PostgreSQL       LLM / accounting   temporary parser
                                                     (only when needed)
```

One Cargo workspace produces one application binary. Keep domain rules, workflow reducers, authentication, storage and adapters in modules or internal crates. Each domain owns its writes and public commands. Avoid a global service locator or raw SQL from handlers. The composition root wires concrete implementations once. A database transaction can span related modules through their typed methods. Shared code contains no secrets.

Illustrative registration in the customer program:

```rust
fn register(app: &mut Application) {
    app.post("/imports", invoices::submit);
    app.post("/exceptions/{id}/approval", purchasing::approve);
    app.events("/runs/{id}/events", audit::subscribe);
    app.job("parse_batch", Class::Isolated, invoices::parse_batch);
    app.flow("reconcile", 1, reconciliation::v1);
    app.tool("lookup_order", purchasing::lookup_order);
    app.effect("post_adjustment", accounting::post_adjustment);
}
```

This is proposed API pseudocode. Derive the job catalog, schema checks, tool descriptions and test fixtures from one registration. Validate duplicate names and missing version handlers at startup. Give each handler an explicit context with the tenant, principal, trace, deadline and narrowly scoped operations. Build the context from authenticated state, never from model-supplied fields. Recheck current authorization on resumed work and before consequential effects. A Rust interface helps prevent accidental coupling. It cannot confine malicious code in the same process.

Parse modes with `clap` before starting threads, obtaining secrets or initializing pools. Each mode uses the same registration and schema.

| Invocation                      | Execution                                                                                                                                             |
| ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `app all`                       | Default. One process runs every ordinary module, including the scheduler. No loopback worker API.                                                     |
| `app api`                       | Serves users, owns queue transactions and exposes a private authenticated job interface for split workers. Disable local claims.                      |
| `app worker --queues=agent,etl` | Runs selected handlers against the private interface. Split trust domains into different processes with distinct identities. No database credentials. |
| `app __exec-job`                | Internal bootstrap for one constrained attempt. Refuse startup without a live inherited channel and valid attempt grant.                              |

Use an in-process implementation of the job interface in `all` and a remote adapter in split mode. Authenticate remote workers with per-replica mTLS, derive queue scope from enrollment and verify the live claim on every operation. Recover enrollment and revocation across API replacement or force fresh enrollment. Extract a queue operationally when measurements show it needs independent capacity or security. Its handler and recovery semantics stay unchanged.

## The embedded scheduler

Use PostgreSQL as the source of truth for tasks, runs, approvals, effects and deadlines. The worker loop lives in the binary. Local wake channels and PostgreSQL notifications only shorten waits. Claim on startup, after a wake and periodically after failures. Compute deadlines against database time. Index pending tasks by queue, due time and priority and in-flight tasks by expiry. Include scheduled work, failed retries and parked workflows.

| Record   | Required invariants                                                                                                                                      |
| -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Run      | Tenant, initiating principal, input digest, immutable flow version, current state and monotonically increasing event sequence                            |
| Task     | Unique logical step or chunk key, eligibility time, attempt token, expiry, failure count and last committed checkpoint                                   |
| Effect   | Stable logical key independent of attempt, request digest, authorization evidence, provider reference and state such as intended, confirmed or uncertain |
| Approval | Principal, bound action digest, business revision, expiry and single-use decision                                                                        |

Reserve queue, tenant and memory permits before claiming. In a short transaction use [`FOR UPDATE SKIP LOCKED`](https://www.postgresql.org/docs/current/sql-select.html#SQL-FOR-UPDATE-SHARE) and an atomic update to issue a fresh claim token. Commit before network or CPU work. Renew a 60-second lease every 15 seconds while the attempt is making progress. Stop issuing effects before the last confirmed deadline on lost contact. Cap overall runtime. Reject publication unless the token is current, the lease is live and the expected state revision matches.

A step returns a result such as complete, continue, park, retry or reconcile. The transaction that advances the run also writes the output reference, audit event and next task. Parked runs free all executor slots. Do not sleep a Rust future for days or serialize its stack. On restart, sweep expired leases and reconstruct the next step from durable state. Use bounded jittered retry and quarantine repeat failures. Waiting for approval consumes no failure budget.

**Crash after sending.** A database commit cannot prove what a remote provider received. Persist intent before sending. Reuse the original provider key on retry and reconcile by durable provider reference. If a single model call or vendor mutation lacks reliable deduplication, record uncertainty and stop automatic repeat. An authorized operator can attach evidence, confirm completion or explicitly approve a new attempt. Audit the resolution. A stale or eventually consistent negative lookup alone cannot authorize replay.

## The application's second users are the people and agents changing it

A software house receives a customer request. Two independent approvers must now sign off on high-value adjustments. Today one buyer is enough. The customer also wants a live view of who still needs to act.

A coding agent starts from one failed acceptance example and follows the registered route into the same purchasing policy and workflow reducer that the scheduler calls. It adds a versioned approval rule, a uniqueness constraint on approver and action revision, the pending-approval event and its status projection. It changes no service discovery, message transport or deployment coordination. The Rust compiler checks every affected caller and exhaustive match. A changed event schema still needs explicit compatibility tests.

Run the built binary with a seeded tenant database, a controllable clock and recorded or synthetic provider replies. Replay a redacted run against old and new rules. Exercise duplicate clicks, two simultaneous approvals, the submitter attempting self-approval, a revoked approver, an order changed between signatures and a crash after posting. Follow one trace from public command through committed events to effect intent. Compare the resulting authorization decisions, ledger entries and external requests. Dry runs have no production egress or real effect credentials.

The agent submits a reviewable patch, migration, replay diff and test evidence. A human approves the permission change and rollout policy. In this example all unposted high-value adjustments must satisfy the new policy immediately. Enforce that in the current authorization check even for runs pinned to workflow v1. Migrate open approvals explicitly and invalidate stale action digests before enabling posting. Keep historical events intact. A rollback that lacks the stronger rule must leave posting disabled.

Use one image digest for all modules, additive migrations and a compatibility window for queued payloads and old flow versions. Deploy the schema expansion before sending new payloads. Retain prior handlers until old runs finish or migrate. Canary by tenant, observe approval outcomes and revert only to a compatible digest. One release can make coordinated changes easier, but it also makes every module share a release queue. The development experiment must measure that cost.

## Protecting the public API

Build two independent [Tokio runtimes](https://docs.rs/tokio/latest/tokio/runtime/struct.Builder.html) from synchronous `main`. Give the web runtime its own threads and the background runtime its own workers, timers and bounded pending work. Run blocking database adapters on limited executors. Reserve admission before submitting blocking calls. Set explicit producer and consumer limits on channels, vendor calls, WebSocket buffers and outstanding tenant tasks. Do not let an agent open an unbounded tree of tools. Enforce wall time, model tokens, external spend and recursion limits per run.

With 100 database connections, reserve 20 for operations and auxiliary consumers. Two overlapping instances could use 40 each, for example 22 public, eight scheduler, four renewal and drain, four audit and analytics and two listener or maintenance sessions. Budget actual broker connections, rollout overlap and optional watchers. Set acquisition, lock and statement timeouts. Stream inputs and model replies with cumulative byte caps independent of Content-Length. Bound compressed and decoded sizes, parser depth, records and frame sizes. Propagate backpressure to the sender. Pause heavy admissions at high memory pressure and resume only after a lower threshold holds.

**Shared failure remains.** Both runtimes use one allocator and share process privileges and the container's CPU quota. Await task handles and turn an ordinary unwinding panic into a failed attempt. An allocator abort, fatal native crash, runaway allocation in trusted code or container OOM can stop the entire application. The scheduler cannot restart a dead host. A deployment restart policy and durable recovery are required. For strict independent API availability, use the same binary's split mode with separately limited workloads.

### Temporary isolation for exceptional work

A handler marked isolated receives a short-lived attempt, never an open database session. For trusted memory-heavy parsing the parent can re-exec the same pinned application using `tokio::process::Command` and `/proc/self/exe` on Linux. Start the child in its minimal bootstrap before any runtime or credential setup. Require a private pipe or socket handshake bound to the current attempt. Use versioned, length-bounded frames, opaque object handles and a narrow operation allowlist. Limit input, output, elapsed time and spend. The parent drains bounded diagnostics, kills on timeout or claim loss, waits for exit and validates the final frame before publication.

- Clear the environment, close all unrelated descriptors and deny ambient network and files. A same-UID descendant may reconnect to visible broker sockets or read process state. Re-exec alone is a crash boundary. Run hostile native tools only in a separate security domain with enforced credential, mount, PID and network isolation outside any authorized descendant scope. If unavailable, refuse the tool. For pure transforms consider [Wasmtime](https://docs.rs/wasmtime/latest/wasmtime/struct.StoreLimitsBuilder.html) with limited memory and instances, explicit imports, fuel and epoch interruption. Bound host calls and compilation separately.
- In a 4 GiB example, budget 2 GiB for the host, two 768 MiB attempts and 512 MiB slack. Require verified [cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html) placement before releasing input. A trusted runtime can provide per-attempt leaves with `memory.max`, lower `memory.high`, `memory.swap.max=0`, CPU and PID limits and leaf-only group OOM. Keep the host outside those leaves. Without delegation ordinary containers provide only an aggregate limit. Route hard-limit work to a separately capped worker or reject it. Raising child `oom_score_adj` helps steer victims without guaranteeing survival. `RLIMIT_AS` bounds virtual mappings, including stacks, allocator arenas and Wasm reservations, and cannot enforce this RSS budget.
- Use a dedicated long-lived spawning thread for Linux [parent-death signaling](https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html). Keep [pre_exec](https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html#tymethod.pre_exec) async-signal-safe. Recheck parent identity in a common PID namespace and re-arm after credential changes. Forward TERM, escalate and reap direct children. A double fork can escape a process group. For containment terminate the whole attempt cgroup, wait for `populated 0` and retry busy cleanup. Attribute an OOM using local and ancestor memory-event deltas. Signal 9 alone proves no cause.

## Optional sleep for the whole program

Without an external listener keep `app all` running. A deployment serving infrequent customers can instead register with an enclosing service. It keeps the public listener, launch record and durable wake sources available while the customer process count is zero. PostgreSQL also remains available. The service launches one `app all` generation. It neither runs workflows nor claims tasks.

**First web request.** Verify origin and route against an approved digest. Private routes require a short-lived, single-use wake ticket signed by an approved issuer. Public entry routes require explicit wake budgets. The proxy holds a bounded live request, pauses body reads and passes only an opaque handle through a mutually authenticated control channel. It verifies the responding instance and generation, strips caller-supplied forwarding identity and forwards once after readiness. The application still authenticates the user. Never persist cookies or replay ambiguous mutations. Cap cold waiters at eight per deployment, headers at 16 KiB and waiting at 30 seconds. Shed excess with 429 and return 503 on timeout. Upgrade WebSockets only after acceptance and pin the instance for their bounded lifetime.

**First background job.** A deployment with direct database producers can opt into a restricted database watcher. [Commit LISTEN before scanning](https://www.postgresql.org/docs/current/sql-listen.html) and repeat after reconnect. Send an opaque candidate ID on commit. [Notifications](https://www.postgresql.org/docs/current/sql-notify.html) are visible to database users, lossy and forgeable. Coalesce hints and revalidate against a narrow projection before launching. Start with a versioned envelope of at most 8 KiB containing deployment, generation, activation ID, demand sequence, trigger class and opaque reference. Send it over the authenticated launch channel. The application scans all due work immediately and claims under its normal rules. No attempt is consumed while booting.

**Fleet cost.** A pinned listener per tenant database is expensive. Default hosted installations accept external submissions into a durable, deduplicated inbox and use a central deadline index. Record an inbox delivery and demand sequence together. The awakened application commits its delivery ID and task before acknowledging. A retry sees the original delivery ID. Require every external change while asleep to use this path or enable the database watcher. Do not silently miss direct writes.

Calculate the earliest pending, retry, parked, schedule and lease-expiry deadline in an indexed projection using PostgreSQL time. Persist schedule eligibility with account changes. Keep applications warm if eligibility cannot be projected reliably. Invalidate earlier deadlines on every relevant mutation, including heartbeat and schedule changes. Recheck due time on firing. Reconcile overdue central records at least every 30 seconds. Direct database watchers also rescan their databases. A one-second schedule or continuous stream belongs on a warm deployment.

**Launch and stop.** Coalesce concurrent requests behind one durable launch intent per generation. Use a deterministic instance key and inspect a timed-out launch before retrying. Keep the authenticated channel open for later triggers. Rate-limit empty or failed starts with exponential backoff. An idle probe after five minutes closes admission reversibly across leased proxy members and pauses claims. Confirm no active requests, streams, writes, jobs or imminent deadlines. Cancel the probe on new demand. Commit a stop decision against the unchanged demand sequence before irreversible drain. Later demand starts the next generation.

Withdraw old routing authority and confirm process exit and database session closure before replacement. If a partitioned generation might still write, revoke its grants and terminate existing sessions or block replacement and alert. Keep the deployment in stopping state until the final deadline read and timer re-arm are durable. Compare demand again before sleeping. Recovery resumes any unfinished stop. A coordinator lease alone cannot fence an existing SQL connection.

## Deploy drain and recovery

On TERM close public admission, stop claims and signal running handlers to checkpoint immediately. Keep database access and renewal capacity alive. For a trial 60-second grace, reserve five seconds for readiness propagation and ten more for HTTP and WebSocket drain. Workflows checkpoint concurrently through second 45. Stop remaining attempts by second 55 and reserve five seconds for cleanup. Park only after the previous executor stops and the checkpoint is durable. A forced kill can leave a live claim until expiry. Track failures and avoid using the retry budget for ordinary deploys. One stopped API interrupts traffic unless a compatible replacement is ready.

## How to falsify the hypothesis

Use the same workload, schema, models, external doubles and resource budget for this monolith and a separately deployed API, agent service and ingestion worker. Keep the comparison implementation credible, with typed contracts, tracing and equivalent recovery semantics. Run a second test using the same binary in split mode to isolate the effect of process placement. Compare total host and database costs, including temporary jobs and shared infrastructure.

- **Enterprise operations.** Run matched steady and burst loads with large files, slow model calls, 24-hour approval waits and a deployment mid-run. Require at least 20% lower median operator time for deployment, diagnosis and rollback, with no increase in lost or duplicate committed work. Target API p99 within the agreed SLO and within 10% of the split reference under identical background load. Kill an isolated parser and exhaust its memory. Require zero API restarts. Kill the host separately and verify replay.
- **The software house.** Randomize at least 24 paired changes across feature additions, authorization fixes, migrations and workflow upgrades. Use fresh workspaces, fixed models, equal token and tool budgets, equivalent task descriptions, blinded reviewers and hidden tests. Include simultaneous patches from several coding agents. Count failed tasks at the time limit. Require at least 25% less median time to an accepted patch with no decline in acceptance rate, no extra median review rounds and no authorization or replay regressions. Report build time, merge conflicts, changed modules, test infrastructure effort and effect on concurrent throughput. Publish paired differences and uncertainty. Inconclusive results do not justify adoption.
- **Optional sleep.** Compare 100 and 1,000 idle deployments over 24 hours against the same applications kept warm. Include proxy memory, timers, PostgreSQL backends and broker cost. Target at least 50% less net memory without higher total cost. At 1,000 cached starts per trigger class require p95 first byte under 15 seconds and first job instruction under 30 seconds. Test simultaneous demand, wake storms, disconnected clients, timer loss, host clock skew, disabled schedules, a failed fence and rollback to warm operation. Reject sleep independently if it misses its targets.
- **Evidence.** Exercise real PostgreSQL, process limits and the built application. Test stale claim publication, duplicate approval, ambiguous provider replies, a forged ticket, leaked descriptors and a stop racing a commit. Temporarily disable the relevant guard in a controlled fixture and require the assertion to fail, then restore it. Report skipped or unavailable infrastructure as missing evidence. These are proposed gates, not results.

Reject the default monolith for the tested workload if its shared failure domain breaks the API objective or if independent releases deliver faster safe changes. A lower container count alone does not validate either hypothesis.

## Migration implications for Melt

This is a proposed architecture, not a description of current Melt behavior. [Melt's worker dependency checks](../../scripts/check-melt-worker-deps.sh) protect a database-free library graph. Preserve that property for handlers. A single linked executable contains API database code and requires a deliberate policy decision before adoption. The [current worker protocol](../../melt/docs/design/scheduler.md) supplies useful claim and park semantics. A local adapter, cooperative checkpoint signal, database-time deadlines and persistent generation recovery need implementation. [Melt flow](../../melt/docs/design/flow.md) lacks a native execution port. Tool isolation and authorization need their own implementation. [Platform's present hosting evidence](../../platform/docs/architecture.md) does not establish cold routing, upgrade forwarding or the proposed fencing guarantees.

**Summary.** Test whether one runnable Rust application makes long-lived business workflows and the changes coding agents make to them easier to verify without sacrificing recovery or API latency.
