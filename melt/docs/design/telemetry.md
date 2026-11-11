# Telemetry

Status: the OpenTelemetry data model, the scrubber, and the exporter live in `anomaly` (`anomaly/crates/anomaly`). This document records what Melt emits and how. Melt owns the emit, `anomaly` owns the data model. Plan: M3.

## Rule

Every Melt crate that emits does so as OpenTelemetry-shaped rows (`anomaly::model`), scrubbed at the sink (`anomaly::scrub`), with W3C trace context (`anomaly::trace`). Melt writes no span format of its own. Rows go to the `episodes` schema through `melt-telemetry`, or to an OTLP endpoint through `anomaly::otlp`.

Every attribute name follows [telemetry-conventions.md](telemetry-conventions.md), and each emitter's tests run `anomaly::conventions::check_span` or `check_log`.

## The runtime

`melt-runtime` starts, restarts, and rolls back workloads, so a deployment shows what happened to it only if the runtime emits. `melt-telemetry` links `melt-runtime`, so the runtime cannot link `melt-telemetry`. The runtime links `anomaly` for `SpanRow`, `TraceContext`, and `scrub_row`. It owns one trait, `SpanSink` (`emit(SpanRow)`). The caller wires the sink: an `anomaly` `Exporter` implements it, and `melt-telemetry` wraps that exporter over its Postgres store. `Runtime::with_telemetry(TelemetryConfig { sink, tenant, project, parent })` turns it on.

### Spans

One span per step, named `melt.runtime.<step>`:

| Step | When |
| --- | --- |
| `pull` | `Runtime::pull` fetches an image by digest. |
| `unpack` | The layers of the image are unpacked. |
| `start` | The container is launched. |
| `healthy` | The health check is waited on. |
| `stop` | A container is stopped: by `Runtime::stop`, or the old one replaced by a deploy. |
| `restart`, `rollback` | The operation. Its `unpack`, `start`, `healthy`, and `stop` spans are its children. |
| `deploy` | The operation of a plain `Runtime::deploy`, with the same children. |

Each operation is one trace. With `TelemetryConfig::parent` set, every span joins that trace as a child of that span, so a caller that traces a whole release sees the runtime's steps inside it.

Attributes: `melt.tenant`, `melt.project`, `melt.step`, `melt.result` (`ok` or `error`), `melt.service`, and `melt.image.digest` (each when known). The resource is an `anomaly::conventions::Resource`: `tenant.id` (which the store copies into the `tenant` column and the trace query filters on), `service.name = melt-runtime`, `service.version`, `service.instance.id`, `vcs.ref.head.revision`, `deployment.id` (`TelemetryConfig::with_deployment`), `project`, `host.name`, and `melt.tier = infra`. A span with a service has `container.name`, and one that acts on a known container (`stop`) has `container.id`. A failed step has status code 2 and the error text as its message. It also carries `exception.type`, a scrubbed `exception.message`, the code location of the step's `end` call (`code.file.path`, `code.line.number`, `code.function.name`), and the error dimensions. The runtime acts for the system, so `enduser.pseudo.id` is `system`.

### Resource usage

The runtime reads the cgroup files it owns (`cpu.stat`, `memory.current`, `memory.peak`, `memory.events`, `io.stat`, `pids.current`, `pids.peak`) with its own uid. The code is `crates/melt-runtime/src/usage.rs`.

- **Span summary.** The lifecycle span of a workload that stopped, restarted or rolled back carries `container.cpu.usage_usec`, `container.cpu.throttled_usec`, `container.memory.peak_bytes`, `container.memory.oom_kills`, `container.io.read_bytes`, `container.io.write_bytes` and `container.pids.peak` (the `anomaly::conventions::CONTAINER_*` constants). The values are read after the cgroup is empty and before it is removed. The `stop` span and the operation span (`deploy`, `restart`, `rollback`, `stop`) both carry them. A file that cannot be read (an older kernel has no `memory.peak` or `pids.peak`, a cgroup without the io controller has no `io.stat`) is left out and listed in `container.usage.missing`. The other values stay. `anomaly-agent-query explain` prints every attribute under `container.cpu`, `container.memory`, `container.io`, `container.pids` and `container.usage`, so this summary is what it prints.
- **Metrics.** A sampler reads the same files for each running container every `TelemetryConfig::sample_interval` (10 seconds; zero turns it off) and emits through `SpanSink::emit_metric`: gauges `container.memory.usage`, `container.memory.peak`, `container.pids.count`, and monotonic cumulative sums `container.cpu.time`, `container.cpu.throttled_time` (`us`), `container.memory.oom_kills`, `container.disk.io.read`, `container.disk.io.write`. The labels are `tenant.id`, `project`, `service.name`, `container.id` and `host.name`, so the cardinality rule holds. Each point has one exemplar: the trace and span id of the workload's `start` span. An adopted container has no `start` span in this runtime and is not sampled.
- **Bounds.** One pass reads seven small files. A failing or panicking sink and an unreadable file never fail or slow a deploy. The sampler is dropped before the container is stopped and joins its thread, so no point arrives after stop.

