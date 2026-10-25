# The fastenv service seam

Status: version 0 (the `fork`, `exec`, `diff` and `du` operations below) is
implemented in `crates/fastenv/src/service.rs`, feature `fastenv-service-seam`.
Version 1, the general runtime contract in "Runtime contract, version 1" at the
end of this document, is designed and **not implemented** as a service. Its
`Backend` interface and client are implemented by `fastenv-backend-trait`. Only
the "Implementation state of the interface" table in that section is a
statement about code.

The seam is a wire contract on a unix socket, so a caller in any language can
speak it. Under the owner's confirmed 23 October 2026 direction
(`prd.md` section 0, `melt/docs/decisions.md`), `melt-runtime` links fastenv's
library, and the library's `Native` backend is a client of this socket.
Platform and other callers may still speak the socket directly. ctl runs the
`fastenv` binary as a child process and links no fastenv crate. The older
sentence that Platform and Melt link no fastenv crate is withdrawn for Melt.
The melt to fastenv entry in `scripts/product-deps.toml` landed with feature
`fastenv-backend-trait`. `melt-runtime` links the library for the `Backend`
interface and `LocalProvider`. No `Native` provider exists yet, because no
fastenv server speaks version 1.

## Transport

`fastenv serve [--socket PATH]` listens on a unix socket. The default is
`<root>/service/fastenv.sock`. The socket is mode 0600, so only the owner
connects. A connection carries any number of requests. Each request is one
line of JSON. Each reply is one line of JSON, in order. `exec` blocks its
connection until the task ends, so a caller opens one connection per task.

## Replies

```json
{"ok": true, "result": {}}
{"ok": false, "error": {"kind": "refused", "message": "..."}}
```

| kind          | Meaning                                                       |
| ------------- | ------------------------------------------------------------- |
| `bad_request` | The line is not a request, or a name or command is malformed. |
| `refused`     | fastenv will not do it, and says why by name. Nothing ran.    |
| `not_found`   | The fork does not exist.                                      |
| `failed`      | The request was valid and the operation failed.               |

## Operations

`fork` starts a task workspace from a supported agent CLI image.

```json
{ "op": "fork", "cli": "claude", "name": "task-1", "quota_bytes": null }
```

`name` is 1 to 64 of `[A-Za-z0-9_-]`. The reply result is `{"fork", "image"}`.

`exec` runs a command in the fork. Every limit below is required.

```json
{
  "op": "exec",
  "fork": "task-1",
  "command": ["agent", "--task"],
  "limits": {
    "memory_bytes": 536870912,
    "cpu_seconds": 600,
    "wall_clock_secs": 900,
    "disk_bytes": 1073741824,
    "cpus": 2.0,
    "pids": 256
  }
}
```

`cpus` and `pids` are optional throttles. The result is `{"exit_code",
"stopped"}`. `stopped` is `null` when the task ended on its own. When
fastenv stopped it, `stopped` is `{"reason": {"limit": ...}, "message": ...}`.
`limit` is one of `wall-clock`, `cpu-time`, `memory`, `disk`. A stopped task
has its whole cgroup killed. A request without every limit is `refused`.
A host without the fastenv host grant is `refused` with the grant text
of `fastenv probe`. There is no weaker mode.

`diff` lists what the task changed.

```json
{ "op": "diff", "fork": "task-1" }
```

The result is `{"changes": [{"path", "change_type"}]}`. `change_type` is
`added`, `modified`, or `deleted`. Paths under `workspace/` are the task's
artifacts. Other paths are changes to the image's root layer.

`du` reports disk use: `usage_bytes` (root layer), `workspace_bytes`,
`total_bytes`, and the quota fields of `fastenv du`.

## Trace context

`fork`, `exec`, and `diff` accept an optional `trace` object:
`{ "traceparent": "00-<trace>-<span>-01", "run_id": "...", "tenant": "...", "repository": "..." }`.
With it the operation emits one span (job contract, "Trace context" in
[redesign-architecture.md](redesign-architecture.md) section 4), and an `exec`
job sees `TRACEPARENT`. A malformed `trace` is ignored. The reply never changes
when the sink is down. The sink is `FASTENV_OTLP_ENDPOINT` of the serving
process.

