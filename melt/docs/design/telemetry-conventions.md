# Telemetry conventions

Status: the registry every emitter follows. `anomaly` owns it, in code: `anomaly::conventions` (`anomaly/crates/anomaly/src/conventions.rs`) holds every name below as a constant. Each emitter owns its conformance: it runs `check_span` or `check_log` over what it emits, in its own tests. Plan: M3. Emit rules: [telemetry.md](telemetry.md).

## Who reads this

An AI agent debugging a Superfield or Melt system, usually from a symptom: a failing test, a deploy id, an error message, or a slow page. It rarely starts from a trace id. It has a small context window, so every output is bounded, deterministic and self-describing. One query and one reading habit work across every service.

## OpenTelemetry version

The names follow the OpenTelemetry semantic conventions **1.37.0** (`SEMCONV_VERSION`). Where OpenTelemetry has a name, we use it. A name it lacks starts with `superfield.`. The wire format is OTLP and does not change.

## Naming rules

- A span name is a low-cardinality verb on a noun, in lower case words joined by dots, such as `melt.runtime.start` or `melt.http.request`. It has at least two words. It never holds an id: no digit-only word, and no hex word of eight or more characters.
- An attribute key is lower case. It uses dots between words, and letters, digits and underscores inside a word.
- An `event` name is a short stable name in the same form, at most 64 characters, such as `collector.failed`.
- A value that is unknown or does not exist is explicit: `unknown`, `none` or `system`. It is never an empty string.

## Resource attributes

On every span, log and metric.

| Attribute | Meaning |
| --- | --- |
| `service.name` | The emitting service. |
| `service.version` | Its release. |
| `service.instance.id` | This process. |
| `vcs.ref.head.revision` | The git commit it was built from. `Resource::new` reads `VCS_REF_HEAD_REVISION`, else `unknown`. |
| `deployment.id` | The deploy that put it there. `none` when it was not deployed by an id. |
| `tenant.id` | The tenant. A system span uses `system`. |
| `project` | The Superfield project. |

A metric series may use only `tenant.id`, `project`, `service.name`, `host.name` and `container.id` (`METRIC_LABELS`). The receiver drops any other key and counts it. The rule and the reasons are in [telemetry.md](telemetry.md), Metrics. `service.version`, `service.instance.id`, `vcs.ref.head.revision`, `deployment.id`, `container.name` and `melt.tier` stay on spans and logs.

## Errors

A span that fails has status error (code 2) and carries:

| Attribute | Meaning |
| --- | --- |
| `exception.type` | The error type. |
| `exception.message` | The message, scrubbed (`anomaly::scrub::scrub_str`). The checker fails a message the scrubber would change. |
| `code.file.path`, `code.line.number`, `code.function.name` | The source location. Rust emitters call `anomaly::conventions::exception(anomaly::code_function!(), ...)`, which takes the file and line from `Location::caller()` (`#[track_caller]`). Nobody types them. |

Agents group errors by host, user, tenant, container and version. So an error span and an ERROR log also carry, whenever the emitter can know them: `host.name`, `container.id`, `container.name`, `service.name`, `service.version`, `deployment.id`, `tenant.id`, `project`, `http.route` (on an HTTP span), and `enduser.pseudo.id`. `check_span` and `check_log` fail one that is missing. An emitter that has none says so with `none`, and an emitter that acts for the system uses `system` as the end user.

`enduser.pseudo.id` is a salted hash of the user id: 32 lower case hex characters (`Resource::pseudonymize`). Set a secret salt with `Resource::with_salt`. No attribute holds a raw name, email address or user id. `check_span` flags the keys `user.id`, `user.name`, `user.email`, `user.full_name`, `enduser.id`, `enduser.name`, `enduser.email`, `client.user.id` and `client.user.name`, and flags any value that looks like an email address.

## Database spans

A span with `db.system.name` carries `db.operation.name`, `db.query.summary`, `db.response.returned_rows` (not on a failed span), and `superfield.db.pool.wait_ms`. The pool wait is its own attribute so a slow pool is not mistaken for a slow query.

`db.query.summary` is the statement with every parameter value removed. `summarize_sql` turns each string, number and hex literal into `?`. A placeholder (`$1`) stays. The checker fails a summary with a quoted string, a number, a long hex id or an email address.