### TRACEPARENT

`start` sets `TRACEPARENT` in the workload's environment to the `start` span's context (version 00, the trace id, the `start` span id). A workload that speaks OTLP and reads `TRACEPARENT` makes its spans children of `start`. A `TRACEPARENT` in the spec is replaced. The variable is not stored in the service state file.

### Secrets

No span carries an environment value. The attributes are fixed keys. The only free text is the error message, which can quote a log tail. Before a row reaches the sink, every environment value of the spec (four or more characters, not all digits) is removed from the message, and then `anomaly::scrub::scrub_row` runs over the whole row. The test `a_secret_in_the_manifest_environment_is_in_no_span` fails when both are removed.

### Token counts

The scrubber redacts the value of any key whose name contains `token`, so it would redact every model call's counts. One narrow exemption keeps them: a non-negative JSON integer under the exact lowercase key `gen_ai.request.max_tokens`, or under `gen_ai.usage.<name>_tokens` where `<name>` is lowercase letters, digits, `_` and `.` and holds no other sensitive word (`gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.usage.cache_read.input_tokens`). Any other value under those keys, such as a string bearer token, a float, or a negative number, is redacted. A count that is a valid card number is redacted as any number is. Every other key keeps the substring rule, so `access_token`, `auth_token`, `api_token` and a bare `max_tokens` lose their values. `anomaly::scrub::genai_token_count` holds the rule. The unit tests in `anomaly/crates/anomaly/src/scrub.rs` and `a_model_span_keeps_its_token_counts_in_the_episodes_store` (`melt-telemetry`) hold it.

### Failure

Telemetry never fails a deploy. The sink call runs under `catch_unwind`, so a panicking sink is ignored. The `anomaly` exporter only queues a row and writes it on its own thread, so a sink that errors, is down, or is slow does not delay the deploy: its batches fail and are retried or dropped there, and are counted in `Exporter::stats`. A sink of another kind must not block in `emit`. If the system has no randomness, a span has no context and is skipped.

## Workers

A worker has zero database connectivity (WORKER-P-001, TQ-X-006). It links no `melt-pg`, `melt-data`, `melt-auth` or `melt-telemetry`, and it holds no OTLP receiver token. So it exports spans and logs through the queue API, never into the store.

The path: the worker builds `melt_worker::TelemetryBatch` rows (`WorkerSpan`, `WorkerLog`, in the field names of `anomaly::model::SpanRow` and `LogRow`) and calls `Api::export_telemetry`. `QuicWorkerApi` sends one buffered `worker.telemetry` call on its existing mutual-TLS QUIC connection. The API server (`melt_queue::api::WorkerApiHandler`, `melt_queue::telemetry`) then, in order:

1. Refuses a body over `TelemetryLimits::max_batch_bytes` with `413 telemetry_batch_too_large`, before it parses the body.
<!-- SCOUT(melt-quic-bounded-handshake-and-preauth-buffer) DOC: an unenrolled caller is refused at the QUIC connection, not with `401`. -->
2. Binds the caller to its enrolled `WorkerBinding`, as for every worker op (`docs/design/scheduler.md`). A foreign or unenrolled caller gets `401` or `403`.
3. Answers `501 telemetry_unavailable` when the app installed no sink.
4. Refuses more than `max_batch_rows` rows with `413 telemetry_batch_too_large`, and a malformed row or one that fails `validate` with `422 invalid_telemetry_row`. The whole batch is refused.
5. Refuses a batch over the caller's rows per second (a token bucket per worker incarnation, `rows_per_sec` and `burst_rows`) with `429 telemetry_rate_limited`. A refused batch takes no tokens.
6. Writes the enrolled identity into every row's resource, over whatever the worker sent under those keys: `tenant.id`, `melt.worker.id`, `melt.worker.incarnation` (`none` for a polling worker) and `melt.worker.agent_type`. The worker's other resource keys, such as `service.name`, stay.
7. Hands each row to the app's `TelemetrySink` (`anomaly::bridge::RowSink`), installed with `WorkerApiHandler::set_telemetry_sink`. An app passes `melt_telemetry::exporter::Exporter` over its `episodes` store, which scrubs and writes as for every other row.