## Limits

| Limit             | How it is enforced                                                            |
| ----------------- | ----------------------------------------------------------------------------- |
| `memory_bytes`    | `memory.max` with `memory.swap.max` 0. An `oom_kill` event reports `memory`.  |
| `cpu_seconds`     | A CPU-time budget read from the run cgroup's `cpu.stat`. Over it, `cpu-time`. |
| `wall_clock_secs` | A timer from task start. Over it, `wall-clock`.                               |
| `disk_bytes`      | The bytes in the fork's upper layer plus its workspace, polled. `disk`.       |

Memory is a kernel limit. The other three are watched by the service every
10 ms to 100 ms, so a task may pass a limit by that margin before it dies.
Disk is polled, so a task can write past `disk_bytes` between two polls.

## Supported agent CLI images

The operator lists them in `<root>/service/agent-images.json`:

```json
{ "claude": "anthropic/claude-cli@sha256:<64 hex>" }
```

An image is pinned by digest. A tag is `failed`. The image must already be in
fastenv's local store under the key `sha256-<hex>` (`fastenv build-base`).
The image must hold the mount points `/proc`, `/dev`, `/tmp`, and
`/workspace`, because the root is read-only and fastenv-ns creates none.

When the node registry is off, or the digest is not in the store, `fork` is
`refused` with the section 5 text of
[redesign-architecture.md](redesign-architecture.md): fastenv does not pull
from upstream, does not resolve a tag, and does not ask docker.

## Not in this seam

- Pulling an image from the node registry at `127.0.0.1:5005`. No pull code
  exists, so only a stored digest runs. This is the gap named in section 5.
- Streaming the task's stdout and stderr. A task's artifacts are its
  workspace. Read them with `diff` and the workspace directory.
- Egress. A task has loopback only (I-3).
- Task policy and pricing. Those are Platform's.

## Runtime contract, version 1

Designed 25 October 2026 by feature `fastenv-general-runtime-design`. This
section is the canonical, normative summary. The chapters of
[docs/technical/runtime-architecture/](../../../docs/technical/runtime-architecture/README.md)
explain the reasoning. The service is not implemented. Each row names the feature
that implements it, and a row is not a capability claim until that feature
merges with executed evidence.

Version 1 is a new negotiated interface. Feature `fastenv-backend-trait` implements
the interface, not the service: `fastenv::backend` (`crates/fastenv/src/backend.rs`)
holds `Backend`, the typed identities, `Mutation`, `Operation`, `Capabilities`,
`Refusal`, bounded cancellable streams, `negotiate`, `decode_envelope`, a line
client (`WireBackend`) and the shared adapter vectors (`run_adapter_contract`).
The rows below say which parts that feature covers. A connection negotiates a major
version before any operation. Today's unversioned `fork`, `exec`, `diff` and
`du` requests are version 0 and keep their meaning. Unknown versions and
unknown fields are refused by name.

### Service identities

| Identity             | Form and rule                                                                                            |
| -------------------- | -------------------------------------------------------------------------------------------------------- |
| Principal            | Enrolled peer. Tenant and project attributes derive from enrollment, never from a request field          |
| Service              | `(principal_id, deployment_id, service_id)`. Names are labels, never authority                           |
| Generation           | Monotonic per service. `replace` is a compare-and-swap that allocates a new immutable spec               |
| Incarnation          | Fresh UUID per process start. A stopped generation may prepare another incarnation with fresh activation |
| Request and session  | Caller UUID plus canonical body digest, inside a durable client session (24 hour default retry window)   |
| Job token            | Job-scoped signed token. The only grant form (owner decision of 25 October 2026, chapter 9)              |
| Queue task and claim | Separate identifiers owned by `melt-queue`. They never stand in for a service or incarnation identity    |

### Operation states

