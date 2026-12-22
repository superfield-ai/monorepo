# Flow: the product worker host

Status: built by `melt-flow-product-worker-host`, 10 November 2026. This is design step 12 of `ctl/docs/technical/control-flow-design.md`, the fourth use case, "a product flow on a task queue". The decision is the entry of 10 November 2026 in `docs/decisions.md`.

Code: `crates/melt-flow/src/host.rs`, `prompt_port.rs`, `log_store.rs`, `reply_protection.rs`, and `log_ops.rs` (feature `api-server`). Tests: `crates/melt-flow/tests/host_flow.rs`, `tests/error_answers.rs`, `tests/reply_protection.rs`, `tests/boundary.rs`, and the compile-fail doctests in `src/lib.rs`.

Evidence is advisory: a developer host with the rootless Postgres of `melt-runtime::testpg`, a real API server over mutual-TLS QUIC, the real `melt-inference` client, and the model-service double. No protected profile has run it, and no real model account has been called.

## What it is

A product registers a `melt_flow::host::FlowHandler` for a job type. One queue task runs one execution of one flow. The engine is shared with ctl: `forge-flow-model` holds the events and `reduce`, and `forge-flow` holds the driver. `melt-flow` holds no transition logic. It supplies the driver's three ports and decides when to call it.

| Port | Melt's implementation | Where it runs |
|---|---|---|
| `PromptPort` | `prompt_port::InferencePromptPort`, over `melt_inference::InferenceClient` | the worker |
| `LogStore` | `log_store::AppOpLogStore`, over the app ops `flow.log.append` and `flow.log.replay` | the worker, reaching the API server |
| `RunPort` | none | a flow with a `run` or `wait` step is refused |

A worker has no database credentials. The ops run in the API server (`log_ops::register`), which owns the `flow_events` table. The default dependency tree of `melt-flow` links no database crate, no tonic and no prost, both flow crates, and no crate under `ctl/`. `tests/boundary.rs` holds that.

## One task, one execution

The task is the execution. Its id is the execution id. The queue API reads the id from the live claim it proves for every app op, never from the request body. A worker that lost its claim gets `409 invalid_token` and stores nothing.

1. The handler reads the log, then asks the product's `FlowSource` for a flow. A task with no log asks for the approved flow (`FlowWanted::Approved`). A task whose log holds events asks for the flow of the digest the log was begun with (`FlowWanted::Started(digest)`), so an execution keeps running under the flow it began with after a newer flow is approved (see "Flow versions in flight" below). A flow with a `run` or `wait` step is refused as `Outcome::Terminal` that names the step and its kind. This runs before any event is logged and before any model call.
2. The driver replays the log. A finished step is not issued again. A step issued with no reply is issued again under its original attempt key.
3. The driver performs the command in flight, appends the event through `flow.log.append`, and reduces. Every event is durable before the next command is issued.
4. The run ends in one of these ways.

| Driver ended | Task outcome |
|---|---|
| `Done` | `Outcome::Done` |
| `Refused` (the model declined, or a step was refused) | `Outcome::Terminal`, not retried |
| `Halted` (budget spent, or judged stalled) | `Outcome::Terminal` |
| `Waiting` (a batch is pending) | `Outcome::Parked`, woken after the product's `wake_after` |
| a port aborted, the log could not be reached, the step limit | `Outcome::Retry` |
| the log was begun by another flow | `Outcome::Terminal` |
| the product cannot supply the flow the execution began with | `Outcome::Terminal`, `started_flow_unavailable` |

A park does not use up the task's failure budget (`scheduler.md`, "Parked tasks"). The queue row stores no handle. The event log is the authority on what the task waits for.

## Model calls

The product gives the handler a `RequestBuilder`. For each prompt step it returns `StepRequest::Call` or `StepRequest::Items` with the `InferenceRequest`. A flow file carries no model detail. The port calls the builder only when it may send a request. A wake that resumes a logged batch handle builds nothing. A builder that cannot build returns a `BuildError`: `SourceChanged` (the source the step reads changed identity) answers `Refused`, and `Other` answers `Failed` (`decisions.md`, 2026-11-12).