The reply counts the rows the sink took (`accepted`) and the rows it dropped because its queue was full (`dropped`). The worker never resends a batch: a resend after a lost reply could store it twice. It refuses a batch over the default bounds itself, before it sends a byte. Over the rate is `ApiError::Transient`, so a worker may try later. The defaults are 1 MiB, 1000 rows, 500 rows per second and a burst of 2000 (`docs/decisions.md`, 2026-11-05).

The task span. The worker runs each task under one `worker.task` span (kind consumer) and exports it through `worker.telemetry` when the task is done. Its parent is the span that enqueued the task: the claim reply's `traceparent`, kept as `Task::traceparent` (`docs/design/scheduler.md`, "Trace context on tasks"). So a request span, or the schedule sweep's span, and the worker span share one trace id. A task with no traceparent, or a malformed one, starts a new trace with no parent: a malformed value is never trusted. While the handler runs, `melt_worker::current_trace()` on its thread is this span, so an app op it calls with `QuicWorkerApi::raw_call` carries it, and a child the app op enqueues has this span as its parent (`docs/design/scheduler.md`, "App ops"). A thread the handler spawns does not inherit it. The span carries `melt.task.id`, `melt.task.job_type`, `melt.task.attempt` and `melt.task.outcome`. Its status is ok only when the task completed. The export is best effort: an API server with no sink, a refusal or a lost connection drops the span and never changes the task's outcome.

The handler's own spans and logs (feature `melt-worker-handler-sees-task-span`). A handler gets the task span explicitly through the `PayloadOut` it is handed: `PayloadOut::trace()` is the `worker.task` span's `TraceContext`, and `PayloadOut::telemetry()` is a `melt_worker::TaskTelemetry` for the task. Both can be cloned into threads the handler spawns, where `current_trace()` is `None`. `TaskTelemetry::span(name)` opens a `HandlerSpan` whose parent is the task span. `HandlerSpan::child` nests under it, and `HandlerSpan::context()` is the parent to hand a call made inside it. A model call takes the task span as parent with `melt_inference::ClientConfig::parent` or `InferenceClient::with_parent`, built from `PayloadOut::trace().traceparent()` with `melt_inference::span::parent_from_traceparent`. `TaskTelemetry::log`, `info`, `warn` and `error` add a log line tied to the task span, and `HandlerSpan::log` one tied to that span. `record_span` and `record_log` take rows the handler built itself. A span is added when it ends (`end_ok`, `end_error`) or, with status unset, when it is dropped. The worker sends these rows in the same `worker.telemetry` batch as the task span, after it, when the task is done. The handler's share of a batch is `MAX_HANDLER_ROWS` (the row bound less one) and `MAX_HANDLER_BYTES` (the byte bound less 64 KiB), so its rows never push the task span out. A row past that share, or added after the task is done, is dropped and counted in the task span's `melt.task.telemetry_dropped` attribute. If the server refuses the whole batch, the worker sends the task span once on its own. Existing handlers compile unchanged. A handler written as a closure over `&Task` sees only `current_trace()`. To get the handle it implements `Handler::handle_with_output`, a one-method change.

`scripts/check-melt-worker-deps.sh` holds the dependency half: `cargo tree -p melt-worker -e normal` names no `melt-auth`, `melt-data`, `melt-pg`, `postgres-protocol`, `melt-telemetry` or `melt-queue`. `tests/melt-worker-deps-selftest.sh` is its defeat run. The worker's tests link the store as dev-dependencies only.

### Tests