An operation reports exactly one of `pending`, `succeeded`, `failed` or
`unknown`. `unknown` is never retried automatically and never read as success.
`exec` and `signal` are not idempotent, so a crash after an external effect
leaves `unknown` until a caller resolves it or abandons it with an audit
record.

A process incarnation moves through these lifecycle states:

```text
created -> preparing -> prepared -> activating -> running -> stopping -> exited -> removed
                       |               |             |
                       +---- failed / uncertain ----+
```

Health (`starting`, `healthy`, `unhealthy`) is orthogonal to lifecycle. A
successful `activate` means the entrypoint `exec` was observed, not that the
service is ready. A missing process is not a successful exit. A missed exit is
`Exit::Unobserved`, never an invented code.

### Operations

`capabilities`, `pull`, `create`, `bind_resource`, `acquire_controller`,
`renew_controller`, `reserve_replica`, `attest`, `prepare`, `activate`,
`operation`, `replace`, `stop`, `signal`, `exec`, `status`, `list`, `adopt`,
`events`, `logs`, `remove`, `gc`, and the version 0 `fork`, `diff`, `du`. The
semantics are in chapter 4. There is no caller-supplied host command. The
legacy `post_exit` hook is refused. Cleanup is a service-owned state machine
with fixed actions.

### Profile schema

A `create` request carries `tier`, `profile` and `credentials.mode`. Each value
below is a versioned acceptance contract. A provider supports a profile only
when every required positive and negative test passes. A correct refusal means
the profile is unsupported.

| Field               | Allowed values                                                                      | Notes                                                                       |
| ------------------- | ----------------------------------------------------------------------------------- | --------------------------------------------------------------------------- |
| `tier`              | `grant`                                                                             | The only native tier. `trusted` is rejected and never accepted              |
| `profile`           | `native-worker`, `native-agent-proxy`, `native-service`, `local-app`, `ci-isolated` | `local-app` is Docker only. `native-agent-proxy` waits for CCSD and storage |
| `credentials.mode`  | `none`, `file`, `ccsd-proxy`                                                        | `ccsd-proxy` is refused until CCSD activation binding exists                |
| `network.egress`    | Names of operator-declared endpoints, for example `queue-api`, `collector`          | Empty unless explicitly granted. Collector egress is never automatic        |
| `limits.disk_bytes` | With a declared `hard` or `observed` capability                                     | `observed` never claims a hard bound                                        |

A request for a tier, profile, mode, field or protocol the provider has not
proven is refused before side effects, naming the field, the reason and the
missing capability. No provider falls back to a weaker one.

### Responsibility boundaries

| Owner                 | Owns                                                                                                                |
| --------------------- | ------------------------------------------------------------------------------------------------------------------- |
| fastenv               | Containment, authorization of its callers, image admission, reservations, process lifecycle, network relays, events |
| Melt (`melt-runtime`) | Deployment intent, health policy, rollout and rollback, worker scheduling, credential orchestration                 |
| CCSD                  | Credential authorization. A runtime start is never a credential grant                                               |
| ctl (flowd)           | CI and agent intent and evidence. A peer client of fastenv, not a library inside any runtime binary                 |
| Platform              | Tenant and product policy                                                                                           |
| anomaly               | Telemetry conventions and detection. fastenv emits through it                                                       |

fastenv owns observed container state. Melt owns desired deployments. Their
records share the immutable incarnation ID, and neither substitutes its own
observation for the other's acknowledged state.

### Rootless scope

Native core preserves RL-1 through RL-9 in `prd.md` section 0.1. It never runs
as host root. There is no native root tier and no native root fallback. Melt's
existing root mode is not moved into core. Any privileged feature needs a
separate `fastenv-ext-*` design and approval.

### Implementation state of the interface

Evidence is the unit and integration tests of `fastenv-backend-trait`
(`crates/fastenv/tests/backend.rs`, `melt/crates/melt-runtime/tests/provider_conformance.rs`).
They run against a test double and the migration provider. No fastenv server and
no container ran for them.

