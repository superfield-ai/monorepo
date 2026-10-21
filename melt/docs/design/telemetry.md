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

### TRACEPARENT

`start` sets `TRACEPARENT` in the workload's environment to the `start` span's context (version 00, the trace id, the `start` span id). A workload that speaks OTLP and reads `TRACEPARENT` makes its spans children of `start`. A `TRACEPARENT` in the spec is replaced. The variable is not stored in the service state file.

### Secrets

No span carries an environment value. The attributes are fixed keys. The only free text is the error message, which can quote a log tail. Before a row reaches the sink, every environment value of the spec (four or more characters, not all digits) is removed from the message, and then `anomaly::scrub::scrub_row` runs over the whole row. The test `a_secret_in_the_manifest_environment_is_in_no_span` fails when both are removed.

### Failure

Telemetry never fails a deploy. The sink call runs under `catch_unwind`, so a panicking sink is ignored. The `anomaly` exporter only queues a row and writes it on its own thread, so a sink that errors, is down, or is slow does not delay the deploy: its batches fail and are retried or dropped there, and are counted in `Exporter::stats`. A sink of another kind must not block in `emit`. If the system has no randomness, a span has no context and is skipped.

### Tests

- `crates/melt-runtime/tests/unprivileged.rs`: the span set, attributes, parents, and `TRACEPARENT` of a deploy, a restart, a rollback, and a stop; a secret in the manifest environment; a failing exporter sink and a panicking sink.
- `crates/melt-telemetry/tests/runtime_spans.rs`: a deploy through the exporter into the `episodes` store, read back whole by `anomaly`'s trace query by trace id, and refused to another tenant.