`crates/melt-worker/tests/telemetry_export.rs` runs a real API server over mutual-TLS QUIC with the `episodes` store on Postgres: a worker's span and log reach the store tagged with its binding, an oversize or over-rate batch is refused by name and stores nothing, a caller bound to another worker is refused, and a server with no sink answers unsupported. It also runs a real worker: its stored `worker.task` span is a child of the enqueuer's span, a sweep-fired task's span is a child of the sweep span, and a planted malformed traceparent starts a new trace. The defeat run drops the queue's column write, and the parent assertion fails. A handler that calls an app op with `raw_call` hands it the task span, and the app op's `enqueue_in` child has that span as its parent. Its defeat run makes `raw_call` send a new root again, and that assertion fails. A handler that opens a span and writes logs with `PayloadOut::telemetry()` from a thread it spawned has them stored with the task span as parent. Its defeat run (`Worker::defeat_handler_trace_for_test`) hands the handler the enqueuer's context instead, and the parent assertion fails. Unit tests in `crates/melt-worker/src/telemetry.rs` cover nesting, the handler's share of the bounds, and rows added after the task is done. `crates/melt-queue/src/telemetry.rs` unit tests cover parsing, stamping, the bounds and the bucket.

## Metrics

A span is one event with a start and an end. A metric is a time series sampled on a clock. The OpenTelemetry data model keeps them apart, so Melt does too. Put no time series into a span or a log line.

### What goes where

| Number | Where | Why |
| --- | --- | --- |
| Peak memory and CPU time of one step, for example one deploy step | A span attribute (`process.memory.usage`, `process.cpu.time`) | One summary of the work the span covers. It has no clock of its own. |
| Utilization over time: `system.cpu.utilization`, `system.memory.usage`, `system.filesystem.utilization` | A gauge | Sampled on a clock. |
| Container gauges: `container.cpu.utilization`, `container.memory.usage` | A gauge | Sampled on a clock. |
| Bytes or requests since start: `http.server.requests`, `system.network.io` | A sum | Added up on a clock. Monotonic when it only grows. |
| Latency or size distributions: `http.server.request.duration` | A histogram | Bucketed on a clock. Its count, sum and buckets are kept. |
| Request id, user id, trace id, route, exception type, version | Never a metric attribute | See the cardinality rule. |

### Linking metrics and traces

By resource attributes: `tenant.id`, `project`, `service.name`, `host.name`, `container.id`. The same five name the service in a span, a log and a metric, so an operator reads the resource use of a host beside the trace of a deploy on it.

By exemplars: a data point may carry the `trace_id` and `span_id` of a span it was measured in. The store keeps up to eight exemplars per point and their value and time. Their filtered attributes are discarded, so an exemplar cannot add a label. `melt telemetry metrics` prints `next: explain <trace>` for each one.

### Host metrics

`melt-collector serve` samples its host every `MELT_COLLECTOR_HOST_INTERVAL` (default `60s`, `0` turns it off) and writes the points to the store. The sampler (`melt_telemetry::hostmetrics`) runs as an ordinary user. It reads `/proc/stat`, `/proc/meminfo`, `/proc/loadavg`, `/proc/diskstats` and `/proc/net/dev`, lists `/sys/block` to tell a whole disk from a partition, and calls `statvfs` on `MELT_COLLECTOR_DATA_DIR` (default `.`). It runs no tool. A file it cannot read or parse drops the points of that file and no others.

Each series carries `host.name` and nothing else. `MELT_COLLECTOR_HOST_TENANT` adds `tenant.id`, which a tenant scoped read needs: a series without a tenant is stored under the empty tenant. The metric names carry what an attribute would otherwise say (`system.network.io.receive`, never a `direction` attribute), so the cardinality rule holds. Disk I/O sums whole disks and skips `loop`, `ram`, `zram` and `fd` devices. Network sums every interface but `lo`.