| Part                                                       | State                                                                                                                        |
| ---------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| Version negotiation, unknown version and field refusal     | Implemented in `backend.rs`. A request naming `principal_id` or any other unknown field is refused by name                   |
| Frame bound (1 MiB)                                        | Implemented for the decoder and the line client. The 64 connection and 16 stream per principal bounds belong to the server   |
| Request digest, changed-body refusal, session retry window | Client side and the `LocalProvider` record. A durable server journal is not implemented                                      |
| `unknown` for a lost reply, a mismatched reply, no resend  | Implemented in `WireBackend`. A request never written is `NotSent`, the only safe retry                                      |
| Bounded, cancellable streams with an explicit gap          | Implemented as `Stream` and `StreamSender`. `WireBackend` has no streaming transport, so its `events` and `logs` are refused |
| Capability and refusal matrix                              | `Capabilities::admit` refuses by field, reason and missing capability. See the table below                                   |
| `Native` provider, `Docker` provider                       | Not implemented                                                                                                              |
| `LocalProvider` (`melt-runtime`)                           | Implemented for `stop`, `snapshot` and a log tail. No tier, no profile, no generations, no events, no durable operations     |

### Capability and refusal matrix

`Capabilities::admit` runs first in every adapter, before any side effect.

| Request field         | Refused when                                                       | Field named           | Missing capability named |
| --------------------- | ------------------------------------------------------------------ | --------------------- | ------------------------ |
| `protocol`            | The version is not in `protocol_versions`                          | `protocol`            | `protocol-version`       |
| `op`                  | The provider does not list the mutation                            | `op`                  | `op:<name>`              |
| `incarnation`         | `activate`, `stop`, `signal`, `exec` or `remove` names none        | `incarnation`         | none                     |
| `expected_generation` | The provider keeps no generations                                  | `expected_generation` | `generations`            |
| `tier`                | `trusted` (always), or any tier the provider does not list         | `tier`                | `tier:<name>`            |
| `profile`             | The provider does not list it                                      | `profile`             | `profile:<name>`         |
| `credentials.mode`    | The provider does not list it, including `ccsd-proxy` today        | `credentials.mode`    | `credentials:<mode>`     |
| `network.egress`      | A name the provider has not declared. The collector is never added | `network.egress`      | `egress:<name>`          |
| `limits.disk_bytes`   | The provider declares neither `hard` nor `observed`                | `limits.disk_bytes`   | `disk`                   |
| `image.digest`        | Not `sha256:` and 64 hex characters                                | `image.digest`        | none                     |

An adapter reports the tiers, profiles and modes it has passed. An empty list is
a valid report. `LocalProvider` reports empty lists because the launcher has a
root tier and the contract has none.

### Owner decision state

| Decision                    | State                                                                                                                                                                                                |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Collector egress            | Decided 25 October 2026: always explicitly granted, never automatic (chapter 8)                                                                                                                      |
| Socket grant form           | Decided 25 October 2026: job-scoped signed tokens, per-connection capabilities rejected (chapter 9)                                                                                                  |
| `trusted` tier              | Decided 25 October 2026: rejected (`prd.md` section 0). The Docker backend is the supported alternative                                                                                              |
| Sibling placement           | **Open.** Bounded siblings versus native nested scopes is undecided. Native nesting is in the design (`prd.md`, nesting paper)                                                                       |
| ctl agent runtime migration | Decided 25 October 2026: allowed only after CI parity. Docker stays the default. It needs its own explicit operator switch, and a request before the conditions hold is refused by name (chapter 10) |

This contract does not decide the open item. Features that depend on it wait
for its recorded canonical answer. Independent contract work can proceed.

### CCSD baseline

CCSD implements four operations today: `Ping`, `KeyCreate`, `KeyInspect` and
`KeySign` (`ccsd/crates/protocol`, `ccsd/crates/core/src/keys.rs`). They serve
proof of possession with a local peer identity. Workload leases, execution
proxies, activation binding, provider adapters and container-log monitoring are
not implemented. `credentials.mode: ccsd-proxy` is therefore refused. Features
reuse these key operations and do not rebuild them. The replies are `Pong`,
`KeyInfo`, `Signature` and `Error`.