* A call answers `Finished`, `Refused`, or `Failed` in the task. A completion with `StopReason::Refused` is `Refused`: a conclusion, never retried. Spend is the usage tokens and the settled cost, and the driver's budget check reads it.
* An `Items` step is a batch of many items keyed by custom id (see "Many items" below). The port submits it and answers `Pending` with the `BatchRecord` as JSON. The driver logs it as `StepPending`, and the handler parks the task.
* On the wake the driver reissues the step under its original attempt key with the logged handle. The port adopts the batch (`adopt_batch`), polls it, and answers `Pending` again with the same handle if it has not ended. When it has ended the port fetches the results and answers `Finished`, `Refused`, or `Failed`. It never submits a second batch for a step whose handle is on the log. A process keeps the handle it already holds, so a wake in the same process takes no new reservation.
* A request error that a retry cannot fix fails the step. A cap refusal, rate limit, 5xx, timeout, or transport failure aborts the step: nothing is recorded and the task retries. A sending record that was already logged stays on the log (see "A batch the log never recorded").
* A key that is refused or cannot be loaded also aborts the step. The error says that nothing was sent only for a batch step whose log proves it (see "A request that was never sent").

## Many items

`StepRequest::Items(vec![(custom_id, request), ...])` is one batch of many items. The port checks every id (`[A-Za-z0-9_-]{1,47}`, unique, at least one item) and answers `Failed` before any provider request when one is bad. One submission takes one reservation and parks one step. A reissue with the logged handle adopts the batch and never submits a second one, and a running batch answers `Pending` with the same handle. When the batch ends the reply is one JSON object keyed by custom id, in custom id order whatever order the provider returned. Each entry has a `status` (`succeeded`, `refused`, `errored`, `canceled`, `expired`, `missing`, `malformed`), `cost_micros` (the item's settled cost, whatever its outcome) and, where it applies, `text`, `error_type`, `stop_reason` and `usage` (`input`, `output`, `cache_read`, `cache_write` tokens, for an item that has a completion: succeeded and refused). `stop_reason` is `end_turn`, `max_tokens`, `stop_sequence`, `tool_use`, `refused`, or the provider's own word for `StopReason::Other`. The key is absent when the provider gave none. A single call step carries no stop reason: a product that needs one sends an `Items` step of one entry. No entry holds the provider's error message. A refused or errored item does not make the step `Refused` or `Failed`: the step is `Finished` and the flow reads each entry. Spend is the sum over every item, and its `usd` equals the sum of the entries' `cost_micros`. An adopted batch carries no request modes, so there is no decoded structured value. The choices are in `decisions.md` (2026-11-10, many-item batch). `tests/multi_batch.rs` covers it without the `api-server` feature, so CI's plain `cargo test -p melt-flow` runs it.

## A refused submission

Feature `melt-flow-reply-names-stop-reason-and-batch-refusal`, 22 December 2026. When submitting a batch ends the step `Failed`, the reason is a `prompt_port::BatchRefused`. Its text starts `batch_refused: ` and holds the step id, `InferenceError::kind()` and the HTTP status when there is one. A product reads it with `BatchRefused::parse`, from the step's reply on the log, and may then switch to single calls. The text holds no provider message. A provider refusal and a failed request check are both this error. A response that does not decode is not: the batch may exist. A submission that aborts is retried as before. Tests: `tests/multi_batch.rs` (advisory, developer host).

## A batch the log never recorded

The provider names a batch only in its reply, and a batch has no key. The port puts a tag of the attempt key in every item's custom id (`{tag}_{id}`, so a host id is at most 47 characters) and, before it sends, logs a sending record on the execution's own event log: a `StepPending` whose looking handle carries the send time (`PortCall::log_sending`, made durable by the driver before anything is sent). A reissue with that handle lists the batches created since the send time, answers `Pending` while one is running, adopts the ended batch whose custom ids carry the tag, and submits only when none does. A reissue with no handle submits, because no submit began. The product keeps no intent record of its own: the `IntentStore` port is removed (`decisions.md`, 2026-11-13, the host logs the send intent). `tests/multi_batch.rs` covers it with its defeat runs, including a driver crash between the sending record and the batch's `StepPending`, and one between the sending record and the send.

## A request that was never sent

Feature `melt-flow-no-spend-when-key-refused`, 30 November 2026. A sending record says that a request may have gone out. The port therefore checks the items, reserves their cost and loads the key (`InferenceClient::prepare_batch`) before it logs the record, then sends with that same key. A step that fails any of the three logs no record. A record that cannot be logged sends nothing and releases the reservation.

A product may settle money on the claim that a step sent nothing, so the port makes it only where the execution's log proves it. A refused or failed key load answers `Aborted` with `prompt_port::RequestNotSent` only when all of these hold: the step is a batch, the attempt key names its first attempt (the number rises with every retry and revisit), the issue carries no logged handle, and the caller keeps a log. A batch sends nothing before its sending record is on the log, so a first attempt with no record has never sent. Nothing is recorded for the step, and the task retries under the queue's failure budget. The error's text starts `request_not_sent: ` and names the step. The task ends `Outcome::Retry` with exactly that text, so the queue keeps it as the task's last error. A product matches it with `RequestNotSent::matches`.

| Step and case | Sending record for this attempt | Error |
|---|---|---|
| batch, first attempt, no logged handle, key refused | none | `request_not_sent` |
| batch, first attempt, cap refusal or a request that fails the check | none | the client's own |
| batch, the record cannot be logged | none, unless the log stored it and its reply was lost | the driver's log error |
| batch, key loaded, then a crash or a send failure | logged | the client's own |
| batch, reissue with a logged handle, key refused | already logged | the client's own |
| batch, later attempt (retry or revisit), key refused | none, though an earlier attempt may have one | the client's own |
| batch, a caller with no log, key refused | none | the client's own |
| single call, any issue, key refused | none, a single call logs none | the client's own |

The claim covers the named step only. Other steps of the same execution may have sent. A single call carries no `request_not_sent`: an earlier issue may have sent a request and recorded nothing, as after a timeout. The proof rests on two things the port cannot check. The request builder keeps a batch step a batch step on every issue, because an issue it made a single call may have sent with no record. Every earlier issue wrote to this same log, from a build that logs the sending record before it sends, so executions begun before 13 November 2026 are drained first (`decisions.md`, 2026-11-13). How a caller settles its own spend is the caller's rule.

Tests: `tests/multi_batch.rs` (the batch claim, the one key load before the record, and each case that keeps the client's own error, a single call after a timeout and a retry attempt included) and `tests/host_flow.rs` (the task outcome and the `flow_events` log). Advisory, developer host.

## What the attempt key does not cover

* A single call has no idempotency key at the provider and logs no sending record. When its reply never reaches the log (a timeout, or a crash before the append), the next issue sends and may pay again (design open question 1, out of scope).
* The spend ledger of `melt-inference` is in memory. A restart loses it, and adoption re-registers a batch's reservation.

## The log

`log_ops::apply` creates `flow_events (tenant, execution_id, seq, flow_digest, record, recorded_at)` with primary key `(tenant, execution_id, seq)` and grants the app role select and insert. It is an idempotent administrator step, run with the product's schema, never at startup.

`flow.log.append` takes `flow_digest` and `records` (one `encode_line` string each), in one transaction under an advisory lock on the execution.

| Case | Answer |
|---|---|
| a `seq` already stored with the same event | `200`, nothing stored |
| a `seq` already stored with another event | `409 seq_conflict` |
| a `seq` past the next one | `409 seq_gap` |
| a digest other than the execution's | `409 flow_digest_mismatch` |
| no live claim | `409 invalid_token`, before the op runs |
| a missing or malformed field, or a record that is not a line of the event log | `400 invalid` |
| the database fails | `500 store_failed` |
| a reply cannot be sealed or opened | `500 reply_protection_failed` |

Feature `melt-flow-log-ops-carry-no-internal-text`, 27 November 2026. Every error answer of both ops has the shape of the queue API's own (`docs/design/scheduler.md`, "Error answers"): `{"error": code, "message": text, "request_id": id}` and nothing else. The code and the text are constants of `log_ops`, so no database, seal, vault or parser error text can reach a caller. The request id is 32 hex characters the server chooses for the answer. An underlying error goes to the API server's log (standard error) only, on one line, `melt-flow: request <id>: <status> <code>: "<detail, escaped>"`. The `seq` numbers that `seq_conflict` and `seq_gap` named in their messages are now in that line. A refusal with nothing to add to its fixed text writes no line. The worker reads the status and the code, which are unchanged.

Tests: `crates/melt-flow/tests/error_answers.rs` (plain `cargo test -p melt-flow` runs it: the crate's own tests turn `api-server` on, advisory, developer host). It runs both ops through a real `WorkerApiHandler` against a database that refuses every connection with a planted marker, a read and a write the database fails with the marker, a reply vault that fails with it, a stored record this server cannot read, malformed requests and the log's refusals. It checks each answer and the matching log line. Defeat run: with `answer` passing the underlying error through as the message, all four tests fail.

`flow.log.replay` answers the digest and every record in order. The worker refuses a replay whose digest is not its flow's, so a flow edited while the task is parked is never folded over another flow's log.

A step reply is never stored in the clear. `log_ops::register` takes a `reply_protection::ReplyProtection`: `encrypted` (the default, melt-data's key service, the row as authenticated context) or `kept_out` (a product-side `ReplyVault`, with only the reply's SHA-256 and the vault's reference in the row). The server seals each `step_finished` record before insert and opens it on replay and before the `seq_conflict` comparison, so the worker, the reducer, adoption and the done payload see plain lines. A sealed record replaces `reply` with a versioned `reply_protection` object (version 1). A record without one, stored before this change, still replays. See `docs/decisions.md`, "step replies are never stored in the clear in the flow event log".

## Flow versions in flight

A release that changes a flow file does not end the executions already in flight. The host reads the log before it loads a flow, and the first replay reuses that read. An empty log is a new execution, which runs the current approved flow. A log with events asks the product for the flow whose `log_store::flow_digest` equals the digest stored with the log, and the host checks the digest of what it gets. A task parked on a batch, woken after the change, adopts its batch and finishes on the old flow.

The product keeps every flow version an execution may still run under. When it cannot supply one (`Err`, or a flow with another digest), the task ends `Outcome::Terminal` with `FlowLoadError::StartedFlowUnavailable`, whose message starts `started_flow_unavailable` and names the digest. This happens before any model call and logs nothing. A batch the execution parked on is then never adopted by the host: it runs to its end at the provider and is paid for. Its handle stays on the log as the last `StepPending` event, so the product can read it with `PendingHandle::parse` and fetch or cancel the batch itself. The stored log format and the app ops are unchanged: `flow.log.replay` already answered the digest. See `docs/decisions.md`, "an execution runs under the flow digest it began with".

## The task result

A finished task's payload is `{"execution", "outcome", "replies"}`. `replies` holds every answered step in log order as `{step, attempt, verdict, response}`. Each response is whole, read from the log's `StepFinished` events. The persisted `ExecState` still cuts its own copy at `MAX_PERSISTED_STEP_RESPONSE_CHARS` (4000), so a product reads a long reply here and needs no `output:` in its flow. See `docs/decisions.md`, "a finished flow task returns every step reply whole". A product decodes the payload with one call, `melt_flow::host::DonePayload::decode`, into typed `DoneReply` values. A product reads a logged pending handle with `melt_flow::prompt_port::PendingHandle::parse`, which tells a looking handle (`{"looking_for": "<key>"}`) from a `BatchRecord`. Neither type changes the bytes: golden tests in `host.rs` and `prompt_port.rs` hold them.

## What stays with the product

Flow versions, drafts, and approval of a version. The `FlowSource` returns the approved flow for a new execution, and a kept version by digest for one in flight. How long a version is kept is the product's choice. Idempotency for a single call. A durable spend ledger. Any shell, container step, or flowd client: a product worker links none.

## Removed

The graph runner that `melt-flow` held before this step is gone: `GraphIntent`, the runner, the file journal, `HumanApproval`, and the flowd wire client, runtime adapter, lease broker, fixtures, and generated messages. It was a second graph engine (finding F9 of the control flow design).