| Name | Kind | Unit | Source |
| --- | --- | --- | --- |
| `system.cpu.time.busy`, `system.cpu.time.idle` | sum, monotonic | `s` | `/proc/stat` (iowait counts as idle, steal as busy) |
| `system.cpu.utilization` | gauge | `1` | busy over busy plus idle since the last reading, so it starts at the second reading |
| `system.cpu.load_average.1m`, `.5m`, `.15m` | gauge | `1` | `/proc/loadavg` |
| `system.memory.limit`, `.usage`, `.available`, `.utilization` | gauge | `By`, `1` | `MemTotal`, `MemAvailable` |
| `system.paging.limit`, `.usage`, `.utilization` | gauge | `By`, `1` | `SwapTotal`, `SwapFree` |
| `system.filesystem.limit`, `.available`, `.usage`, `.utilization` | gauge | `By`, `1` | `statvfs` (available is what an ordinary user may use) |
| `system.filesystem.inodes.free`, `.utilization` | gauge | `{inode}`, `1` | `statvfs` |
| `system.disk.io.read`, `.write`, `system.disk.operations.read`, `.write` | sum, monotonic | `By`, `{operation}` | `/proc/diskstats` (512 byte sectors) |
| `system.network.io.receive`, `.transmit`, `system.network.errors.receive`, `.transmit` | sum, monotonic | `By`, `{error}` | `/proc/net/dev` |

Sums are cumulative since the sampler started. There are no GPU metrics yet: no vendor tool is read, and none is guessed. `explain` reads them: for each `host.name` in the trace it reads `system.memory.available` (below 256 MiB), `system.filesystem.available` (below 1 GiB), `container.cpu.throttled_time` and `container.memory.oom_kills` (any rise) from 10 minutes before the trace to 5 minutes after it, and prints one `metric` item per series that crossed, with `next` (`melt telemetry metrics <name> --since <window>`). A sampler series without `tenant.id` is stored under the empty tenant, so a tenant caller does not see it.

### The cardinality rule

A series is a metric name plus its attributes. Its attributes may use only `tenant.id`, `project`, `service.name`, `host.name` and `container.id` (`anomaly::conventions::METRIC_LABELS`, owned by [telemetry-conventions.md](telemetry-conventions.md)). The value is a non-empty string of at most 256 bytes. The number of series is bounded by the fleet and never by traffic.

The receiver merges the resource attributes and the point attributes, with the point winning. It drops every key outside the set and every allowed key with another kind of value. The point is still stored. The drops are counted once per point and key (`Receiver::label_drops`: a total and a count per key, at most 64 named keys, the rest under `__other__`). A request id or a user id is therefore dropped, and it never makes a series. `service.version`, `deployment.id` and `service.instance.id` are dropped from metrics too: a release is read from its deploy span, not from a label. A row that reaches the store with a bad label is rejected by `MetricRow::validate`, so a second emitter cannot get around the receiver. A query that filters on a key outside the set is refused.

### Stored points

One row per data point in `episodes.metrics`: tenant, name, the series (the sorted labels), kind (`gauge`, `sum`, `histogram`), unit, monotonic, temporality, start and time in ns, value, the histogram buckets, the labels, and the exemplars. The key is `(tenant, name, series, time)`, so a retried batch cannot duplicate a point. A histogram's `value` is its mean (sum over count), and the buckets are in `histogram`. The retention cut that prunes spans and logs prunes metrics too (30 days by default). The exponential histogram and the summary are refused as rejected points, counted in the partial success.

### Receiving, forwarding, asking

`POST /v1/metrics` takes OTLP protobuf or JSON with the bearer token, the gzip and size limits, and the tenant stamp of `/v1/traces`. The credential names the tenant. The exporter (`anomaly::otlp::OtlpHttp`) forwards metric rows to `/v1/metrics` of an outside collector, with the same retry rule as spans.

`anomaly::metrics::MetricQuery::series` reads a name, label equals value filters and a time range. It returns each series with its points and its exemplar trace ids, newest first. It needs `telemetry.read`, is tenant scoped, and is bounded (20000 points, with `truncated`).

`melt telemetry metrics <name> [--service S] [--since D]` prints one item per series: `labels`, `kind`, `unit`, `count`, `min`, `max`, `latest`, `latest_at` and up to three `exemplars`, each with `next` (`melt telemetry explain <trace>`). It has the schema, byte budget, cursor and `next_command` of the other agent commands. It never prints the points. Default window one hour.

### Tests