## Queue and worker spans

A span with `messaging.system` carries `messaging.destination.name`, `superfield.messaging.attempt` (the attempt number, from 1) and `superfield.messaging.enqueue_delay_ms` (enqueue to start).

## HTTP spans

A span with `http.request.method` carries `http.route`, the template such as `/users/:id`, never the raw path (`unmatched` when no route matched), and `http.response.status_code`. The checker fails a route with an id-like segment.

## Client-tier spans

A span whose resource has `melt.tier` of `client` carries `superfield.client.page` (the page or component) and `superfield.client.action` (the user action name). It uses the trace id the server received, so one trace crosses the tier.

## Logs

Every log line has a severity, a short stable `event` name, and `trace_id` with `span_id` whenever a span is active. `melt_telemetry::logline::LogLine` builds them: it takes the current `TraceContext` and fills both ids, and it adds the resource attributes. It replaced the free-form `log_line`. It prints `event` first, then `severity`, the trace ids, the resource attributes, and the fields in the order given, and it writes that order out key by key. No Melt library crate enables serde_json's `preserve_order`, because Cargo would turn it on for every crate in a consumer's build and change JSON key order there. `scripts/check-melt-preserve-order.sh` fails if one does. An ERROR line carries what an error span carries. `check_log` fails a span id with no trace id, a missing `event`, and a missing resource attribute.

## Worker rows

A row a worker exports through `worker.telemetry` carries `melt.worker.id`, `melt.worker.incarnation` (`none` for a polling worker) and `melt.worker.agent_type` in its resource, with `tenant.id`. The API server sets all four from the worker's enrolled binding. A worker cannot set them. See [telemetry.md](telemetry.md), Workers.

## FastEnv runtime signals

`fastenv` (`crates/fastenv/src/runtime_telemetry.rs`) emits these for one incarnation. Every row carries `fastenv.principal`, `fastenv.incarnation`, `fastenv.tier` and `fastenv.service` from enrollment. A caller cannot set them, nor any resource key, nor a key that names a destination.

| Signal | Kind | Meaning |
| --- | --- | --- |
| `runtime.started`, `runtime.stopped` | log | Lifecycle. `fastenv.stop.cause` is `requested`, `deadline`, `oom_kill`, `exit_<code>` or `unknown`. |
| `admission.refused` | log (WARN) | `fastenv.refusal.field` and `fastenv.refusal.capability`. |
| `fastenv.runtime.usage` | span | Cgroup usage. A file that was unreadable is named in `container.usage.missing`. |
| `container.cpu.usage_usec`, `container.memory.peak_bytes`, `container.memory.oom_kills`, `container.io.read_bytes`, `container.io.write_bytes`, `container.pids.peak` | gauge | Only for a file that was readable. Never a zero for a missing file. |
| `fastenv.start.duration` | gauge, `s` | The native launcher's clone to entrypoint exec only. Nothing else may use the name. |
| `fastenv.docker.<stat>` | gauge | A Docker engine statistic, from a closed list. Never a start duration. |
| `fastenv.telemetry.dropped` | gauge | Rows dropped by the bounded exporter: queue full, failed batch, or stop. |

## The checker

`check_span(&SpanRow) -> Vec<Problem>` and `check_log(&LogRow) -> Vec<Problem>`. An empty list means the row conforms. A `Problem` names the attribute and says `missing` or why it is wrong. `report` joins them into one line for an assertion message.

## Conformance of each emitter

| Emitter | Test |
| --- | --- |
| `anomaly` | `anomaly::conventions` unit tests (a conforming span, each missing attribute, a literal in a database summary, an email value, bad names) and `tests/conventions.rs`. |
| `melt-runtime` | `telemetry.rs` unit tests, and every span the `unprivileged.rs` tests collect. |
| `melt-http` | `tests/telemetry.rs`: `Span::to_row` for an ok, an unmatched and a 5xx request. |
| `melt-telemetry` | `logline.rs` unit tests, `tests/logline_conformance.rs` (the `melt-collector` binary's error line), and `tests/runtime_spans.rs` (the spans read back from `episodes`). |

An emitter that is added later adds its own `check_span` call to its tests.
