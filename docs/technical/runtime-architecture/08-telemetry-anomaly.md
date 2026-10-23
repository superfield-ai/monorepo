# 8. Telemetry, logs, and anomaly

## Attribution and transport

Each component emits its own events through anomaly's conventions, scrub and exporter libraries. fastenv owns lifecycle, resource observations, admission refusals, and relay state. Melt owns deploy decisions and scheduler decisions. flowd owns CI/agent meaning. Programs own application spans. `check_span` and `check_log` validate the emitter's declared schema.

The service derives tenant, project, deployment, service, incarnation and tier from authenticated enrollment and its records. User attributes cannot overwrite them. Callers may supply bounded nonreserved attributes and a syntactically validated W3C parent trace. Trace context is correlation, not authority.

`create` names an enrolled `collector_id`, never an arbitrary endpoint URL. Domain policy resolves it to one admitted destination. Enabling telemetry requires the explicit collector egress grant while the default-egress owner decision remains pending. The runtime injects `TRACEPARENT` and `OTEL_EXPORTER_OTLP_ENDPOINT` from verified state; callers cannot supply conflicting values. The program's endpoint is the namespace-local relay address, while the host exporter uses the operator-controlled destination.

## Signals and budgets

| Signal                                                     | Emitter and meaning                                                                                       |
| ---------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| `fastenv.start.duration`                                   | Native launcher: clone-to-entrypoint-exec only; excludes preparation, queueing, credentials and readiness |
| Lifecycle start/stop and cgroup usage                      | fastenv, tagged with actual incarnation and cause; unknown exits remain unknown                           |
| Deployment prepare-to-ready and queue-to-work measurements | Melt/controller and worker API, including credential activation and app readiness                         |
| Scheduler reserve/start/drain/backoff                      | Melt, with controller epoch and reservation ID                                                            |
| CI/agent step                                              | flowd, with provider/profile and evidence status                                                          |
| Application spans/logs                                     | Program, correlated to the active incarnation and task attempt                                            |

New metric names beyond existing `anomaly::conventions` must be added there by their owning implementation feature. The Docker adapter emits the same generic deployment measurements and source-labeled Docker stats; it never fabricates `fastenv.start.duration`. A conformance profile specifies which signals it requires.

Telemetry export uses bounded queues and a nonblocking enqueue path. A full queue drops ordinary telemetry with explicit counters; a failed sink cannot block start or stop indefinitely. Sampler shutdown cancels bounded reads and exporter work before join; no unbounded network write can hold process cleanup. Security and lifecycle journal records are not best-effort telemetry and retain chapter 4's durability rules.

## Log capture, detection, and public redaction

Log bytes have `(incarnation, segment, raw_offset)` identity. Capture goes to a bounded, access-controlled spool readable only by the runtime and the enrolled monitor. The monitor scans the raw stream with overlap/state across chunks and rotation, durably writes its cursor and any incident before acknowledgment, and requests attributable CCSD denial. No raw-log access is granted through the ordinary `logs` API.

Public output is redacted before publication into a separate bounded stream with its own segment/offset space. Raw and redacted offsets are not interchangeable because redaction changes byte lengths. In monitored proxy mode a chunk is published only after monitor acknowledgment and redaction; deletion of its raw segment waits until the relevant cursor is durable. An encoded/split credential fixture must be detectable even when its public representation is removed. Durable detection receipts let restart replay safely without losing incidents.

If the monitor is unavailable, the required-monitor profile stops activation of new credentialed work and denies existing credential use through CCSD's monitored-source policy. Bounded capture may backpressure until the workload is stopped; it cannot silently discard unscanned bytes and still report monitoring coverage. Cleanup/termination always remains possible. Local-app profiles that permit unmonitored output declare that gap, and may drop/rotate output with explicit gap records. Raw spool storage and monitor CPU are charged to the admitted workload/domain budget.

This changes a real trust boundary: runtime log capture sees secrets an application prints. CCSD's monitor adapter and protected spool are prerequisites for a monitored-container claim; anomaly scrubbing alone does not implement leak response. Restored cursors are checked against segment generation so a rotated or reused file cannot be mistaken for old content.

## Efficiency evidence

Seven cgroup file reads describe one sample pass, not its total cost. Record sampler interval, threads/processes, relay and monitor costs, serialization, exporter queue memory, dropped samples, collector CPU/storage, and worker API traffic. Report per-workload and shared overhead separately. Benchmarks use an independent local clock as well as exported measurements so lost telemetry cannot make a slow or failed start disappear from the latency distribution.

## Canonical destination

Metric names belong to anomaly conventions. Runtime capture/sampling belongs to fastenv, monitoring and incident state to CCSD, and deployment/scheduler measurements to Melt. Their implementation features update `melt/docs/design/telemetry-conventions.md` and the product design documents together.