- `anomaly/crates/anomaly/tests/metrics.rs`: a gauge, a sum and a histogram with an exemplar posted as JSON and as protobuf and read back by query; the retried batch; a forbidden key dropped and counted, with fifty request ids making one series (defeat run: stop calling `filter_labels` in `Rows::labels` and `a_forbidden_attribute_key_is_dropped_and_counted` fails, because the store then refuses the rows); the authority paths; the size limit; the exporter forwarding to a collector; the command inside its budget with a cursor.
- `crates/melt-telemetry/tests/hostmetrics.rs`: a fixture `/proc` and `/sys` tree gives the expected points and values, the kinds, the CPU utilization from the second reading, `host.name` only on every series, `MetricRow::validate` on each point, and a missing, garbled or empty tree (defeat run: drop the kilobyte to byte conversion in the `meminfo` parser and `a_fixture_tree_gives_the_expected_points` fails).
- `crates/melt-cli/src/telemetry_cmd.rs`: the flags of `metrics`.

## Error rollups

Every question about errors reads a rollup, never raw spans. The `anomaly` store updates `episodes.error_rollups` in the same transaction that writes a span or a log, so a question reads a few hundred rows whatever the raw volume. The code is `anomaly::rollup` (write) and `anomaly::query::RollupQuery::top` (read).

What is rolled up: a span with error status or an `exception` event, and a log with severity ERROR (17) or above. The fingerprint is `anomaly::analysis::fingerprint` over the service, the span name (or `log`) and the message after `normalize_message`, so a number or an id in a message does not split one error.

A row is keyed by the one-minute UTC bucket, the fingerprint, and these dimensions: `service` (`service.name`), `version` (`service.version`), `deployment` (`deployment.id`), `host` (`host.name`), `container` (`container.id`), `tenant` (`tenant.id`), `project`, `route` (`http.route`), `error_type` (`exception.type`, else `error.type`), and `user` (`enduser.pseudo.id`). A row holds the count, first and last seen, the highest severity, up to three example `trace_id:span_id` pairs, and the distinct users, tenants and hosts as exact sets of at most 256. A set keeps a 257th member only to say "at least 256". The user is the emitter's salted hash. A value that holds `@` or a space is stored as `invalid`, and the scrubber runs over the row first, so a rollup holds no raw personal data.

Bound: a bucket and fingerprint keep at most 64 dimension combinations. Further combinations merge into one `overflow` row of the same tenant. It reads as `__other__` on every dimension but tenant, and `merged` counts the occurrences merged into it. Its count and sets still add to the error, so the error totals stay right. Rollup rows are pruned with the raw rows, by the same cut, so they live at least as long (30 days by default).

Rebuild: `Store::rebuild_rollups` deletes every rollup row and recomputes them from the raw rows in one transaction. `melt-collector rebuild-rollups` runs it.

### Asking: `top`

`RollupQuery::top(caller, TopQuery)` takes `by` (any of the ten dimensions, none groups by fingerprint), a window in minutes (default 60, at most 43200), `filters` (dimension equals value, or `fingerprint` to keep one error), a minimum severity, `rank_by` (`urgency`, `count`, `rate`, `new`, `spread`) and a `limit` (at most 100). A group is a fingerprint and the values of the `by` dimensions. It returns the key, count, rate per minute (count over the window), trend, first and last seen, distinct users, tenants and hosts, example ids, the urgency with its parts, and `next` (`melt telemetry explain <trace id>` of the first example). The trend is the count in the last quarter of the window against the quarter before it. `rank_by` `rate` orders by the count in the last quarter, `new` by the first time the fingerprint was ever seen (newest first), and `spread` by distinct tenants, users and hosts together. Ties break on count, then fingerprint, then key.

A caller needs the `telemetry.read` role. A tenant caller sees its own tenant only, may group by every dimension but `tenant`, and is refused a filter on another tenant. Only an operator caller may group by `tenant`.

Speed rule: `TopResult::rows_read` counts the rollup rows every statement of a question returned. It depends on the minutes, fingerprints and dimension combinations in view, never on the number of raw spans. The test `rows_read_do_not_grow_with_raw_spans` ingests 1000 and then 100000 spans and asserts equal reads.

### Urgency

Urgency is an integer from 0 to 100. It is the sum of the parts below, clamped. The same inputs give the same score.

