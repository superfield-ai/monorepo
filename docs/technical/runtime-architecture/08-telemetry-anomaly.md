# 8. Telemetry: fastenv emits what it owns, through anomaly

## The rule

Each side emits what it owns, through anomaly's library, in anomaly's names. The names come from `anomaly::conventions`, and every emitter runs `check_span` or `check_log` on what it sends.

## Today

Both sides already link `anomaly`. fastenv emits one span per job step with anomaly's exporter and scrub. `melt-runtime` emits lifecycle spans and samples cgroup gauges. The move keeps that split and settles who emits what.

## Who emits what

| Signal                                                                                                                                                                                     | Emitter                         | Why                                                                                           |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------- | --------------------------------------------------------------------------------------------- |
| `fastenv.container.start`, `fastenv.container.stop`, with the usage summary (`container.cpu.usage_usec`, `container.memory.peak_bytes`, OOM kills, exit code) and `fastenv.start.duration` | the fastenv service             | it owns the cgroup and the clock around `clone` and `execve`                                  |
| `container.cpu.utilization`, `container.memory.usage`, and the other gauges, on `sample_interval`                                                                                          | the fastenv service             | the sampler moves with `usage.rs`. An idle worker type has no container, so it has no sampler |
| `melt.runtime.deploy`, `melt.deploy.step`, `melt.scheduler.scale`, `melt.scheduler.start`, `melt.scheduler.idle_stop`                                                                      | `melt-runtime`                  | the deploy and the scheduling decision are melt's                                             |
| `forge.ci.step`, `forge.agent.run`                                                                                                                                                         | flowd                           | the job's meaning is ctl's                                                                    |
| the program's own spans and logs                                                                                                                                                           | the container                   | nests under the start span through `TRACEPARENT`                                              |
| `system.*` host gauges                                                                                                                                                                     | `melt-collector`'s host sampler | unchanged                                                                                     |

## How the pieces join

- **Trace context.** The caller puts a W3C `traceparent` in `create`. fastenv's start span is its child. The container gets `TRACEPARENT` with the start span as parent. That is the one variable a container gets that the caller did not name.
- **Resource attributes.** fastenv fills `container.id`, `host.name`, and the tier. The caller fills `tenant.id`, `project`, `service.name`, and `deployment.id` in `create`. fastenv copies them onto every span and gauge it emits. The five names an operator queries by are the same on fastenv's gauges, melt's spans, and the program's logs.
- **Endpoint.** `create` names the OTLP endpoint. fastenv sends its own spans there and sets `OTEL_EXPORTER_OTLP_ENDPOINT` in the container to the same value. Nothing is read from the host environment.
- **Reaching the collector.** A container's network is loopback only. anomaly's receiver is HTTP over TCP. So the default `network.egress` of every `create` is `["collector"]`: exactly one destination, the domain's collector. Everything else stays denied. anomaly does not change. The owner must confirm this default.
- **Scrub.** fastenv runs `anomaly::scrub` on its spans and on the `logs` stream before any reader sees it. CCSD's log monitor reads that same scrubbed stream (chapter 7).
- **Bounds.** A failing sink never fails or slows a start or a stop. The sampler is dropped before the container is stopped and joins its thread, so no point arrives after stop. One pass reads seven small files.
- **Record.** The run record carries `trace_id`.

## The efficiency bench reads production signals

The cold-start bench in chapter 11 reads `fastenv.start.duration` from the start span. The numbers in chapter 1 come from the same signal production reports, so a regression in the field looks exactly like a regression on the bench.

## On the Docker provider

It emits melt's spans only. It owns no cgroup, so `melt-runtime` reads `docker stats` for the gauges and marks them `superfield.source=docker`.

## Where this chapter's facts will live

`melt/docs/design/telemetry-conventions.md` and `anomaly::conventions` for the names. `melt/docs/design/telemetry.md` section "The runtime" moves to `crates/fastenv/docs/` with the sampler.