| Part | Weight |
| --- | --- |
| severity | 0 below ERROR, 15 for ERROR (17 to 20), 25 for FATAL (21 and above), by the highest severity in the group |
| spread | for each of distinct tenants, users and hosts: 0 for under 2, 2 for 2 to 4, 4 for 5 to 19, 6 for 20 to 99, 8 for 100 and above (at most 24) |
| growth | 0 when nothing in the last quarter; 10 when the quarter before had none; else by percent change: 4 for 1 to 49, 8 for 50 to 99, 14 for 100 to 299, 20 for 300 and above |
| newness | 20 when the fingerprint was first seen inside the window; 12 when it was first seen after the first sight of the latest deployment of its service (the service has at least two deployments); else 0 |
| recency | 10 when seen in the last five minutes |
| steady noise | minus 25 when each of the seven full UTC days before today has occurrences and the busiest day is at most twice the quietest |

### The agent surface

`anomaly::agent::Agent` answers `melt telemetry top|findings|search|trace|explain|changes|metrics` for an AI agent with a small context window. [debugging.md](../debugging.md) is the recipe with a sample of each output. Every command prints one JSON object with `schema` (`melt.telemetry/1`), stays inside a byte budget (default 8192, `--budget-bytes`), reports the rows it left out as `omitted` with a `next_cursor` and a `next_command`, and gives each item a `next` command. A cursor is an offset into a fixed order, so it holds while the data does not change. Commands are read only, tenant scoped through `Caller`, and scrub text again on read. Exit codes: 0 results, 3 none, 2 a bad request, a refusal, or a failure. `trace <id> --raw` is the old flat output with its old exit codes.

- `top` is `RollupQuery::top` plus the analyzer's latency outliers and orphan calls as their own kinds (only when grouping by service and error type). `--filter fingerprint=<id>` keeps one error, so `top --by host --filter fingerprint=<id>` says where it happens. It ranks by count unless `--rank-by` is given.
- `findings` is `Analyzer::peek`: the analyzer's aggregation over a window, with no cursor and no write (the cursor-moving `run` is unchanged).
- `search` reads `episodes.spans` grouped by trace (`SEARCH_SQL`), newest first. Filters: service, status, minimum trace duration, attribute, text, time, and any `top` dimension.
- `trace --summary` builds the tree in memory: the critical path runs from the root that ends last into the child that ends last, `self_ms` is the duration minus the time the children cover, failing subtrees sort first, and three or more siblings with the same name, service and outcome off the critical path collapse into one row with a count (`COLLAPSE_MIN`).
- `explain` names the earliest-ending failing span on the critical path, the path from the root, the error attributes, the span with the most self time, usage attributes (`container.cpu*`, `container.memory*`, `host.cpu*`, `host.memory*`, `process.memory*`), the metric series of the trace's hosts that crossed a threshold (`kind` `metric`), the `changes` of the involved services in the 24 hours before the trace, and the count of the same fingerprint in the 7 days before. Each item cites a span id. It says `inconclusive` and lists `unseen` when a span has a parent that is not stored, the trace is truncated, or no span on the critical path failed.
- `changes` reads the `melt.runtime.deploy`, `restart` and `rollback` spans (`CHANGES_SQL`) with `service.version`, `vcs.ref.head.revision` and `deployment.id`.

### Tests

- `crates/melt-runtime/tests/unprivileged.rs`: the span set, attributes, parents, and `TRACEPARENT` of a deploy, a restart, a rollback, and a stop; a secret in the manifest environment; a failing exporter sink and a panicking sink.
- `anomaly/crates/anomaly/tests/error_rollups.rs`: the rollup and `top` against an in-memory driver that evaluates the crate's SQL: each dimension, each `rank_by`, the filters, one fingerprint across numbers and ids, equal rows read for 1000 and 100000 spans, a defeat run that scans raw rows, tenant authority, no personal data, the overflow row, the set cap, a retried span, rebuild, and prune.
- `anomaly/crates/anomaly/tests/agent_commands.rs`: each agent command against fixture traces: the output, the byte budget cut, the cursor continuation, the stable order, tenant isolation of every command, `inconclusive` on an orphan call, the N+1 collapse (defeat run: raise `COLLAPSE_MIN` above 214 and `an_n_plus_one_is_one_row` fails), a bare `top` of ten groups inside the budget, and `top --by` with a fingerprint filter finding the one bad host, version and tenant. The driver refuses every write.
- `crates/melt-telemetry/tests/runtime_spans.rs`: a deploy through the exporter into the `episodes` store, read back whole by `anomaly`'s trace query by trace id, and refused to another tenant.
