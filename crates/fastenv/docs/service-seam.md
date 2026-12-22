# The fastenv service seam

Status: version 0 (the `fork`, `exec`, `diff` and `du` operations below) is
implemented in `crates/fastenv/src/service/v0.rs`, feature `fastenv-service-seam`.
It is built only with the non-default cargo feature `redesign-pending`
([architecture.md](architecture.md) section 13). Its consumer is Stage 4 item 2,
milestone M6.
Version 1, the general runtime contract in "Runtime contract, version 1" at the
end of this document, is served for a bounded set of operations:
`fastenv-wire-lifecycle-server` implements `capabilities`, `create`, `prepare`,
`activate`, `status`, `operation`, `stop` and `remove` as a server, and
`fastenv-native-server-replace` adds `replace`
(`crates/fastenv/src/wire_server.rs`, `service::serve_v1`), behind the socket
grant, on the durable journal, the admission ledger, a real cgroup and the
prepare barrier. `fastenv-wire-event-log-streams` adds its two reads,
`events` and `logs`, as bounded cancellable streams on a connection of their
own (`crates/fastenv/src/wire_streams.rs`), scoped by the authenticated
principal and the journal's record of what it owns. Everything else in the
contract is still designed and not
served. See "The version 1 lifecycle server, as implemented", "`replace`, as
implemented" and "The wire event and log streams, as implemented". Its
`Backend` interface and client are implemented by `fastenv-backend-trait`. Its
durable journal and restart recovery are implemented as libraries by
`fastenv-runtime-journal-recovery`. The socket grant (job-scoped signed
tokens) is implemented as a library and as a gated connection by
`fastenv-socket-grant`. The authorized layer cache (authorize, pin, bounded safe
expansion, verified immutable trees, crash-safe GC) is implemented as a library
by `fastenv-registry-authorized-cache`, against a local trait. The version 1
server runs it at `prepare`, over the node registry ("The node registry pull,
as implemented") or the descriptor transport. Its live source
over the authorized registry descriptor transport, and the mapping from a
verified job or controller enrollment to a registry grant, are implemented as a
library by `fastenv-registry-live-source`
(`crates/fastenv/src/registry_source.rs`); the installed transport host was not
on `PATH` where that evidence ran, so its live half is declared as a run-time
skip. The profile-level conformance
suite and its self-validation are implemented by
`fastenv-runtime-conformance`. Atomic admission reservations, durable volume
ownership with fenced writer attachment, and the cgroup limit semantics are
implemented as libraries by `fastenv-runtime-admission-storage`. The version 1 server calls the journal,
recovery, the socket grant, the admission ledger, the cgroup limits and the
launcher barrier. It serves no `pull` operation: an image is pulled when
`prepare` admits it. Only the
"Implementation state of the interface" table in that section is a statement
about code.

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

`fastenv serve --socket PATH` listens on a unix socket, only when the operator
opts in with `--socket`. There is no default path, and `fastenv serve` binds no
version 0 socket without it. The seam is ungated: it takes no token and puts no
bound on a request line. The socket is mode 0600, so only the owner
connects. A connection carries any number of requests. Each request is one
line of JSON. Each reply is one line of JSON, in order. `exec` blocks its
connection until the task ends, so a caller opens one connection per task.

A default build has no version 0 socket and no `--socket` flag. Its `fastenv
serve` needs `--wire-socket` and `--wire-config`, and serves version 1 only. A
build with the `redesign-pending` feature serves version 0 as above, on
`--socket` only.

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
A walk that fails, such as on a directory the task made mode 000, counts as
over the limit and stops the task as `disk`, never as zero bytes.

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

- Streaming the task's stdout and stderr on the version 0 `fork` path. A version 0 task's artifacts are its
  workspace. Read them with `diff` and the workspace directory: `exec` has no stream. A job on the version 1
  server is different. Its stdout and stderr are captured and read through the version 1 `logs` stream when the
  operator configures a `capture` section ("The job output capture", feature `fastenv-ns-job-output-capture`).
- Egress. A task has loopback only (I-3).
- Task policy and pricing. Those are Platform's.

## Runtime contract, version 1

Designed 25 October 2026 by feature `fastenv-general-runtime-design`. This
section is the canonical, normative summary. The chapters of
[docs/technical/runtime-architecture/](../../../docs/technical/runtime-architecture/README.md)
explain the reasoning. The service is implemented for the bounded set of
operations named in the status paragraph at the top of this document, and for
nothing else. Each row names the feature that implements it, and a row is not a
capability claim until that feature merges with executed evidence.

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

### The client's reply timeout

`backend::UnixTransport` waits for a reply until the server answers or closes, unless it is given `ReadTimeouts`
(`with_read_timeouts`). With them, each exchange has a deadline for the whole reply line: one wait for `prepare`, a
stop's grace (capped at 600 s) plus a margin for `stop`, and one wait for every other call. An exchange that wrote its
line and has no whole reply by then fails with `sent: true` and `no reply within <n> s`, so a mutation is `unknown`.
The transport is then dead: every later exchange fails as not sent until a new connection is dialled, so a late reply
is never read as the answer to another request. Only `melt deploy scheduler` sets the timeouts. Its `prepare` wait is
630 s. An operator `images.max_secs` above 600 can therefore read as `unknown` while the server still prepares.
Streams (`events`, `logs`) keep their own deadlines. Tests: `tests/unix_transport_timeout.rs`.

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
`renew_controller`, `reserve_replica`, `replica_state`, `release_replica`,
`attest`, `prepare`, `activate`, `operation`, `replace`, `stop`, `signal`,
`exec`, `status`, `list`, `adopt`, `events`, `logs`, `remove`, `gc`, and the
version 0 `fork`, `diff`, `du`. The semantics are in chapter 4, and
`replica_state` and `release_replica` are the two the controller family needs
to report a replica's lifecycle state and to acknowledge its cleanup
(chapter 6, "Capacity, idle, and drain"): without them a reservation could
neither hold a draining replica's capacity nor ever be released. There is no caller-supplied host command. The
legacy `post_exit` hook is refused. Cleanup is a service-owned state machine
with fixed actions.

### Profile schema

A `create` request carries `tier`, `profile` and `credentials.mode`. Each value
below is a versioned acceptance contract. A provider supports a profile only
when every required positive and negative test passes. A correct refusal means
the profile is unsupported.

| Field                      | Allowed values                                                                                       | Notes                                                                                                                                                                                                                                                                                                  |
| -------------------------- | ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `tier`                     | `grant`                                                                                              | The only native tier. `trusted` is rejected and never accepted                                                                                                                                                                                                                                         |
| `profile`                  | `native-worker`, `native-agent-proxy`, `native-service`, `native-nested`, `local-app`, `ci-isolated` | `local-app` is Docker only. `native-agent-proxy` waits for CCSD and storage. `native-nested` requires recursive containment, aggregate cgroup accounting, parent-owned lifetime and independent non-escalation enforcement                                                                             |
| `credentials.mode`         | `none`, `file`, `ccsd-proxy`                                                                         | `ccsd-proxy` is served only by a daemon with an enrolled CCSD receipt issuer, as a fail-closed activation gate ("Credential activation, as implemented"). `file` is refused by the native server                                                                                                       |
| `network.egress`           | Names of operator-declared endpoints, for example `queue-api`, `collector`                           | Empty unless explicitly granted. Collector egress is never automatic                                                                                                                                                                                                                                   |
| `limits.disk_bytes`        | With a declared `hard` or `observed` capability                                                      | `observed` never claims a hard bound                                                                                                                                                                                                                                                                   |
| `volumes[].before_service` | A service id of the job's deployment, on a writable mount of a bounded job                           | The setup-job volume hand-over ("The setup-job volume hand-over"). Absent from the encoding when unset                                                                                                                                                                                                 |
| `incarnation_env`          | An environment name, `[A-Z_][A-Z0-9_]*`, not also set in `env`                                       | The provider hands the job the incarnation it allocated at `prepare` under this name. Admitted only with `Capabilities::incarnation_env`, else refused as `incarnation-env`. Absent from the encoding when unset, so older specs keep their digest. Feature `melt-native-provider-typical-app-profile` |
| `image_user`               | `{image_uid, image_gid}`, both non-zero                                                              | The job runs as this identity ("An image identity"). Admitted only with `Capabilities::map_user`, else refused as `map-user`. A zero is refused as `user:root`. Absent from the encoding when unset, so older specs keep their digest. Feature `melt-native-first-initdb-guide-and-image-user`         |

A request for a tier, profile, mode, field or protocol the provider has not
proven is refused before side effects, naming the field, the reason and the
missing capability. No provider falls back to a weaker one.

The version 1 server (`wire_server.rs`) delivers a spec's `env` and `files` to
the job, and declares `incarnation_env`, exactly where its launcher delivers
them. With a launcher that does not, it refuses a spec that sets either field by
name (`env-delivery`, `file-delivery`, `incarnation-env`) before any side
effect. It never accepts a field and drops it. See "Job env and files, as
delivered".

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

| Part                                                               | State                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Version negotiation, unknown version and field refusal             | Implemented in `backend.rs`. A request naming `principal_id` or any other unknown field is refused by name                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| Frame bound (1 MiB)                                                | Implemented for the decoder and the line client. The 64 connection and 16 stream per principal bounds belong to the server                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| Request digest, changed-body refusal, session retry window         | Client side and the `LocalProvider` record. The durable server side is `fastenv::journal`, in the next rows                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Durable journal (`journal.rs`)                                     | Implemented as a library: intent and result fsynced, request dedup, sessions, `unknown`, token revocations. No server calls it                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Generations and incarnations (`journal.rs`)                        | Implemented: immutable generations with compare-and-swap, fresh incarnation IDs, exact-incarnation targeting, stale requests refused                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Events (`journal.rs`)                                              | Implemented: journal-derived, cursors, replay after restart, explicit `gap`, and the scope each event belongs to (`events_scoped`). Retention is a count budget, not 24 hours                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| Restart recovery (`recovery.rs`)                                   | Implemented against a probe trait and the Linux `/proc` and pidfd probe. It adopts, kills or refuses by proven identity                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| Corruption and competing roots                                     | Implemented: a corrupt history, a second daemon on one root, and a journal for another cgroup root are refused                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Domain watchdog (`watchdog.rs`)                                    | Implemented as a library and as a separate process: one locked, epoch-fenced watchdog per domain, fsynced deadline/cgroup enrollment pinned to the journal's process identity, acknowledgment before activation, enforcement through a re-checked pidfd, admission closed and jobs terminated when it is lost, and `unavailable`/`unknown` where a deadline cannot be established. `fastenv watchdog` starts it for a real server and a throwaway server starts its own. See "The independent domain watchdog, as implemented" and "Starting the domain watchdog"                                                                                      |
| Socket grant (`socket_grant.rs`)                                   | Implemented as a library and as `service::serve_gated`: signed job tokens, peer binding, expiry, durable revocation. `fastenv serve` binds no version 0 socket by default, and `delegate_token` and `revoke_token` are deleted. See "Socket grant, as implemented"                                                                                                                                                                                                                                                                                                                                                                                     |
| `unknown` for a lost reply, a mismatched reply, no resend          | Implemented in `WireBackend`. A request never written is `NotSent`, the only safe retry                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| Bounded, cancellable streams with an explicit gap                  | Implemented as `Stream` and `StreamSender`, and served over the socket by `fastenv-wire-event-log-streams`: one connection per stream, durable cursors, explicit retention gaps, authority rechecked for the stream's life, and a slow reader bounded and charged. See "The wire event and log streams, as implemented"                                                                                                                                                                                                                                                                                                                                |
| `events` and `logs` as a server (`wire_streams.rs`)                | Implemented and served: scoped by the authenticated principal and by the journal's record of which service an incarnation belongs to, 16 streams per principal, a ledger charge per stream, cancellation by closing the write half, and the redacted public stream as the only source of a log byte. `events` is advertised by every daemon; `logs` only where a capture spool is configured                                                                                                                                                                                                                                                           |
| Capability and refusal matrix                                      | `Capabilities::admit` refuses by field, reason and missing capability. See the table below                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| Conformance suite (`conformance/`)                                 | Implemented as a library: a shared case catalog, a journal-backed fixture, a report with a verdict, and self-validation. See "Conformance suite, as implemented". It proves no profile and no isolation                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `Native` provider                                                  | The fastenv-side `Native` backend is not implemented. The Melt-side client of the socket (`melt_runtime::native`, feature `melt-runtime-fastenv-provider`) is implemented and run against a test double and `LocalProvider` only. See `melt/docs/design/deploy.md`, "Native deployment client, as implemented"                                                                                                                                                                                                                                                                                                                                         |
| `Docker` provider (`docker.rs`, feature `docker`)                  | Implemented as an optional backend, off by default. A `local-app` subset that it refuses to widen. See "Docker backend, as implemented". It is not grant-tier and not a fallback                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| Layer cache (`layer_cache.rs`)                                     | Implemented as a library: per-call authorization, pin before use, bounded safe unpack, immutable verified trees, crash-safe GC. See "Layer cache, as implemented"                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Live registry source (`registry_source.rs`)                        | Implemented as a library: the `ctl-registry-descriptor-transport` wire protocol with `SCM_RIGHTS` descriptor passing, and the verified enrollment-to-registry grant mapping. The version 1 server calls it at `prepare` when the operator file names `registry_socket`. No `pull` operation calls it. The installed transport host is a declared run-time skip. See "Live registry source, as implemented"                                                                                                                                                                                                                                             |
| Admission ledger (`quota/admission.rs`)                            | Implemented as a library: ancestor-charged atomic reservations, control-plane reserve, cleanup headroom, durable state, crash reconcile, audit. No server calls it. See "Admission and volumes, as implemented"                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| Controller and replica reservations (`reservations.rs`)            | Implemented as a library and served by the version 1 server: durable controller leases, monotonically fenced epochs, atomic worker-type and ancestry-budget replica reservations, restart expiry with preserved reservations, and release only after reconciled cleanup. See "The controller and replica reservations, as implemented"                                                                                                                                                                                                                                                                                                                 |
| Volumes (`quota/volume.rs`)                                        | Implemented as a library: owner, byte and inode budget, retain policy, compare-and-swap fenced exclusive writer. Fenced against conflicting writers.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Cgroup limit semantics (`run_cgroup.rs`)                           | Implemented: read-only controller check, group OOM policy, throttle, OOM and refused-fork events. Ran on a real cgroup v2 subtree                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Storage quota & bounds (`quota/`, `fastenv-runtime-storage-quota`) | Implemented: synchronous ENOSPC byte/inode bounds via rootless user-namespace tmpfs, static prjquota assignment, three-domain storage accounting (writable layers, persistent volumes, capture spools), admission capability reporting, and hostile-writer profile refusal. See `scout/storage-bound-feasibility.md` and `tests/runtime_storage_quota.rs`.                                                                                                                                                                                                                                                                                             |
| `LocalProvider` (`melt-runtime`)                                   | Implemented for `stop`, `snapshot` and a log tail. No tier, no profile, no generations, no events, no durable operations                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| Launcher moved from Melt (`launcher/`)                             | Implemented as a library and in fastenv-ns: the seccomp allow list, Landlock policy builder, health contract and cgroup sampler moved from `melt-runtime`, the image-to-host mapping (`launcher::mapping`) and the prepare barrier (`launcher::barrier`, `fastenv-ns run --barrier`). No server calls them. See "Launcher moved from Melt, as implemented"                                                                                                                                                                                                                                                                                             |
| I-5 payload denial run (`ns/i5_run.rs`)                            | Implemented and executed at fixture tier: the job seccomp filter installed in a real payload, every denylisted call refused, the x32 ABI killed, ordinary syscalls and programs still working, a positive control outside the filter, and a dropped-restriction defeat run. It is advisory component evidence and proves no profile and no tier; the grant-tier run (`tests/grant_host.rs`) is outstanding. See "The I-5 payload denial run, as implemented"                                                                                                                                                                                           |
| Log pipeline (`log_pipeline.rs`, `log_pipeline/detect.rs`)         | Implemented as a library: bounded raw capture on `0600` files under a `0700` spool, a privileged monitor subscription whose acknowledgment is earned by the digest of the raw bytes it was served, a separately addressed redacted public stream, explicit gap records, required-monitor fail-closed and cleanup headroom. `fastenv-wire-event-log-streams` wires it into the version 1 server: a configured daemon captures its jobs' output and serves the redacted stream as `logs`, while the raw spool stays reachable only through the monitor enrollment. See "The log pipeline, as implemented". Developer-host evidence; it proves no profile |

### Journal and recovery, as implemented

`crates/fastenv/src/journal.rs` and `crates/fastenv/src/recovery.rs` implement
the "State and recovery" rules of chapter 4. Evidence is
`crates/fastenv/tests/runtime_journal.rs`. It ran against a fake host process
table, and against real child processes through the Linux probe. It ran no
container and no fastenv server, and it is developer-host (advisory) evidence.

Journal rules:

- The log is append-only and hash-chained, one record per line, fsynced per
  record. A final record with no newline is dropped. A record that fails its
  checksum, a gap, a reorder, or a damaged snapshot refuses the journal as
  corrupt. A second process on the same root is refused by an exclusive lock.
  A journal opened under another cgroup root is refused. A same-uid rollback of
  the log tail is not detected, because that uid is inside the trust boundary
  (chapter 9).
- `begin` journals intent before any effect and returns `Fresh` once. A repeat
  of the request returns the stored operation. A changed body, a request ID of
  another session, a session of another principal, a closed session, an
  expired session (24 hours from open), and an unseen session are refused. A
  client that outlives the window opens a new session before then, as
  `melt deploy scheduler` does (`melt/docs/design/scheduler.md`, "The provider
  session and reply timeouts"). An operation is read by principal and request
  ID, so a request of an earlier session stays readable.
  Terminal results are dropped by `prune` after the retry window. Unknown and
  pending operations are kept.
- `complete` journals the result, and the lifecycle move that goes with it, in
  one fsync. A ticket completes once.
- A restart turns every operation that has intent and no result into
  `unknown`, whatever the operation is. An unknown operation is never driven
  again under its request ID. A caller resolves it with an actor and a note, or
  abandons it. A new effect needs a new request ID.
- A mutation of a process must name an incarnation that belongs to the same
  principal and scope, in a lifecycle state that takes the operation. A name
  alone, another scope, a stale `expected_generation`, an exited incarnation,
  and a second live incarnation of one generation are refused. `replace` is
  compare-and-swap, and the check runs again when the generation is allocated.
  An incarnation ID is never reused. A spec digest is stored once per
  generation and never rewritten.
- Activation needs a durable process identity (boot ID, PID, start time, and a
  cgroup that ends with `inc-<incarnation>`). The `Activating` move needs it.
- A refusal that is an authority failure writes a `denial` record under the
  presenting principal, with the reason and no request body. After 256 per
  principal per boot only a counter moves.
- If a record cannot be written, admission is refused. A terminal record may
  spend a reserve file. If that fails, the outcome is kept in memory, reported
  with `durable: false`, and written before the next record. A crash while it
  is only in memory leaves the operation `unknown`.
- Events carry a domain cursor and survive restart. A cursor older than the
  retained events returns `gap { snapshot_revision, earliest_cursor }`. A
  cursor ahead of the head is refused. Retention is a count budget
  (`max_events`). The contract's 24 hour floor is not enforced: under the
  budget an event is kept without limit, and over it the oldest is dropped.
- Token revocations are journaled and acknowledged after fsync. A revocation
  record the disk refuses is held in memory like any terminal record. The token
  reads as revoked from then on, and every `revoke_token` of it answers
  `persistence-failed` until the record is written. This feature stores
  revocations. `fastenv-socket-grant` uses them.

Recovery rules, in `recovery::reconcile`:

- The host boot ID must equal the journal's. A different boot ID on a record
  means the host rebooted: nothing is signalled, an activated incarnation is
  `Exited` with `Unobserved`, and an unactivated one is `Failed`.
- A process is proven only with the same boot ID, the same start time, the
  recorded cgroup, and a pidfd that is checked again after it is opened. A
  PID that fails any part is foreign and is never signalled.
- Proven and never activated (`Created` or `Preparing`): killed through the
  pidfd, `Failed`. Proven and `Prepared` with a durable identity: left prepared
  and pinned, barrier still held. Proven and `Running` or `Stopping`: adopted.
- `Activating` at restart is `Uncertain`, pinned, and left running. The
  contract does not say whether to kill it. This is the conservative state
  choice, listed in "Owner decision state".
- A gone process leaves `Exited` with `Unobserved` or `Failed`. Members left in
  its daemon-owned cgroup are killed by cgroup.
- A cgroup `inc-<uuid>` under the reserved root that the journal does not know,
  or that a finished incarnation left running, is killed. Any other name is
  reported and left alone. A probe error leaves the incarnation `Uncertain`.
- The version 1 server decides again about what the restart left live. See
  "A job never reads running after its process is gone".

### Socket grant, as implemented

`crates/fastenv/src/socket_grant.rs` implements the owner decision of 25
October 2026 (chapter 9, "Socket access and principal assignment") and
`service::serve_gated` puts it in front of the version 0 operations. Evidence is
`crates/fastenv/tests/socket_grant.rs`. It tests fake peers and real OS processes
over real unix socket pairs, including descriptor passing via `SCM_RIGHTS` between
independent processes while the connection creator remains alive. It ran no
container, no namespace launcher and no `fastenv serve`. It is developer-host
(advisory) evidence.

Rules as implemented:

- A token is `fgt1.<service generation>.<hex claims>.<hex HMAC-SHA256>`, the MAC
  from the `hmac` crate and checked in constant time by it. The key
  is 32 random bytes held in memory by one `Authority`, so one service
  generation. The claims are version, token ID, audience (service and
  principal), service generation, incarnation, job, ancestor token IDs, the
  grant, issue time and expiry. A missing or unknown claim fails to parse and is
  refused.
- A connection carries no authority, and neither does its creator. A
  connected descriptor can be passed to another process, so `SO_PEERCRED`
  names only the process that connected. `service::serve_gated` turns on
  `SO_PASSCRED` for the listener before the first accept, so every request byte
  carries the kernel's `SCM_CREDENTIALS` for the process that wrote it.
  `FramedStreamReader` reads them with each line, and the gate pins that sender
  through a pidfd for that line alone (`SenderPeer`). `Conn::admit_sender`
  checks every request line: recovery is complete, the journal takes records,
  the signature, the claims, the sender (uid, pid, start time and cgroup read
  through the pidfd) against the enrollment of the token's principal, the
  enrollment's boot ID against this boot, revocation of the token and of every
  ancestor, the live state of the incarnation, expiry, then the request against
  the grant. Nothing is cached between requests.
- A stream connection never falls back to its creator. `Conn::admit` on a
  connection from `Authority::connect_stream` refuses as `peer-unverifiable`.
  `Authority::connect` is for a caller that supplies the proof of the sender
  itself.
- Descriptor transfer: a live creator that passes its connected descriptor and
  its token to another enrolled process does not authorize that process. The
  gate names the process that sent the line, and refuses it as
  `token-audience-mismatch`. The holder's own requests, expiry, restart and
  descendant revocation behave as before. An authorized process that proxies
  for another at the application level acts under its own identity, and that
  is outside this guarantee.
- Bounded framing: a line is at most `MAX_LINE_BYTES` (1 MiB). A longer line, a
  line whose sender changes before its newline, invalid UTF-8, or a message
  that carries descriptors is refused as `token-invalid`, and the connection
  closes. The gate closes every descriptor it was sent. A read that ends a line
  within the bound and starts the next is not an oversized line.
- A sender the gate cannot pin is refused as `peer-unverifiable`: one that
  exited before the gate read its line, one in a PID namespace the daemon
  cannot see, and bytes written before `SO_PASSCRED` was on.
- Trust in the kernel: a process can claim another PID in `SCM_CREDENTIALS`
  only with `CAP_SYS_ADMIN` over that PID's namespace, and another uid only with
  `CAP_SETUID`. A fastenv job holds no capability
  (`ns::drop_all_capabilities`). A PID reused after its sender exited names a
  process whose start time no enrollment holds.
- Defeat run: in a build with debug assertions,
  `service::serve_gated_connection_with_defeat` with
  `Defeat::SubstituteConnectionPeer` checks the connection creator in place of
  the sender. The transferred-descriptor request is then admitted and reaches
  the service, which shows the sender check is what refuses it.
- Evidence is `crates/fastenv/tests/socket_grant.rs`, module
  `gated_v0_connection`, which runs only with the `redesign-pending` feature:
  `real_processes_direct_token_and_transferred_descriptor_with_defeat`,
  `stale_peer_and_revoked_old_connection_cases`,
  `a_request_from_a_sender_that_exited_before_the_gate_read_it_is_refused`,
  `a_line_whose_sender_changes_midway_is_refused_and_closes_the_connection`,
  `expiry_and_descendant_revocation_hold_for_a_real_holder_on_the_sender_path`,
  `bounded_framing_refuses_oversized_lines`,
  `a_line_of_the_full_bound_pipelined_behind_another_is_admitted` and
  `a_request_that_carries_descriptors_is_refused_and_the_gate_keeps_none`.
- Enrollment is `Authority::enroll`. A sandbox caller is enrolled from the
  durable identity the journal holds for its incarnation. A host controller is
  enrolled from an operator-owned record naming one pinned process. A host uid
  other than the daemon's is refused. One process is one principal.
- Lifetime: default 15 minutes, maximum 60, never past the job deadline or the
  parent token. An explicit lifetime past a cap is refused. The default is
  clamped to it. There is no renewal.
- Revocation: `Authority::revoke` journals the token ID and shuts down every
  open connection that presented the token or a descendant. It succeeds only
  after the fsync. A descendant is refused through its ancestor list, with no
  extra record. `end_job`, `end_job_of` and `retire_incarnation` revoke by job
  and by incarnation. An incarnation the journal shows as exited, failed or
  removed ends its tokens on the next request, whether or not anyone called
  `retire_incarnation`.
- What a revoke guarantees on a full disk (feature
  `fastenv-bulk-revoke-reaches-every-token-on-a-full-disk`): a bulk revoke
  attempts every token it selected. Each is refused by this process from then
  on, and every open connection recorded as having presented it or a descendant
  is closed, whether or not its record is durable. If any record is not durable, the call
  returns `persistence-failed` after the last token was attempted. A repeated
  single or bulk revoke does not succeed while the record of a selected token is
  only in memory. The held records are written by the next journal write that
  the disk accepts, such as a repeat of the revoke. Nothing writes them on a
  timer. A daemon that restarts first loses them. It still refuses every earlier
  token, because its signing key is new. Tests: the `on_a_full_disk` tests and
  `a_revocation_held_in_memory_is_not_success_until_it_is_written` in
  `tests/socket_grant.rs`, and
  `a_revocation_with_no_space_is_held_and_every_repeat_is_refused_until_it_is_written`
  in `tests/runtime_journal.rs`. Defeat run, by hand on 4 December 2026: with
  the early return restored in the bulk loop,
  `end_job_of_on_a_full_disk_revokes_and_disconnects_every_token` fails because
  a token is left unrevoked.
- A revoke holds against a racing request and a racing issue. A request records its
  token on its connection first and reads revocation again after the record. A revoke that
  returned before the record is seen by that read, which closes the connection and refuses
  the request. A revoke that returns after the record closes the connection itself. A bulk
  revoke (`end_job`, `end_job_of`, `retire_incarnation`) announces its selection, waits for
  an issue under way, and then lists its tokens. An issue that matches the selection while
  the revoke runs is refused (`grant-revoked`). An issue that starts after the bulk revoke
  returned succeeds as before. Work a request already completed before the revoke returned
  is not cancelled. `ControllerPlane::enforce` attempts every selected controller and names
  each one whose expiry could not be written.

- Delegation has no wire verb: `delegate_token` and `revoke_token` are deleted.
  `Authority::issue_child` is the library call. A child grant that is not a
  subset of its parent is refused (`grant-wider-than-parent`). It is never
  clamped. A child names an enrolled principal and expires no later than its
  parent. The issue is journaled (`Delegate` record, token ID only) before the
  token is returned. Only the operator or the server revokes a token
  (`Authority::revoke`).
- Budget: `mutation_budget` counts admitted mutations. A mutation is charged to
  the token and every ancestor under one lock, or to none. A charge is not
  refunded when the operation later fails.

- Verbs: one function, `socket_grant::verb_of`, names the verb of a line. The
  gate and the server both call it. A line names exactly one of a top-level `op`
  (version 0), `body.op` or `query`, and a line that carries both a query and a
  body op is refused (field `request`, reason `token-invalid`). Each verb has one
  row in one table (`socket_grant::VERBS`): its name, whether it reads or
  mutates, and what it charges. A mutation is charged to the budget and a read
  is not. The agent volume `create`, `put` and `remove` are mutations. `attest`
  is a read. A verb with no row is `operation-not-granted`. `fork`, `diff` and
  `du` are rows for the version 0 seam only.
- Requests: every operation named in the grant is checked, reads the same as
  mutations. A scope is `(deployment_id, service_id)`. Image, endpoint, mount, tier, profile
  and per-request resource ceilings must each be named in the grant. A resource
  with no ceiling in the grant is refused. A version 0 fork (the
  `redesign-pending` seam through `service::serve_gated`) is owned by the
  principal whose `fork` succeeded. Any other principal, and any fork the gate
  did not see created, is `scope-denied`.
- Refused outright, in any grant: host hooks (`post_exit`, `hooks`,
  `host_command` and the like), host paths (`host_path`, `source`), host
  accounts (`uid`, `user`, `run_as`), reserved attributes (`principal_id`,
  `tenant`, `project`, and the like, also inside `labels`, `attributes`,
  `annotations` and `env`) and the `trusted` tier.
- Three refusals on a connection close it.

Refusal names. The owner decision names `grant-revoked`, `grant-expired` and
`token-audience-mismatch`. The rest are implementation names, chosen as
refusals in the safe direction, and the owner has not ruled on the spelling:

| Reason                                                                                                                          | Refused when                                                                                                         |
| ------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `token-missing`, `token-invalid`                                                                                                | No token, or a token that is malformed, forged, tampered or has a bad claim                                          |
| `token-audience-mismatch`                                                                                                       | Another peer, incarnation, cgroup, boot or service generation presents the token                                     |
| `grant-expired`, `grant-revoked`                                                                                                | Past expiry, or revoked (itself, an ancestor, its job, or a retired incarnation)                                     |
| `recovery-incomplete`, `persistence-failed`                                                                                     | Recovery has not completed, or the journal cannot take a record                                                      |
| `peer-unverifiable`                                                                                                             | The peer is gone or cannot be pinned                                                                                 |
| `operation-not-granted`, `scope-denied`, `scope-required`, `not-granted`                                                        | The grant lacks the operation, the scope, a scope on the request, or a named item                                    |
| `grant-wider-than-parent`, `ttl-invalid`, `budget-exhausted`                                                                    | Delegation or budget rules                                                                                           |
| `token-too-large`                                                                                                               | At issue only: the grant's token would be over the 16 KiB cap ("Replica families and the token cap, as implemented") |
| `host-hook-refused`, `host-path-refused`, `host-account-unauthorized`, `reserved-attribute`, `unsupported-tier`, `not-enrolled` | The refused-outright list, an unenrolled principal, or a foreign host account                                        |

Not implemented by this feature, and not claimed:

- The version 0 seam does not use the gate, and `fastenv serve` does not bind it
  unless `--socket` opts in. The operator socket's verbs issue tokens to a
  long-running `fastenv serve`: `fastenv issue-watcher-token` for CCSD's
  lifecycle watcher ("The watcher token, as implemented"), `fastenv
enroll-controller` and `fastenv run-enrolled` for a recorded controller ("The
  controller enrollment, as implemented" and "The native deploy token, as
  implemented"), and `fastenv grant-job` for one job ("The job grant, as
  implemented"). Every other token is issued by the library
  (`Authority::issue_root`), `service::serve_gated` and the version 1 server
  (`wire_server`).
- Revocation does not terminate a running `exec` or a running descendant. It
  closes the connection and refuses what follows. The "recorded policy for
  running descendants" has no code. The version 1 server serves `exec` now
  ("`exec`, as implemented"): a revoked token's running `exec` runs on inside its
  incarnation's cgroup until it exits or the incarnation is stopped.
- `service::serve_gated` serves no version 1 operation: a gated line that passes
  its gate and is not a version 0 request is `bad_request`. The version 1
  operations are served by `wire_server`, which carries the same gate; the
  version 1 request view of the gate was added by
  `fastenv-wire-lifecycle-server` ("The version 1 lifecycle server, as
  implemented").
- Mount traversal pinning and symlink replacement have no code and no test.
  A request cannot name a host path at all, so there is no host path to
  traverse. Health probe and collector exporter records are not implemented.
- Fork ownership is in memory. After a restart no fork belongs to any
  delegated principal, so it is refused.
- A rate limit across all connections of a principal is not implemented. Only
  the budget and the three-refusal close are.
- A connected descriptor that a token holder passes to another process still
  presents the holder's peer identity, because `SO_PEERCRED` is fixed at connect.
  That process also needs the token. Passing the descriptor alone delegates
  nothing, as the decision says. A holder that also hands over the token has
  delegated by its own act, which no check on the daemon side can tell apart
  from the holder proxying the request.
- Denials are logged by reason through `tracing`. They are not written as
  journal `denial` records.

### Conformance suite, as implemented

`crates/fastenv/src/conformance/` implements the shared suite of chapter 11
("Test the advertised profile"). Evidence is `crates/fastenv/tests/conformance.rs`
and `melt/crates/melt-runtime/tests/provider_conformance.rs`. The second file
runs in repository CI (melt-runtime is a CI package, and fastenv is not). All of
it is unprivileged evidence from the uid that ran it: advisory on a developer
host, and never grant-tier proof.

What a run is:

- A `Harness` names one provider and gives the suite its `Backend`. A harness
  may also give fault control: count an effect, lose a reply, kill the daemon at
  a durable boundary, restart, shrink event retention. A case that needs fault
  control and finds none is `not covered`. It is never a pass.
- `run_profile(harness, profile)` runs the cases the profile requires and
  returns a `Report`. The report records the exact provider, backend version,
  tier label, evidence tier, protected flag, host, kernel and architecture, the
  provider's capability set as it reported it, every case with its outcome,
  the counts of assertions and of each outcome, the verdict and the claims.
- The profiles are the six of chapter 5 and `contract-v1-core`, the subset
  that runs today. `contract-v1-core` is not a deployment profile and gives no
  eligibility for one.

Outcomes. They never share a count:

| Outcome               | Meaning                                                                                                                 | Counts as executed |
| --------------------- | ----------------------------------------------------------------------------------------------------------------------- | ------------------ |
| `asserted`            | A positive case ran and every check held                                                                                | Yes                |
| `refusal_verified`    | A negative case: the request was denied before any side effect                                                          | Yes                |
| `refused_unsupported` | The provider does not list the profile or the capability a positive case needs. The profile is unsupported              | No                 |
| `skipped`             | A host prerequisite is absent. The test records itself by name in `FORGE_TEST_SKIP_LOG`, and `ci/skips.tsv` declares it | No                 |
| `not_covered`         | No code exists to test the requirement, or the harness cannot observe it. Names the plan feature that owns it           | No                 |
| `unknown`             | An outcome the case could not learn                                                                                     | No                 |
| `failed`              | A check did not hold                                                                                                    | No                 |

The verdict is `failed` if any case failed. Otherwise it is `unsupported` if any
positive case was refused, with the missing capabilities named. Otherwise it is
`incomplete` if any case was skipped, not covered or unknown. Otherwise it is
`supported`. A provider that does not list a profile gets `refused_unsupported`
for its positive cases without running them, and its refusal cases still run and
pass on their own.

Self-validation, `Report::validate`, re-derives counts, verdict and claims from
the results and rejects a report that overclaims:

| Overclaim                                                   | Rejected when                                                                                                                                             |
| ----------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `TierRelabeled`                                             | The tier label is `grant` without grant evidence, the evidence is above what the provider kind can produce, or the subject is the rejected `trusted` tier |
| `SiblingCountedAsNested`                                    | A peer container or sibling service with a parent name/label claimed as satisfying native recursive containment for `native-nested`                       |
| `GrantProofUnearned`                                        | Grant proof is claimed without a native provider, grant evidence, a protected runner, a grant host and a supported profile                                |
| `CaseMissing`                                               | A case the profile requires is absent, so a missing check would read as a pass (the retry identity case is one)                                           |
| `RefusalCountedAsExecution`                                 | A refusal is recorded as the verified execution of a positive case                                                                                        |
| `CountMismatch`, `VerdictMismatch`, `SupportedWithoutProof` | The counts, verdict or claim differ from what the results give                                                                                            |
| `EmptyAssertion`, `SilentGap`                               | A success asserts nothing, or a skip, gap or refusal carries no reason or owner                                                                           |

Cases that run today, against the fixture and where noted `LocalProvider`:
request identity (duplicate returns the stored operation, a changed body is
refused, a lost reply repeats no effect, an uncertain exec is never run again),
death of the daemon before and after every durable intent and result write
(including a torn write), scope and incarnation targeting, generations and
incarnations, the activation barrier, replay of events across a restart and an
explicit gap, the adapter contract vectors, refusal of unknown wire fields and
host hooks, refusal of an ungranted collector, refusal of an unproven disk bound,
and the pinning of a real child process by start time. Daemon death is the
journal's crash and torn-write fault followed by a reopen from disk. No
operating system process is killed. The real-process cases remain in
`tests/runtime_journal.rs`.

Requirements with no code to test are listed in the catalog with their reason
and owner, and every profile that requires one is `incomplete` at best:

| Case                                               | Profiles                                                 | Owner                               |
| -------------------------------------------------- | -------------------------------------------------------- | ----------------------------------- |
| Grant isolation                                    | the native three, `ci-isolated`                          | `fastenv-seam-services`             |
| Authorization of enrolled principals at a provider | the native three, `ci-isolated`                          | `fastenv-seam-services`             |
| Image admission at the backend                     | all five                                                 | `fastenv-seam-services`             |
| Hard storage quota                                 | every native profile but `native-service`, `ci-isolated` | `fastenv-seam-services`             |
| Group OOM, CPU, pids and observed disk             | all five                                                 | `fastenv-seam-services`             |
| Deadline survives daemon death                     | `native-worker`, `ci-isolated`                           | `fastenv-seam-services`             |
| CCSD activation and proxy-only mode                | `native-agent-proxy`                                     | `fastenv-credential-activation`     |
| Log monitoring and redaction order                 | `native-agent-proxy`                                     | `fastenv-seam-services`             |
| Controller fencing, reservations and drain         | `native-worker`                                          | `melt-scheduler`                    |
| Readiness and ingress                              | `native-service`, `local-app`                            | `melt-runtime-fastenv-provider`     |
| Recursive containment and non-escalation           | `native-nested`                                          | `ctl-nested-containers-via-fastenv` |
| Docker-specific signals (runs, see below)          | `local-app`                                              | `fastenv-docker-backend`            |
| Untrusted CI job confinement                       | `ci-isolated`                                            | `ctl-ci-fastenv-backend`            |
| Process, mount, pin and credential inventories     | all five                                                 | `fastenv-seam-services`             |

Current results. `contract-v1-core` is `supported` for the journal fixture on an
unprivileged developer host, with fixture evidence. `LocalProvider` lists no
profile, so every profile is `unsupported` for it, and its refusal cases pass.
A fixture that lists `native-worker` is `incomplete`, never `supported`. No
provider of `Native` kind exists. The `Docker` backend lists `local-app` and its
report for that profile is `incomplete`, never `supported`, because four required
cases have no code (see "Docker backend, as implemented"). Every run is advisory.

`native-service` at grant tier, 6 November 2026, recorded again after the launcher was reinstalled at
20:49 (feature `fastenv-grant-runs-after-reinstall`, main `958c1bb3`). The `Native` provider ran every
case the catalog requires for `native-service` in one recorded run, at tier `grant`, on an unprotected
developer host (kernel 6.8.0-147-generic, x86_64), with the reinstalled
`/usr/local/libexec/fastenv/fastenv-ns` (sha256 `3ac27b39…a32a2`, features `barrier map-user nest-scope
nest-narrow relay pinned-root relay-datagram release-env relay-probe-reuse`, probe `ok`). The verdict is
`supported`: 23 of 23 required cases executed, 563 assertions, nothing skipped, refused, not covered,
unknown or failed (`tests/native_service_profile.rs`). This run replaces the one recorded earlier that
day by feature `fastenv-native-service-profile-proven`, which named the launcher installed before (features
`barrier`, `relay`, `pinned-root`) and so no longer passes the gate. The evidence is advisory
developer-host evidence, never protected-runner proof: the subject is not `protected`, and the report
claims no grant proof. One harness served every integration the cases need on one server
(`NativeHarness::start_integrated`): fault control, the local registry stand-in, a relay peer, a relay
ingress and health endpoint, operator volumes, and other principals in processes of their own. The
throwaway server started with that recorded run as its profile evidence advertised `native-worker` and
`native-service` ("The native-service profile gate, as implemented"). The defeat runs of the same file
passed on that launcher: the run with `readiness-health-and-ingress` removed is refused `overclaim` and
`case-not-executed`, a forged claim with no run is refused `no-run`, a hand-built run is refused, every
other profile is `not-provable`, and an unreadable evidence file refuses the server. A run recorded on
this host is checked again each time a server opens with it, so it holds only on the boot and the
launcher it names.

`Grant isolation` is the row `fastenv-defeat-run-i5` owns, and it stays a gap.
The I-5 and 5a payload denials, the architecture branch, the ordinary-syscall
case and the dropped-restriction defeat run are executed, but at fixture tier by
`ns::i5_run`, so they say what the filter does and nothing about the grant tier.
Only the `grant_host_*` runs on a protected grant host can close the row, and
none has run ("What the I-5 defeat run recorded" in
[redesign-architecture.md](redesign-architecture.md)).

`Deadline survives daemon death` is the row `fastenv-runtime-watchdog` owns, and
it stays a gap. The watchdog exists and the behaviour the row describes is
executed end to end against real processes
(`crates/fastenv/tests/runtime_watchdog.rs`, "The independent domain watchdog,
as implemented"), but that run is the version 1 server under the cgroup
fixture, not a conformance provider: no provider of `Native` kind serves version
1 through the conformance harness, and the `Docker` backend refuses
`limits.wall_clock_secs` outright. The row closes when a `Native` provider runs
the case, not before.

The skipped case is `host-process-identity-is-pinned`, which needs a readable
procfs and a child process. The two tests of `provider_conformance.rs` that run
it record a skip by name when the host lacks either, and `ci/skips.tsv` declares
both with a reason. The test `every_test_that_can_skip_is_declared` fails if a
test that can skip is not declared. The CI lane has both prerequisites, so no
skip is expected there.

Storage row split, reconciled 5 November 2026 (feature `fastenv-native-service-profile-proven`). The
catalog used to bundle volumes, writer fencing and hard quota into one row,
`storage-volumes-fencing-and-hard-quota`, required by every native profile and
`ci-isolated`. That made `native-service` require a hard quota. Canon does not:
the `native-service` row of
[05-providers.md](../../../docs/technical/runtime-architecture/05-providers.md)
asks for persistent volume fencing, and `quota::check_hostile_writer_admission`
(`crates/fastenv/src/quota.rs`) refuses only the hostile writers,
`native-agent-proxy` and `ci-isolated`, without proven hard bounds (see "Hard
disk bound and storage quota status" below). The row is now two.
`storage-volumes-and-writer-fencing` is required by every native profile and
`ci-isolated`. `storage-hard-quota` is required by every native profile except
`native-service`, and by `ci-isolated`. `native-worker` and `native-nested`
keep the hard quota they required before the split, until their own features
settle it. `storage-hard-quota` stays `not covered`. The fencing row has a body
now (see "Network and volume case bodies, as implemented" below), and a harness
with no volume control still leaves it `not covered`. The split proves nothing by itself.
`crates/fastenv/tests/storage_row_split.rs` holds the catalog to the split,
ties it to `quota::is_hostile_writer_profile`, and runs the defeat runs that
undo it. The foundation contract moved to version 2 because its volume case is
now the fencing row.

### Network and volume case bodies, as implemented

Feature `fastenv-native-service-case-bodies-network-and-volumes`
(`crates/fastenv/src/conformance/cases_network.rs`). Both rows are required by
the native profiles and `ci-isolated`, and need the profile advertised. The
throwaway server advertises only `native-worker` unless it is named a passing recorded run
("The native-service profile gate, as implemented"), so a `native-service` run on any other server
reports both `refused, unsupported: profile:native-service`, never passed.

`storage-volumes-and-writer-fencing`. Volumes are operator configuration, so the
harness provisions one through `conformance::VolumeControl` and reads the
server's own fence record. The `Native` provider implements it over
`wire_server::Config::volumes` when the server has the volumes integration. The
case prepares a writer and checks the fence generation moved by one with that
incarnation as the only writer. It then checks that a contending writer from the
same scope is refused `writer-attached` while the first is live, that a second
prepare and a writer from another scope (`foreign`) attach nothing, that a stop
detaches the writer without moving the fence, and that the next writer is
admitted, advances the fence and activates. A harness with no volume control
leaves the case `not covered`. Result on this developer host at grant tier:
`asserted` for `native-worker` (`crates/fastenv/tests/native_volumes.rs`). The
defeat run removes the fence from the server's store (`VolumeDefeat::NoFencing`),
admits a second writer and the case fails.

`networking-declared-paths-and-denials`. The case asks the server for an
undeclared egress endpoint, a raw peer address, an undeclared ingress endpoint,
a readiness probe on no declared health endpoint and an ungranted collector.
Each must be refused by field and leave no service behind. Every declared
endpoint must be admitted. Completing a path needs traffic from inside the job
and a far end whose record can be read, so it runs only against a harness that
serves `NetworkControl`. `NativeHarness::start_with_relay_peer` (feature
`fastenv-relay-table-in-config`) runs a far end on host loopback, declares it in
the server's relay table as the `database`-class endpoint `conformance-peer`
(job loopback port 15601), and binds the host's `/usr`, `/bin` and libraries so
the job has `/bin/bash`. The case runs a job granted that endpoint: it sends a
fresh token through the relay with bash's own `/dev/tcp` client, reads the far
end's reply and sends it back. The far end's record must hold the token and then
the reply. Result on this developer host at grant tier: `asserted` for
`native-worker` (`crates/fastenv/tests/native_network.rs`). Without
`NetworkControl` the case reports `not covered` with the reason, and with no
relay table the reason names it. Two defeat runs: the same server with the table
dropped reports `not covered` again, and a client that drops each spec's network
in front of the real server admits an undeclared path, so the case fails.

### Readiness and ingress body for Native, as implemented

Feature `fastenv-native-readiness-ingress-body`
(`crates/fastenv/src/conformance/cases_readiness.rs`). The row
`readiness-health-and-ingress` has two bodies. A provider that admits exposure
through the relay (`NetworkAdmission::Relay`, the `Native` server) runs this
one. Every other provider runs the Docker body in `cases.rs`, unchanged: a raw
`127.0.0.1:19090:9090` publish and an exec probe, which `admit_exposure` refuses
under the relay.

The case first asks for an undeclared ingress name, the raw Docker publish, an
exec probe, a probe on a port no health endpoint declares, and an `http` probe
of a path the endpoint does not scope. Each must be refused by field and leave
no service behind. The positive path needs a job server and a declared ingress
to reach it, so it runs only against a harness that serves `IngressControl`.
`NativeHarness::start_with_ingress` declares the ingress `conformance-web` on a
host loopback port free at start and the health endpoint `conformance-health`
scoping `/healthz`, both to job port 15602, and binds the host's `/usr`, `/bin`
and libraries so the job runs the host's `python3` as its server. One job names
the ingress and an `http` probe of `/healthz`: `activate` must report it ready
with a 2xx at that path, and the case must read the job's fresh token through
the ingress from the host. A second job names no ingress and a `tcp` probe of
the same port: `activate` must report it ready from a plain connect, with no
path and status 0, and the ingress must not reach it.

A server with no recorded `native-service` run advertises only `native-worker`, so a `native-service` run there still
reports the row `refused, unsupported: profile:native-service`. The body is
observed with `conformance::run_case_body`, which runs one row's body without
the profile gate and is never a `Report` or a profile claim. Result on this
developer host at grant tier: `asserted`
(`crates/fastenv/tests/native_readiness.rs`). Defeat runs: a job that never
listens is reported not ready by `activate` and the case fails, a client that
drops undeclared ingress names in front of the real server admits one and the
case fails, and a server with no ingress declared reports `not covered` with the
denials that held.

Reconciled per owner confirmation: native nested profile requires recursive
containment and parent-owned lifetime per the confirmed 23 October 2026 requirement;
sibling services are explicitly distinct and never count as native nesting acceptance.
Mechanism feasibility is left to the bounded prototype without weakening RL-1
through RL-9 or payload I-5.

### The native-service profile gate, as implemented

Feature `fastenv-native-service-profile-proven` (`crates/fastenv/src/native_foundation.rs`,
`throwaway.rs`, `conformance/native.rs`). A server advertises `native-service` only on a recorded `Native`
run of that profile that passed. Nothing else makes it advertise the profile.

- The run. `NativeHarness::start_integrated` with `Integrated::native_service()` starts one server with
  every integration the profile's cases need. With the registry and any other integration, the stand-in
  serves one layer that holds what every case's jobs run: `/bin/sh`, `sleep`, `true`, the networking
  case's `/bin/bash`, the limits cases' shell tools (`CATALOG_TOOLS`), the host's `python3` and the
  modules its job server imports, and an empty `/data` for the volumes. A server with its own image
  admission runs only a digest its registry serves, so the workload's image and the identity cases' jobs
  use that digest. The server offers `native-service` as a candidate under trial
  (`throwaway::Hooks::trial_profile`), at start and at every restart, so the catalog runner runs the
  profile's positive cases there. The method line says so. A trial is not evidence.
- The gate. `native_foundation::proven_profile(run, launcher)` passes a run only when the profile is one a
  run can prove (`PROVABLE_PROFILES`, `native-service` only), `Report::validate` finds no overclaim, the
  verdict is `supported`, every case the catalog requires is present and executed, the fastenv-ns receipt
  re-verifies on this boot (`conformance::native::admit`), and the receipt names the launcher the server
  uses. Every other reason is returned by name.
- The server. Two servers take a recorded run (`NativeRun::write_to`) as evidence: the throwaway server,
  through `throwaway::Integrations::profile_evidence`, and `fastenv serve`, through the operator file's
  `profile_evidence` (feature `fastenv-serve-advertises-proven-profiles`). Both check it with the one
  function `wire_serve::proven_profile_evidence(path, launcher)`, which runs the gate against the
  server's own launcher, each time the server opens, and advertise the run's profile only when it
  passes. A run that does not pass refuses the server by name (`profile-evidence`), so it advertises
  nothing from it. `fastenv-throwaway --integrations` and a consumer's JSON integrations file take the
  same field. `tests/serve_profile_evidence.rs` runs the shipped `fastenv serve` with and without the
  evidence, with a `fastenv run-enrolled` helper that admits a native-service `create` as
  `melt deploy plan` does, and the defeat runs (a forged run, a run of another launcher path, a run
  missing a case, an absent path).
- The consumer check. `native_foundation::accept_profiles(advertised, runs, launcher)` refuses each
  advertised profile other than `native-worker` that has no passing run in `runs` (`no-run`), and every
  profile a run cannot prove (`not-provable`). The foundation's own refusal of a server that advertises a
  downstream profile (`accept`) is unchanged: a foundation pass never publishes one.

Defeat runs (`tests/native_service_profile.rs`). The recorded run with one required case removed is
refused for that case, and a server named it as evidence does not start. A server offering
`native-service` with no run is refused `no-run`. A hand-built run with a fixture's results and a forged
receipt is refused for its verdict and its receipt. A run of `native-agent-proxy`, `native-nested` or
`ci-isolated` is refused `not-provable`. An absent evidence file refuses the server.

### Native foundation evidence contract

`conformance::foundation::NATIVE_FOUNDATION` (version 2, `FOUNDATION_CONTRACT_VERSION`) names the fifteen
cases a native foundation pass needs. They cover seven mechanisms: authority, image, lifecycle, resource,
network, volume and recovery. Each case has an open owning feature, held to `ACTIVE_OWNERS`. A merged feature
cannot own a case, so the table above names `fastenv-seam-services` for every foundation gap.

`FoundationContract::refusals` compares a recorded `FoundationRun` (head, base, kernel, profile, subject,
results) with the contract and returns only reasons to refuse. It refuses a provider that is not Native, a
tier below grant, an unprotected runner, an absent grant host, a missing or repeated case, a kind rewritten
from refusal to positive, a refusal recorded as an assertion (or the reverse), a case that was skipped,
not covered, unknown or refused as unsupported, a pass with no assertion, and any claim of
`native-worker`, `native-agent-proxy`, `native-service` or `ci-isolated`. A foundation pass never advertises
those profiles. `downstream_gaps` lists each of their other required cases with its owner.

No Native provider serves version 1, so no run satisfies the contract. The journal fixture runs the matrix
for real and the contract refuses it (`crates/fastenv/tests/native_foundation.rs`). That refusal is the
evidence today.

### Release-profile evidence gate, as implemented

Owner decision, 31 October 2026: protected proof is not required (`docs/engineering-strategy.md` section 4).
Advisory evidence is enough to accept this feature and the consumer cutovers that wait on it. Protected evidence is
optional. A record must still name its true tier.

`conformance::release::RELEASE_GATE` (version 1, `RELEASE_EVIDENCE_VERSION`, `crates/fastenv/src/conformance/release.rs`)
assesses a `ReleaseRecord` against a `ReleaseExpectation` (the exact head and base the consumer cuts over from).
The record carries the commit and base, the label (`Protected`, `Advisory`, `DockerTrusted`), the
`FoundationRun` (provider, tier, host, kernel, per-case outcomes), the coverage receipt (the foundation contract
version it cites and the profiles it claims) and an optional protected runner receipt. `assess` returns a
`ReleaseAssessment`: the true `tier`, a `protected` flag that is true only when a protected label is fully backed,
the required cases the provider did not execute (`unsupported`, never passed) and the `refusals`.

The gate accepts advisory-or-better evidence: a fixture, local launcher, Docker or developer-host record is accepted
at its true tier and is never reported protected. It refuses: a wrong head, a stale base (also when the runner
receipt or the inner run names another commit), a skipped prerequisite, a missing, repeated, failed or relabeled
case, a tier label that does not match the tier, a tier above the provider's ceiling, a protected label that the
evidence does not back (not a Native provider, not grant tier, not a protected run, no grant host, no runner
receipt, a non-`protected` install profile, or a caller sharing the flowd uid), a foundation contract version other
than the current one, a self-granted gate, and any claim of `native-worker`, `native-agent-proxy`, `native-service`
or `ci-isolated`. An empty refusal list is not proof of a workload: it means the record is a truthful record of what
ran.

This is foundation evidence only. Downstream application, CI and credential profiles supply their own workload
evidence and are validated at their own consumer cutover head.

State, 31 October 2026: implemented and tested with a positive control, a real advisory record produced on the
development host (the journal fixture run, accepted at tier fixture, not protected) and defeat runs
(`crates/fastenv/tests/release_evidence.rs`). No Native provider serves version 1, so no record has grant tier. The
optional protected path is in `ctl/docs/technical/ci-sandbox-backends.md`, "Protected runner path (optional)".

### The integrated native foundation, as implemented

`native_foundation` (`crates/fastenv/src/native_foundation.rs`, feature `fastenv-seam-services`) observes a
live `wire_server::Server` and records, for nine integrations, whether the server serves each one. The
result is advisory wiring evidence: it launches nothing and is never grant-tier proof.

| Integration               | Observed wired when                                                    | Wired in                                                                                          |
| ------------------------- | ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `authenticated-client`    | always: `Server::open` builds the socket grant authority               | `serve_connection`                                                                                |
| `authorized-images`       | `Config::images` is set and the launcher mounts a job root             | `do_prepare` admits and pins, `do_activate` rechecks, `release_held` releases                     |
| `lifecycle-journal`       | every served mutation is advertised on a durable journal, generations  | `mutate`                                                                                          |
| `streams`                 | `events` is advertised                                                 | `wire_streams` (`logs` only where a capture spool is configured)                                  |
| `controller-reservations` | an operator replica ceiling exists in `worker_max`                     | `reservations`                                                                                    |
| `network-and-health`      | a relay table declares an ingress or health endpoint                   | `relay`                                                                                           |
| `fenced-volumes`          | `Config::volumes` is set and the launcher mounts volumes               | `attach_volumes` in `do_prepare`, `detach_volumes` only after a confirmed cleanup                 |
| `telemetry`               | `Config::telemetry` is set                                             | `enable_telemetry` in `do_prepare`, `Started` in `do_activate`, `Stopped` and shutdown in release |
| `cleanup`                 | always: `Server::open` reconciles and enrolls deadlines before serving | `recovery::reconcile`                                                                             |

An integration whose configuration is absent is refused as unsupported and never defaulted on.

How the three new integrations behave, all failing closed:

- **Images.** `Server::answer_admitted` passes the gate's `AdmittedAuthority` to `prepare`. The server calls
  `ImageAdmission::admit` before any charge or launch. The one implementation, `LiveImageAdmission`, runs
  `registry_source::Preparation` over the authorized `LayerCache`: the grant is derived from the verified
  authority, the registry is asked on every call (a warm cache is not permission), and the pin is held for
  the incarnation. A refusal fails the incarnation with field `image` and capability `image-admission`, and
  no process is launched. A call with no verified authority (the `answer` entry point) is refused as
  `no-verified-authority`. `do_activate` calls `recheck`, so a tree edited after the pin refuses the
  activation and the held job runs no code. The pin is released on stop, remove, abandon and failure.
- **Volumes.** A spec's `volumes[].name` names an operator volume in `Config::volumes`. A read-only mount
  attaches as a reader and any other as the one exclusive writer. The expected generation is the volume's
  current one, so the fence is the liveness proof of the old writer from the journal: a live, failed or
  uncertain writer refuses the handover. A name with no volume is refused `unknown-volume`, and a daemon
  with no volumes refuses a spec that names one (`volumes-not-served`). `remove` detaches with the journal
  as proof and never deletes data. One writer comes from another scope: the setup job of
  "The setup-job volume hand-over".
- **Telemetry.** `Config::telemetry` names one enrolled collector. The spec never names a destination. An
  incarnation is exported only when its own `network.egress` lists `collector`, which the shared gate admits
  only when the operator's relay table declares a `collector` endpoint. `RuntimeTelemetry` then records
  `Started` at activation, `Stopped` and the shutdown at release, and admission refusals by field.

Owner decision recorded here: the collector an incarnation exports to is the daemon's single configured
`collector_id`. The version 1 spec has no `collector_id` field, and `deny_unknown_fields` keeps it that way.
A per-service collector choice needs a spec change and is not made here.

Not claimed, and the reason:

- The pinned image tree as the job's root and the volume mounts are now implemented as a contract and are
  recorded in "The job's root and volume mounts, as implemented". The kernel mount itself is not observed
  without a grant host.
- The image admission policy revision is an input (`LiveImageAdmission::policy_revision`), as in
  `registry_source`. The registry enrollment is in memory and does not survive a restart.
- The telemetry run drives a launcher that drops the job's relay ends, so no collector connection was
  carried and no row left the process. The sink in the test is in memory.
- Every test uses the cgroup fixture, an in-process registry stand-in and a hand-built `AdmittedAuthority`
  in the shape the gate produces. None is grant-tier proof.

`publish` lists the wired integrations (labeled `advisory`) and the refused ones with reasons. It always
refuses `native-worker`, `native-agent-proxy`, `native-service` and `ci-isolated` by name: their own
features gate them. `accept` returns every reason a foundation cannot be accepted: an integration absent
from the observation, an integration observed unwired, a server that advertises a profile the foundation
never claims, and every refusal of `FoundationContract::refusals` for the recorded run. It never returns
an accepted state. The defeat runs omit one integration at a time and forge profile completeness, and
each fails acceptance (`crates/fastenv/tests/native_seam_services.rs`).

The catalog rows moved to this feature (`networking-declared-paths-and-denials`,
`storage-volumes-and-writer-fencing`, `storage-hard-quota` (one row until the split of 5 November 2026),
`deadline-survives-daemon-death`,
`logs-monitoring-and-redaction-order`) are not passed. Each needs a Native provider run on a protected
grant host, and none exists. `networking-declared-paths-and-denials` and `storage-volumes-and-writer-fencing`
have bodies now ("Network and volume case bodies, as implemented"). The rest stay `not covered`.
`grant-isolation` and `image-admission-at-native-and-ci-backends` moved again, with
`authorization-enrolled-principals`, to `fastenv-native-service-case-bodies-identity`; see "The identity
cases, as implemented". `Server::open` still defaults `profiles` to `native-worker`, which `accept`
refuses as forged completeness until the profile's own feature passes. A server serving the
`contract-v1-core` profile only is what the integration tests use.

### The identity cases, as implemented

Feature `fastenv-native-service-case-bodies-identity` (`crates/fastenv/src/conformance/cases_identity.rs`)
gives bodies to the catalog rows `grant-isolation`, `authorization-enrolled-principals` and
`image-admission-at-native-and-ci-backends`. The gate pins each request line to the process that sent it,
so each other principal is a process of its own: `fastenv-line-client`, started through
`ThrowawayServer::spawn_enrolled` and enrolled as a host controller with the grant the case chooses
(`Harness::identity`). A harness with no such control, such as the journal fixture, reports the three cases
`not covered`.

- `grant-isolation`: two principals, each granted its own service, each run a real job. Neither reads the
  other's service, events or logs, neither stops the other's incarnation or creates in its service, and
  the two jobs share no namespace the launcher made private (the user and mount namespaces are never the
  host's). The I-5 payload denials stay `tests/grant_host.rs` and `acceptance::I5_DEFEAT_RUN`.
- `authorization-enrolled-principals`: an enrolled caller succeeds within its scope. A missing, forged or
  copied token, an unenrolled principal, a wider child grant, an expired grant, a foreign incarnation and
  an event stream outside the scope are each denied by name.
- `image-admission-at-native-and-ci-backends`: the gate admits only the pinned digest the grant names. Four
  unpinned forms, an ungranted digest and a digest another grant has warmed are refused. The server's own
  admission needs an authorized registry descriptor socket. A throwaway server has none unless one is
  configured, so a harness started with `NativeHarness::start` reports the case `not covered` and names
  that socket. No CI backend is wired to an authorized registry cache.

  `NativeHarness::start_with_registry` (feature `fastenv-throwaway-authorized-registry`) configures one.
  It starts `conformance::registry_stand_in::RegistryStandIn` on a Unix socket under the throwaway parent,
  serves one layer built from the host's own `/bin/sh`, `sleep` and `true` and their shared objects
  (`job_root_layer`, uid 0, mtime 0, so the digest depends on the host's binaries and is never committed),
  and sets `throwaway::Integrations::images` to it. The stand-in answers the descriptor transport in the
  order ctl documents, checks the caller against `SO_PEERCRED` and the bytes against the digest, and
  honours no defeat flag. It is not ctl's code. Nothing reaches the network. The harness enrolls each
  principal it enrolls at the gate in the registry too, for the image's repository only, through
  `ImageAdmission::enroll_controller`: the digests still come from the principal's verified token. The
  case's positive control is then the served digest, since a server with its own admission runs only a
  digest its registry serves. `crates/fastenv/tests/native_images.rs` runs the case at grant tier, and its
  defeat run rewrites each unpinned image to the served digest and fails the case.

The positive cases need the profile advertised: a server with no recorded `native-service` run advertises `native-worker` only, so they run
there and report `refused, unsupported` for `native-service`. `crates/fastenv/tests/native_conformance.rs`
runs them at grant tier with `FASTENV_THROWAWAY_NS`, and three defeat runs remove one mechanism each (an
unenrolled principal stays admitted, every grant holds every earlier one, an unpinned image is rewritten to
the granted digest); each fails its case. Evidence tier: grant evidence from an unprotected developer host,
advisory.

### The job's root and volume mounts, as implemented

Feature `fastenv-launcher-job-root-and-volume-mounts` (`crates/fastenv/src/launcher/barrier.rs`,
`wire_server.rs`, `native_foundation.rs`). Evidence is advisory unless stated: see "Not observed".

Contract. `HoldLauncher::prepare_mounted(argv, barrier, job_ends, agent, &JobMounts)` is the one launch the
server calls. `JobMounts { root, binds }` holds the pinned, verified image tree as `root` and each volume as a
`ns::Bind`. A launcher that mounts them says so with `mounts_job_root_and_volumes() -> true`. The default says
`false`, and the default `prepare_mounted` refuses non-empty mounts instead of starting the job in the
launcher's own root or without its volume. `JobMounts::apply` sets a `ns::RunSpec`'s root and binds for a
launcher that runs fastenv-ns, so the daemon decides both and a spec cannot keep an unverified root.
fastenv-ns already binds inside the job's own mount namespace (`build_root`), so no host privilege is added
and the rootless policy is unchanged.

Server behaviour, in `do_prepare` order:

1. `admit_image` pins and verifies the tree. `check_volumes_named` refuses a daemon with no volumes.
2. `plan_mounts` runs before anything is charged or launched. The root is `ImageAdmission::job_root(holder,
verify = true)`, which rechecks the pin and the tree against its manifest again, so an edit between the
   pin and the launch refuses (field `image`, capability `image-admission`). Each spec volume becomes a bind
   of `Volumes::data_dir` at the spec's `path`, read-only exactly when the spec says so. The mount point must
   already be a real directory of the verified tree, reached without a symlink: making one would change the
   immutable tree, so a missing one is refused `mount-refused`. A launcher that does not mount is refused
   with field `launcher` and capability `job-root-and-volume-mounts` before any cgroup exists.
3. The launcher holds the job. `attach_volumes` then takes the fence: a reader, or the one exclusive writer
   the journal's liveness proof admits. The grants are kept per incarnation. A refusal abandons the held job,
   releases the pin and detaches. No code has run.
4. `do_activate` proves every grant is still current (`recheck_volumes`) beside the image recheck. A writer
   whose token was superseded, or a reader whose attachment is gone, refuses with `grant-revoked` and the job
   stays held and runs nothing.
5. `stop`, `remove` and abandon release the pin and detach the volume. `stop` previously did not detach a
   volume. It now does, with the killed and reaped cgroup as proof. Data is never deleted.

`native_foundation::observe` publishes `authorized-images` and `fenced-volumes` as wired only when the
launcher mounts. With a launcher that does not, they are refused as unsupported with that reason.

Implementer defaults, not owner decisions: the mount point must pre-exist in the image, unless the operator writes
`ci.make_mount_points` ("The operator's `ci` section, prototype" below). Without it (no overlay is added
to create one), and the rw bind is requested at launch while the fence is taken right after the hold and
re-proven at activation. Both are the conservative options. Neither changes a canon document.

Defeat runs (`tests/native_seam_services.rs`): `defeat_run_without_tree_verification_a_tampered_image_becomes_the_root`
(`Defeat::NoMountVerification` hands the launcher a tampered tree that
`a_tampered_tree_is_refused_before_the_mount_and_runs_no_code` refuses) and
`defeat_run_without_the_writer_fence_a_second_writer_is_accepted` (`VolumeDefeat::NoFencing`).

Not observed by that feature, and so not claimed there: the test launcher (`NoAgentHold`) records the
`JobMounts` and mounts nothing. The production launcher and `fastenv serve` came with
`fastenv-hold-launcher-mounts-implementation`: see "The production launcher, as implemented".

### A job's broker sockets, as decided

Decided from canon, 7 November 2026 (feature `melt-native-snapshot-through-brokers`, ccsd ADR 0013, step 12). The
owner delegates technical calls, and this is the most conservative option. A job that must reach CCSD Postgres
brokers gets them through an ordinary volume, mounted read-only. No new mount kind is added to this seam. The
operator registers one volume over the directory the brokers listen in, shared read-only across service scopes
(`quota/volume.rs`, rule 4), and keeps only the broker sockets in it. The job names it in `volumes` with
`read_only: true`, and `plan_mounts` binds it read-only as it binds any read-only volume. Connecting to a Unix
socket writes nothing to its directory, so the read-only bind is enough. The job needs no egress for it.

The client keeps the rest. melt-runtime's `JobSpec::broker_mount` is always sent read-only, and a broker mount that
names the job's source or output volume, or shares a mount path with either, is refused as unsupported (field
`broker_mount`) before any side effect. Melt refuses a broker directory that holds anything but sockets.

Alternatives rejected: a socket mount kind (it widens the seam for what a read-only volume already does); the
operator's `host_binds` (they reach only a job with no admitted image, and then every such job); a relay
(the broker reads the peer's kernel UID from the Unix socket, which a relay would replace).

Observed at grant tier, 7 November 2026 (feature `melt-native-snapshot-grant-tier-run`, branch commit `3a8f089d`).
Advisory developer-host evidence, never protected-runner proof: an unprotected developer host (kernel
6.8.0-147-generic, x86_64), the throwaway server on the installed `/usr/local/libexec/fastenv/fastenv-ns` (sha256
`3ac27b39…a32a2`), testpg, and real CCSD Postgres brokers in the test process
(`melt/crates/melt-cli/tests/native_snapshot_real.rs`, run by `melt/scripts/native-real-env.sh snapshot`). The
server mounted the broker volume read-only at `/run/pg-brokers` in each tool job. `pg_dump`, `pg_restore` and
`psql` in the job reached the brokers' sockets across fastenv-ns's user namespace. The broker read the job's host
UID through `SO_PEERCRED` (fastenv-ns maps the user one to one), and core admitted the connection because that UID
was the session's principal: 8 connections allowed, none refused, for the snapshot before the migration, its
restore and the backup check. The defeat run gives the brokers' sessions, policy and vault entry to another UID:
the same job's connection is refused, the dump fails, and the deploy stops before the migration. The image needs
`/run/snapshot` and `/run/pg-brokers` as directories, because a bind needs its mount point.

The run found one defect, fixed with it. The server's journal keeps a scope after its incarnation is removed and
refuses a second `create` of the name (`already-exists`), so the snapshot's second tool job never started. melt's
`NativeJobs::start` now starts a job that ended as a `replace` of the generation the server holds. Its defeat run
is `JobDefeat::CreateOverEndedJob` (`melt-runtime/tests/native_job.rs`). The fixture provider now keeps a removed
scope as the server does.

Not observed: a broker, core and workload under three accounts, and a protected runner.

### The operator's `ci` section, prototype

Hero Pass code: compile only, untested. Absent, nothing below changes a job.

```json
{ "ci": { "make_mount_points": true,
          "hard_disk": [ { "first_project_id": 70000, "projects": 16, "bytes": 10737418240, "inodes": 200000 } ] } }
```

- `make_mount_points` needs `images`. A mount point or a delivered file's place that the pinned image lacks is made
  in the upper layer of an overlay that only this launch has. The pinned tree is the lower layer and is never written.
  The job's root is read-only before the job runs. A symlink, or a file where a directory belongs, stays refused. So
  does a missing point inside another mount. The server lists it as the capability `makes_mount_points`
  (`launcher/mount_points.rs`).
- `hard_disk` needs `images` and `volumes`. The operator mounts the volume filesystem with `prjquota` and gives each id
  of a class the same hard limits, once. A newly registered volume takes a free id of the largest class inside its
  budgets. Before an id counts, the server writes past its byte limit and its inode limit, and both writes must fail.
  A limit that is not proven refuses the open. The server then reports `disk: hard`, and refuses every job that has no
  admitted image, that writes a volume without a proven limit, or whose writable volumes together pass
  `limits.disk_bytes` (`disk-not-bounded`). An agent volume holds no project, so such a server refuses a job that writes
  one (`quota/projects.rs`).

### The production launcher, as implemented

Feature `fastenv-hold-launcher-mounts-implementation` (`crates/fastenv/src/launcher/ns_hold.rs`,
`wire_serve.rs`, `main.rs`, `ns/mod.rs`). Evidence tiers are stated per item. A fixture or developer-host run is
advisory. Only a run on the grant host against a fastenv-ns built from the exact commit is grant-tier.

**The launcher.** `launcher::ns_hold::NsHold` is the first production `HoldLauncher`. It runs the installed
`fastenv-ns run --barrier`, installs the status and barrier descriptors and the relay ends, reads "prepared" and
finds the held job's host pid. It spawns the one binary the grant covers as the daemon's own user. It makes no
namespace and no mount itself, and no privilege or rootless policy rule changes.

- With `JobMounts::root` set, the root is the pinned image tree and the launcher passes the new `--pinned-root`
  flag (`RunSpec::pinned_root`). fastenv-ns then makes the root bind read-only before any other mount, binds each
  volume where the daemon said (read-only exactly when it said), and mounts `/proc`, `/dev` and `/tmp` only on
  directories the tree already holds (`ns::require_under`, which creates nothing and refuses a symlink). A
  missing mount point fails the setup with `ENOENT` before the barrier. The tree is never written. A
  `--pinned-root` run cannot also carry an overlay.
- With no admitted image, the job gets a fresh empty scratch root, the operator's read-only `host_binds` and a
  read-write `/workspace`. That is the previous harness behaviour, now in production code.
- The capability is observed, never assumed. `NsHold::observe` runs `<launcher> features`. `mounts_job_root_and_volumes()`
  is true only when the output lists `barrier` and `pinned-root` (`REQUIRED_FEATURES`). A launcher that predates
  them, or cannot be run, claims no mount. The server then refuses a job with an admitted image or a volume with
  field `launcher` and capability `job-root-and-volume-mounts`, and `native_foundation::observe` publishes
  `authorized-images` and `fenced-volumes` as unsupported. A job that asks for a relay is refused by name when the
  launcher does not list `relay`.
- `ns::FEATURES` now lists `pinned-root`. That is the launcher feature this build needs, so a stale installed
  launcher is detected and the grant-host test reports "not run" naming it.

**`fastenv serve`.** `fastenv serve --wire-socket PATH --wire-config FILE` also opens the version 1 server
(`service::bind`, `Server::serve`) on `PATH` (mode 0600). `fastenv serve` binds no version 0 socket by default.
Without both flags it binds nothing. `FILE` is the operator's JSON (`wire_serve::OperatorConfig`, unknown fields refused):
`state_dir`, optional `launcher`, `workspace`, read-only `host_binds`, `worker_max`, optional `cgroup_root`, optional
`profile_evidence`, and three integrations. `profile_evidence` is the absolute path of a recorded `Native` run
(`NativeRun::write_to`, as `fastenv record-profile` writes it, "Recording the native-service run"; feature
`fastenv-serve-advertises-proven-profiles`). At every open `server_config` checks it with
`wire_serve::proven_profile_evidence` against the launcher the file names (`launcher`, else `grant::GRANT_PATH`), and the
server advertises the run's profile after `native-worker` only when it passes. A run that does not pass refuses the open
before either socket is bound: `serve` exits 1 and its stderr starts `profile-evidence:`, then names the run's profile, the
path and each cause (`unreadable`, `receipt`, `launcher-differs`, `case-not-executed`, `not-supported`, `overclaim`,
`not-provable`). Absent: the server advertises `native-worker` only. A run is evidence only for the launcher and boot it was
recorded on, so a consumer that builds each environment per run records or names a fresh run per run.
`cgroup_root` is one plain name (letters, digits, `-`, `_`) for the reserved cgroup root, default `fastenv-wire`. `serve` and
`watchdog` on one config share it. Recovery at open kills the members of any `inc-` child not in the server's own journal, so
two servers running at once on one host (parallel tests) each need their own name
(`platform-real-server-tests-pass-in-parallel`):

- `images`: `cache_dir`, exactly one of `node_registry` (`http://<loopback>[:port]`, "The node registry pull, as
  implemented") and `registry_socket` (the authorized descriptor socket), neither ever guessed, `policy_revision`,
  `principals` (the host controllers and the repositories each may pull) and the expansion bounds. It builds
  `LiveImageAdmission` over `LayerCache` and `NodeRegistry` or `LiveRegistrySource`. A tampered tree, a lost pin or
  a withdrawn repository is refused before any code runs (the unchanged server paths in "The job's root and volume
  mounts").
- `volumes`: `dir`, the operator's volume registry (`Volumes::open`). The fence, the exclusive writer and the
  `grant-revoked` check at `activate` are unchanged.
- `capture`: `max_raw_bytes` (required, above zero), optional `max_public_bytes` (default `max_raw_bytes` plus 64 KiB),
  optional `ended_retention_secs` (above zero, default 604800, 7 days: how long an ended job's closed capture stays
  readable, "What an ended job's capture costs") and optional absolute `spool_dir` (default `<state_dir>/state/logs`). It sets `wire_server::LogCapture` on the
  declared-gap profile with a per-start redaction key, so the daemon advertises `logs` and captures every job's
  output. Absent: output is drained and discarded and `logs` is not advertised ("The job output capture").
- `relay`: the bounded TCP relay table, a list of `relay::Declared` entries (feature
  `fastenv-relay-table-in-config`). It is loaded whole with `relay::Declarations::load` when the file is read, so a
  bad table is refused at load with the relay's own refusal name (`operator config: relay: ...`), and an unknown
  field in an entry is refused too. The server then advertises the table's egress, ingress and health endpoints.
  Absent, a job has loopback and nothing else, and a spec that names an endpoint is refused by field.

A section the operator did not write is an integration the server refuses as unsupported. `host_binds` has no
write flag. The daemon refuses to run as host root and refuses to open without a delegated cgroup v2 subtree.
`serve` prints a line when the installed launcher lacks a required feature. It still serves, and refuses the
affected jobs by name.

**The node registry pull, as implemented** (feature `fastenv-serve-pulls-layout-from-node-registry`, 24 November
2026; `src/node_registry.rs`). With `images.node_registry` in the operator file, `prepare` pulls the image the spec
names from that registry over the OCI distribution protocol, by digest only.

- The address is plain HTTP on loopback (`127.0.0.0/8`, `[::1]` or `localhost`), normally
  `http://127.0.0.1:5005`. Redirects are not followed. Any other address refuses the operator file by name.
- An image repository names that registry by the same `host[:port]` the operator wrote, as `melt deploy` writes it
  (`127.0.0.1:5005/acme/app`). `principals` and the controller's `images` list that full repository and the manifest
  digest. A repository on any other host is refused `not-found`. Nothing is pulled from upstream:
  `melt deploy` imports an upstream image into the node registry first (`melt/docs/design/deploy.md`, "Native
  replacements").
- Every `prepare` checks the grant (expiry, repository, digest) and asks the registry for the manifest, a warm cache
  included. The manifest is hashed before it is read (`corrupt`). An index resolves to this host's `linux`
  platform. Layers are tar or gzip tar. A zstd or any other layer media type is `source-error`, and the server's log
  names it. Each layer is hashed while it is expanded (`blob-digest-mismatch`). An unreachable registry is
  `authority-unavailable`.
- `max_secs` is one deadline for the whole `prepare`. Every registry request ends by it, and each layer is read under
  it below the decompressor, so a trickling registry or a stream of empty gzip members is `expansion-exceeded`.
- The layers are expanded bottom first into the one tree the image digest names, with the layer cache's rules and
  one set of bounds for the whole image. A `.wh.<name>` entry removes that name from the layers below, and
  `.wh..wh..opq` empties its directory of them. A later entry replaces a lower one. Two directories merge.
- `proc`, `dev` and `tmp` are added as empty directories when the image lacks them, because fastenv-ns creates none
  in a pinned root and `melt image build` writes none. This is part of the expansion, before the tree is sealed, so
  the tree's manifest covers them. An image that holds `proc`, `dev` or `tmp` as a link or a file is refused
  `unsafe-path` with `launcher mount point <name> is not a directory` at expansion, because fastenv-ns could not mount
  there (feature `melt-upstream-import-hardening`). Every other mount point (a volume path, a delivered file) must be
  in the image.
  `melt image build` writes them as empty entries (`melt/docs/design/deploy.md`, "Building an image").
- The cache's archive rules still apply. A device node, a fifo or a hard link to anything but an earlier regular
  file of the same layer is refused (`unsupported-entry`). An absolute symlink target, which many distribution base
  images hold, is written relative to the tree root as the layer is expanded ("Archive entries" in the layer cache's
  rules).
- The registry must hold what was pushed to it. ctl's node registry on flowd is pull only (it answers a write with
  405, `ctl/docs/technical/ci-node-oci-registry.md`), so a `layout` push needs a registry on loopback that accepts
  writes. `melt registry serve` is that registry (`melt/docs/design/deploy.md`, "Node registry").
- The registry asks for no credential. Authority is the operator's enrollment and the token's image digests.
  `policy_revision` is not sent to it.

Evidence is `tests/node_registry_pull.rs`, with a test registry on loopback that takes the requests
`melt deploy` makes. The admission `server_config` wires runs everywhere. At grant tier on the developer host
(24 November 2026, advisory, the installed `fastenv-ns`) the shipped `fastenv serve` pulled a pushed two-layer image
with no mount points, and the job printed a file of the upper layer and exited 0. The defeat run took the node
registry wiring out, and the same `prepare` was refused `image: authority-unavailable`. On 25 November 2026
(feature `melt-deploy-imports-upstream-images-into-node-registry`, advisory) a `melt deploy` against the shipped
`fastenv serve` ran a layout service and a job from an upstream-shaped image that `melt deploy` imported, whose
program is reached through an absolute symlink (`melt/crates/melt-cli/tests/native_upstream_import_real.rs`). Its
defeat run refuses the absolute link, and `prepare` is refused `image: unsafe-path`. The same day the carbonext
postgres digest (`sha256:ca0bd484...b641d`) was pulled from Docker Hub, pushed into a test node registry and expanded
by the wired admission with no refusal. No job ran from it. Not run: flowd's registry, a registry product, and a
protected runner.

**Recording the native-service run.** `fastenv record-profile --out DIR [--launcher PATH] [--work DIR]` is the
shipped way to make the file `profile_evidence` names, with no checkout. It starts a throwaway server as the invoking
user, runs every case the profile requires against it once, writes
`DIR/fastenv-native-throwaway-native-service.native.json`, and applies the gate `serve` applies. It prints that path, alone,
on stdout (its log lines go to stderr) and exits 0 only when the run proves the profile. Otherwise it exits 1 with `profile-evidence:` and each cause.
`--launcher` is the launcher the operator file names (default `grant::GRANT_PATH`). `--work` is a short directory for
sockets (default `$HOME/tmp/ft`). The host needs the installed `fastenv-ns` under its grant, a delegated cgroup v2
subtree, `/bin/sh`, `/bin/bash` and `/usr/bin/python3`. A second principal's process is the same binary run as
`fastenv-line-client`. It was run from a copy of the binary outside the repository on the developer host
(24 November 2026, 23 of 23 cases, `supported`, advisory), and `serve_profile_evidence` passed on that file.
`conformance::native::record_with_launcher` is that recording as a library call, which `record-profile` and `melt dev`
make (feature `melt-dev-run`, `melt/docs/design/deploy.md`, "Dev runs: `melt dev`"). The calling binary answers as the
line client when it is started under that name.

A case the provider refuses is logged on stderr with its own field and reason (`conformance case refused`), because
the report keeps only the missing capability's name. The server's image admission also logs each refusal with its step
and the detail behind the name, such as the tree entry that differs (`image admission refused`) (feature
`grant-host-reference-run-diagnosable-and-stable`). Tests: `tests/conformance_refusal_log.rs` and
`a_refused_image_admission_logs_the_step_and_the_detail_the_name_drops` in `tests/registry_live_source.rs`.

Implementer defaults, not owner decisions: a pinned tree must hold `/proc`, `/dev` and `/tmp`, because creating them
at launch would change the verified tree (the node registry expansion adds missing ones before it seals). The held job is found as the child of the job's PID 1
that still holds the barrier descriptor, because PID 1 also parents the relay agent. The daemon-side launcher
(`NsHold`) gives each held job one pipe for its stdout and stderr and returns the read end in `Held::output`
("The job output capture").

**The limits case on a busy disk** (feature `fastenv-record-profile-disk-check-under-load`, 27 November 2026). Code:
`conformance/cases_limits.rs`.

The cause was proven on the developer host on 27 November 2026. The case's disk job ended its write with a bare `sync`,
which flushes every filesystem of the host, so the job waited for every other process's writes. Under 55 to 60 percent
`full` io pressure, `sync` of one 4 MiB file took 100 to 330 ms and a bare `sync` took 42 to 58 seconds. The unchanged
case failed with "did not end within 60s" while the job's `sync` sat in the kernel wait `wb_wait_for_completion` for
more than 80 seconds. `stat` counted the file's 4 MiB of blocks on ext4 before any flush.

- The disk job runs `sync /data/fill`, so it waits for its own file. The server's disk report is unchanged.
- Each service of this case is given 60 seconds divided by the share of time the host did not lose to io:
  `60 / (1 - p/100)` seconds, where `p` is the highest `full avg10` of `/proc/pressure/io` seen while waiting. The
  deadline never passes 180 seconds. With no pressure, or no pressure file, it is 60 seconds.
- A service that outlives its deadline fails the case, which names the pressure seen and the deadline. Every failure of
  this case ends with `/proc/pressure/io` as it read at the failure.
- Cases other than this one and the inventory case below keep their fixed 60 seconds.

The 60 and 180 second bounds and the formula are implementer defaults, not owner decisions.

What ran under load, on 27 November 2026 at head `9efb806db`, with the installed launcher `b79584168b4972ff`, as an
ordinary user, debug profile. Other work loaded the host at the same time. Five runs in a row of `record-profile` under
the load script had a median `full avg10` of 65 to 77 percent. The limits case passed in four. In the third it failed,
naming the pressure: the memory-bound service had not ended after 180 seconds with a peak of 89 percent. In that run
`recovery-process-mount-pin-and-credential-inventories` also failed, on its fixed 60 second wait. In one run of an earlier series
that case failed because a service that died with its server still read `Running`.

Tests: the unit tests in `cases_limits.rs` (the deadlines, the pressure reading, the script). At grant tier,
`tests/native_limits.rs` runs two disk defeat runs, a job that writes past the bound it was to stay inside and a job
that writes past its bound and never ends, and both fail the case. `tests/record_profile.rs` runs `record-profile`
under `scripts/io-pressure-load.sh` with `FASTENV_IO_LOAD=1`. All of it is advisory developer-host evidence. Not
covered: the profile's other cases under io load, and a filesystem that counts a file's blocks only after a flush of
the whole filesystem.

**The inventory case on a busy disk** (feature `fastenv-record-profile-io-load-followups`, 27 November 2026). Code:
`conformance/cases_limits.rs`. In the load runs above,
`recovery-process-mount-pin-and-credential-inventories` failed twice. Once its control service had not ended after a
fixed 60 seconds. The cause is inferred to be the busy disk, as for the limits case.

- Its waits for a service to end use the limits case's deadline, 60 seconds stretched by io pressure up to 180.
- Its waits for a cgroup to empty are 10 seconds stretched the same way, up to 30.
- Every failure of the case ends with `/proc/pressure/io` as it read at the failure.

The 10 and 30 second bounds are implementer defaults, not owner decisions.

The second failure was "the incarnation that died with its server reads Running, not ended". That change named the
pressure in it and did not remove it. The same state was reproduced on 27 November 2026 from a restarted server that
adopted the old job's process while it was still exiting, so that is the inferred cause of this failure. That path is
fixed: see "A job ends with its server".

Tests: at grant tier, `tests/native_limits.rs` runs two inventory defeat runs, a leftover process and a job that never
ends, and `tests/native_faults.rs` one, a process left behind by a dead server. Each fails the case naming the
pressure. Without the grant these and the disk defeat runs print `not run:` with their name and the missing
prerequisite, and the CI lane does not start them (`ci/not-run-in-ci.tsv`).

**The job output capture** (feature `fastenv-ns-job-output-capture`, 15 November 2026). `NsHold::prepare_mounted`
makes one close-on-exec pipe per held job and hands the write end to the installed `fastenv-ns` as the descriptors 1
and 2 it is spawned with (`Stdio`), so the job's stdout and stderr both reach it. The launcher is unchanged and
static, and no loader variable is added. The read end is `Held::output`. The daemon is its only reader:
`Server::start_capture` runs `Pipeline::pump` on it when the config has a `capture` section, and otherwise drains
and discards it so a job never blocks on a full pipe. The controller reads the redacted public stream through the
version 1 `logs` stream with the job token whose grant names that job. A token for another job is `scope-denied`.
Over the `max_raw_bytes` bound the capture keeps the output up to the bound and drops the rest with a `spool-full`
gap record that counts the bytes it dropped, the public stream carries it as a
`[fastenv: gap spool-full ..., N bytes not captured]` line, and the job is neither killed nor blocked. Anything the
launcher itself writes to stdout or stderr is in the same stream.

**What an ended job's output holds** (feature `fastenv-job-output-not-lost-over-spool-bound`, 28 November 2026).

- A read that is larger than the room left is not dropped whole. The part that fits is kept, cut back to its last
  line end when one lies within the declared match length (4 KiB) of the cut. Without such a line end the exact
  prefix is kept when the spool is empty or has more than that length of room. A capture already dropping takes no
  fragment of a later read.
- A job that exits or is stopped reads ended only after its capture has closed, so its output and loss counts are in
  the spool. The wait is bounded at 10 seconds, for a pipe something outside the job's cgroup still holds. A
  `logs` stream of such a job stays open until the capture closes.
- A `logs` stream ends `closed` only when the capture is closed, every captured byte and loss marker is published
  and read, and every queued frame has been handed to the reader's socket. Its deadline still bounds the stream.
- The cut also moves back to the start of any registered secret it would split within one read.
- A publication of more than 64 KiB is scrubbed in pieces of at most 64 KiB, cut at line ends or white space, with
  private key blocks removed first. Before, the pattern scrub replaced the whole publication with one `[redacted]`.
  A run of more than 64 KiB with no white space is still replaced whole.
- `spool-full` losses at one position that are published together share one marker with their summed count.
  Publication holds back the end of an open capture, so the losses of a job that stays at its bound are published
  together. The default `max_public_bytes` is `max_raw_bytes` plus one 64 KiB segment, which leaves room for markers
  and for what redaction adds. A smaller `max_public_bytes` set by the operator prunes the oldest output.
- With no monitor, a raw segment leaves the spool once publication has read all of it. That `rotation` gap gets no
  marker in the public stream, because no output is missing there.

Not claimed: a secret split across two reads at the spool bound can leave its first part in the output, where no
registered fingerprint matches it. `serve` registers no secret, so only the pattern scrub applies there, and a token
cut at the spool bound inside a long line, or a name and its value split between two 64 KiB pieces, may not match
it. Output past the bound that a reader's own publications made room for is captured, and the public stream's bound
then prunes the oldest published segment. A reader that names a pruned position gets a `public-pruned` gap. A reader
that names none starts at the earliest retained position. A PEM private key block that straddles two publications
has only its first part replaced, because the later part carries no `BEGIN` line.

What ran, on this host with the installed launcher (`FASTENV_HOST_GRANT=1`, real `fastenv serve`, a pinned
one-layer `/bin/sh` image from the registry stand-in), in `tests/ns_job_output_capture.rs`:

| Test                                                                           | What it shows                                                                                                                                                                                                                           |
| ------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `a_jobs_stdout_and_stderr_are_read_through_logs_by_its_own_token_and_no_other` | A stdout and a stderr marker are read through `logs`, `logs` is advertised, the stream ends `closed`, another job's token is `scope-denied`, another principal's token and a bad token are refused                                      |
| `output_over_the_spool_bound_is_a_counted_gap_and_the_job_exits_normally`      | About 400 KB against a 16 KiB bound, read while the job runs and again after it reads ended: both streams end `closed`, hold the output up to the bound, and kept plus counted bytes equal the bytes printed. The job exits with code 0 |
| `defeat_run_a_launcher_with_no_capture_pipe_serves_no_output`                  | With the pipe removed (debug-only `FASTENV_DEFEAT_NS_NO_CAPTURE_PIPE=1`) no marker is served. The marker test run under the same variable fails                                                                                         |
| `defeat_run_a_config_with_no_capture_section_serves_no_logs`                   | No `capture` section: `logs` is `false` in the hello, a `logs` open is refused, and the job still runs to exit 0                                                                                                                        |

Not proven: redaction of a planted secret on the real launcher (`wire_streams.rs` proves it on a fixture
launcher), a monitor reading the protected raw spool (CCSD's), several processes in one job writing at once, a
host without this grant, and a reader of one job who is another process of the same uid inside that job's user
namespace (an accepted boundary, `grant_host.rs`). The other-principal denial in the test is
`token-audience-mismatch`, because that token is bound to a different process, so it does not reach a scope check.
The capture is advisory evidence on this development host.

What `serve` does not do, and so is not claimed: it enrolls no caller but one. `Server::authority` enrollment is bound
to a process identity (uid, pid, start time, cgroup). The operator socket's verbs make one: `fastenv
issue-watcher-token` for CCSD's lifecycle watcher when the file has a `ccsd` section ("The watcher token, as
implemented"), and `fastenv enroll-controller` or `fastenv run-enrolled` for a principal of the file's `controllers`
record ("The controller enrollment, as implemented", "The native deploy token, as implemented"). It creates no volume: volumes are created with the
admission ledger the server owns, and the registry in `volumes.dir` must already hold them. Both are open work, not
decisions.

**What ran, on host `6.8.0-146-generic`, installed launcher listing `barrier map-user nest-scope`** (built before
the relay, mount and nest-narrow changes).

| Case                                                                              | Result                                                               |
| --------------------------------------------------------------------------------- | -------------------------------------------------------------------- |
| `grant_host_job_mounts_bind_a_volume_writable_and_another_read_only`              | ran for real on the installed launcher. Grant-tier for the bind only |
| `grant_host_the_production_launcher_pivots_into_a_pinned_tree_and_mounts_volumes` | not run: the installed launcher predates `pinned-root`               |
| `grant_host_the_prepare_barrier_holds_in_a_job`                                   | ran for real on the installed launcher                               |
| `ns_hold` and `wire_serve` unit tests, `tests/hold_launcher_mounts.rs`            | ran, advisory (no job started)                                       |
| `tests/native_seam_services.rs`, including both defeat runs                       | ran, advisory (fixture launcher)                                     |

`grant_host_job_mounts_bind_a_volume_writable_and_another_read_only` had never run before. Its first real run failed
its own assertion: the read-only bind did refuse the write (`Read-only file system`), and the assertion expected
status 1 where dash reports 2. The assertion now accepts any non-zero status. That observation is the first
write-through-a-read-only-bind seen on a kernel. It used the harness's stand-in root, not a pinned tree.

Still unobserved, so unsupported: the pivot into a read-only pinned tree, a refused write into the tree, the
`pinned-root` defeat run (a tree that lacks a mount point is refused with the flag and written to without it), and
`NsHold` starting a held job. All four are in
`grant_host_the_production_launcher_pivots_into_a_pinned_tree_and_mounts_volumes`. It needs the operator to reinstall
fastenv-ns from this commit (`scripts/build-fastenv-ns.sh`, then `scripts/fastenv-host-grant.sh`, which needs sudo),
then to run `FASTENV_HOST_GRANT=1 cargo test -p fastenv --test grant_host` and record the head, the kernel and the
launcher build here. Until then the criterion's grant-host run is open. Even then the tree is a harness stand-in,
not a layer-cache tree that `LiveImageAdmission` expanded.

### A throwaway server for tests

Feature `fastenv-throwaway-rootless-server-for-tests` (`crates/fastenv/src/throwaway.rs`,
`crates/fastenv/src/bin/fastenv-throwaway.rs`). `ThrowawayServer::start` opens the server `fastenv serve
--wire-socket` opens (`wire_serve::open_server`, `NsHold`, the Linux probe), in the calling process, as the calling
user. It uses a private root `fe-<pid>-<n>` under a parent the caller names, a socket `v1.sock` in it, and a private
cgroup root `fastenv-throwaway-<pid>-<n>` under the delegated subtree (`wire_serve::delegated_placement_named`).
Dropping it stops accepting, writes `cgroup.kill` on that root, removes the cgroup tree and removes the root.

- fastenv-ns is `Launcher::Named(path)` or `Launcher::Workspace { workspace, target_dir }`, which builds the static
  launcher as `scripts/build-fastenv-ns.sh` does. `grant::GRANT_PATH` is never consulted. A named path that is
  missing, or a launcher that does not list `barrier`, `relay` and `pinned-root`, is refused by name
  (`launcher-unreadable`, `launcher-lacks-features`), never replaced by another binary.
- Every check runs before anything is made: host root (`host-root`), a named launcher's features, a socket path too
  long for a unix address (`socket-path-too-long`), a delegated cgroup v2 subtree (`no-cgroup-delegation`), the
  workspace build (`launcher-build-failed`), a dynamic build (`launcher-not-static`), and the launcher's own
  `probe` (`no-host-grant`). The host grant for the launcher's path is the operator's step. The helper never makes it.
- Integrations are `throwaway::Integrations`: read-only `host_binds`, `images`, `volumes`, `worker_max`, `relay`,
  `profile_evidence`, `controllers` and `ccsd`, as in the operator file. An absent one is refused by the server as
  unsupported, as under `fastenv serve`. With no admitted image a job's scratch root is empty, so a test that runs `/bin/sh`
  workloads names `host_binds` such as `/usr`, `/bin` and `/lib` (`tests/native_limits.rs`). A file written before
  `controllers` or `ccsd` existed parses to the same value.
- Volumes (feature `melt-dev-run`). `register_volume` is `fastenv register-volume` in process, with the operator
  record of `Integrations::controllers`: the principal is recorded (`controller-not-recorded` otherwise) and enrolled
  (`not-enrolled` otherwise), and the id and budgets are within its `volume_prefixes` and ceilings ("The volume
  registration, as implemented").
- CCSD's watcher (feature `melt-dev-ccsd-setup`). `Integrations::ccsd` is the operator file's `ccsd` section: CCSD's
  receipt issuer, and its watcher principals in `watchers`. `issue_watcher_token` is `fastenv issue-watcher-token` in
  process (`watcher_token::issue`, "The watcher token, as implemented"): a principal `watchers` does not name is
  refused `watcher-not-recorded`, and a server with no `ccsd` section `no-receipt-issuer`.
- `check_host` runs every check a start makes of the host and the launcher, in the order host root, launcher features,
  static build, delegated cgroup and probe, for a caller that refuses before it makes anything of its own.
- A job that ends on its own is recorded `Exited` with a lifecycle note when its run cgroup's kernel limit counters
  moved: `limits: oom-killed kills=N group=true; cpu-throttled periods=N usec=N; pids-refused times=N`
  (`run_cgroup::limit_note`, read in `Server::record_own_exit` before the cgroup is killed). The note is in the
  snapshot's `note` and the lifecycle event's `data.note`. The catalog case `limits-oom-cpu-pids-and-observed-disk`
  (`conformance/cases_limits.rs`) reads it.
- Root pid (feature `fastenv-incarnation-root-pid`, capability `incarnation_root_pid`, listed as
  `incarnation-root-pid`). Each `ServiceView` in a snapshot carries `root_pid`, the host pid of the incarnation's
  root process, only while the incarnation is `running` and the journalled process is still that process (same start
  time and cgroup). Every other process of the job descends from it, so a caller can bind a peer's `SO_PEERCRED` pid
  to the incarnation. It is absent from the encoding before the job runs and once it stops, never a stale or invented
  pid. A provider that does not declare the capability reports none.
- Observed disk (feature `fastenv-observed-disk-in-snapshot`). Each `ServiceView` in a snapshot carries `disk`, the
  incarnation's observed disk use: `bound`, `bytes`, `inodes`, `limit_bytes`, `over` and `final_reading`. The server
  walks the incarnation's exclusive-write volumes with `quota::volume::Volumes::observe_usage` at snapshot time, and
  freezes the last reading (`final_reading: true`) when they detach, so a later writer never moves it. `over` is
  bytes above the declared `limits.disk_bytes`, or a volume above its own byte or inode budget. `bound` is the bound
  the server declares, so a server that declares `observed` never reports a hard bound: the write past the limit is
  not refused, only reported. The field is absent from the encoding when nothing was observed (no writable volume,
  a walk that failed, or an incarnation prepared by an earlier daemon), so a client built before it reads the same
  snapshot, and absent is never zero. Writes outside a writable volume, such as the job's `/tmp` tmpfs, are not observed. No
  event is sent on crossing the bound: the reading is in the snapshot only. The catalog case writes four times its
  bound into a writable volume and asserts the report (`tests/native_limits.rs`, grant tier).
- The domain watchdog. The server starts and holds its own as a separate process, so a timed job is admitted
  ("Starting the domain watchdog").
- Signals (feature `melt-dev-run`). The watchdog and each job launcher (`NsHold::own_process_group`, off for
  `fastenv serve`) start in a process group of their own, so a terminal's interrupt or hangup reaches only the
  process that serves. A caller that stops its deployment on a signal still finds it running. The watchdog still ends
  when that process is gone, and each job with it (`PR_SET_PDEATHSIG`).
- Authority. The server enrolls nobody by itself. `enroll_self` enrolls the calling process as a host controller and
  returns its token. `spawn_enrolled` starts a command held behind `/bin/sh` on a pipe, enrolls the held pid, writes
  its token (mode 0600) and only then lets `sh` exec the command in place, so the pinned peer is the command itself.
  `enroll_self_for` is `enroll_self` with a lifetime of the caller's choice, 3600 seconds at most.
- `spawn_enrolled_renewing` is `spawn_enrolled` for a command that outlives its token. Each token lives the named
  `ttl`. When two thirds of it has passed, a new token for the same principal and pid replaces the token file in one
  rename, as `run-enrolled --renew` does. Renewal ends when the command ends, when the principal is enrolled again,
  when the server restarts, or when the returned `Renewal` is dropped. The command runs in a process group of its own.
- `fastenv-throwaway` wraps the same steps for a CI shell: it runs one command enrolled, passes the socket as
  `FASTENV_THROWAWAY_SOCKET`, tears the server down and exits with the command's code. A refusal exits 3.
- A consumer crate uses it from its tests with `fastenv` as a dev-dependency at the same pinned tag as its Melt
  crates. Nothing in it reads this repository's layout: the workspace and target dir are arguments.

Tests: `crates/fastenv/tests/throwaway_server.rs` (the refusals by name, a launcher lacking `relay` among them, a
registration for a recorded and an unrecorded principal, a renewed token admitted after the first expired, and
a live start, capabilities and teardown where the host allows) and `melt/crates/melt-cli/tests/native_typical_real.rs`.
Where this host stands is in `melt/docs/design/deploy.md`, "The typical app profile on the native provider".

### Job env and files, as delivered

Feature `fastenv-server-delivers-job-env-and-files` (`crates/fastenv/src/wire_server.rs`,
`launcher/barrier.rs`, `launcher/ns_hold.rs`). Before it, the server accepted a spec's `env` and `files` and the
launcher started every job with `PATH` and `HOME` only, which broke the refuse-by-name rule above.

**The seam.** `HoldLauncher` gains `delivers_env()`, `delivers_files()` and `prepare_delivered(.., &JobDelivery)`.
The defaults are `false` and a refusal of a non-empty delivery, so a launcher that delivers nothing says so.
`JobDelivery` holds the environment entries and the files (`DeliveredFile`: path, content, mode). The server builds
it at `prepare`: the spec's `env`, then the incarnation it just allocated under the name in `incarnation_env`, then
each file with its mode, `0400` when the spec names none (`DEFAULT_FILE_MODE`, the docker adapter's default).

**Admission.** `Capabilities::incarnation_env` is `launcher.delivers_env()`. In `mutate`, after `Capabilities::admit`
and before the journal records anything, `admit_delivery` refuses a `create` or `replace` spec:

| Refused                                                                                    | Field             | Missing capability |
| ------------------------------------------------------------------------------------------ | ----------------- | ------------------ |
| `env` set, launcher does not deliver env                                                   | `env`             | `env-delivery`     |
| `incarnation_env` set, launcher does not deliver env (by `Capabilities::admit`)            | `incarnation_env` | `incarnation-env`  |
| `files` set, launcher does not deliver files                                               | `files`           | `file-delivery`    |
| An env name that is empty or holds `=` or NUL, or a value that holds NUL                   | `env`             | none               |
| A file path that is not absolute and clean (`.`, `..`, empty part, NUL, `/` itself)        | `files.path`      | none               |
| A file under `/proc`, `/sys`, `/dev` or `/tmp` (the launcher mounts those after the files) | `files.path`      | none               |
| A file path named twice, or one that is, holds or lies under a volume's path               | `files.path`      | none               |
| A file mode with bits beyond `0777`                                                        | `files.mode`      | none               |

At `prepare`, a job whose root is a pinned image tree needs each file path to be a plain file of the tree already,
with plain directories above it (`check_file_point`). The launcher binds onto it and never creates one, because that
would change the verified tree. A missing one is refused as `files.path` (`file-delivery`) before anything is
charged or launched.

**The launcher.** `NsHold` delivers both, on every installed fastenv-ns, because neither needs a launcher feature.
The job's environment is fastenv-ns's own (`ns::RunSpec`), so `NsHold::job_env` sets exactly `PATH`, `HOME` and each
delivered variable on the fastenv-ns process. A delivered `PATH` or `HOME` replaces the default. Nothing of the
daemon's own environment is inherited. fastenv-ns is static, so no variable reaches a loader (G-5). Each file is
written with its mode into a fresh `0700` directory under the launcher's `scratch` (`files-<pid>-<n>`), never inside
the job's root, and bound read-only at its path after every other bind. The directory is removed when the job is
reaped, or at once when the launch fails. A file whose path is, holds or lies under another bind's target (the
operator's `host_binds`, the scratch-root `/workspace`, a volume) fails the launch rather than being written into
that bind's source. The bound file keeps its inode's owner, the daemon's uid, which the job's user namespace maps
to the job's own uid, so a `0400` file is readable by the job and by nobody else in it.

**Where delivered file bytes live, and for how long** (feature `fastenv-journal-keeps-no-secret-file-bytes`). The
journaled spec (`<state>/specs/<digest>.json`) holds, for each file, the SHA-256 of its content (`content_sha256`)
and never its bytes. The bytes live in the file store, `<state>/secret-files/<scope hash>/<content sha256>`, a `0700`
directory of `0600` files that `write_spec` fills before the spec is stored. A restart, a replace or a watchdog
recovery reads them from there with no client present (`read_spec`). If a stored file is gone, the prepare fails by
name ("delivered file ... is not in the file store") and nothing is launched. The store directory is removed when the
service's last incarnation is removed (`do_remove`). The scratch copies the launcher binds into the job are
separate, live under the launcher's `scratch`, and are removed at reap. The scaled path keeps no bytes at all
(melt `deploy.md`, "Secrets of a scaled service"). A spec stored before this change still holds `content` and is read
as it is. Defeat run: `Defeat::JournalKeepsFileBytes` writes the bytes into the spec again, and
`defeat_run_a_journal_that_keeps_file_bytes_fails_the_scan` shows the scan finds them.

Decided from canon, not by the owner: env reaches the job through fastenv-ns's environment, not a new launcher
flag, because `ns::RunSpec` already defines the job's environment as the launcher's own and a new flag would need a
reinstall of the root-owned launcher. Files are read-only binds, as the docker adapter mounts them, because a
pinned root is never written and a scratch root is discarded. A file the job may write is not offered.

**What ran, on the developer host with the grant (installed launcher listing `barrier map-user nest-scope`).**

| Case (`crates/fastenv/tests/job_delivery.rs` unless named)                                     | Result                                                                                                              |
| ---------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| `grant_host_the_real_launcher_delivers_env_and_a_0400_file_to_the_job`                         | ran with `FASTENV_HOST_GRANT=1` on the installed launcher: the job saw both, mode 400, read-only, nothing inherited |
| `grant_host_defeat_run_a_launcher_that_drops_env_leaves_the_job_without_it`                    | ran: with `DeliveryDefeat::DropEnv` the job saw neither variable                                                    |
| `a_spec_whose_env_or_files_the_launcher_cannot_deliver_is_refused_by_name_with_no_side_effect` | ran, fixture launcher: refused by field, no generation allocated                                                    |
| `defeat_run_accept_and_drop_admits_env_and_files_the_launcher_cannot_deliver`                  | ran: with `Defeat::AcceptAndDropDelivery` the same specs are accepted and prepared                                  |
| `the_server_hands_a_delivering_launcher_the_env_the_incarnation_and_the_files`                 | ran, recording double: the env, the allocated incarnation and both files with their modes                           |
| `an_env_or_file_entry_that_cannot_be_delivered_as_asked_is_refused_by_field`                   | ran                                                                                                                 |
| `ns_hold` unit tests for `job_env` and the file binds                                          | ran                                                                                                                 |

Not run: the whole path through `fastenv serve` with a real image. The pinned-root half needs a launcher that lists
`pinned-root`, which the installed one does not, so a delivered file in a pinned tree is unobserved on a kernel. The
real-launcher test uses a scratch root. Melt's typical profile on the real server is also not run here: its relay
and pinned-root steps need a reinstalled launcher.

**The launch environment** (feature `melt-initial-task-payload-at-launch`). A caller that knows a value only at launch, such
as the first task a Melt worker runs, sends `{"op":"prepare_launch","launch_env":{NAME:value}}` instead of
`{"op":"prepare"}` (`Mutation::PrepareLaunch`). `op()` is `prepare` for both, so a grant of `prepare` covers it and the
journal records a `prepare`. A `prepare` keeps its bytes. `Capabilities::launch_env` is `launcher.delivers_env()`, and
`admit` refuses a `prepare_launch` against a provider without it by field `launch_env` and capability `launch-env`,
before anything else and so before any side effect. It also refuses an empty map, more than 8 entries, a name that is
not `[A-Z_][A-Z0-9_]*`, and a value over 120 KiB (`LAUNCH_ENV_VALUE_MAX`; Linux caps one environment string at 128 KiB)
or with a NUL. At `prepare` a name the spec already sets (`env` or `incarnation_env`) is refused as `launch_env` and the
incarnation is failed. The values join the job's environment after the spec's. They are outside the spec digest, and
the journal holds only a digest of the request body, so no value is ever written there (`job_delivery.rs`, the
launch-environment cases, scan every journal file). The docker adapter and the conformance fixture declare no
`launch_env`.

### Layer cache, as implemented

`crates/fastenv/src/layer_cache.rs` implements the "Registry and cache" and
"Admission and quotas" rules of chapter 4 for one thing: turning an authorized
compressed layer into an expanded, pinned, immutable tree. Evidence is the unit
tests in `crates/fastenv/src/layer_cache/tests.rs`. They are developer-host
(advisory) evidence. No container, namespace launcher or `fastenv serve` ran.

What the source is. fastenv links no ctl crate. The cache asks a local trait,
`DescriptorSource::describe(grant, (repository, digest, policy revision), now)`.
It has the shape of the authorized descriptor API merged in ctl
(`ctl/crates/oci/src/descriptor.rs`): the source returns an open,
content-verified file and never a blob path. These unit tests implement that
trait with `FixtureSource`, which copies the decision order of ctl's
`Registry::describe`. The live implementation over the registry transport, and
the mapping from a verified enrollment to the source's grant, are
`registry_source.rs` (see "Live registry source, as implemented"). The cache
itself still trusts the grant it is handed; deriving that grant is the source's
job. "The same policy evaluator for HTTP and local reads" is ctl's property and
is not proven here.

Rules as implemented:

- Order of a launch: parse the digest (`sha256:` and 64 lowercase hex, else
  `malformed-digest` and the source is never asked), ask the source, check the
  source answered for the digest asked, take a pin, then reuse or expand. The
  source is asked on every call, a warm hit included. A cached tree is never
  permission. Any source error is a refusal. An unavailable authorizer is
  refused unless the grant carries an unexpired offline authorization, which is
  the source's rule.
- The cache API returns an expanded tree path. It has no call that returns a
  blob path, and a path-shaped digest is refused as malformed.
- Pins are files under `pins/<layer>/`, written under an exclusive cache lock
  before extraction. A pin has a kind (`launching`, `live`, `prepared`,
  `rollback`, `retained`), a holder and a principal. `retain` takes a rollback
  or retained pin from a pin the caller holds. GC keeps a layer while any pin
  file exists, and an unreadable pin file counts as a pin.
- Expansion is bounded by regular-file bytes, entry count (implicit parents
  included) and wall-clock time. All three limits are required. The time limit is
  one deadline per preparation: the source's requests end by it, and the layer's
  own bytes are read under it, below the decompressor. The decompressed
  stream is also capped, so a header-only bomb stops. The compressed bytes are
  hashed while read and compared with the digest before anything is published.
- Archive entries: normal relative paths only (no `..`, no absolute path, no
  NUL, at most 4096 bytes and 64 components). A parent that is a symlink or file
  is refused, so nothing is written through a link. An absolute symlink target
  `/a/b` at an entry `d` directories deep is written as `../` repeated `d` times
  followed by `a/b`. Inside the job's pinned root, which is the tree, both name
  the same file, and on the host the relative one cannot leave the tree. It is
  rewritten while the tree is built, before it is sealed, so the tree's manifest
  covers it and one digest gives one tree. The written target of every symlink,
  rewritten or not, may use leading `..` only, never above the tree root. An empty
  target is refused. Hardlinks are accepted only to an
  earlier regular file of the same layer. Devices, fifos, sparse files and paths
  a layer repeats are refused. Whiteout names (`.wh.*`) are refused in a single
  layer blob and applied between the layers of an image ("The node registry
  pull, as implemented"). Modes are normalized to 0444 and 0555 for files and
  0555 for directories. Ownership and extended attributes are not applied.
- Publication: the tree is built in a staging directory beside its final name,
  sealed read-only, and described by a manifest (path, kind, mode, size, SHA-256,
  link target) kept outside the tree. The manifest is written, then the tree is
  renamed into place, under the cache lock. A tree is compared with its manifest
  before every reuse, and `recheck` repeats the comparison and the pin check
  before exec. A missing or damaged manifest, an extra, missing or changed entry,
  and a changed mode are `tree-integrity`.
- GC deletes only layers with no pin. For each layer it journals `intent`,
  renames the tree to `.trash-*` in the same directory, journals `trashed`,
  removes it, removes the manifest, and journals `done`. `LayerCache::open` replays
  the journal under the lock: a layer pinned since the crash is kept, any other
  half-collected layer is finished, and detached trash and orphan manifests are
  removed. An unreadable middle journal line refuses the open. A torn final line
  is ignored. Staging directories of dead processes are removed.

Refusal names of the cache (a source refusal keeps the source's name):

| Reason                                                                                                                               | Refused when                                                                    |
| ------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------- |
| `grant-revoked`, `grant-expired`, `authority-unavailable`, `stale-policy-revision`, `repository-not-granted`, `not-found`, `corrupt` | The source refused. `not-found` also covers a digest the repository can't reach |
| `source-error`                                                                                                                       | The source failed in any other way                                              |
| `malformed-digest`, `holder-invalid`                                                                                                 | The digest is not `sha256:<64 lowercase hex>`, or the pin holder is empty       |
| `source-digest-mismatch`, `blob-digest-mismatch`                                                                                     | The source answered for another digest, or the bytes do not hash to it          |
| `expansion-exceeded`                                                                                                                 | `bytes`, `files` or `time` ran out                                              |
| `unsafe-path`, `unsupported-entry`, `duplicate-entry`, `bad-archive`                                                                 | An entry broke the archive rules above                                          |
| `tree-integrity`                                                                                                                     | A published tree or its manifest does not match                                 |
| `pin-lost`, `gc-journal-corrupt`, `io`                                                                                               | The named pin is gone, the GC journal is unreadable, or the file system failed  |

Defeat runs: the tests `defeat_run_warm_cache_without_authorization_...` and
`defeat_run_without_pinning_...` turn off warm-hit authorization and pinning in
a test-only build of the cache. With authorization off an ungranted caller
launches a cached layer. With pinning off GC deletes the active layer. The real
path refuses the first and keeps the second.

Not implemented by this feature, and not claimed:

- The `pull` operation, and any wiring from `build-base`, `fork` or the existing
  `gc` command to the cache. `build_base.rs` and `gc.rs` are unchanged and still unpack without these
  checks. `melt-runtime` `unpack.rs` and `store.rs` are unchanged. Their layer
  unpack has no byte, file or time bound and no manifest.
- A shared policy revision with HTTP. The source over the registry transport and
  the enrollment-to-grant mapping are implemented by `fastenv-registry-live-source`
  and are not part of this feature's evidence.
- Charging expanded bytes to a grant or its ancestry. The bounds apply per
  extraction. There is no aggregate budget and no pull concurrency limit.
- Linking pins to journal incarnations. Holders are caller strings. Nothing
  releases a pin when the journal marks an incarnation exited, and `Launching`
  pins are not swept at recovery. A caller must release.
- Overlay mounts and a hard disk quota. Free-space
  checks, and a bound on the hash cost of re-verifying large trees, are absent.
- A same-uid process can edit the cache, the manifest and the pins together. That
  uid is inside the trust boundary (chapter 9).
- Native recursive containment is confirmed (23 October 2026; reconciled 27 October 2026);
  sibling services are explicitly distinct and do not count as native nesting acceptance.

### Live registry source, as implemented

`crates/fastenv/src/registry_source.rs` implements the cache's
`DescriptorSource` over the authorized registry descriptor transport, and the
mapping from a verified job or controller enrollment to a registry grant
(feature `fastenv-registry-live-source`). Evidence is
`crates/fastenv/tests/registry_live_source.rs`. It is developer-host
(advisory) evidence. No container, namespace launcher or `fastenv serve` ran.

The transport. fastenv links no ctl crate (`docs/engineering-strategy.md`
section 3: the development harness is not a runtime dependency), so the wire
types are fastenv's own and are kept field-compatible with
`forge-flowd-protocol`'s `registry_describe` request and response
(`ctl-registry-descriptor-transport`, in ctl 0.15.0). A request is one
length-prefixed JSON frame on a unix socket, 4-byte big-endian length first, at
most 16 MiB. An allowed answer carries one open descriptor by `SCM_RIGHTS` with
`MSG_CMSG_CLOEXEC`. The socket path is configuration; this module never guesses
it, and there is no HTTP path and no fallback.

Authority. `RegistryAuthority::grant_for` takes a
`socket_grant::AdmittedAuthority` — the signed claims of a token the gate
verified and bound to the sender the kernel named — and returns a
`RegistryGrant`:

- repositories come from the operator's `RegistryEnrollment` for that
  principal. A request names a repository; it never adds one.
- the digest set is the verified token's image grant, so a pull of a digest the
  token does not name is refused even where the registry would serve it. This
  is the digest grant chapter 4 asks for, narrowed by repository plus
  reachability and nothing finer.
- the principal is `uid:<the uid the kernel reported for the verified sender>`,
  which the transport host compares with `SO_PEERCRED`. A caller cannot name
  its own principal.
- `expires_at` is the verified token's expiry in seconds, so the registry grant
  never outlives the token. An enrollment for another incarnation than the
  token's, or none at all, is a refusal before any socket is touched.

Checks on every call, a warm cache hit included, in this order: the grant's own
expiry; the digest text (`sha256:` and 64 lowercase hex, so a malformed or
path-shaped digest is refused by name and never reaches the socket); the
repository against the grant; the digest against the grant; a policy revision
older than one already observed (revisions only rise). Then the transport is
asked, and the registry's own evaluation is the authoritative one. The source
caches no decision. It keeps only the highest policy revision a reply reported.

Refusals, all of them fail-closed:

| Reason                   | Refused when                                                                                                                           |
| ------------------------ | -------------------------------------------------------------------------------------------------------------------------------------- |
| `authority-unavailable`  | The transport cannot be reached, or the host says the authority is unreachable and the grant has no unexpired offline authorization    |
| `stale-policy-revision`  | The caller's revision is older than one already observed, the host says it is not current, or the answer came under another revision   |
| `repository-not-granted` | The enrollment does not grant the repository, or the host refuses it                                                                   |
| `not-found`              | The digest is outside the verified token's grant, or the registry cannot reach it under the repository                                 |
| `grant-revoked`          | The host revoked the grant, or no registry enrollment matches the verified principal and incarnation                                   |
| `grant-expired`          | The verified token is dead                                                                                                             |
| `malformed-digest`       | The digest is not `sha256:<64 lowercase hex>`                                                                                          |
| `source-error`           | An answer with no descriptor, for another digest, repository or kind, one naming a warm root nobody asked for, or an unreadable answer |

`Preparation` is the pull and launch-preparation seam: derive the grant, then
`LayerCache::launch`, which pins before it extracts or reuses anything.
`Preparation::recheck` asks the registry again and re-checks the pin and the
tree against its manifest immediately before exec: authorization that was true
at preparation is not authorization now. The unpack, pin and GC paths are the
cache's, unchanged.

**Host and base.** Kernel `6.8.0-146-generic`, `x86_64`, host `9944b3d73aca`,
uid 1003, rustc 1.99.1. Provider: none — this is a library, not a backend
profile, so there is no provider and no profile verdict. Tier: developer-host,
advisory. `host_grant false`. The host is the unprivileged agent sandbox: an
outer seccomp filter is already installed on the process (`Seccomp_filters: 1`)
and the LSM profile is `docker-default (enforce)`. Base `84579bac`. The exact
commit of the run is the commit that adds this section; a commit cannot name its
own hash. Reproduce with
`cargo test -p fastenv --test registry_live_source -- --nocapture`.

**What executed, with its assertions.** 25 tests, all passing, 1 recording a
skip by name:

| Test                                                                            | What it asserted                                                                                                                                                                                                                                                                             |
| ------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `a_pull_and_a_launch_preparation_run_over_the_registry_transport`               | The derived grant's repositories, digests, principal, token id, job and expiry; one transport call; the tree's content and `0555`/`0444` modes; one pin, one manifest, no staging; the request carried no path and no `blobs/sha256` text; `promote` then `recheck` asked the registry again |
| `a_warm_reuse_asks_the_transport_again_and_does_not_re_extract`                 | A second launch asks the source again (2 calls) and reuses the same inode, with two pins and one tree                                                                                                                                                                                        |
| `withdrawing_the_repositorys_reach_refuses_a_warm_reuse`                        | After `set_access`, the warm reuse is `stale-policy-revision` under the old revision and `not-found` under the current one; the tree is still on disk and still refused                                                                                                                      |
| `revoking_the_repository_from_the_enrollment_refuses_before_the_socket`         | `repository-not-granted` with the transport call count unchanged, then `registry-not-enrolled` after `unenroll`                                                                                                                                                                              |
| `revoking_the_grant_at_the_registry_refuses_a_warm_reuse`                       | `revoke_grant` makes the warm reuse `grant-revoked`                                                                                                                                                                                                                                          |
| `a_request_for_a_repository_the_enrollment_never_granted_is_refused`            | The same digest under another repository is `repository-not-granted`, and nothing is published                                                                                                                                                                                               |
| `a_digest_outside_the_verified_tokens_grant_is_refused`                         | A stored, reachable digest the token does not name is `not-found`                                                                                                                                                                                                                            |
| `an_unreachable_transport_is_authority_unavailable_and_not_permission`          | With a warm tree and a socket nothing listens on, the launch is `authority-unavailable` and the source did ask                                                                                                                                                                               |
| `an_unavailable_authority_refuses_unless_the_grant_is_authorized_offline`       | Authority down is `authority-unavailable`; an unexpired `offline_until` is honored; an expired one is refused                                                                                                                                                                                |
| `the_registry_grant_dies_with_the_verified_token`                               | At the token's expiry no grant derives (`grant-expired`) and the transport is asked nothing                                                                                                                                                                                                  |
| `a_token_for_another_incarnation_than_the_enrolled_one_is_refused`              | A token for another incarnation, and a workload token against a controller enrollment, are `registry-incarnation-mismatch` before any socket call                                                                                                                                            |
| `gc_racing_a_preparation_keeps_the_pinned_layer_and_collects_it_after_release`  | A GC thread sweeping continuously removed no pinned layer while 25 prepare/recheck/release cycles ran and every tree held its content; after release GC removed exactly that layer, and the next prepare pulled it again                                                                     |
| `tampering_with_the_expanded_content_refuses_the_next_reuse`                    | A changed file in a published tree is `tree-integrity` on the next launch and on `recheck`                                                                                                                                                                                                   |
| `an_extra_file_in_a_published_tree_refuses_the_next_reuse`                      | An entry the manifest does not list is `tree-integrity`                                                                                                                                                                                                                                      |
| `a_malformed_digest_never_reaches_the_transport`                                | Four malformed or path-shaped digests are `malformed-digest` with zero transport calls                                                                                                                                                                                                       |
| `a_descriptor_for_another_digest_is_refused_and_nothing_is_published`           | `descriptor-digest-mismatch`, with no tree, pin or staging directory                                                                                                                                                                                                                         |
| `content_that_does_not_hash_to_the_digest_is_refused`                           | A host that substitutes bytes and skips its own check is caught by the cache as `blob-digest-mismatch`                                                                                                                                                                                       |
| `a_described_answer_without_a_passed_descriptor_is_refused`                     | `no-descriptor-passed`; an answer with no `SCM_RIGHTS` handle is not permission                                                                                                                                                                                                              |
| `an_answer_naming_a_path_fastenv_did_not_ask_for_is_refused`                    | `unsolicited-warm-root`; fastenv refuses an answer naming a path it did not request                                                                                                                                                                                                          |
| `a_caller_principal_the_kernel_does_not_confirm_is_refused_by_the_host`         | A hand-built frame claiming another uid is refused by the host's `SO_PEERCRED` binding, with no descriptor passed                                                                                                                                                                            |
| `a_layer_over_a_bound_is_refused_and_nothing_is_published`                      | Each of the byte, file and time bounds refuses with `expansion-exceeded` and leaves no tree, staging directory or pin                                                                                                                                                                        |
| `defeat_run_a_fixture_source_serves_a_warm_layer_the_live_source_refuses`       | See the defeat table below                                                                                                                                                                                                                                                                   |
| `defeat_run_bypassing_current_authorization_admits_a_withdrawn_repository`      | See the defeat table below                                                                                                                                                                                                                                                                   |
| `the_installed_registry_transport_serves_a_pull_and_a_launch_or_names_its_skip` | Recorded a skip by name: the installed transport was not named on this host                                                                                                                                                                                                                  |
| `every_test_that_can_skip_is_declared`                                          | The one test that can skip is declared in `ci/skips.tsv` with a reason and is a test of this file                                                                                                                                                                                            |

What ran, and what did not. Every test but one runs fastenv's real client,
framing, descriptor passing and grant mapping against a stand-in transport host
in the test file, over a real unix socket and a real on-disk blob store. The
stand-in implements the decision order ctl documents
(`ctl/docs/technical/ci-node-oci-registry.md`, "Authorized local descriptors")
and reads `SO_PEERCRED` for the caller principal. It is **not** ctl's code, and
its agreement with ctl's evaluator is not proven here.

Prerequisite omission. The installed transport host is `flowd` with an
`oci_registry:` section. No ctl build was on `PATH` on the host this evidence
ran on, so flowd was never asked.
`the_installed_registry_transport_serves_a_pull_and_a_launch_or_names_its_skip`
is the test that asks it, named by `FASTENV_REGISTRY_SOCKET`,
`FASTENV_REGISTRY_REPOSITORY` and `FASTENV_REGISTRY_DIGEST`. Without them it
records a skip by name, which `ci/skips.tsv` declares with its reason. A skip is
not a pass: until that test executes, "pull and launch preparation from a real
registry transport" is proven for fastenv's half of the protocol only.

Defeat runs:

| Run                                                                        | What it shows                                                                                                                                                                                                           |
| -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `defeat_run_a_fixture_source_serves_a_warm_layer_the_live_source_refuses`  | With the pre-feature fixture source, a layer whose repository reach the registry has withdrawn is launched again from the warm cache. The live source asks the registry on the same warm hit and refuses it `not-found` |
| `defeat_run_bypassing_current_authorization_admits_a_withdrawn_repository` | With the source's per-call repository, digest and revision checks off and the host's reachability check bypassed, the same withdrawn layer is served from the warm cache. Undefeated, it is refused                     |

Not implemented by this feature, and not claimed:

- `Mutation::Prepare` is wired to `Preparation` by `fastenv-seam-services`
  (see "The integrated native foundation, as implemented"). `Mutation::Pull` is
  not, and `build_base.rs`, `gc.rs` and `fork.rs` still
  unpack without these checks.
- The registry enrollment is in memory. Nothing persists it across a restart,
  and no operator command writes one.
- The policy revision a caller is authorized under is an input. The transport
  has no operation that reads the current revision, so a stale refusal carries
  only the newest revision this process has already observed, and refreshing it
  needs a successful call.
- No aggregate byte budget, no pull concurrency limit, and no charge of
  expanded bytes to a grant or its ancestry. The cache's per-extraction bounds
  are all that apply.
- A manifest descriptor is never asked for: over this transport the cache pulls
  one layer blob. Manifests and indexes are read only by the node registry pull
  ("The node registry pull, as implemented").
- A same-uid process can edit the cache, the manifest and the pins together.
  That uid is inside the trust boundary (chapter 9).

### Admission and volumes, as implemented

Feature `fastenv-runtime-admission-storage` implements the "Admission and quotas"
rules of chapter 4 as libraries: `crates/fastenv/src/quota/admission.rs`,
`quota/volume.rs`, `quota/durable.rs` (reached as `fastenv::quota::*`) and the
limit helpers in `run_cgroup.rs`. Evidence is `crates/fastenv/tests/runtime_admission.rs`
and the unit tests in `run_cgroup.rs`. It is developer-host (advisory) evidence.
No fastenv server and no container ran, and no server calls these libraries.

What ran on a real cgroup, and what is simulated:

| Part                                                       | How it was tested                                                                                                                      |
| ---------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| Group OOM (`memory.max`, swap 0, `memory.oom.group`)       | Real. A run cgroup under the delegated `user@UID.service` subtree, a real `sort` over the limit, `oom_group_kill` read from the kernel |
| PID creation denial (`pids.max`)                           | Real. The kernel refused forks, `pids.events` counted them, the shell was not killed                                                   |
| CPU throttling (`cpu.max`)                                 | Real. `nr_throttled` rose and the workload exited 0                                                                                    |
| Controller files written (`memory.oom.group`, `cpu.max`)   | Real, read back from the cgroup                                                                                                        |
| Controller absent or unreadable refuses admission          | Simulated. A directory with a fake `cgroup.controllers`                                                                                |
| Reservations, ancestors, headroom, volumes, fencing, crash | Real files on the developer host, real threads. No cgroup is involved                                                                  |
| Daemon crash and torn state file                           | Simulated. The ledger is dropped and reopened, and a truncated state file is read back. No process was killed                          |

Each real-cgroup test records a skip by name (`ci/skips.tsv`) when the host has no
delegated subtree with the `cpu`, `memory` and `pids` controllers. `fastenv` is
not a CI package, so the repository CI lane does not run these tests. They ran on
a developer host with the delegation.

Admission rules, all fail closed:

- **Ancestors.** A reservation is charged to its grant and to every ancestor up to
  the domain in one step. If any one lacks room, nothing is charged and the refusal
  names the grant and the dimension. A child grant cannot be wider than its parent.
  Usage is recomputed from the reservations on every check, so no counter can
  drift.
- **Dimensions.** Memory, CPU, pids, containers (prepared, running and stopping
  incarnations), pulls, expanded bytes, writable bytes, log bytes, records,
  streams, connections and network buffers.
- **Reserves.** The domain keeps a control-plane reserve and a cleanup headroom.
  Work may use only capacity minus both. Denial records, terminal events and
  cleanup draw from the headroom pool, which work never reaches. A headroom with no
  record or no log byte is refused at open.
- **Workloads.** A workload with no memory, pids, CPU or disk limit, or a limit of
  zero, is refused. A required cgroup controller that is not delegated is refused.
  A hard disk guarantee is refused. Nothing is charged by a refusal.
- **Durability.** A reservation is stored before `reserve` returns. If it cannot be
  stored, it is refused. If a release cannot be stored, the reservation stays
  charged. After a crash `reconcile` frees a holder only when the caller supplies a
  complete live inventory.
- **Phases.** Prepared, running and stopping all hold the full charge. A phase
  never moves backwards.

Volume rules, all fail closed:

- A volume records its owner principal, service scope, byte budget, inode budget,
  retain policy and attachment generation. The byte budget is reserved in the
  ledger as writable bytes.
- `exclusive-write` attach is compare-and-swap on the generation. A second writer
  is refused unless a `Liveness` source proves the old incarnation `Terminated`.
  A live or unknown writer refuses the handover. `JournalLiveness` maps only
  `Exited` and `Removed` to terminated. `Failed` and `Uncertain` are unknown.
- A writer proves itself at the point of use with `check_write`. A handover kills the
  old token at once.
- `multi-write` and any other access are refused by name. Only an explicitly
  shared read-only volume crosses service scopes, and only for its owner principal.
- Removing a service detaches. It never deletes data. A volume is deleted only on
  the owner's request, only while detached, and only if its policy is
  `delete-on-request`.

Truthful limit semantics (`run_cgroup::events_between`): CPU throttling, reaching
`memory.max`, and a refused fork are events and not exits. Only an OOM kill is an
exit, and with `memory.oom.group` it takes the whole group.

Not implemented, and not claimed:

- **Hard disk bound and storage quota status.** Implemented by
  `fastenv-runtime-storage-quota` (`crates/fastenv/src/quota/`, `tests/runtime_storage_quota.rs`).
  Rootless user-namespace tmpfs (`size`, `nr_inodes`) proves synchronous hard bounds
  for ephemeral scratch and spools under RL-1..RL-9 without extra host privilege.
  Host-provisioned `prjquota` supports durable volumes with static allocation, while
  dynamic quotactl requires optional extension `fastenv-ext-quota` (`CAP_SYS_RESOURCE`).
  Loop mounts and FUSE are rejected. Three-domain storage accounting tracks writable
  layers, persistent volumes, and capture spools. Hosts without proven hard bounds
  refuse hostile-writer profiles (`native-agent-proxy`, `ci-isolated`) rather than
  substituting polling.
- **No server wiring.** No `serve` path calls the ledger, the volume registry or the
  limit events. No launcher creates the run cgroup from an admitted reservation.
- **No event delivery.** Limit events are read from the kernel counters on demand.
  Nothing journals them or sends them on the event stream.
- **Per-grant caps on log retention, connections and network buffers** are
  accounted as reservation dimensions. Nothing yet takes such a reservation when a
  log stream, a connection or a relay opens.
- **Sibling placement versus native nested scopes** stays open. Admission charges a
  grant tree and a flat set of run cgroups. It does not depend on either answer.

Defeat runs, both in `runtime_admission.rs`:

| Mechanism removed                                        | Fixture and result                                                                                                                                                                                            |
| -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Ancestor accounting (`Defeat::SkipAncestors`)            | Two child grants that each fit, together over the domain. The defeated ledger admits both and `audit` reports `Oversubscribed` on the domain. The undefeated ledger refuses the second and its audit is empty |
| Exclusive attachment fencing (`VolumeDefeat::NoFencing`) | A stale-generation attach over a live writer. The defeated registry admits a second writer and `audit` reports `TwoWriters`. The undefeated registry refuses it                                               |

#### The setup-job volume hand-over

Feature `native-setup-job-writes-its-service-volume`. A volume registered to a service's scope is written by that
service, and by one other kind of writer: a setup job that declares it ends before the service starts. The job's
mount carries `before_service: <service_id>`, a service of the job's own deployment (`ServiceSpec`,
`volumes[]`). The field is absent from the encoding when unset, so older specs keep their digest, and an older
server refuses a spec that sets it. `create` refuses it by name (`volumes.before_service`) on a read-only mount,
on a spec without `limits.wall_clock_secs` above zero, and on a name that is no service id. The gate admits it
only when the token's grant holds that service too (`scope-denied` on field `volumes`).

At `prepare` the server attaches the job as the volume's one exclusive writer
(`Volumes::attach_hand_over`), under the same compare-and-swap fence as any writer. The grant holds only while
the service has no live incarnation: none in the journal in a state other than `exited`, `removed` or `failed`,
and no attachment of the volume's scope that is not proven terminated. A `failed` incarnation that still holds
the volume is caught by the second test. The write is revoked as every writer's is: the volume detaches when the
job's exit is recorded, or on `stop`, `remove` or an abandoned prepare, each only after its cgroup read empty.
The service then attaches as the writer, and its scope is the only one that holds the volume.

Refused, each with no job code run:

| Refusal           | When                                                                                            |
| ----------------- | ----------------------------------------------------------------------------------------------- |
| `foreign`         | A writable mount of another scope's volume with no `before_service`                             |
| `not-ordered`     | `before_service` names a service that is not the volume's scope (reported under `foreign`)      |
| `service-live`    | The service has a live incarnation                                                              |
| `writer-attached` | Another writer holds the volume. Also the service's own writer or reader while the job holds it |

The server does not know the client's run order. `before_service` is the job's declaration of it, and what the
server enforces is that the two never hold the volume together. Shared writes between two running workloads stay
unsupported.

#### Read-only attach of a shared volume

Feature `melt-native-read-only-volume-mounts`. A mount with `read_only: true` attaches as `Access::ReadOnly` and binds read-only. The volume's own scope is always admitted. Any other scope of the same principal is admitted only when the volume was registered `--shared-readonly`, and is refused `foreign` ("<id> is not shared read-only across service scopes") otherwise. A writable mount of another scope's volume stays refused `foreign` ("may be written only by its own service scope"), so a reader never writes. A Unix socket in the data directory is reachable through the read-only bind. Tests: `volume_read_only_attach_from_another_scope_needs_shared_readonly_and_never_writes` (`runtime_admission.rs`), and `read_only_mount_real.rs` on a grant host.

### Launcher moved from Melt, as implemented

Feature `fastenv-launcher-from-melt`, under the owner decision of 23 October 2026 that fastenv is the one
container launcher. Code: `crates/fastenv/src/launcher/` and `crates/fastenv/src/ns/mod.rs`. It is a library
and a launcher protocol. No `fastenv serve` path calls it, so no profile is supported because of it.

What moved from `melt-runtime`, with its tests. `melt-runtime` now calls each piece in fastenv, and its
`Runtime`, `LocalProvider` and every consumer (`melt deploy`, `testpg`, `testmail`, Platform's tests) behave as
before. Docker stays the default where it was, and nothing switches a consumer.

| Piece                                                      | fastenv module                                   | What stays in `melt-runtime`                                  |
| ---------------------------------------------------------- | ------------------------------------------------ | ------------------------------------------------------------- |
| moby's default seccomp allow list, compiled by seccompiler | `launcher::seccomp`, generated `seccomp_profile` | the install between `clone` and `execve` in its launcher      |
| Landlock path and TCP-port policy builder                  | `launcher::landlock`                             | the unprivileged tier that applies it                         |
| Health contract and the dispatch of one probe attempt      | `launcher::health`                               | reaching the network namespace (`ProbeTarget`), health policy |
| cgroup v2 usage reader, periodic sampler, sink seam        | `launcher::sampler`                              | the lifecycle spans that carry a usage summary                |

What did not move, by name. Each is the legacy `LocalProvider` path. Each stays working in `melt-runtime` until
`melt-runtime-fastenv-provider` cuts its consumers over and `melt-runtime-delete-launcher` removes it. None is
reachable from native core.

- The root tier. Native core has no root tier and no root fallback (RL-1).
- The rootless tier's `newuidmap` and `newgidmap` mapping with subordinate ranges. RL-6 forbids both.
- The bridge, veth and published-port network. RL-4 forbids network configuration, and a native job has no
  ambient network: its network namespace holds loopback only.
- The unprivileged tier: Landlock, seccomp and a ptrace supervisor with no namespaces. OD-5 rejects a
  confinement-only tier, and the `trusted` tier is rejected.
- The image store, unpack and named-user resolution. Image admission belongs to `layer_cache`
  (`fastenv-registry-authorized-cache`).
- cgroup creation with limits. fastenv's run cgroup is `run_cgroup` under the delegated subtree (RL-5).

The source guardrail (`tests/rootless_guardrail.rs`) scans the moved code like the rest of core. Its
capability scan skips only the string literals of the generated allow list, which name syscalls a job may make,
never a call fastenv makes. An identifier there, such as a planted `capget` call, is still caught.
fastenv-ns's own job filter (`ns::seccomp`, claim I-5) is unchanged. The moved allow list is not added to it
here, so the job policy is neither widened nor narrowed by this feature.

**Identity mapping.** `launcher::mapping::resolve` decides before launch whether an image runs under the one
mapping the grant gives: the invoking host uid and gid, a range of one. It returns the image identity inside and
the host identity outside. fastenv-ns writes it with `--map-user UID:GID`. The version 1 server does not call
`resolve`: it takes the numbers a spec names ("An image identity" below). fastenv-ns
refuses a zero uid or gid at parse and again before the user namespace exists, so no job holds root inside it.
Without `--map-user` it maps the invoking identity to itself, as the version 0 `exec` seam always has. The image
refusals are in the matrix below.

**An image identity.** A version 1 spec may name `image_user: {image_uid, image_gid}`. The provider does not read the image to
find it: the caller resolves a name in the image (`melt/docs/design/deploy.md`, "The image user"). The server
hands the pair to its launcher as `JobDelivery::user`, and `NsHold` passes it as `--map-user`. The mapping is
still the one the grant gives, a range of one: the named identity inside the user namespace is the server's own
host uid and gid outside it. So the job holds nothing more on the host, and files the server's uid owns show as
the named identity inside. `Capabilities::map_user` is `HoldLauncher::maps_user()`, which `NsHold` answers from
the installed launcher's `map-user` feature. The image conditions of `launcher::mapping::resolve` are not applied
on this path. A file an image layer gives another owner is, in the expanded tree, the server uid's, as every
file of that tree is. The socket grant gate still refuses `user`, `uid`, `gid` and every other key that
chooses a host account (`host-account-unauthorized`), anywhere in a request. The identity here is the image's
side of the mapping, and its keys say so: no request chooses the host side.

**Prepare barrier.** `fastenv-ns run --barrier` holds the job after every layer is installed: the namespaces, the
read-only root, no_new_privs, the capability drop, Landlock and the seccomp filter. The job writes `prepared` on
the status fd and reads one byte from fd 4, whose only write end the daemon holds in a `launcher::barrier::Barrier`.
Only the release byte lets it exec. EOF, or any other byte, ends it with `prepare barrier: ECANCELED` or `EPROTO`
and exit 125, and no image or pre-start code runs. The held process is the one that execs, so its pid and start
time do not change. `Barrier::release` takes an `ActivationGrant`. Only `ActivationGrant::authorize` makes one,
and only when the journal holds the incarnation in `activating` with a durable identity equal to the one the
daemon observes now. `fastenv-ns features` prints `barrier map-user`. A launcher installed before this feature
prints its usage instead.

Evidence, all developer-host and advisory. CI runs the first two.

- `crates/fastenv/tests/launcher_barrier.rs` runs the barrier conformance (`launcher::barrier::conformance`)
  through `PlainHold`, a fixture with no isolation that holds at the same barrier code fastenv-ns runs, with a
  real journal: code is held until activation, a grant needs the journal's `activating` and the observed
  identity, another incarnation's grant is refused, the authorized release execs with a stable pid and start
  time, and a closed barrier runs nothing (13 assertions). It runs the mapping conformance too. The fixture
  creates no cgroup, so the identity's cgroup is the reserved name, not an observation.
- The unit tests of each moved module, and `melt-runtime`'s tests that call them (`unprivileged.rs`, `testpg.rs`,
  `containers_only.rs`, `provider_conformance.rs`, `docker_provider.rs`), pass on a developer host as uid 1003.
  The root-tier and rootless-tier tests need root or the extra ids RL-6 rules out, and are declared in `ci/not-run-in-ci.tsv`.
- `grant_host_the_prepare_barrier_holds_in_a_job` and `grant_host_a_mapped_job_runs_as_the_image_user` run the
  same conformance and the mapping through fastenv-ns under the host grant. They have not run: the fastenv-ns
  installed at the grant path predates this protocol, and they report themselves not run by name until an
  operator reinstalls it from this commit. Grant-tier proof of the barrier and the mapping is outstanding.
- On a grant host, `grant_host_job_runs_as_the_user_with_no_capabilities` passes against the installed
  launcher. The capability drop it checks runs before the barrier and is unchanged by this feature.

Defeat runs. `Defeat::ReleaseBeforeAuthorization` makes the fixture exec at once after `prepared`. The
conformance fails `code-is-held-until-activation` and `closing-the-barrier-runs-no-code` by name.
`mapping::conformance::Defeat::RootFallback` maps a root image to uid 0 instead of refusing it. The conformance
fails `root-image-is-refused` and `root-group-is-refused` by name.

Not done here, each owned by a dependent feature: the server wiring of `prepare` and `activate` to the barrier,
since landed by `fastenv-wire-lifecycle-server` ("The version 1 lifecycle server, as implemented"); the
preparation timeout, still unimplemented; the CCSD side of the activation receipt (`ccsd-bind-session-to-container`, landed as a library against a fixture source: see `ccsd/docs/architecture.md`; receipt verification and durable consumption at the barrier landed in `fastenv-credential-activation`, see "Credential activation, as implemented"; fastenv's `attest` operation and the receipt's wire message landed in `fastenv-serves-attest-and-receipt`, see "attest and the receipt frame, as implemented"),
registry transport (`fastenv-registry-live-source`), log and event streams, since landed by
`fastenv-wire-event-log-streams`, recursive containment
(`ctl-nested-containers-via-fastenv`), named-user resolution from an image's own files, and any consumer
cutover. No owner decision is changed or needed by this feature.

### The I-5 payload denial run, as implemented

Feature `fastenv-defeat-run-i5`. Code: `crates/fastenv/src/ns/i5_run.rs`,
`ns::seccomp::job_filter_without`, the list regressions in
`crates/fastenv/src/security_regression.rs`, and the grant-tier tests in
`crates/fastenv/tests/grant_host.rs`. It is a library and a test, not a server
path, so no profile is supported because of it.

What runs, at fixture tier, everywhere including the unprivileged CI lane:

- A payload is a forked process that sets `no_new_privs`, installs the real
  `ns::seccomp::job_filter()`, makes one call, and reports `(rc, errno)` through
  a pipe. Every call on the denylist is EPERM, `clone` with a `CLONE_NEW*` flag
  is EPERM, and `clone3` is ENOSYS.
- The architecture branch: an x32 syscall number kills the payload by SIGSYS,
  and the same number outside the filter does not.
- The positive case: the payload still does file IO, anonymous memory, a plain
  `fork` and `wait`, `uname` and `clock_gettime`, and still runs `/bin/sh`,
  `git`, the compiler and the linker. A program that fails unconfined too is
  named as not run, never counted and never failed.
- The positive control: the same call with no fastenv filter installed, so a
  denial is never read as the filter's work by default.
- The defeat run: the job filter with one rule dropped
  (`ns::seccomp::job_filter_without`, called only from `ns::i5_run`). Either the
  call is exposed, which attributes the denial to the filter, or it stays denied
  and the run names the independent layers it observed on that host. The method
  carries its own control on `getppid`, so a harness that cannot see a forbidden
  success fails rather than passing quietly.
- The record is handed to `conformance::acceptance::I5_DEFEAT_RUN`, which
  refuses it: the tier is below the contract, the runner is not protected, there
  is no grant host, and no `fastenv-ns` was observed. A fixture relabelled as
  grant evidence is refused as above its provider ceiling.

What does not run. The grant-tier half: six `grant_host_*` tests that run the
same cases through the launcher at the grant path in a real job. They need
`fastenv-ns` installed by root with its AppArmor profile on the protected runner
grant profile, they are listed by name in `ci/not-run-in-ci.tsv`, and they print
`not run: <test>: <reason>` otherwise. No grant host has run them, so I-5 has no
grant-tier proof, and this
run is advisory. The full record, with the kernel, host, profile, commit and
per-case assertions, is "What the I-5 defeat run recorded" in
[redesign-architecture.md](redesign-architecture.md).

### The version 1 lifecycle server, as implemented

Feature `fastenv-wire-lifecycle-server`. Code: `crates/fastenv/src/wire_server.rs`
and `service::serve_v1`, with `backend::WireBackend::connect_with_token` as the
client half and the version 1 request view in `socket_grant` as the gate's.
Evidence is `crates/fastenv/tests/wire_lifecycle.rs` (14 tests, every lane) and
`grant_host_the_v1_lifecycle_server_runs_a_real_service` in
`crates/fastenv/tests/grant_host.rs`, which has not run.

What is served. A connection negotiates a major version before any operation
and the server then answers `capabilities`, `create`, `prepare`, `activate`,
`status` (the `snapshot` query), `operation`, `stop` and `remove`, since
`fastenv-native-server-replace` also `replace`, and since
`fastenv-native-server-exec` also `exec`.
`Capabilities` reports exactly those seven mutations (`create`, `prepare`,
`activate`, `replace`, `stop`, `exec`, `remove`; five when this feature landed), the one tier `grant`, the
one credential mode `none`, `durable_operations: true`, `generations: true` and
the 1 MiB frame bound. It reported `events: false` and `logs: false` when this
feature landed; `fastenv-wire-event-log-streams` serves both, so `events` is
now `true` and `logs` is `true` on a daemon with a capture spool configured
("The wire event and log streams, as implemented"). Nothing else is
advertised, and `Capabilities::admit` refuses every other operation by field
with the capability it lacks, before any side effect.

What each operation does:

- `create` admits the profile against the host's proven storage bound,
  allocates the next immutable generation by compare-and-swap, and writes the
  spec once, fsynced. Since `fastenv-native-server-replace` the spec is written
  before the allocation, under its scope and its own digest, and the generation
  names that digest; a spec an earlier daemon wrote under the generation's key
  is still read. A second `create` of the same
  service is `already-exists`.
- `prepare` allocates a fresh incarnation, reserves memory, CPU, pids, disk and
  one container slot atomically up the grant chain, makes the cgroup
  `inc-<incarnation>` under the daemon's reserved root with those limits, starts
  the job held at the prepare barrier, places the held process in the cgroup,
  then journals the process identity the host reports for it (boot ID, PID,
  start time, cgroup). No image code has run when it returns. A second
  `prepare` while one incarnation of the generation is live is
  `incarnation-live`. Nothing is charged by a refusal, and a failure after the
  launch closes the barrier, releases the reservation and fails the incarnation.
- `activate` moves the incarnation to `activating`, which the journal refuses
  without a durable identity, reads the identity from the host again, and
  releases the barrier only under an `ActivationGrant` that matches both. The
  release is the one external effect; a crash after it leaves the operation
  `unknown`. A barrier no instance of this daemon holds is `barrier-closed`:
  nothing pretends a release happened.
- `stop` resolves only the incarnation the request named. A job still held at
  the barrier is ended by closing it, with no signal. Otherwise the daemon opens
  a pidfd for the journalled PID, checks the pinned process's start time and
  cgroup against the journalled ones, and signals through that pidfd alone:
  `SIGTERM` within the grace, then `SIGKILL`. A PID that fails any part is
  `identity-mismatch` and is never signalled. Whatever the entrypoint left is
  killed by cgroup, then the cgroup is removed and the reservation released.
- `remove` is terminal: the journal takes it only from `exited` or `failed`, so
  it can never end a running process.
- `status` names the incarnation the service is running: the live incarnation of
  the newest generation, or the newest allocated when none is live.
  `Journal::snapshot` orders by allocation (`IncRec::seq`), because an
  incarnation ID is a fresh UUID and does not order.
- `operation` returns the stored operation of a request ID under the presenting
  principal. A request the principal never made is `not_found`, never success.

Authority. Every request line presents a `fgt1` job token and is bound to the
kernel's `SCM_CREDENTIALS` for the process that wrote that line, pinned through
a pidfd (`socket_grant`). The principal, the scope, the image, the tier, the
profile and every per-request ceiling come from the token's grant, never from
the request. On a version 1 line one function (`socket_grant::verb_of`) names the verb, and
the gate and the server both use it. A line carrying both `query` and `body.op`
is refused. The gate reads the tier, profile, image digest, egress, volumes and limits
from `body.spec`, so a host hook, a host path, a host account, a reserved
attribute (including inside the spec's own `env`, `labels` or `annotations`
maps), an undeclared endpoint and the `trusted` tier are each refused by name.
`operation` is scopeless: it names a request ID inside a durable session, and
the journal only ever returns a request of the presenting principal. The server
asserts its own uid is not 0 and never changes uid, chowns for a caller, or
falls back to a weaker provider.

`credentials.mode` is `none` only, so nothing in this path waits on CCSD. `file`
is refused because no secret is materialised, and `ccsd-proxy` because
activation binding does not exist. Both name the capability they need.

Restart. `Server::open` replays the journal, runs `recovery::reconcile` before
the first accept, then reconciles the admission ledger against the journal's
live inventory and removes the reserved cgroup of every incarnation that is no
longer live. Only then is the token authority marked recovered; until it is,
every request is `recovery-incomplete`. The daemon holds the only write end of
each barrier, so a daemon that dies releases nothing: a held job reads EOF and
exits 125 with `prepare barrier: ECANCELED`, having run no image code. A pidfd
is kept for every adopted process, so a PID the journal names cannot come to
mean another process while the daemon runs.

What ran, and what is a fixture. `crates/fastenv/tests/wire_lifecycle.rs` runs
the daemon as a separate operating-system process over a real unix socket with
`SO_PASSCRED`, a real client (`WireBackend` over `UnixTransport`), a real
fsynced journal, a real on-disk admission ledger, a real barrier pipe and a real
`/bin/sh` that execs `sleep`. The daemon is ended with SIGKILL or stops dead at
a named durable boundary, and the next daemon reconciles. cgroup v2 delegation
is the one fixture: an ordinary uid on a host with a read-only `/sys/fs/cgroup`
cannot make a cgroup, so `wire_server::fixture` lays the cgroup tree out as
ordinary files and reports its membership in place of `/proc/<pid>/cgroup`.
Start times, pidfds, signals and kills stay the kernel's. The run therefore
proves the wiring, the durability and the refusals; it proves no containment and
no profile, and it is developer-host (advisory) evidence, never grant-tier
proof.

| Case                                                                            | What it asserts                                                                                                                                                                                                                                                                                                       |
| ------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `the_server_advertises_only_what_it_implements`                                 | The five mutations, one tier, one mode, no egress; the shared adapter vectors over the socket; `pull` refused by name though the grant allows it. It asserted no events and no logs when this feature landed; it now asserts the served event stream and that a daemon with no capture spool advertises no log stream |
| `only_credentials_mode_none_is_served_and_the_trusted_tier_is_refused`          | `file` and `ccsd-proxy` refused with `credentials:<mode>`; `trusted` refused as `unsupported-tier`; nothing created                                                                                                                                                                                                   |
| `the_gate_refuses_host_paths_host_accounts_and_reserved_attributes`             | `host-path-refused`, `host-account-unauthorized`, `reserved-attribute` (also inside `spec.env`), `not-granted` for an undeclared endpoint, `scope-denied`, `token-missing`                                                                                                                                            |
| `one_real_service_runs_through_the_whole_version_one_lifecycle`                 | create, prepare, activate, status, operation, stop, remove on one real process; the barrier holds until activate; one durable identity; the cgroup made and removed with it                                                                                                                                           |
| `a_daemon_that_dies_at_the_intent_boundary_leaves_unknown_and_launches_nothing` | Intent durable, nothing launched; the operation is `unknown`; the same request ID is never driven again; a new request ID works                                                                                                                                                                                       |
| `a_daemon_that_dies_at_the_launch_boundary_runs_no_code_and_reconciles`         | The held job dies with its daemon and runs no image code; the incarnation has no durable identity, is failed at restart, its cgroup swept and its reservation freed                                                                                                                                                   |
| `a_daemon_that_dies_at_the_result_boundary_leaves_a_running_service_uncertain`  | The release happened; the operation is `unknown`, the incarnation `Uncertain`, adopted and left running; a stop of it ends the process the journal named                                                                                                                                                              |
| `a_caller_that_dies_before_its_reply_does_not_duplicate_the_launch`             | A caller killed before it reads its reply; the re-enrolled caller's retry is answered from the record; one request ID, one incarnation                                                                                                                                                                                |
| `a_stale_stop_is_refused_and_the_replacement_keeps_running`                     | A stop naming an exited incarnation is `incarnation-state`; the replacement's process is untouched and `status` names the replacement                                                                                                                                                                                 |
| `a_journalled_pid_that_now_names_another_process_is_never_signalled`            | The journalled PID reports another start time and cgroup: the stop is `identity-mismatch` and the process stays alive                                                                                                                                                                                                 |

Defeat runs, both in `tests/wire_lifecycle.rs`:

| Mechanism removed                                                      | Fixture and result                                                                                                                                                                                                                                                                         |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Durable request verification (`wire_server::Defeat::NoDurableRequest`) | The server stops presenting the caller's request ID to the journal, so nothing dedups. A daemon dies at the launch boundary and the caller retries the same request ID: the defeated server launches a second job (two incarnations), the undefeated one answers from the record (one)     |
| Incarnation verification (`Defeat::NoIncarnationVerification`)         | The journal stops checking a mutation's target (`journal::Defeat::DisableIncarnationChecks`) and the server resolves a `stop` to the service's live process instead of the named one. The stale stop then ends the replacement; undefeated it is refused and the replacement keeps running |

Not implemented by this feature, and not claimed:

- `pull`, `replace`, `signal`, `exec`, `list`, `adopt`, `events`, `logs`, `gc`,
  `bind_resource` and `attest` had no wire server when this feature landed.
  `replace` has one now, in "`replace`, as implemented", and so does `exec`,
  in "`exec`, as implemented", and so does `attest` (with an enrolled receipt issuer), in "attest and the receipt frame, as implemented". The others still have none. `Capabilities` does not list
  them (`bind_resource` is an in-process seam: see "Credential activation, as implemented"), and each is refused by field. The controller and replica operations
  had no server either when this feature landed; they have one now, in
  "The controller and replica reservations, as implemented", and so do `events`
  and `logs`, in "The wire event and log streams, as implemented".
- Image admission. `prepare` runs the spec's command through the launcher's own
  root; it does not resolve the spec's image digest to a tree. The digest is
  admitted by form, must be named in the grant, and is hashed into the
  generation's immutable spec digest, and nothing else uses it. The layer cache
  and the live registry source are still called by no server.
- The preparation timeout. The launcher owns its own
  wait for `prepared`; a job that never reaches the barrier fails `prepare`
  through the launcher's error, with no deadline of the server's own. Health is
  the measurement of the declared readiness probe (see "Health in the snapshot,
  as implemented"), not a recurring health check. The wall-clock deadline of a timed job is not
  the server's either: `fastenv-runtime-watchdog` put it in the independent
  domain watchdog, and this server only admits, enrolls and reconciles it
  ("The independent domain watchdog, as implemented").
- Event and log streams. No streaming transport was served by this feature, so
  `events` and `logs` were `false` in its `Capabilities` and its client refused
  them. `fastenv-wire-event-log-streams` serves both; everything else in this
  list is unchanged.
- Volumes, the per-grant caps on log retention, connections and network
  buffers, and limit-event delivery. `prepare` takes the workload reservation
  and nothing else.

- No operator command issues a token. `fastenv serve` binds no version 0 socket
  by default and serves version 1 with `--wire-socket`. `service::serve_v1` takes a `Server` a caller built, and the only
  callers are the tests above.
- Grant-tier proof. `grant_host_the_v1_lifecycle_server_runs_a_real_service`
  has not run: it needs `FASTENV_HOST_GRANT=1` on a grant host, a `fastenv-ns`
  at the grant path that speaks the `barrier` protocol, and a delegated cgroup
  v2 subtree. It is listed by name in `ci/not-run-in-ci.tsv` and prints
  `not run: <test>: <reason>` otherwise. No profile is supported because of this
  feature.

### A job's lifetime is the server's, not a connection's

Feature `fastenv-job-outlives-preparing-connection`. Code: `LaunchThread` in
`crates/fastenv/src/wire_server.rs`. fastenv-ns sets `PR_SET_PDEATHSIG`, and
Linux sends that signal when the thread that forked the process ends, not when
the process ends. The server used to start fastenv-ns from the thread serving
the connection that sent `prepare`, so closing that one connection killed the
job. A client that reconnects, as Melt and flowd do ("Melt and flowd reconnect
to that configured service" in
[03-architecture.md](../../../docs/technical/runtime-architecture/03-architecture.md)),
would have killed its own running jobs.

Every launch now runs on one thread the server owns for its whole life. A
connection that closes ends nothing it prepared or activated. The launch thread
ends only when the server is dropped, which in a throwaway server is what a
restart does, and when the server process dies. The job then dies with its
server, as it did before this feature, and the owner decided on 6 November 2026
that it stays so (see "A job ends with its server"). The timed-job deadline is
the domain watchdog's, not this thread's. `stop` and `remove` still end every process of the incarnation they
name.

Evidence is `crates/fastenv/tests/wire_connection_lifetime.rs`, grant evidence
from an unprotected developer host, advisory. Each test prints `not run:` with
the throwaway refusal's name where the host allows no throwaway server.

| Case                                                                         | What it asserts                                                                                                                                                                                                     |
| ---------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `a_job_outlives_the_connection_that_prepared_it_and_ends_at_its_stop`        | One connection creates, prepares and activates a real job and closes; the job is alive, and a second connection sees it `running`, stops it (the process is gone, the cgroup empty) and removes it (no cgroup left) |
| `a_job_still_ends_when_its_server_dies`                                      | A restart of the server ends a job the old server started, after the connection that started it had already closed                                                                                                  |
| `defeat_a_job_launched_from_the_connection_thread_dies_with_that_connection` | `wire_server::Defeat::LaunchOnConnectionThread` starts fastenv-ns from the connection's thread again: the job dies when that connection closes                                                                      |

The identity line client (`crates/fastenv/src/bin/fastenv-line-client.rs`) no
longer keeps a connection open per job: every line it sends goes on a fresh
connection.

### A job ends with its server

Owner decision, 6 November 2026. The owner was asked: "Should a native job keep
running when its fastenv server dies, so the next server takes it over?" The
owner answered "no". On the Native provider every job ends with its server. A
restarted server reports each such incarnation as ended, with a reason. It never
adopts it and never relaunches it.

How this fits canon. Chapter 3 says "Long-lived services may survive daemon
death for adoption, while job policy can require termination". Chapter 4 says
"Processes that were already activated may be adopted". Both allow adoption and
neither requires it. This decision takes the termination branch for the Native
provider. The server's own recovery still adopts a process it can prove running
(`recovery::reconcile`). A Native job never gives it one: fastenv-ns sets
`PR_SET_PDEATHSIG`, and the server's launch thread ends with the server. The next
server finds the process gone and moves the incarnation to `exited` with the note
`the process is gone`. fastenv-ns is unchanged.

**A job still exiting at restart** (feature `grant-host-reference-run-diagnosable-and-stable`). The kill is
asynchronous, so the next server can still see the old job's process. A launcher whose jobs end with their server says
so (`HoldLauncher::jobs_end_with_server`, true for `NsHold`). For it, recovery never adopts such a process
(`recovery::JobsAtRestart::EndWithTheirServer`). It kills it and its cgroup, and records `exited` with the note
`the job ended with its server`, or `failed` for a job never activated. A cgroup that does not empty within the 2
second cleanup grace holds the incarnation `uncertain`, which refuses a new exec, until the server's recheck timer or a
later restart finds it empty (see "A job never reads running after its process is gone").

The failure this fixes. A server that adopted the exiting process read it `running`. A new exec on it passed the
incarnation check, found no image pin, because the pin belonged to the dead server, and was refused as
`image: pin-lost` with the missing capability `image-admission`. The same refusal was reproduced on the developer host
with the installed launcher, on the server code before this change, by holding the old job in its exit with `ptrace`
across a restart. In the death-boundary case, which retries its exec across a restart, that refusal reads
`REFUSED, unsupported: image-admission`.

That refusal failed `record-profile` in all three grant-host reference cases on 27 November 2026 at main `b086369ae`.
That this path caused it is inferred from the code and the reproduction. That run logged no reason, so another image
admission refusal is not ruled out. The next one is logged with its step and reason. Tests:
`a_job_still_exiting_at_restart_ends_with_its_server_and_is_never_adopted` (`tests/native_faults.rs`, grant tier) and
two cases in `tests/runtime_journal.rs`.

**A job never reads running after its process is gone** (feature `fastenv-job-state-after-server-death`). The cause:
recovery decided once, when the server opened, and nothing watched what it left live. The thread that records a job's
own exit is started only by the daemon that launched the job. So, for a launcher whose jobs can outlive their server,
an adopted job whose process exited later read `running` with no end, and so did a job adopted while it was still
exiting (`recovery::reconcile_one`). For every launcher an `uncertain` one waited for the next restart. The Native
provider had already stopped adopting an exiting job ("A job still exiting at restart" above), so this does not claim
a new fix for the `record-profile` failure of "reads Running, not ended".

The version 1 server now decides again about every incarnation its restart left live, with the same rule
(`recovery::reconcile_incarnation`).

- Before it answers a request or opens a stream, it checks the pidfd of each adopted incarnation that does not read
  `uncertain`. An exited one is finished first, so no later read says `running`. A gone process leaves `exited` with
  `unobserved` and the note `the process is gone`, or `failed` for one never activated. The charge, the volumes and
  the deadline go back only on a cgroup proven empty.
- A cgroup that does not empty holds the incarnation `uncertain`, with the reason.
- A timer repeats the check every second and also decides each such `uncertain` incarnation. One whose activation
  was in flight stays `uncertain` while its process runs, and is finished once it is gone.
- A `stop` of such an incarnation records its end itself. The check and the timer leave it alone until the stop's
  result is stored.

**The edges of that rule** (feature `fastenv-job-state-edge-cases`).

- **A job that dies as its stop begins.** For every job, adopted or launched by this daemon, a `stop` holds that
  job's gate from before its intent is journaled until `stopping` is recorded. A request that arrives meanwhile, and
  a stream open, wait for that record, so neither answers `running`. The record of the job's own exit and the recheck
  move the job only under the same gate. A job's own exit is recorded only while the job still reads `running`. A
  `stop` that finds the process already gone records `exited` with `unobserved` and the note
  `the process was already gone when the stop reached it`. A job that ended before the stop took the gate keeps the
  record it has, and the stop is refused on `incarnation-state`.
- **A recovery write the journal refuses.** When neither the end nor `uncertain` can be recorded, the daemon shows
  the incarnation as `uncertain` in the snapshot and in every other read of its state, with a note in the snapshot
  that says the write was refused and is retried. Nothing is written for that hold, so it is not an event.
  The charge, the volumes and the deadline stay. The timer retries every second, and the first move the journal takes
  ends the hold. A restart decides again from the record. A terminal record that only fails to reach the disk is not a refusal: it is kept in memory and reported as not durable ("Journal and recovery,
  as implemented").
- **A stream open.** It runs the same check as a request before it answers.
- **Any refused write of a job's move** (feature `fastenv-refused-journal-write-marks-job-uncertain`). One rule at the
  journal: when `Journal::transition` or `Journal::complete_noted` cannot write a move of a live incarnation (an exit, a
  stop, a failure or `uncertain`), the incarnation is shown `uncertain` in every read, with a note that the write was refused
  and is retried. This covers a launched job's own exit and a `stop` of a job taken over after a restart, as well as the
  recovery writes above. The admission steps (`preparing`, `prepared`, `activating`) are not covered: no job runs yet. The
  hold is in memory, so it is not an event. The recheck timer decides every held incarnation again from the process and the
  cgroup, starts when a hold is made, and ends when none is left. A job whose process still runs keeps the hold until a
  `stop` is recorded. The first move the journal records ends the hold.
- **A read waits for the release that follows an end.** The recheck records an end and gives back the charge, the volumes
  and the deadline under the job's gate, so a read that follows the end waits for the release. `Config::release_pause` is a
  debug pause between the two.

An open event stream learns of an end from the timer or from another request, so it can learn late: one interval, plus
the 2 second grace of each `uncertain` cleanup the timer waits out before it. The 1 second interval is an
implementer default, not an owner decision. Adoption applies only to a launcher whose jobs can outlive their server.
On the Native provider every job still ends with its server.

| Test (`tests/wire_lifecycle.rs`, a real daemon process ended with SIGKILL)                     | What it checks                                                          |
| ---------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| `a_job_whose_payload_died_with_its_server_reads_ended_with_a_reason`                           | The next daemon's first answer says it ended, with the reason           |
| `a_job_alive_across_a_restart_is_adopted_and_reads_running_until_its_payload_dies`             | Adopted and `running`. The first read after the payload dies says ended |
| `an_uncertain_recovered_job_whose_payload_dies_is_ended_without_another_restart`               | The timer finishes an `uncertain` one once its process is gone          |
| `a_recovered_job_whose_cgroup_empties_late_is_ended_by_the_timer`                              | Held `uncertain` and charged, then finished once the cgroup reads empty |
| `a_stop_of_an_adopted_job_is_not_overtaken_by_a_read_or_the_timer`                             | The stop's own result is stored                                         |
| `defeat_run_without_the_recheck_an_adopted_job_reads_running_after_its_payload_died` (defeat)  | Without the recheck the job reads `running` after its payload died      |
| `a_payload_killed_as_its_stop_begins_ends_with_a_reason`                                       | A paused stop, a killed payload: no `running` read, ended with a reason |
| `an_adopted_payload_killed_as_its_stop_begins_ends_with_a_reason`                              | The same for an adopted job                                             |
| `defeat_run_without_the_stop_hold_a_dead_job_reads_running_as_its_stop_begins` (defeat)        | Without the hold the dead job reads `running` during the pause          |
| `a_refused_recovery_write_leaves_the_job_uncertain_and_is_retried`                             | Refused writes: `uncertain` and charged, then recorded on disk          |
| `defeat_run_without_the_unrecorded_hold_a_refused_recovery_write_reads_running` (defeat)       | Without the hold the dead job reads `running`                           |
| `opening_an_event_stream_records_the_end_of_a_dead_adopted_job`                                | With the timer an hour away, a stream opened after the death has it     |
| `defeat_run_without_the_stream_open_check_the_stream_misses_the_end` (defeat)                  | Without the check at the open the stream does not carry the end         |
| `a_refused_write_of_a_jobs_own_exit_leaves_it_uncertain_and_is_retried`                        | A refused own exit reads `uncertain` and charged, then is recorded      |
| `defeat_run_without_the_journal_hold_a_refused_own_exit_reads_running` (defeat)                | Without the journal hold the job reads `running`                        |
| `a_refused_stop_write_after_a_takeover_leaves_the_job_uncertain`                               | A refused stop after a restart reads `uncertain`, then a stop records   |
| `defeat_run_without_the_journal_hold_a_refused_stop_reads_running` (defeat)                    | Without the journal hold the job reads `running`                        |
| `an_event_stream_opened_during_a_paused_stop_reports_the_true_state`                           | The open waits for the stop, and the stream carries the end             |
| `defeat_run_without_the_stop_hold_a_stream_opens_during_a_paused_stop` (defeat)                | Without the hold the open is answered during the pause                  |
| `a_read_of_an_end_waits_for_the_release_that_follows_it`                                       | A paused release: a second read waits for it                            |
| `defeat_run_with_the_release_outside_the_gate_a_read_sees_the_end_before_the_release` (defeat) | Outside the gate the read sees the end with the charge still held       |

At grant tier, the job still exiting at restart in `tests/native_faults.rs` is finished by the same daemon once it has
gone. These are developer-host and fixture runs, advisory.

What a provider declares. `FaultControl::adoption` has no default. Every
provider says whether it adopts. `Ok` declares adoption, and the cases run every
step on the same incarnation after a restart. `Err(why)` declares that every
job ends with its server, and the cases check that guarantee in place of the
adoption steps. The journal fixture and the Docker provider declare adoption.
The Native provider declares none (`conformance::native::NO_ADOPTION`).

The guarantee, checked by `ended_with_its_server` in
`crates/fastenv/src/conformance/cases.rs` after the case's restarts: the service
still names the same incarnation (no relaunch), that incarnation reads `exited`
or `failed` with a non-empty note, a new exec on it is refused on `incarnation`
and runs nothing, and its events record exactly one end with no lifecycle move
after it.

### The faults-using cases at grant tier

Features `fastenv-native-fault-cases-at-grant-tier` and
`fastenv-native-jobs-end-with-server`. Code:
`crates/fastenv/src/conformance/mod.rs` (`FaultControl::adoption`),
`conformance/native.rs` (`NO_ADOPTION`), `conformance/cases.rs`
(`ended_with_its_server`) and `conformance/cases_limits.rs`. Evidence is
`crates/fastenv/tests/native_faults.rs`, the main run in
`tests/native_conformance.rs` and the exec catalog run in `tests/wire_exec.rs`,
grant evidence from an unprotected developer host, advisory.

The main Native run starts its harness with `NativeHarness::start_with_faults`,
so every case that calls `ctx.faults()` reaches its body. Every one of them
passes against the Native provider: the duplicate, the changed body, the lost
reply, scope and incarnation targeting, the activation barrier, the explicit
retention gap, and the four restart cases below.

The four restart cases keep every assertion that does not need adoption. For a
provider that declares no adoption, the step that needed the same incarnation
running after a restart is replaced by the guarantee in "A job ends with its
server". A provider that declares adoption still faces the adoption steps.

| Case                                                    | What runs for a provider that declares no adoption                                                                                                                                                                                                                                                                                   |
| ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `retry-uncertain-exec-is-never-rerun`                   | The interrupted exec is listed, answers `unknown` across two restarts and ran once. In place of a new exec on the same incarnation: the incarnation ended with its server, a new exec on it is refused and runs nothing, and the interrupted exec still ran once. A provider that declares adoption fails if the new exec is refused |
| `recovery-death-at-every-durable-boundary`              | Each boundary whose retry is answered from the journal is checked in full. A boundary whose retry must run the exec anew is refused on `incarnation`, runs nothing, and stays refused across a second death. At every boundary the incarnation ended with its server                                                                 |
| `events-replay-across-restart`                          | The events before the restart replay unchanged after it. The restart adds only lifecycle events of the incarnation, after the head, with exactly one end. A second restart changes nothing. Resuming at the head is empty and a cursor ahead of the head is refused                                                                  |
| `recovery-process-mount-pin-and-credential-inventories` | After a restart every stored operation reads back, no removed incarnation's mount or process is revived, the service names no second incarnation. The running job's cgroup is empty, its pidfd pin reads gone, the incarnation ended with its server, and remove then leaves no host mount and an empty cgroup                       |

Defeat runs, in `tests/native_faults.rs`. A fault control whose restart does
nothing fails the death-boundary check over a real `prepare`, and fails the
catalog's `recovery-death-at-every-durable-boundary` case (the server left dead
answers the retry with a refusal). A server that relaunches each dead job of the
case after a restart fails the same case. A provider that declares adoption and
does not adopt fails `retry-uncertain-exec-is-never-rerun`. A provider that
declares no adoption and leaves a process in the ended incarnation's cgroup
fails `recovery-process-mount-pin-and-credential-inventories`.

### `replace`, as implemented

Feature `fastenv-native-server-replace`. Code: `crates/fastenv/src/wire_server.rs`
(`SERVED_MUTATIONS`, `do_generation`, `write_spec`, `read_spec`) and
`crates/fastenv/src/journal.rs` (`validate_target`, `allocate_generation`).
Evidence is `crates/fastenv/tests/wire_replace.rs`, developer-host (advisory)
evidence with the same cgroup fixture as `wire_lifecycle.rs`.

`replace` is served and advertised: `SERVED_MUTATIONS` lists it, so
`capabilities` reports it and `Capabilities::admit` admits it. It is a
compare-and-swap on the service's current generation. The journal compares the
request's `expected_generation` with the current generation when it records
intent, and again under its lock when it allocates. A stale, absent or future
`expected_generation` is refused by field (`expected_generation`,
`stale-generation`) before intent, so nothing is journalled, stored or
allocated. A service with no generation is `unknown-scope`.

What it does. It admits the profile against the host's storage bound, stores
the new spec fsynced under its scope and digest, then allocates the next
generation, whose journal record names that digest. The spec is immutable: a
generation's digest is written once and never rewritten, and `read_spec`
refuses a stored spec whose digest is not the generation's.

What it does not do. It touches no incarnation, as chapter 4 says ("never
mutate a running incarnation") and the catalog case
`lifecycle-generations-and-incarnations` asserts. The running incarnation keeps
its own generation's spec and stays the one `status` names. The old incarnation
ends only through `stop`, which names it exactly and signals it through its
pidfd. The new generation runs only through a fresh `prepare` at the new
generation and an `activate`. A `prepare` that names the old generation is
`stale-generation`.

Restart. The spec is durable before the generation, so no restart leaves a
generation without its spec. A daemon that dies after intent leaves the
operation `unknown` and the generation unchanged. A daemon that dies after the
allocation and before the result leaves the operation `unknown`, the new
generation durable and preparable, and the running incarnation adopted. The
same request ID is answered `unknown` and allocates nothing. A spec stored by a
request that died before allocating is an unreferenced file.

| Case                                                                                   | What it asserts                                                                                                                                                                                                    |
| -------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `replace_advances_the_generation_and_the_old_incarnation_is_stopped_through_its_pidfd` | `replace` advertised; generation 2 allocated once per request ID; the generation 1 process untouched; a generation 1 `prepare` refused; generation 2 runs its own spec; `stop` of the old incarnation ends only it |
| `a_stale_generation_is_refused_by_name_and_nothing_changes`                            | Stale, absent and future `expected_generation` refused as `stale-generation`; no operation, no stored spec, no generation; generation 2 still runs its own spec                                                    |
| `a_daemon_that_dies_between_allocate_and_activate_leaves_a_consistent_journal`         | Death after allocation: `unknown`, generation 2 durable with its spec, the old process adopted and running, the retry allocates nothing, generation 2 prepares and activates                                       |
| `a_daemon_that_dies_before_replace_allocates_leaves_the_generation_unchanged`          | Death after intent: `unknown`, generation 1 unchanged, a new request ID allocates generation 2                                                                                                                     |

Defeat run: `defeat_run_without_the_generation_compare_a_stale_replace_overwrites_the_spec`.
`wire_server::Defeat::NoGenerationCompare` sets
`journal::Defeat::DisableGenerationCompare`, which skips the compare at intent
and at allocation for `replace` only. A replace that still expects generation 1
then allocates generation 3. Undefeated it is refused and generation 2 stays.

Not claimed. Grant-tier proof of the catalog case against the Native provider
is `the_default_workload_passes_the_lifecycle_case_at_grant_tier_where_the_host_allows`,
which lives with the workload limits it needs on branch
`fastenv-native-worker-lifecycle-case-memory-limit`.

### `exec`, as implemented

Feature `fastenv-native-server-exec`. Code: `crates/fastenv/src/wire_server.rs`
(`SERVED_MUTATIONS`, `admit_exec`, `do_exec`), with the version 1 request view
in `socket_grant` (`View::v1`). Evidence is `crates/fastenv/tests/wire_exec.rs`:
developer-host (advisory) evidence with the same cgroup fixture as
`wire_lifecycle.rs`, and grant-tier tests through the installed fastenv-ns on a
throwaway server, never protected-tier proof.

`exec` is served and advertised: `SERVED_MUTATIONS` lists it, so
`capabilities` reports it and `Capabilities::admit` admits it. It names the
exact incarnation it targets, and the journal admits it only for a `running`
incarnation of this principal in this scope. Before any intent is journalled,
the server refuses by field an argv that names no program or holds a NUL byte
(`command`), and any exec limit (`limits`, missing capability `exec-limits`):
an exec is bound by its incarnation's limits, and a limit of its own would not
be enforced, so it is refused rather than accepted and dropped.

What it does. The journal records intent first. The server then checks that the
incarnation's journalled process is the one the host reports, by start time and
cgroup. It launches the command through the incarnation's own launcher with its
generation's root, volumes, environment and files, held at a barrier of its
own, places the held process in the incarnation's cgroup `inc-<incarnation>`,
checks the placement, and only then releases it and waits for it. The result is
`{"incarnation", "exit"}`, the command's own exit code. The incarnation's
limits bind the command, and `stop` ends a command that is still running,
because `stop` kills the whole cgroup.

What it does not do. The command is a fresh launch in the same containment. It
does not join the running process's PID, mount or network namespace, and it has
no relay: the installed fastenv-ns has no join mode, and this feature adds no
launcher privilege. It runs only while the incarnation's journalled process is
alive. A command is never run on a host path the spec did not grant.

Idempotency and uncertainty. The request ID is the idempotency key. A repeat of
it is answered from the journal and launches nothing. A changed body under the
same ID is refused by field (`request`). A reply lost on the way back is
answered from the journal on the retry. A failure before the release ran
nothing, so it is `failed`. Once the release is written the command may have
run: an exit that cannot be observed is `unknown`, and a daemon that dies
between the launch and the durable result leaves the request `unknown` at
restart. An `unknown` exec is never run again: every retry of its request ID
answers `unknown`. A new effect needs a new request ID.

The gate. `exec` is also a version 0 fork operation, whose rule is that the
caller owns the named fork. That rule now applies only to version 0 lines. A
version 1 `exec` is scoped like every other version 1 mutation.

| Case                                                                           | What it asserts                                                                                                                                                                |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `exec_is_advertised_runs_once_and_reports_the_commands_exit`                   | `exec` advertised; the command runs once and its exit code is the result; an empty argv, a NUL byte, an exec limit and a stopped incarnation refused by field, running nothing |
| `an_exec_runs_in_the_incarnations_cgroup_and_stop_ends_it`                     | The running command's PID is a member of `inc-<incarnation>`; `stop` ends it and the exec is answered                                                                          |
| `a_retried_exec_with_the_same_request_id_returns_the_first_result`             | The same request ID returns the stored result, and `operation` agrees; the command ran once                                                                                    |
| `a_lost_exec_reply_is_answered_from_the_journal_and_never_runs_again`          | The caller hangs up before the reply; the retry is answered from the journal; the command ran once                                                                             |
| `a_changed_exec_body_under_the_same_request_id_is_refused`                     | Refused by field `request`; the changed command never ran                                                                                                                      |
| `a_restart_mid_exec_reports_unknown_and_never_runs_the_command_again`          | The daemon dies after the command ran and before its result is durable; across two restarts the retry is `unknown` and the command ran once                                    |
| `grant_tier_exec_runs_once_and_a_retry_or_a_lost_reply_never_runs_it_again`    | Through fastenv-ns: one launch per exec, the exit code reported, a retry and a lost reply launch nothing, a changed body refused                                               |
| `grant_tier_an_exec_interrupted_by_a_restart_is_unknown_and_never_run_again`   | Through fastenv-ns: the journal dies before the result; the request is listed as interrupted and answers `unknown` across restarts with one launch                             |
| `grant_tier_the_catalog_exec_cases_run_their_bodies_against_the_native_server` | The catalog's duplicate, changed-body, lost-reply, uncertain-exec and death-boundary cases pass against the native server                                                      |

The catalog cases `retry-uncertain-exec-is-never-rerun` and
`recovery-death-at-every-durable-boundary` pass against the native server. Their
`unknown` and no-second-run checks hold. Their later steps check that the
incarnation ended with the server that died, by the owner decision in "A job
ends with its server", in "The faults-using cases at grant tier".

Defeat run: `defeat_run_without_durable_request_verification_a_retried_exec_runs_twice`.
`wire_server::Defeat::NoDurableRequest` stops presenting the caller's request
ID to the journal. The same exec request sent twice then runs its command
twice. Undefeated, the retry is answered from the record and it runs once.

### The controller and replica reservations, as implemented

Feature `fastenv-controller-reservations`. Code: `crates/fastenv/src/reservations.rs`,
served by `wire_server::Server::answer` on the same version 1 connection, with
the two extra operation names in the gate's own table (`socket_grant`).
Evidence is `crates/fastenv/src/reservations.rs`'s unit suite (15 tests) and
`crates/fastenv/tests/controller_reservations.rs` (8 tests: a two-process
race, a two-session lease race, the restart, and both defeat runs).

What is served. Five operations, as their own request family. They carry the
same identity fields as a lifecycle envelope — `protocol`, `session`,
`request`, `scope`, and `expected_generation` where it applies — and their body
is `reservations::ControllerOp`:

| Operation            | Body                                                | What it does                                                                                                     |
| -------------------- | --------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `acquire_controller` | none                                                | Allocates the next epoch for `(principal, deployment)` and returns the lease and the scoped snapshot of replicas |
| `renew_controller`   | `epoch`                                             | Extends the lease the presented epoch names                                                                      |
| `reserve_replica`    | `epoch`, `max_replicas`, `limits`                   | Validates epoch, generation, worker-type ceiling and ancestry budget in one step, then allocates a replica ID    |
| `replica_state`      | `epoch`, `replica`, `state`, optional `incarnation` | Moves the replica forward and binds it, once, to the exact incarnation it became                                 |
| `release_replica`    | `epoch`, `replica`                                  | Releases the capacity, and only once cleanup is reconciled against the journal                                   |

These are not `Mutation`s, so `Capabilities::operations` — which the shared
adapter contract requires to hold mutation names only (`run_adapter_contract`) —
does not list them, and `Capabilities::admit` is not what gates them. The
socket grant's op table is: a token whose grant does not name the operation and
the scope is refused as `operation-not-granted` or `scope-denied`, and
`body.limits` is checked against the token's per-request ceilings before the
daemon sees the line.

One fenced controller. The lease is per `(principal, deployment)`, as chapter 6
says, because a deployment label is not authority and two principals may name
the same one. `acquire_controller` allocates `high_water + 1` from a durable
high-water mark, so an epoch is never reissued. A live lease held by another
session is refused as `controller-held` and never stolen; the session that
holds it gets its own lease back, so a lost reply does not burn an epoch. Every
reservation mutation presents an epoch, and one the record does not hold is
refused as `epoch-stale` even when the process that held it is alive and its
token is still valid. The defaults are chapter 6's: a 15-second lease, renewal
every 5 seconds, both configurable.

Atomic reservations. `reserve_replica` checks, in one step under one lock,
before anything is charged:

1. the epoch, against the durable lease record;
2. the deployment's current generation, read from the journal and never from
   the request;
3. the worker-type ceiling, which is the operator's configured
   `Config::worker_max[service_id]` — a worker type with no configured ceiling
   has no reservation authority at all and is refused as
   `worker-type-unconfigured`. The caller's own `max_replicas` binds only when
   it is smaller, so a controller cannot raise the operator's ceiling;
4. the ancestry budget, through `quota::admission`: the charge is made to the
   grant node and every ancestor up to the domain in one step, so a child grant
   cannot create capacity by delegation.

Then it allocates a replica ID. The admission charge is made before the record
is written and taken back if the record cannot be stored, so a refused or
undurable reservation charges nothing; a release that cannot be written leaves
the capacity charged, which is the conservative direction. A repeated request
ID with the same body returns the stored reservation; with another body it is
`request-changed`; and after that reservation was released the ID is
`request-spent`, so a controller that lost its reply never gets a second
replica.

Capacity is held, not inferred. Prepared, starting, running, draining and
uncertain replicas all count against the ceiling. A replica that leaves
`prepared` must name the exact incarnation it became, and the binding is
immutable: a name the journal holds no incarnation for under that principal and
scope is `unknown-incarnation`, a second different one is `replica-bound`, and
none at all is `incarnation-required`. `release_replica` reconciles
cleanup against the journal rather than taking the caller's word: a bound
incarnation the journal still reports live is `cleanup-not-reconciled`, one it
cannot speak for — unknown to it, or `uncertain` — is `cleanup-unknown`, and a
replica that left `prepared` with no incarnation ever bound is `cleanup-unknown`
too. Absent evidence is never free capacity, which is what
`CapacityState::Unknown` means.

Restart. `Reservations::open` expires every controller lease the previous
daemon handed out, durably, before the daemon serves anything: a lease that
could still be renewed after a restart would let two controllers scale one
deployment. The high-water mark keeps every expired epoch, so the successor's
epoch is strictly greater than any a resumed controller could still hold, and
the resumed one gets `lease-expired` for a renewal and for a reservation. Every
replica reservation is preserved, and `acquire_controller` hands the successor
the whole scoped snapshot, so it accounts for each one before allocating
another. A replica whose bound incarnation the journal reports gone is released
at open; the live inventory the admission ledger is reconciled against includes
every surviving replica ID, because each is a holder of its own charge —
reconciling the ledger against the journal's incarnations alone would free
every replica's capacity at every restart.

| Case                                                                         | What it asserts                                                                                                                                                                                                                                                                                                                           |
| ---------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `two_real_clients_race_the_controller_lease_and_the_ancestry_budget`         | Two real client processes, each its own principal, get their own epoch 1 on the same deployment label and cannot touch each other's replicas; their reserves race for the one grant they share, and exactly what it holds is admitted                                                                                                     |
| `one_controller_at_a_time_and_a_successor_fences_the_predecessor`            | Two concurrent sessions, one lease: one wins, the loser is `controller-held` and reserves nothing; after expiry the loser takes epoch 2 and the predecessor is `epoch-stale` for renew, reserve and release                                                                                                                               |
| `a_restarted_service_fences_a_resumed_controller_and_keeps_its_reservations` | Two slow starts — one a real activated process, one a reservation still in flight — fill a ceiling of two; after SIGKILL the lease is expired, both reservations are preserved, the resumed controller is `lease-expired`, and the successor's epoch 2 still cannot exceed the ceiling                                                    |
| `a_restart_keeps_the_ancestry_charge_of_every_preserved_replica`             | The grant that holds two replicas refuses the third by the exhausted dimension, before the restart and after it                                                                                                                                                                                                                           |
| Unit suite (`reservations.rs`)                                               | Lease uniqueness and expiry, renewal, every held state counting, cleanup reconciliation, restart expiry and epoch monotonicity, request dedup and spend, stale generation, unconfigured worker type, undurable reservation charging nothing, the ancestry budget, the operator's ceiling binding over the caller's, and the state diagram |

Defeat runs, in both suites:

| Mechanism removed                                          | Fixture and result                                                                                                                                                                                                                                                                                        |
| ---------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The held states (`reservations::Defeat::CountRunningOnly`) | Only running replicas count, the way a scheduler reading "healthy replicas" from a status API counts. The same two slow starts then look like free capacity and four replicas are reserved for a ceiling of two; undefeated, the third and fourth are `worker-type-max`                                   |
| Epoch fencing (`reservations::Defeat::NoEpochFence`)       | A reservation mutation is admitted whatever epoch it presents. The resumed predecessor frees the slot the successor already owns, the slot is handed out again, and three replicas of a worker type whose ceiling is two are in flight; undefeated, the release is `epoch-stale` and no third slot exists |

Not implemented by this feature, and not claimed:

- The scheduler itself. Observe, drain, stop, the restart budget and the
  backoff are `melt-scheduler`; this is the capacity authority it calls, and
  nothing here starts a timer or a reconciliation loop.
- The per-worker drain gate. Chapter 6 puts it in the queue API, so a
  `draining` replica is one a controller reported under its epoch. This file
  counts it; it does not refuse claims.
- Handing a replica reservation over to the workload reservation that `prepare`
  takes. They are two charges today, so a replica that is also prepared is
  charged twice — the conservative direction, and the integration under
  `melt-scheduler` owns closing it.
- CPU and disk in the replica reservation. `ReservationIntent` carries bytes
  and pids, which is what the seam declares; `prepare`'s own workload
  admission charges the spec's four limits.
- Grant-tier proof. `tests/controller_reservations.rs` uses the same cgroup
  fixture as `tests/wire_lifecycle.rs`, so it is developer-host (advisory)
  evidence: it proves the lease, the fence, the atomic reservation, the
  durability and the refusals, and it proves no containment and no profile. No
  profile is supported because of this feature.

### The independent domain watchdog, as implemented

Feature `fastenv-runtime-watchdog`. Code: `crates/fastenv/src/watchdog.rs`
(the watchdog process and the daemon's enroller) and its wiring in
`crates/fastenv/src/wire_server.rs` (`admit_deadline`, `enroll_deadline`,
`require_deadline_ack`, `abandon_prepared`, `reconcile_deadline`). Evidence is
`crates/fastenv/src/watchdog.rs`'s unit suite (8 tests) and
`crates/fastenv/tests/runtime_watchdog.rs` (9 fixtures and one defeat run,
across three real operating-system processes).

What it is. One watchdog per trust domain, in its own process, under the same
ordinary uid as the daemon (RL-1). It holds no socket and accepts no command:
its whole input is the fsynced enrollment records the daemon writes under
`<state>/watchdog`, each naming one incarnation, its wall-clock deadline, its
daemon-owned cgroup `inc-<incarnation>` and the pinned process identity the
journal recorded for it. It runs inside the domain's control-plane reserve,
which `quota::admission::DomainConfig::work_budget` already withholds from every
workload, so it takes no workload reservation and adds no reservation class.

Rules as implemented:

- **Enforcement is the watchdog's alone.** The daemon admits, enrolls and
  reconciles; it runs no deadline timer, because a timer in the request-serving
  process is what a crash disables. The watchdog kills the job at its deadline
  whether or not any daemon is alive.
- **One per domain, with a monotonic epoch.** The directory is held by an
  exclusive `flock`; a second watchdog on it refuses. Each generation takes the
  next epoch, and an acknowledgment names the epoch that wrote it, so an
  acknowledgment a dead generation wrote never passes for a live one.
- **Liveness is proven, not assumed.** The holder record carries the watchdog's
  boot ID, pid and start time, and a heartbeat it rewrites once per pass. The
  daemon counts a watchdog live only when that process is the one the record
  names and its heartbeat is inside `Config::watchdog_stale_after_ms`.
- **A timed job is admitted only under a live watchdog.** `prepare` of a spec
  with `limits.wall_clock_secs` above zero checks supervision before an
  incarnation is allocated, anything is charged and anything is launched.
  Without one it is refused by field with the capability it lacks, and nothing
  is allocated or charged.
- **A timed job activates only after acknowledgment.** `prepare` enrolls the
  deadline after the process identity is durable and before the incarnation is
  `Prepared`, then waits `Config::deadline_ack_wait_ms` for an acknowledgment at
  the live epoch. Without one the held job is abandoned: the barrier closes, it
  exits having run no image code, its cgroup goes and its reservation is
  released. `activate` checks the acknowledgment again against the epoch that is
  live then, so a watchdog that died between `prepare` and `activate` stops the
  release.
- **The deadline is measured from preparation.** The job runs no code until it
  activates, so a deadline taken at `prepare` can only fire earlier than one
  taken at activation, never later: the bound stays a bound. There is no
  renewal, and none is claimed.
- **Nothing is signalled that cannot be proven.** At the deadline the watchdog
  opens a pidfd for the enrolled pid, re-observes its start time and cgroup
  against the enrolled ones, and sends `SIGTERM` then `SIGKILL` through that
  pidfd alone (`Config::deadline_grace_ms`). A pid that fails any part is left
  alone; only the named cgroup is killed. An enrollment written under another
  boot ID is retired without a signal, because its process died with the host.
- **No outcome means "the deadline was met".** The terminal record is
  `Enforced { pinned }` when something was ended, `Vanished` when the deadline
  passed with nothing of the job left to end, or `HostRebooted`. A deadline with
  no live watchdog reads `Unavailable` with the reason; records that cannot be
  read read `Unknown`. `Enroller::observation` has no success arm.
- **One unreadable record never hides the rest.** An enrollment that is present
  and does not parse is reported by name — `Pass::undecided` in the watchdog,
  `RecoveryView::deadlines_unknown` at restart — and every other deadline in the
  directory is still acknowledged, enforced and reconciled.
- **Loss of the watchdog closes admission and reconciles.** While no watchdog is
  live, every timed-job `prepare` is refused. `Server::open` re-checks every
  deadline it previously admitted before the first reply: one the live watchdog
  acknowledges again is `deadlines_supervised`; one whose incarnation the journal
  no longer holds live is `deadlines_released`; one nobody will acknowledge is
  terminated by job policy, by cgroup and by name, and is
  `deadlines_terminated_unsupervised`. A long-lived service without a wall clock
  enrolls nothing and is adopted as before.
- **Release is the daemon's.** `stop` and `remove` drop the enrollment after the
  job is ended and its cgroup and reservation are released. The acknowledgment
  is removed before the enrollment, so a watchdog reading between the two finds
  an enrollment it has not acknowledged at its epoch and does not enforce it.
  Any terminal record it already wrote stays readable.

Refusals this feature adds. Each is a `Refusal` by field, with the `deadline`
capability named, and each is answered before any image code runs.

| Field                    | Reason                      | Refused when                                                                                                    | Missing capability |
| ------------------------ | --------------------------- | --------------------------------------------------------------------------------------------------------------- | ------------------ |
| `limits.wall_clock_secs` | `watchdog-unavailable`      | `prepare` or `activate` of a timed job while no live watchdog holds the domain. Nothing is allocated or charged | `deadline`         |
| `limits.wall_clock_secs` | `deadline-not-acknowledged` | The live watchdog did not acknowledge the enrollment inside the bound, or has not acknowledged it by `activate` | `deadline`         |
| `limits.wall_clock_secs` | `deadline-not-durable`      | The enrollment record cannot be written, so no deadline is durable                                              | `deadline`         |
| `limits.wall_clock_secs` | `identity-not-durable`      | No pinned process identity exists to tie the deadline to                                                        | `deadline`         |
| `limits.wall_clock_secs` | `deadline-unknown`          | The watchdog's records cannot be read, so the deadline cannot be established                                    | `deadline`         |

A wall-clock deadline is not a static capability of the version 1 server, and
`Capabilities` gains no field for it: support holds only while a live domain
watchdog has acknowledged the deadline. The `Docker` backend still refuses
`limits.wall_clock_secs` outright ("Docker backend, as implemented"); that
adapter has no watchdog.

What ran, and what is a fixture. `crates/fastenv/tests/runtime_watchdog.rs` runs
three separate operating-system processes — the test, the version 1 daemon and
the domain watchdog — over a real unix socket with `SO_PASSCRED`, signed job
tokens bound to the kernel's view of the sender, a real fsynced journal, a real
on-disk admission ledger, fsynced enrollment and acknowledgment records, a real
barrier pipe and a real `/bin/sh` that execs `sleep`. The daemon and the
watchdog are ended with `SIGKILL`, independently and together, and the next
daemon reconciles. cgroup v2 delegation is the one fixture, the same
`wire_server::fixture` tree `tests/wire_lifecycle.rs` uses, read by both the
daemon and the watchdog. Start times, pidfds, signals and kills stay the
kernel's. The run therefore proves the supervision, the durability and the
refusals; it proves no containment and no profile, and it is developer-host
(advisory) evidence, never grant-tier proof.

| Case                                                                                 | What it asserts                                                                                                                                                                                                                                                              |
| ------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `a_timed_job_outlives_its_daemon_and_the_watchdog_still_ends_it_at_its_deadline`     | The acknowledgment names the live epoch and the enrollment pins the exact pid; the daemon is SIGKILLed, the job keeps running, and the watchdog ends it at its deadline, `pinned`; the next daemon reports `exited_unobserved` and the cgroup is gone                        |
| `a_timed_job_is_not_activated_until_its_deadline_is_acknowledged`                    | A watchdog that acknowledges nothing: `prepare` is `deadline-not-acknowledged` with `deadline`, the job ran no image code and its cgroup and reservation are gone; the next generation acknowledges and the same service runs                                                |
| `a_timed_job_is_refused_while_no_watchdog_holds_the_domain_and_a_service_still_runs` | `watchdog-unavailable` with `deadline`, and no incarnation allocated at all; a service with no wall clock prepares, activates and enrolls nothing                                                                                                                            |
| `losing_the_watchdog_closes_admission_and_the_restart_terminates_the_timed_job`      | The watchdog is SIGKILLed under a running timed job: another timed job is refused, the running one is not ended by the loss alone and reads `Unavailable`, and the next daemon terminates it as `deadlines_terminated_unsupervised`                                          |
| `losing_every_supervisor_reports_an_unavailable_deadline_and_never_a_met_one`        | Daemon and watchdog both SIGKILLed: the job outlives its deadline, every reading is `Unavailable`, no outcome record claims an enforcement, and recovery terminates the job rather than call the deadline met                                                                |
| `a_recovered_daemon_releases_the_deadline_of_a_job_that_is_already_over`             | Both supervisors and the job are gone, as a host reboot leaves them: the inventory reports `exited_unobserved`, the deadline is `deadlines_released` rather than supervised or enforced, and the reservation and cgroup are given back                                       |
| `an_enrollment_from_a_previous_boot_is_retired_without_signalling_anything`          | The durable enrollment of a live timed job is rewritten to name another boot, as a reboot would leave it, and a real watchdog of this boot reads it: the verdict is `HostRebooted`, nothing is signalled, the process keeps its cgroup, and the deadline reads `Unavailable` |
| `the_watchdog_never_signals_a_pid_that_is_no_longer_the_enrolled_process`            | The host reports the enrolled pid as another process: the verdict is `Vanished`, not an enforcement, and the process that holds the pid is alive and unsignalled                                                                                                             |
| `a_second_watchdog_on_one_domain_refuses_and_the_first_keeps_the_domain`             | The second watchdog refuses on the lock and exits non-zero; the first still acknowledges a timed job at epoch 1                                                                                                                                                              |

Defeat run, in `tests/runtime_watchdog.rs`:

| Mechanism removed                                                 | Fixture and result                                                                                                                                                                                                                                                                                           |
| ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Independent deadline enrollment (`Defeat::NoIndependentDeadline`) | The deadline is held by a thread of the request-serving daemon, the way a controller that owns its own timer holds it, and nothing is enrolled. The daemon is SIGKILLed: the timed job outlives its deadline and the watchdog has no record of it. The same sequence undefeated ends the job at its deadline |

Not implemented by this feature, and not claimed:

- Renewal. Deadlines are absolute from enrollment. There is no lease the daemon
  refreshes, so "misses renewal" in chapter 3 is not a kill condition here.
- An operator command. Added by `fastenv-throwaway-starts-domain-watchdog`: see
  "Starting the domain watchdog" below.
- CPU-time and disk deadlines. Only `limits.wall_clock_secs` is supervised;
  `cpu` and `disk` stay the cgroup's and the quota's.
- Grant-tier proof. The run uses the cgroup fixture, so it proves no profile and
  no containment. `deadline-survives-daemon-death` therefore stays an open
  conformance row (see the gap table above): no `Native` provider serves
  version 1 through the conformance harness.

### Starting the domain watchdog

Feature `fastenv-throwaway-starts-domain-watchdog`. Code:
`crates/fastenv/src/throwaway.rs` (the watchdog entry and
`ThrowawayServer::start_watchdog`, `stop_watchdog`, `watchdog_pid`),
`crates/fastenv/src/wire_serve.rs` (`watchdog_dir`, `open_watchdog_on_host`),
`crates/fastenv/src/main.rs` (`fastenv watchdog`) and
`Supervisor::run_while` in `crates/fastenv/src/watchdog.rs`.

Before this feature nothing but `tests/runtime_watchdog.rs` started a domain
watchdog. Every timed job on a throwaway server or on `fastenv serve` was
therefore refused `watchdog-unavailable`, such as the seed job of `melt deploy`
in `melt-native-typical-real-run-on-host`. `admit_deadline`,
`enroll_deadline` and `require_deadline_ack` are unchanged: a timed job is still
admitted only under a live watchdog that acknowledged its deadline.

- **A real server.** `fastenv watchdog --wire-config FILE` takes the domain of
  the server `fastenv serve --wire-config FILE` opens. It reads the same
  operator file and uses only its state directory: the watchdog directory is
  `<state_dir>/state/watchdog` (`wire_serve::watchdog_dir`, the directory the
  server's `Config::dir` enrolls under). It probes the same delegated cgroup
  root (`fastenv-wire`), refuses host root, and runs in the foreground as its
  own process under the same ordinary uid as `serve` (RL-1). A second one on the
  same domain is refused on the lock. It is started beside `serve`, not by it,
  so a `serve` that dies does not take it along and the deadline still holds.
  It is not restarted by fastenv: while it is down, timed-job admission is
  closed and `Server::open` reconciles as "Loss of the watchdog" above says.
  Which service manager restarts `serve` and `watchdog` is the host's, and
  fastenv installs neither.
- **A throwaway server.** `ThrowawayServer::start` starts the watchdog as its
  own process after the server opens, and refuses by name (`watchdog`) when it
  does not come to hold the domain inside 20 seconds. The process is the same
  executable, run again through `/proc/self/exe` with
  `FASTENV_THROWAWAY_WATCHDOG_DIR` set. A function in `.init_array` reads that
  variable before `main`, runs `watchdog::Supervisor`, and exits, so a consumer
  test binary such as `melt-cli`'s needs no fastenv binary to find, and the
  supervisor runs before any thread exists. Its probe is the server's
  `LinuxProbe` on the server's private cgroup root. A restart keeps the
  watchdog, because a restart is a daemon death. `stop_watchdog` is a watchdog
  death: `SIGKILL` to the exact pid it started, then a wait. `start_watchdog`
  starts the next generation at the next epoch. The drop stops it. The watchdog
  also stops itself once the process that started it is no longer its parent,
  so it never outlives that process. That matches "A job ends with its server":
  every job of a throwaway server already ends with its process.
- **What the throwaway watchdog does not claim.** It runs in the cgroup of the
  test process, not in a control-plane reserve, and it is grant evidence from an
  unprotected developer host, advisory.

Evidence is `crates/fastenv/tests/throwaway_watchdog.rs`, at grant tier with
`FASTENV_THROWAWAY_NS`. Each test prints `not run:` with the throwaway refusal's
name where the host allows no throwaway server.

Which launcher the throwaway and native tests use. One rule holds it,
`crates/fastenv/tests/support/launcher.rs`: `FASTENV_THROWAWAY_NS` names a
launcher and wins, else `FASTENV_HOST_GRANT=1` selects the installed launcher at
`fastenv::grant::GRANT_PATH`, else the test builds its own under the cargo target
dir. The AppArmor userns profile grants only the installed path, so a fresh build
gets `uid_map` EPERM and the test prints `not run: ... no-host-grant`. Run the
grant-host tests with `FASTENV_HOST_GRANT=1`. `src/throwaway.rs` never consults
`GRANT_PATH`: only the test harness chooses it.

**Starting a shell for a grant-host run** (feature `native-grant-host-run-notes`). The tests that start a throwaway server need a process under a cgroup v2 subtree delegated to the uid, which `check_host` tests as a `user@UID.service` parent in `/proc/self/cgroup` and refuses as `no-cgroup-delegation`. The same holds for Melt's `native_reference_real` grant-host cases (`wire_serve::delegated_placement`). The cases of `crates/fastenv/tests/grant_host.rs` run jobs straight through the launcher and check only the grant probe. A shell started outside the user service (a plain `ssh` session is under `session-N.scope`) is refused. Start it with `systemd-run --user --scope -p Delegate=yes bash`, then run the tests with `FASTENV_HOST_GRANT=1` from there. Checked on 8 December 2026 (systemd 255, kernel 6.8.0-147-generic, ordinary user): `systemd-run --user --scope -p Delegate=yes cat /proc/self/cgroup` printed a path under `user@1003.service/app.slice/` and exited 0. Advisory.

**Not run on the real server here: `scram_verifier`.** No case in `crates/fastenv/tests/grant_host.rs` or in the real-server wire tests runs a job with `scram_verifier`. The one real-server run of it is Melt's `grant_host_the_reference_app_deploys_serves_scales_and_stops`, for the `initdb` job only (`melt/docs/design/deploy.md`, "Starting a shell for the grant-host cases" and the grant-tier runs of 28 November 2026).

The installed launcher is not the same binary as a fresh build (`cmp` differs at
byte 26 on this host, 15 November 2026). It lists `barrier map-user nest-scope
nest-narrow relay pinned-root relay-datagram release-env relay-probe-reuse`. Two
tests need a launcher built with feature `nest-scope`:
`tests/recursive_containment.rs` (REASON near line 1103, feature check near line 1182) and `tests/native_containment.rs` (REASON near line 1890). Build the
launcher from the current commit with that feature and install it before those
run. Every other test needs only the `REQUIRED` features in `src/throwaway.rs`.

| Case                                                                                       | What it asserts                                                                                                                                                                                                                                                                                              |
| ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `a_timed_job_is_admitted_and_ended_at_its_deadline_then_refused_once_the_watchdog_is_gone` | The watchdog is its own live process and the server reads it live. A real job with a 2 s wall clock is admitted and acknowledged, runs, and is ended by the watchdog as `Enforced { pinned: true }`. The watchdog is SIGKILLed and the next timed job is `watchdog-unavailable` with `deadline`              |
| `losing_the_watchdog_under_a_running_timed_job_never_reads_as_a_met_deadline`              | The watchdog dies under a running timed job: the job keeps running, its deadline reads `Unavailable`, another timed job is refused. The server restarts: the job ends with it, the deadline is released or terminated and never supervised or enforced. The next watchdog takes a new epoch and admits again |
| `defeat_a_timed_job_is_admitted_with_no_live_watchdog`                                     | Defeat run: `Defeat::NoIndependentDeadline` drops the admission check, and with the watchdog ended the timed job is admitted, which is what the first case's refusal assertion fails on                                                                                                                      |

`wire_serve`'s unit test `the_watchdog_directory_is_the_one_the_server_enrolls_under`
pins the one directory both processes use. `fastenv watchdog` itself has not run
against a `fastenv serve` here: it shares `open_watchdog_on_host` with nothing
else, and the throwaway path proves the supervisor and its probe.

### The log pipeline, as implemented

Feature `fastenv-runtime-log-pipeline`. Code: `crates/fastenv/src/log_pipeline.rs`
and `crates/fastenv/src/log_pipeline/detect.rs`. Evidence is those files' unit
suites (27 and 8 tests) and `crates/fastenv/tests/runtime_log_pipeline.rs`
(9 fixtures and one worker helper: a real workload process, three crash
boundaries, a slow monitor against the spool bound, a declared-gap drop, a
restart that lost its capture, and both defeat runs).

What it is. A library: the bounded raw capture spool, the privileged monitor
subscription with its durable segment and cursor acknowledgment, and the
separately addressed redacted public stream, on real files under the runtime's
own uid and charged through `quota::admission`. No server called it when this
feature landed, and the version 1 wire server reported `events` and `logs` as
`false` because no streaming transport existed.
`fastenv-wire-event-log-streams` built that transport and wired this library
into the server: a configured daemon captures its jobs' output here, and
`Pipeline::read_public` is what its `logs` stream carries. `ScopedStreams` is
implemented by `wire_streams::LogSource`, against the journal's record of which
principal owns an incarnation. Everything below is unchanged by that wiring:
the monitor subscription is still in-process only, and still CCSD's.

Chapter 8's byte identity, kept. A log byte has `(incarnation, segment,
raw_offset)` identity, and a raw offset is a byte offset in that segment's own
`0600` file under a `0700` spool directory. Segment numbers are allocated
monotonically and never reused, and every segment records the capture generation
that wrote it, so a cursor from an earlier generation is refused as
`segment-generation-mismatch` rather than reading a rotated or reused file as old
content.

Two offset spaces that are not interchangeable. Public segment numbers start at
`PUBLIC_SEGMENT_BASE` (2^32), so a cursor of one stream names a segment the
other's index does not hold and is refused by name: `unknown-raw-segment` for a
public cursor presented to the monitor, `unknown-public-segment` for a raw
cursor presented to the public reader. The spaces are disjoint by construction,
not by convention. A public cursor also carries the redaction version its
offsets belong to, because redaction changes byte lengths, and a cursor from
another version is `redaction-version-mismatch`. `read_public` opens only the
public stream's own files, and `Pipeline` has no public raw read at all: the
monitor subscription is the only way to a raw byte.

The acknowledgment is earned. `enroll_monitor` returns a `MonitorEnrollment`
with no public constructor, so the subscription cannot be reached by a caller
that was not admitted. The enrollment value is an operator-configured string
compared for equality; ADR 0006's **signed source registration is not
implemented**, and this is named as the stand-in, not as a signature. A batch
carries the bytes of `[from, through)`, the `overlap_bytes` already-seen bytes
before it, the segment layout that maps a match index back to a raw position,
the explicit losses inside the range, and the digest of exactly the range's raw
bytes. The acknowledgment presents that digest back, and the source recomputes
it over its own raw bytes: a receipt over redacted output, over a replayed
range, or over bytes from another position is `scan-not-of-raw-bytes`, the
durable cursor does not move, and the incident is re-scanned instead of lost. An
acknowledgment whose receipt does not say the incidents are already durable is
`incidents-not-durable`. The same range with the same receipt is answered from
the record, so a lost reply stores nothing twice; with another receipt it is
`receipt-changed`.

Gaps are explicit, and nothing advances past unseen data. Every loss is a
`GapRecord` with a sequence number, its raw position and the bytes known lost.
A loss inside the half-open range an acknowledgment covers must be named by its
record id, or the acknowledgment is `gap-not-acknowledged` and moves nothing. A
loss at the frontier is not inside any range yet — an acknowledgment cannot
advance over an empty one — so it is required by the first range that passes it,
before the cursor does. Publication is the other question and uses the
inclusive range, so a loss at the end of what was captured still reaches the
public stream as a marker naming its raw position and byte count, never as raw
bytes.

Publication, rotation and the publication cut. In a monitored profile a chunk is
published only after acknowledgment: `publishable` is the acknowledged cursor
for `required` and `optional`, and the capture frontier only for a profile that
declares the unmonitored-output gap. The cut is the last record boundary inside
the publishable range with the last `overlap_bytes` always held back, so a
credential cannot straddle it and be half published; a run longer than
`max_record_bytes` with no boundary is cut anyway and recorded as
`record-unbounded` incomplete coverage. A raw segment is deleted only once both
the acknowledged and the published cursors are durably past it, and a segment
retained out before it was scanned gets a `rotation` gap record.

Failing closed, and cleanup headroom. A `required` profile never discards
unscanned bytes: when the spool bound has no room, `append` returns
`Backpressure`, nothing is written and nothing is lost, and `pump` checks the
room before it takes a byte off the pipe, so the writer blocks on its own pipe.
`admit_activation` refuses new credentialed work as `source-paused` when the
monitor is past the lag threshold — resumable, and distinct from an incident
freeze — and by the recorded reason when monitoring is lost, both with the
missing capability `monitored-capture`. A capture that did not survive a restart
is monitoring loss by name (`capture-restart`), with its own gap record. The
cleanup record is reserved out of the admission headroom pool before any
work-class capacity is taken and capture never draws on it, so closing a
capture, recording its gaps and releasing it stay possible with the work budget
exhausted; a spool bound the headroom cannot cover refuses the capture as
`cleanup-headroom` and charges nothing.

What an ended job's capture costs (feature `fastenv-log-budget-released-when-job-ends`, 11 December 2026).
`open_capture` charges the whole spool bound (`max_raw_bytes` plus `max_public_bytes`) as `log:<inc>`. Before this
feature only `release_capture` gave it back, and only `remove` called that. The melt scheduler removes only prepared
jobs that never ran, so every job that exited or was stopped kept its bound for ever, and a restart kept it too. On
carbonext staging 63 ended jobs held 1061093376 of the 1071644672 `log_bytes` budget while their spools held 37 MB,
and every later job ran with its output discarded (`no capture spool for this job`). Now:

- `close_capture` lowers the `log:<inc>` charge to the raw and public bytes the spool still retains, with
  `Ledger::shrink`. A shrink only lowers a charge, refuses a raise as `shrink-raises`, and is never refused by a
  budget. A publication after the close settles the charge again, and never raises it. The closed capture stays
  readable through `logs` until it is released.
- `Pipeline::open` closes what did not survive, then sets each closed capture's charge to its retained bytes, so a
  restart frees what a closed spool no longer holds.
- `retain` releases every closed capture that closed `ended_retention_secs` ago or earlier: both reservations are
  released and its `raw/` and `public/` dirs are deleted. `open_capture` runs it first. A new capture that still does
  not fit, in the work budget or the cleanup headroom, releases the oldest closed captures one at a time until it
  fits. A capture that is still open is never shrunk or released for room.

Closed is the pipeline's word for ended: `pump` closes a capture at the end of file of the job's output pipe. Not
claimed: a publication after the close can leave the retained bytes up to one raw segment plus the markers above
the charge, because a shrink never raises it. The melt scheduler still does not remove exited replicas; that is a
melt change and out of scope.

| Case                                                                                            | What it asserts                                                                                                                                                                                                                                                 |
| ----------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `log_pipeline::tests::closed_captures_never_exhaust_the_log_budget`                             | 20 captures open, write and close in turn on a budget of 4 spools, every one is charged its retained bytes after close, none is released for room, and the first one's output is still readable                                                                 |
| `log_pipeline::tests::defeat_run_a_closed_capture_that_keeps_its_bound_exhausts_the_log_budget` | Defeat run (`Defeat::ClosedCaptureKeepsItsBound`): with no shrink at close and no release for room, the fifth open fails `Budget(Exhausted { dim: LogBytes })` with four ended jobs holding the whole budget                                                    |
| `log_pipeline::tests::a_restart_charges_closed_captures_by_their_retained_bytes`                | Captures that kept their bound, one of them never closed, are charged exactly their retained bytes after a reopen, which match the files on disk, and the cleanup records are unchanged                                                                         |
| `log_pipeline::tests::retention_reclaims_the_oldest_ended_capture_for_a_new_one`                | A new capture that does not fit releases the oldest closed capture and deletes its dirs; a retention pass on a test clock releases the captures older than `ended_retention_secs` and keeps the younger ones; the live capture keeps its whole bound throughout |
| `quota::admission::tests::shrink_lowers_a_charge_and_never_refuses`                             | A shrink lowers a charge with the budget full, the freed room admits new work, a raise is refused by name, and the lower charge is durable                                                                                                                      |
| `runtime_log_pipeline::a_restart_over_closed_captures_charges_only_what_their_spools_hold`      | Real `/bin/sh` jobs pumped through real pipes keep their bounds under the defeat; the restart charges only what their spools hold and a new capture fits at once                                                                                                |

Restart. `Pipeline::open` bumps the capture generation and reconciles every
segment file against its durable length before anything is served. A file
shorter than its record has its length cut to what is there and the difference
recorded as a `restart` loss. A file longer than its record holds bytes that
were written and never acknowledged: it is cut back and the loss recorded, not
hidden. A public file longer than its record is cut back and loses nothing,
because redaction is a pure function of `(input, fingerprints, version)` and
republication writes the same bytes. Every capture still open belonged to a pipe
the previous process held, so it is closed, marked as monitoring loss and given
a gap record.

The detector. `log_pipeline::detect` holds the keyed fingerprint set and the
redactor. A registered secret is kept only as an HMAC-SHA256 digest; the
plaintext is consumed by `register` and never stored, and a match carries the
digest and the lease id, never an excerpt. The bounds are ADR 0006's — matches
to 4 KiB, a record to 64 KiB, normalization depth two, expanded bytes at most
four times the input — and a secret or a record outside them is declared as
incomplete coverage, never silently skipped. Normalization is whitespace
removal and then one decoding (base64 standard and url-safe, padded and not,
hex, percent), with every decoded byte mapped back to the input span it came
from, so a hit in a normalized view is removable from the raw bytes. The pattern
layer is `anomaly::scrub` and is not rewritten here: `fastenv = ["anomaly"]` in
`scripts/product-deps.toml` is that link, and `base64` and `hmac` are imported
spec-bound and cryptographic primitives ("Buy versus build", step 5).

| Case                                                                                    | What it asserts                                                                                                                                                                                                                                                                                                                                                                                          |
| --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `one_real_workload_is_captured_scanned_published_and_leaves_no_credential_in_public`    | A real `/bin/sh` prints the planted secret plain, base64, hex and split over a write boundary into a real pipe; the capture rotates, at least one fixture crosses a segment boundary, every form is an incident, no incident record carries an excerpt, no form reaches the public stream, and coverage is complete                                                                                      |
| `a_crash_between_the_scan_and_the_acknowledgment_loses_no_incident`                     | The worker captures everything, stores its incidents durably and dies before acknowledging; the protected spool holds every fixture in the clear under mode `0600` while the public stream is empty; the successor re-scans from the durable cursor and the incidents deduplicate to one record per position                                                                                             |
| `a_crash_between_the_acknowledgment_and_the_publication_republishes_the_same_bytes`     | The acknowledgment is durable and nothing was published from it; the successor publishes exactly it, and a third worker changes nothing                                                                                                                                                                                                                                                                  |
| `a_crash_between_the_public_write_and_its_cursor_cuts_the_file_back_and_republishes`    | Redacted bytes are fsynced with no cursor naming them; the next open cuts the file back, the public stream is empty, and republication is byte-identical and idempotent                                                                                                                                                                                                                                  |
| `a_slow_monitor_fills_the_spool_and_the_required_profile_refuses_instead_of_discarding` | The spool bound is exhausted with the monitor behind: capture backpressures, nothing is dropped, no gap is recorded, the writer is blocked on its pipe and not killed, new credentialed work is `source-paused`, nothing unscanned is published, and cleanup still succeeds                                                                                                                              |
| `a_declared_gap_profile_drops_with_an_explicit_marker_and_never_claims_coverage`        | A profile that declares the gap drops, records a `spool-full` gap, publishes a marker naming the raw position with none of the lost bytes beside it, publishes fewer lines than the workload printed, never reports complete coverage, and takes no credentialed work                                                                                                                                    |
| `the_capture_that_did_not_survive_a_restart_fails_closed_for_credentialed_work`         | The restart records the loss, monitor health is `capture-restart`, credentialed activation is refused with missing capability `monitored-capture`, uncredentialed work is not stopped, the durable bytes are still scannable, and cleanup is never blocked                                                                                                                                               |
| Unit suite (`log_pipeline.rs`)                                                          | Rotation without segment reuse, the two offset spaces, cursor generation, a credential split over two chunks, the receipt refusals, gap acknowledgment at and inside a range, incident dedup, the lost reply, publication waiting on the acknowledgment and holding back the match length, deletion behind both cursors, the lag threshold, the spool bound in both directions, and the cleanup headroom |
| Unit suite (`detect.rs`)                                                                | A secret kept only as a keyed digest, the declared bounds, plain/base64/hex/split/percent all found and all removed, deterministic redaction, the span mapping back to raw bytes, the scan cost, and `anomaly::scrub` doing the pattern layer                                                                                                                                                            |

Defeat runs, in both suites:

| Mechanism removed                                                            | Fixture and result                                                                                                                                                                                                                                                                                                                                                                      |
| ---------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The protected source (`log_pipeline::Defeat::MonitorReadsPublic`)            | The subscription serves the redacted public stream, which is what reusing the ordinary `logs` API would give the monitor. Over the same range it finds zero matches and sees the redaction marker, and its receipt is refused as `scan-not-of-raw-bytes` so the cursor never moves past unscanned raw. Undefeated, the same range yields every planted form and the receipt is accepted |
| The disjoint offset spaces (`log_pipeline::Defeat::SharedOffsetSpace`)       | One cursor may address either stream. A replay from a raw offset then returns the public stream's bytes at that number, which are not the bytes the holder of that cursor asked for. Undefeated, each is refused by name: `unknown-public-segment` and `unknown-raw-segment`                                                                                                            |
| The acknowledgment order (`log_pipeline::Defeat::AckBeforeIncidentsDurable`) | An acknowledgment is taken before the incidents are durable. A crash then advances the cursor past an incident no store holds; undefeated it is `incidents-not-durable`                                                                                                                                                                                                                 |
| The publication gate (`log_pipeline::Defeat::PublishBeforeAck`)              | Publication reads to the capture frontier instead of the acknowledged cursor, and output the monitor has not scanned is disclosed; undefeated publication stops at the acknowledgment                                                                                                                                                                                                   |

Not implemented by this feature, and not claimed:

- The signed source registration of ADR 0006. The enrollment value here is an
  operator-configured string, named as the stand-in. A real signature, provider
  revocation, CCSD's incident store, its denial latch and its freeze are
  `ccsd-container-log-adapter`. This file is the protected source that adapter
  reads and the acknowledgment it must earn; the monitor loop in the integration
  test is the test's own, and the fingerprint set CCSD owns is a fixture there.
- The wire transport for either stream. No opcode, no streaming server and no
  backpressure path existed in this feature, so it left `events` and `logs` as
  `false` and `WireBackend` refusing both. `fastenv-wire-event-log-streams`
  implements all three ("The wire event and log streams, as implemented"); the
  raw subscription still has no opcode and is not reachable over the wire. The
  optional Docker adapter's own `logs` is the engine's log tail, not this spool.
- Denying credential use that is already running. `admit_activation` is the
  fastenv half: it stops activation of new credentialed work. Denying a live
  credential is CCSD's monitored-source policy.
- The collector exporter and the telemetry attribution of chapter 8. Scan cost
  and dropped samples are reported on the types here; nothing exports them
  (`fastenv-runtime-telemetry`).
- Which profiles may carry credentialed work. `admit_activation` refuses a
  declared-gap profile outright, which is the conservative direction and this
  unit's own choice. Profile policy is `fastenv-seam-services`.
- Grant-tier proof. `tests/runtime_log_pipeline.rs` runs real processes, real
  pipes, real fsynced files and real `_exit` crashes as an ordinary uid, and it
  proves the capture, the subscription, the acknowledgment, the redaction, the
  bounds, the durability and the refusals. It proves no containment, no profile
  and no CCSD incident handling. It is developer-host (advisory) evidence. No
  profile is supported because of this feature.

### The wire event and log streams, as implemented

Feature `fastenv-wire-event-log-streams`. Code:
`crates/fastenv/src/wire_streams.rs` (the server half: the open, the two
sources, the registry, the bounds and the loop), `backend.rs` (the frame codec,
the stream transport and the client half), `wire_server.rs` (the dispatch, the
capture wiring and the capability report), `socket_grant.rs` (the two stream
reads, and the scope of a `logs` request resolved from the journal) and
`journal.rs` (the scope an event belongs to, and `events_scoped`). Evidence is
`crates/fastenv/tests/wire_streams.rs` (11 fixtures and two helper processes: a
daemon and a second enrolled principal) and the unit suite in
`wire_streams.rs` (3 tests: the open parsed by field, the bounded slot and its
charge, and the in-process authorized seam).

What is served. `Capabilities` reports `events: true` on every daemon, because
the event stream is the durable journal, and `logs: true` only on a daemon that
has a capture spool configured: a capability is never advertised for a source
that does not exist. `WireBackend::events` and `WireBackend::logs` are
implemented and no longer refuse.

The transport. A request and its reply are one line each, so a stream gets a
connection of its own. The open is the first line on it and presents the job
token exactly as any request does; the reply says what was opened (the stream
id, the clamped buffer and deadline, and the position it resumes from); every
line after it is a frame — an item, a `gap`, a `log_gap`, or the `end` with its
reason. An item of a byte stream carries `through`, the position just past it,
because a chunk's own `at` says where it starts and not where the next one
does, and `through` is the cursor a reader persists. The reader cancels by
closing its write half, which is also what a reader that dies does, so there is
no cancel opcode and a vanished reader frees its stream; any byte a reader
sends on an open stream is a cancel too, because a stream connection carries no
further requests. The client's reader waits in bounded steps, so a dropped
`Stream` reaches the server within one step rather than when the next frame
happens to arrive.

Scope, and what it is not. An event stream names the scope it replays; the
principal is the gate's and is never a request field, and the journal now
records the scope each event belongs to, so `events_scoped` serves one
principal's one service. Its cursor advances past every event of that principal
it examined, not only past the ones the narrowing delivered, so a reader of one
scope makes progress through another scope's events instead of asking for the
same page forever. An event the journal attributes to no scope — a revocation,
or a denial of a request that was refused before its scope was authorized —
reaches no scoped stream at all, which is the safe direction and is why a
denial is not readable through a scope-limited stream. A log stream names an
incarnation and no scope: which principal and service an incarnation belongs to
is the journal's record, so the gate resolves it there (`INCARNATION_SCOPED` in
`socket_grant.rs`), refuses another principal's incarnation and an incarnation
it does not know with the same `scope-denied`, and refuses a `scope` field that
disagrees with the resolved one. The server checks the same thing again before
it opens the stream, so whose output is served does not rest on one check in
one place.

Authority for the life of the stream, not only at the open. Before every batch,
`Authority::recheck_read` runs every check the gate makes per request line: the
signature, the claims, the sender pinned through the pidfd taken when the open
was admitted, the enrollment, revocation of the token and of every ancestor,
the live state of the incarnation, expiry, and the operation and scope against
the grant. Nothing is cached. A stream whose authority has gone ends as
`revoked` with the refusal's own name (`grant-revoked`), and carries no further
byte. The recheck interval is the operator's (`Bounds::recheck_every`,
250 ms by default). This is on top of, not instead of, the gate's existing
teardown: `Authority::revoke` also shuts down every connection that presented
the token.

Bounds, and a slow reader. The number of streams one principal may hold open at
once is bounded (16 by default), and the seventeenth is refused as
`stream-limit`. Each open stream reserves a slot and its buffer from the
admission ledger (`Kind::Stream`: one stream and its network buffer bytes)
before it writes a frame, and the reservation is released when the stream ends
any way at all — cancelled, revoked, deadline, or a daemon that died, whose
reservations the next daemon's ledger reconcile frees. Nothing the server
writes ever blocks: the connection is non-blocking, the frames queue in a
bounded outbox, and the socket's own send buffer is bounded with it rather than
left at the host default. A reader that is not draining is never served by
discarding: the server stops reading its source, keeps the cursor where it is,
and resumes if the reader drains; past the stream's deadline the stream ends and
the reader opens another at its own durable cursor. One reader stalling never
blocks another, because each stream is its own connection and its own thread.
Processor time is bounded with memory: a stream that has stopped reading its
source waits for the reader to drain rather than turning again at once, so a
reader that never drains cannot spend a core for the whole deadline of its
stream. The wait costs no latency, because the poll arms `POLLOUT` whenever the
outbox has bytes and so returns the moment the reader drains.
A source that has nothing more waits for the reader to take what is queued
before the stream says `closed` or sends its gap. When a stream ends for any
other reason, what the reader has not taken is dropped in favour of the
end frame — it was never delivered, and the reader resumes it from its own
cursor — and the attempt to deliver that frame is itself bounded (`END_GRACE`).
A reader that never drains at all cannot be told anything: it sees the
connection close, which is why a durable cursor and not an end frame is what a
reader resumes from.

Gaps, retention and recovery. An event cursor older than the journal's
retention budget is `gap { snapshot_revision, earliest_cursor }`: the reader
reconciles a snapshot at that revision and opens another stream at that cursor.
A cursor past the head of the sequence is refused at the open as
`cursor-ahead`, never answered with an empty stream that would read as "nothing
has happened". A public log position behind retention is a `log_gap` naming the
kind, the position asked for, and the earliest position still retained; it also
names what the capture itself recorded as lost, by kind and position, with no
byte of it and never an excerpt. A reader behind retention is served no bytes at
all, least of all other ones. A reader that named no position asked for the
start of what is retained, and that is resolved after publishing, so it is never
handed a position the same turn's pruning has already taken.

Where the bytes come from. The log stream is `Pipeline::read_public` and
nothing else, so no raw byte can leave through it: the two offset spaces are
disjoint by construction, and a raw position presented to a log stream is
refused by name as `unknown-public-segment` at the open. The reader's own turn
is what publishes and prunes, so the public stream's bound is enforced by the
same call that serves it. The protected raw spool stays what it was: `0600`
files under a `0700` directory, reachable only through
`Pipeline::enroll_monitor`, which is CCSD's and which no wire operation here
calls. There is no `raw_logs` query and no `raw` field: both are refused by
name.

The capture, now wired. `wire_server::Config::capture` configures the spool,
and `Server::open` opens it before anything reconciles the ledger, so a
restart's segment reconciliation and its monitoring-loss records happen before
the first reply and the spools this daemon holds are in the inventory the
ledger reconcile counts. `prepare` opens the capture last, once nothing else in
the launch can fail, and takes over the job's output: the launcher hands the
daemon the read end of the job's stdout and stderr (`Held::output`), and the
daemon is its only reader, so the job's output goes to the bounded spool and
nowhere else. With no capture configured the pipe is drained and discarded,
because a job whose output nobody reads blocks on a full pipe. `remove`
releases the spool. No monitor is enrolled by this feature, so the only honest
setting is the profile that declares the unmonitored-output gap: it publishes
to the capture frontier and never reports complete coverage. The publication
cut still holds back the last record boundary and the last `overlap_bytes`, so
the tail of a live workload's output is not published while its capture is
open, and nothing pretends it is.

| Case                                                                            | What it asserts                                                                                                                                                                                                                                                                                                                                                                                                |
| ------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `one_real_service_streams_its_events_and_its_redacted_logs_to_a_socket_client`  | `events` and `logs` are advertised and served; the scope's whole history replays and every event belongs to it; the durable cursor is the last event applied; the run's output arrives redacted in every planted shape; the protected spool still holds every shape in the clear under `0600` files in a `0700` directory; a raw segment number, a `raw_logs` query and a `raw` field are each refused by name |
| `a_reader_resumes_its_durable_cursors_on_the_daemon_that_replaces_a_killed_one` | The daemon is SIGKILLed while the job runs on; the next daemon serves both streams from the cursors the reader persisted; every event is past the persisted cursor; no line is served twice or skipped across the restart; the capture that did not survive is an explicit marker in the public stream                                                                                                         |
| `retention_and_rotation_are_explicit_gaps_and_never_other_bytes`                | A position retention has overtaken opens, and then gets a `public-pruned` gap naming the earliest retained position and the rotation the capture recorded, with no bytes and no excerpt beside it; resuming where the gap said starts exactly there                                                                                                                                                            |
| `an_event_cursor_behind_retention_is_a_gap_with_a_snapshot_to_reconcile`        | A cursor older than the retention budget is a gap with a revision and an earliest cursor, nothing is served before it, the snapshot at that revision is this scope's, resuming there has no gap; a cursor from the future is refused by name; a daemon with no spool advertises no log stream                                                                                                                  |
| `a_revocation_ends_an_open_stream_and_closes_the_gate_behind_it`                | A durable revocation written while the stream is open, with no connection torn down, ends it as `revoked` with `grant-revoked`, and the next open on that token is refused                                                                                                                                                                                                                                     |
| `one_stalled_reader_is_bounded_while_another_completes`                         | A reader that never drains holds a bounded fraction of what the run printed and is not served the end of it; another reader completes the whole stream meanwhile and the daemon keeps answering requests; the stalled stream ends at its deadline; the per-principal bound refuses one stream too many; a cancelled stream's slot is reusable at once                                                          |
| `a_stalled_reader_costs_no_processor_time_while_it_holds_its_stream`            | A reader that never drains its stream spends under a quarter of the stall window in processor time, measured from the daemon's own `utime`+`stime`, while its frames stay queued for it: the server waits for it to drain instead of spinning. Reverting that wait spends the whole window on a core                                                                                                           |
| `a_stream_is_refused_outside_the_principal_and_scope_its_grant_holds`           | A scope the grant does not hold is `scope-denied`; another principal's incarnation and an incarnation that does not exist are denied identically; each principal's own event stream carries only its own incarnation                                                                                                                                                                                           |
| Unit suite (`wire_streams.rs`)                                                  | The open parsed by field with both bounds clamped to the server's; the per-principal slot bound, the ledger charge for each open stream and the release of both on drop; the in-process authorized seam serving the redacted stream to its owner and denying another principal and an unknown incarnation alike                                                                                                |

Defeat runs, in `tests/wire_streams.rs`:

| Mechanism removed                                                                                               | Fixture and result                                                                                                                                                                                                                                                                                                                       |
| --------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The mid-flight authority check (`wire_streams::Defeat::NoRecheck`)                                              | The open is admitted once and the stream then answers from its source, the way a subscription that authorizes at subscribe time behaves. A token revoked while the stream is open goes on being served output the workload printed after the revocation; undefeated the stream ends as `grant-revoked` and none of it reaches the holder |
| The scope narrowing (`Defeat::NoScope`)                                                                         | The event feed stops narrowing by principal and scope and tails the whole domain sequence, the way a shared tail of one journal does. Another principal's incarnation events then reach this caller; undefeated the stream carries only its own scope                                                                                    |
| The disjoint offset spaces (`wire_server::Defeat::SharedLogOffsets`, `log_pipeline::Defeat::SharedOffsetSpace`) | One cursor may address either stream. A raw position presented to the public log stream then opens and is answered with the public bytes at that number, which are not the bytes the holder of that cursor asked for; undefeated the open is refused by name as `unknown-public-segment`                                                 |

Not implemented by this feature, and not claimed:

- Streams of any other operation. `exec`'s stdout and stderr, and the `list`
  and `adopt` reads, have no server. `Capabilities::operations` is unchanged:
  the five mutations and nothing else.
- The monitor subscription over the wire. There is no opcode for it and there
  will not be one here: the raw stream is reached only through
  `Pipeline::enroll_monitor`, in process, by CCSD's adapter
  (`ccsd-container-log-adapter`).
- The 64 connections per principal bound. This feature implements the 16
  streams per principal bound and the per-stream buffer charge; the connection
  count is still unbounded above the gate's three-refusals-and-close.
- Telemetry. The streams count their frames and their backpressured turns on
  `Served` and log them; nothing exports them (`fastenv-runtime-telemetry`).
- The collector, the 24 hour event floor, and `events` for an operation this
  server does not serve. Retention is a count budget
  (`Config::max_events`), exactly as `journal.rs` reports it.
- A monitored capture. No monitor is enrolled, so the configured profile is
  the one that declares the unmonitored-output gap. A required-monitor profile
  is `ccsd-container-log-adapter`'s to drive, and `admit_activation` is not
  called by this server.
- Grant-tier proof. `tests/wire_streams.rs` runs real processes, real sockets,
  real pipes and real fsynced files as an ordinary uid, and it proves the
  streams, their scoping, their authority, their bounds, their durability and
  their refusals. It proves no containment and no profile: the cgroup tree and
  the launcher are the same fixtures wire_lifecycle.rs uses, and the detector's
  fingerprint set is the test's. It is developer-host (advisory) evidence. No
  profile is supported because of this feature.

### The bounded TCP relay, as implemented

Feature `fastenv-network-relay`. Code: `crates/fastenv/src/relay.rs` (the
operator declaration, the endpoint ids, the setup-time socketpairs, the
on-connect destination and DNS validation, expiry and revocation, the ledger
charge, the bounded pump, the readiness probe and the in-job agent),
`ns/mod.rs` (`--relay`, the agent fork inside the job's namespaces and the
descriptor close), `wire_server.rs` (the setup in `prepare`, the start, the
readiness in `activate`, the revoke-and-close in `stop` and `remove`, and the
capability report), `backend.rs` (`Capabilities::network_admission`,
`ingress_endpoints`, `health_endpoints`, and the `network.ingress` and
`readiness` refusals), `socket_grant.rs` (`network.ingress` scoped by the
grant, exactly as `network.egress` is), `quota/admission.rs` (`Kind::Relay`)
and `network.rs` (the shared vocabulary, with `relay::Class` re-exported and
`RelayAuthority` implemented). Evidence is
`crates/fastenv/tests/network_relay.rs` (13 fixtures including four defeat
runs, plus three helper processes: a peer, a worker and a daemon) and the unit
suite in `relay.rs` (11 tests).

**What the problem was.** The grant namespace is loopback-only.
`ns::setup_and_fork` unshares `CLONE_NEWNET` and `ns::loopback_up` brings up
`lo` and nothing else, so a job has no route out and the host has no route in
(I-3 in [redesign-architecture.md](redesign-architecture.md) section 3). A
worker therefore could not reach its queue API, its database or its collector,
and a declared ingress could not reach it. The alternative on the table was the
one `melt-runtime`'s bridge tier takes — a veth pair, a Linux bridge and an
nftables policy, which need `CAP_NET_ADMIN` and `CAP_SYS_ADMIN` — and that is
exactly the host privilege this design refuses. This feature adds no host
privilege at all: it adds no interface, no address, no route, no bridge and no
firewall rule, and the only host object it creates is a `127.0.0.1` TCP
listener for each declared ingress, in the daemon process, as the daemon's own
unprivileged uid.

**Setup-time socketpairs, and no descriptor afterwards.** Every TCP connection
a job makes or receives crosses one `AF_UNIX` `SOCK_STREAM` socketpair made by
`relay::Setup::open` before the launcher starts the job. The job's ends are
installed by the launcher at `relay::RELAY_FD_BASE..` and the daemon keeps the
peer ends for the life of the relay. After setup nothing is created for the job
and nothing is sent to it: `relay.rs` never calls `sendmsg` with `SCM_RIGHTS`,
so there is no payload relay descriptor and no control descriptor to leak.
`slots` is an endpoint's pair count, so the connections it carries at once are
bounded by construction, and no counter a job could race decides it. The bound
is 64 pairs across one incarnation's whole grant and 16 endpoints, its health
endpoint included, and the operator sets each endpoint's own count. The
operator's table may declare up to 256 endpoints
(`relay::MAX_TABLE_ENDPOINTS`).

**Reused stream pairs.** Feature `fastenv-relay-pairs-reused-after-close`. Under
a launcher that lists `relay-pair-reuse` in `fastenv-ns features`, a pair
carries one connection after another, so `slots` bounds the connections at once
and not over the service's life. The agent table then names wire version 2
(`relay::PAIR_REUSE_WIRE`, set by `Pairs::reuse_pairs`), and an agent refuses a
version it does not speak. The open and its reply are unchanged. After them each
side writes frames of one kind byte, a four byte big-endian length and the
payload (`relay_stream.rs`):

| Kind | Frame        | Meaning                                                                                  |
| ---- | ------------ | ---------------------------------------------------------------------------------------- |
| 1    | `DATA`       | 1 to `MAX_BUFFER_BYTES` payload bytes                                                    |
| 2    | `HALF_CLOSE` | The sender's TCP input ended. The receiver shuts down the write side of its connection   |
| 3    | `END`        | The sender's last frame of this connection. Before both half-closes it ends a broken one |

A pair returns to the endpoint's free set once a side has written its `END` and
read the other's. Neither side reads past that `END`, so no byte of one
connection reaches the next. A half-close is carried, so a client that shuts
down its write side still reads the whole reply. A pair is spent, shut down and
never reused, when the other side closes it, when a frame or an open is
malformed, when an open names a destination, another endpoint or the wrong kind
of slot, when the daemon's wait for the agent's answer times out, or when
revocation or `close` shuts it while it carries bytes. Spending one pair touches
no other. A refusal that is not the frame's fault (a destination or a job port
that does not accept, a name that does not resolve, a fence, an expired or
revoked grant, `connections-exhausted`) leaves the pair free. A new connection
that finds every pair busy waits up to `relay::SLOT_WAIT` (5 seconds) for one,
then is closed as `slots-exhausted`. With every pair spent it is closed at once.
Datagram flows keep their own pair reuse and are not framed this way.

**An older launcher spends on close.** A launcher that does not list
`relay-pair-reuse` gets the agent table it always did, carries raw bytes, and a
pair is spent when its connection closes, so `slots` bounds the connections over
the incarnation's life and the next one is `slots-exhausted`. The daemon says on
its own log which of the two applies to each relay. One exception keeps a slow
start from spending a health endpoint's pairs there: a readiness probe whose
connect found nothing accepting in the job carried no byte, so the agent answers
it `destination-unreachable` and waits on the same pair for the next open, and
the daemon gives the slot back (`Relay::give_back`). Only a launcher that lists
`relay-probe-reuse` runs that agent, and the daemon gives a slot back only for
one (`HoldLauncher::reuses_refused_probe_pairs`). An agent older than that stops
reading a pair once it answered on it.

**A lifetime bound is optional.** `max_connections` on a stream endpoint (not
`health`, not a datagram class) bounds how many connections it carries in all,
under either launcher. The next is refused `connections-exhausted`: an inbound
one is closed, and an egress open is answered with the reason. A connection that
never opened is not counted. Zero is `connection-limit-out-of-range` at load.
`Relay::stats` counts the connections each endpoint carried.

**The workload holds no relay descriptor.** Only the agent does. On the
fastenv-ns path, PID 1 forks the agent, then closes every relay descriptor
itself, and the job's own `close_range(STATUS_FD + 1, ..)` before `execve`
(`ns::exec_job`) closes them again in the job. `network_relay.rs` measures it
rather than asserting it: the worker lists `/proc/self/fd` and probes every
number in the relay range, and the run requires `relay-descriptors 0`.

**Immutable endpoint IDs.** A slot is bound at setup to exactly one declared
endpoint, and that endpoint's id is `sha256` over a domain tag, the
incarnation, and the whole declaration as it stood when the pairs were made
(`relay::EndpointId::derive`). The open frame the job writes names the id of
the slot it was given and nothing else that could pick a destination; `host`,
`port` and `addr` are parsed only so that a frame carrying one is refused by
name (`caller-destination-refused`) instead of silently ignored, because
ignoring a field reads as support for it. A frame that names another endpoint
is `endpoint-mismatch`. Editing a declaration cannot move a live endpoint: the
edit is a different digest, so it is a different endpoint, and the next
incarnation gets it.

**Destinations and DNS are validated on connect, not at setup.** A literal
address is the declared one. A DNS name is resolved at connect time and the
_whole_ answer must be inside the set of addresses the operator pinned: a name
that has come to mean one pinned and one other address is refused whole
(`dns-not-declared`), because answering with the pinned half is not a safe
reading of a changed name. An empty pinned set is refused at load
(`dns-not-pinned`), since it would make the resolver the authority. A name that
resolves to nothing is `dns-unresolved`. Nothing is retried anywhere else.

**Classes, and what each one is for.** `queue`, `database` and `collector` are
egress: the agent listens on the declared loopback port _inside the job_ and
the daemon connects out to the declared host service. `ingress` is inbound: the
daemon listens on `127.0.0.1:<declared port>` on the host and the agent
connects to the declared port inside the job. `health` is the daemon's alone:
nothing listens for a caller, a spec cannot name one (`health-not-declared`),
and the daemon runs one probe per readiness kind. For `http`, `Relay::probe`
speaks one `GET` for a path the declaration scopes. A path outside that set is
`health-path-not-scoped`, so a health endpoint is not a way into the job. For
`tcp`, `Relay::probe_tcp` is a TCP connect to the endpoint's job port and
nothing more (`fastenv-daemon-tcp-probe-is-tcp`): its open frame carries no
path, the agent connects inside the job and answers the open, the daemon reads
that answer as the whole probe, and it ends the connection without sending a
byte: an `END` frame on a reused pair, and a shutdown of the pair otherwise. A health endpoint may scope no path at all. It then serves only `tcp`,
and an `http` probe on it is `health-path-not-scoped`. The open frame and the
agent are unchanged, since the agent already connected on any health open
whatever its path. So the relay wire protocol keeps its version, and an agent
built before this change serves a `tcp` probe as is. The class fixes the direction, so a declaration cannot name
`database` and point inward (`class-flow-mismatch`).

**A job-side port is one service, inside one job**
(`fastenv-relay-job-port-rules-per-grant`). Each job is its own network
namespace, so the rules for ports inside a job run over the endpoints one
incarnation holds and not over the operator's table. An incarnation holds the
endpoints its spec names and the health endpoint declared on its readiness
port. It holds no other health endpoint. Four grants are refused: two egress
endpoints with one job listen port, an egress listener on a port that another
held endpoint names as its job port, two health endpoints on one job port, and
more than 16 endpoints. The first three are `host-unsupported`, naming the port
and both endpoints. The last is `too-many-endpoints`. The crossing is refused
because an inbound connection would land in the agent's own egress listener and
be carried out to that endpoint's host destination, so a declared ingress would
expose the egress path instead of the job. Two health endpoints are refused
because readiness is admitted by port, so one port would name two scoped path
sets. An ingress and the readiness of the same server name one job port, which
is the ordinary case. The daemon refuses such a spec at `create` and `replace`,
before any side effect, and `relay::Setup::open` asks again before it makes a
pair (`relay::Declarations::admit_grant`). A deploy client asks the same check
before it changes anything (`melt-deploy-preflight-checks-relay-grant`).
`Capabilities::job_endpoints` reports each declared endpoint's name, its role
inside a job (`listener`, `target` or `health`) and that port, and no host
destination. `Capabilities::admit_relay_grant` runs `relay::admit_job_grant`
over them. `admit_grant` runs the same function, and `Setup::open` applies the
same rules to what it holds. The table load keeps the checks of
one endpoint, unique names, and one host port for each inbound endpoint, because
the daemon's listeners are all on one host.

**Rolling back the binary rolls back the table.** A `fastenv serve` built before
`fastenv-relay-job-port-rules-per-grant` applies the job-side port rules and the
16 endpoint bound to the whole table. It refuses a table that uses the per-grant
freedoms: two endpoints that cross job-side ports or share a job listen port,
two health endpoints on one job port, or more than 16 endpoints. When the table
uses any of them, a rollback of the fastenv binary across that change must also
roll the endpoint table back.

**One job calls another job's service** through two endpoints. The service is
granted an `ingress` endpoint from a host loopback port to its own job port. The
caller is granted an egress endpoint whose destination is that host port, and
whose `listen_port` is the same number as the service's job port. Both jobs then
use one port for the service, so an absolute URL the service returns about
itself, such as a paging link on `127.0.0.1:8091`, also works in the caller:

```json
[
  {
    "name": "a",
    "class": "queue",
    "protocol": "tcp",
    "listen_port": 8091,
    "to": { "kind": "addr", "addr": "127.0.0.1", "port": 18091 },
    "slots": 8,
    "max_buffer_bytes": 65536
  },
  {
    "name": "b",
    "class": "ingress",
    "protocol": "tcp",
    "listen_port": 18091,
    "to": { "kind": "job_port", "port": 8091 },
    "slots": 8,
    "max_buffer_bytes": 65536
  }
]
```

The host port may be any free one, 8091 included. One job cannot hold both `a`
and `b`.

**Whose vocabulary admits ingress and readiness.** `network.ingress` and
`readiness` are the two request fields a relay carries, and they are not the
only way a provider could carry them, so `Capabilities::network_admission`
names which model a provider declared and the shared `Capabilities::admit`
reads nothing else:

| `network_admission` | Who admits `network.ingress` and `readiness`                                                                                                                    | Declared by                                                                        |
| ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `relay`             | The shared `admit`, against `ingress_endpoints` and `health_endpoints` and the paths each one scopes. The rows of the matrix below                              | The version 1 daemon (`wire_server.rs`)                                            |
| `none`              | The shared `admit`, by refusing both outright: `network.ingress` naming `ingress`, `readiness` naming `readiness`. There is no list to consult and none is read | The conformance fixture, melt's `LocalProvider`                                    |
| `provider`          | The provider itself, in a vocabulary of its own, before any side effect. The shared `admit` reads neither field and renames no refusal                          | The Docker backend (a `127.0.0.1:host:container` publish and its own three probes) |

The field exists so an absent declaration is never a silent fallback either
way. Without it an empty `ingress_endpoints` would have to mean both "refuse
everything" and "this provider speaks another vocabulary", and the second
reading would have renamed the Docker backend's own refusals and refused the
loopback ingress and exec readiness it already serves. `none` is the serde
default, so a version 1 capabilities line written before the field existed
decodes as the model that carries nothing, and an old peer is never read as
exposing a job
(`capabilities_without_a_network_model_decode_as_carrying_nothing`).

**Readiness.** Under `relay`, `Capabilities::health_endpoints` reports each
readiness endpoint and the exact paths it scopes, and `Capabilities::admit`
admits a spec's `readiness` against that and nothing else: a port with no
declared endpoint is refused naming `health:<port>`, an unscoped path is
refused naming
`health:health-path-not-scoped`, and `readiness.kind: exec` is refused outright
naming `readiness:exec`, because running a command inside the job has no server
here. Only an `http` probe names a path, so only an `http` probe needs one
scoped: a `tcp` probe is admitted by the declared endpoint on its port alone,
even one that scopes no path, and an `http` probe is refused unless its path,
the empty one included, is one the endpoint scopes
(`fastenv-tcp-probe-needs-no-path-scope`). The daemon and
`melt_runtime::native_job_fixture` admit through the same `Capabilities::admit`,
so they agree. The daemon then runs what the probe names and nothing else
(`fastenv-daemon-tcp-probe-is-tcp`). A `tcp` probe is a TCP connect to the job
port through the endpoint on that port, with no HTTP request, and never
borrows one of the endpoint's scoped paths. Its `readiness` record has an empty
`path`, `status` 0 and a `status_line` that starts `tcp:`. It is ready as soon
as the job accepts, so a port that never speaks HTTP, such as Postgres, is
ready. An `http` probe is one `GET` of its own path, which must be scoped, and
is ready on a 2xx. `activate` runs the probe through the relay and reports `ready`
and the `readiness` record it measured. A spec with no readiness probe reports
neither: a readiness that was not measured is never reported as ready, and a
probe that did not answer is reported as not ready with the reason it gave.

**Health in the snapshot, as implemented.** Feature
`fastenv-snapshot-reports-health`. `activate` journals what the probe measured
as a `health` record of the incarnation (`Journal::record_health`): `healthy`
when it answered, `unhealthy` when it did not answer within
`readiness_wait_ms`. The record is also a `health` event carrying the
`readiness` record, so a reader resuming from a cursor sees the change. The
snapshot reports the incarnation's recorded health while it is `running`, and
`unobserved` otherwise. An incarnation with no declared probe, or one whose
probe never ran (no relay, no endpoint on its port, a failed record), has no
record and reads `unobserved`: a provider never reports healthy for an
incarnation it did not probe. A new incarnation starts `unobserved`, whatever
its predecessor measured. `starting` is not reported: the probe runs inside
`activate`, before the incarnation is `running`. The probe runs once, at
`activate`. A service that stops answering later is not re-probed, so a
recorded `healthy` means "answered after activation", and an exit still moves
the snapshot to `unobserved`. A refused probe gives its relay pair back (see
"The bounded TCP relay, as implemented"), so a slow start probed more times than the endpoint
has pairs still reads `healthy` once it listens, under a launcher that lists
`relay-probe-reuse`. Melt's native health gate (`melt_runtime::native::Deployer::gate`)
waits for `healthy` on a service with a probe and now passes against this
server. Tests: `crates/fastenv/tests/native_health.rs` (grant tier) and the
health test of `crates/fastenv/tests/runtime_journal.rs`. Defeat run:
`wire_server::Defeat::HealthyWithoutProbe` journals `healthy` without probing,
and the never-ready job then reads healthy and fails its check;
`wire_server::Defeat::RelayRefusedProbeSpendsPair` spends a pair per refused
probe, and the slow start then reads unhealthy. The slow-start pair runs only
under a launcher that lists `relay-probe-reuse`, so on a host whose installed
fastenv-ns predates it they print `not run:`. Grant-tier run, 6 November 2026 (feature
`fastenv-grant-runs-after-reinstall`, main `958c1bb3`, the reinstalled launcher that lists
`relay-probe-reuse`, developer host, advisory): every test of `native_health.rs` passed. The slow start
was refused 120 times with nothing accepting, spent no pair and read `healthy` after 6.7 s. Its defeat
run was refused 48 times, then `slots-exhausted`, and read `unhealthy`. Melt's gate ran the same path:
`melt/crates/melt-runtime/tests/native_health_gate.rs` deploys a slow start through
`melt_runtime::native::Deployer` and it passes the gate, and under
`Defeat::RelayRefusedProbeSpendsPair` the same deploy fails the gate on `unhealthy`. The relay unit tests
`a_probe_that_finds_nothing_accepting_spends_no_pair` (100 probes on 4 pairs,
then ready) and its defeat run on any host.

**Expiry and revocation close pairs, not only the next open.** Every open
checks the grant's expiry and its revocation first. `Relay::revoke` shuts down
every daemon-side end of a pair that is carrying bytes, so revocation reaches
work in flight, and leaves an unspent pair readable just far enough to answer
its next open with `relay-revoked` — a job learns why it was cut off instead of
being handed a dead descriptor with no reason. `stop` and `remove` revoke and
then close, which shuts down every pair, spent or not. The daemon holds the
only daemon-side ends and the only ingress listener, and the agent it forks
carries `PDEATHSIG`, so a daemon that dies takes the job's whole network with
it. A daemon-side end is held as an `OwnedFd` for the relay's whole life and is
never handed to anything that could close it, so a freed descriptor number can
never come to mean another socket that a later `shutdown` would reach.

**A slot waits for the job's whole life, and a revoke reaches a pair that is
still connecting.** An egress slot's thread waits for the job's open with no
deadline of its own: it ticks every `FRAME_TIMEOUT` (30 seconds) and only
`close` ends the wait. `close` shuts every pair, so a waiting slot wakes at
once on end of file and does not wait out a tick. A job may call out for the first time at any point
before its grant expires. Before `fastenv-egress-slots-survive-and-revoke` the
wait was one 30 second read after `prepare`. A job that opened its first
connection 31 seconds after setup then found both slot threads returned
(`agent_gone` read 2) and was never served. A pair is marked live before the
revocation flag is read again, so a revoke that lands while a slot is past
admission and not yet live (resolving or connecting) is seen by that slot,
which answers `relay-revoked` and carries nothing. A revoke that lands after
the mark finds the pair live and shuts it. The ingress path does the same once
the agent has answered. The pump ends the pair both ways on a read or write
error, such as a destination's TCP reset, and on a hang-up with nothing left to
read, and a side it is not waiting on leaves the poll set. A reset therefore
reaches the job's end as EOF and the pump's thread returns while the job still
holds its end. On a reused pair the same ends cross as `END` frames. The relay tests
`a_first_outbound_connection_at_31_seconds_after_prepare_succeeds` (its defeat
run restores the 30 second return and fails),
`a_destination_reset_ends_the_pump_thread` and
`a_revoke_during_connect_lets_no_byte_flow` cover the three.

**The relay window, renewed** (feature `fastenv-relay-window-renews-for-a-live-service`).
Every relay always has a finite expiry, one window (`relay_ttl_ms`, 24 hours
served) after `prepare`. Only the daemon moves it, and only for a running
service whose authority still stands. When less than half of a window remains,
the daemon decides again, every second (more often under a window shorter than
8 seconds). A renewal sets the expiry to the moment of the decision plus the
window, and only when all of these hold at that moment:

| Must hold                                                                                                                                                                                                                                            | When it does not                     |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------ |
| The incarnation is recorded `running`                                                                                                                                                                                                                | Nothing is logged                    |
| The authority is recovered and the journal is not degraded, the readiness a token is checked under. A degraded journal refuses `stop` and may have lost a revocation                                                                                 | `not renewed: authority-unavailable` |
| The spec has no wall clock (`limits.wall_clock_secs` absent or zero). A timed job keeps one window                                                                                                                                                   | Nothing is logged                    |
| The principal that owns the incarnation holds an enrollment now                                                                                                                                                                                      | `not renewed: owner-not-enrolled`    |
| Neither the token that authorized the `prepare` nor an ancestor of it is revoked, and a token bound to a sandbox incarnation has not lost it. The token's ordinary expiry does not count: a deploy token lives at most one hour and the deploy exits | `not renewed: token-revoked`         |
| No policy-tightening transaction fences the token's job or the relay                                                                                                                                                                                 | `not renewed: policy-fenced`         |
| The relay is not revoked, closed or already expired                                                                                                                                                                                                  | Nothing is logged                    |

That a standing enrollment is enough, whether or not the process enrolled is
still alive, was decided by the planning session on 3 December 2026, not by the
owner: the service itself runs on that authority, and `unenroll-controller` or
`melt deploy stop` ends it.

A token from `grant-job` is no exception. A job prepared with one and with no
wall clock in its spec is renewed after the grant's lifetime has passed, until
`revoke-job`, `unenroll-controller` or the job's end. A job that must end with
its grant names a `limits.wall_clock_secs` shorter than the time left on that
token when `prepare` is sent. Leave a margin for `prepare` itself, near whose end
the deadline starts, and for the watchdog's kill grace. Nothing compares the two,
so a longer one lets the job run past its grant.

A refused renewal cuts nothing early. The relay ends at the expiry it already
has, so authority outlives the lost condition by one window at most. The window
is measured on the host's wall clock, as the expiry always was: a clock that
jumps forward over a renewal and is then set back stretches that window by the
jump. A token revocation that returns `persistence-failed` has taken effect in
the running daemon and may not be on disk yet ("What a revoke guarantees on a
full disk"), so repeat it until it succeeds. A later
tick renews if every check holds again before that expiry, so a later
`run-enrolled` for the same principal restarts the renewal of any relay not yet
expired. A renewal is refused while the clock reads at or past the expiry. Expiry itself
is not recorded, though: a host clock set back before the expiry makes an
expired relay that is still open admit new connections again, as it did before
renewal existed, and it can then be renewed. `stop`, `remove`
and a job's own exit end the relay at once, as before. So would a relay revoke
alone (`Server::revoke_relay`), which no operator command or socket operation
calls. So does a policy
tightening wherever its planes are wired. The served `fastenv serve` wires none.

`melt deploy stop` and `fastenv unenroll-controller` are the operator's tools
for a deployed service. `unenroll-controller` and a token revocation end the
renewal, and so, within one window, new opens, live vendor tunnels and live
datagram flows. They never cut a plain TCP pair that is already carrying bytes:
that pair ends when either side closes it, or on `stop`.

A renewal changes only the expiry (`Relay::renew`). It adds no pair, endpoint,
destination or ledger charge, and a live tunnel or flow reads the new expiry on
its next turn. The daemon logs
`fastenv serve: relay of <incarnation>: renewed to <expires_ms>`, and
`fastenv serve: relay of <incarnation>: not renewed: <reason>` once for each
reason. A job prepared with no verified token, which only an in-process caller
can do, keeps one window. A restarted `fastenv serve` renews nothing: the relays
of its jobs ended with the old daemon.

Tests, developer host and CI image, fixture cgroup host and fixture launcher,
with a 4 second window. In `tests/network_relay.rs`:
`a_running_service_still_takes_new_connections_after_three_relay_windows`,
`an_unenrolled_owner_gets_no_renewal_and_the_relay_ends_within_one_window`,
`a_revoked_preparing_token_or_ancestor_gets_no_renewal`,
`a_degraded_journal_gets_no_renewal`, `a_timed_job_keeps_one_relay_window`,
`a_job_not_recorded_running_gets_no_renewal`,
`a_fenced_job_gets_no_renewal_until_the_fence_lifts_before_the_expiry` and
`stop_ends_a_renewed_relay_at_once`. The unit test
`renew_never_revives_a_revoked_closed_fenced_or_expired_relay` covers the relay,
`a_live_tunnel_outlasts_the_first_window_when_renewed` (`vendor_egress.rs`) a
tunnel, and `a_live_flow_outlasts_the_first_window_when_renewed`
(`network_datagrams.rs`) flows both ways. Each check has a debug-only defeat
(`wire_server::Defeat::RelayNoRenewal` and the `RelayRenew*` variants) with a
defeat run beside its case. Not run: a window against the shipped
`fastenv serve` on a grant host, whose window is 24 hours with no setting.

**The relay is charged.** Before any pair exists, `Setup::open` reserves
`Kind::Relay` from the admission ledger up the grant chain: one `connections`
per setup-time pair, `network_buffer_bytes` for one buffer in each direction of
each pair, and one `pid` for the agent process. A grant chain that cannot hold
it is refused as `relay-budget` and nothing is created and nothing charged. The
reservation is released when the relay closes, however it closes.

**Bounded, and nothing queued past the bound.** The pump holds one buffer per
direction and reads a direction only once its buffer is drained, so a slow
destination backpressures the job instead of growing a queue, and nothing is
discarded to keep up. Each frame is length-prefixed and bounded
(`MAX_FRAME_BYTES`), so a length past the bound is refused rather than
allocated.

**Unsupported is refused, never worked around.** TCP only, except the
`datagram` and `datagram_ingress` classes: a stream declaration naming `udp`,
`quic`, `unix` or anything else is `protocol-unsupported` at load, with no
fallback. `udp` and `quic` are carried only by a declared endpoint of those two
classes ("The datagram class, as implemented"), and the protocol inventory is
`fastenv-network-protocol-compat`. A host form that is not
a literal address or a plain DNS name — a URL, a wildcard, a path, a
`host:port` string, an empty or a hyphen-edged label — is `host-unsupported`.
A loopback port a declaration cannot bind is `listen-not-loopback`, and the
relay binds `127.0.0.1` and nothing else, in two places.

| Case                                                                                | What it asserts                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ----------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `a_worker_reaches_its_queue_api_database_and_collector_and_serves_declared_ingress` | Four separate peer processes and a worker job driven through `create`, `prepare` and `activate` over the real socket: the capability report names the three egress endpoints, the one ingress and the one readiness endpoint with its scoped path; the worker completes an exchange with each service and each service's own fsynced record proves it; `activate` reports `ready` with status 200 from `/healthz`; a host loopback connection to the declared ingress is answered by the job; the worker holds `relay-descriptors 0`; the ledger holds one `relay` reservation of 24 connections and both buffers of each pair while it is live and none after `stop`; the host's interfaces and routing table are byte-identical before and after; a granted-but-undeclared endpoint is refused by field and capability in both directions; an endpoint the grant does not name is denied by the gate first, in both directions; an unscoped readiness path and an exec probe are each refused by name; the canary records nothing                                                                                                                                                                                                                                                                                                                                                            |
| `a_daemon_that_dies_takes_the_jobs_network_with_it`                                 | The declared ingress carries while the daemon lives; the daemon is SIGKILLed with no shutdown; the ingress listener and the relay agent are both gone, so neither the host's ingress port nor the job's own loopback port carries another byte                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `a_destination_change_never_moves_a_live_endpoint_and_a_moved_name_is_refused`      | A pinned name carries work; the operator's edit of the same name is a different endpoint id, and the live endpoint's remaining pair still goes where its own declaration said; a name that comes to mean one pinned and one other address is refused whole as `dns-not-declared` with nothing connected and no substitution of the pinned half; a name resolving to nothing is `dns-unresolved`; the canary records nothing                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `revocation_closes_a_pair_in_flight_and_refuses_the_next_open`                      | A revocation while a pair is carrying bytes closes it both ways, the job's end reaches EOF, and no byte written after it reaches the destination; the next open on an unspent pair is refused as `relay-revoked`; a grant whose window has passed refuses an open as `relay-expired` with nobody acting                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `a_dead_agent_leaves_the_job_with_no_network_and_a_closed_relay_ends_every_pair`    | A real agent process carries work over its in-job loopback listener; killed, its listener is gone, the job's own connect fails and the daemon counts the slots as `agent-gone` rather than inventing a pair; closing the daemon's half ends the live pair and the unspent one alike                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `an_unsupported_host_or_protocol_is_refused_with_no_fallback`                       | `udp`, `quic`, `unix`, `http` and `dns` are each `protocol-unsupported` at load, with the `relay:protocol-unsupported` capability named; six host forms that are not a literal address or a plain DNS name are `host-unsupported`; an ingress port that cannot be bound is `listen-not-loopback`; a declared destination nothing accepts is `destination-unreachable` on the pair; a scoped health path answers 200 and an unscoped one and an undeclared endpoint are refused by name                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `a_relay_is_charged_to_the_budget_and_a_grant_too_small_gets_none`                  | The ledger's own usage shows one connection per pair, both buffers of each, and one pid for the agent; closing gives all of it back; a grant node too narrow refuses as `relay-budget` and charges nothing; a table past the whole-grant pair bound is `too-many-slots`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `the_pairs_are_the_bound_and_no_descriptor_is_ever_sent`                            | Both of an endpoint's pairs carry work and are then spent, there is no third, and a `MSG_PEEK` with a control buffer on every slot finds zero `SCM_RIGHTS` messages                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `grant_host_relay_carries_a_job_in_its_own_network_namespace`                       | The grant-tier run: a job in its own loopback-only namespace, with the agent forked by its PID 1, writes a row to a host database through a setup-time pair and gets the reply, and a connect to an undeclared host service from inside the namespace is refused. Named prerequisites; reports itself not run without them (`ci/not-run-in-ci.tsv`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `the_daemon_runs_a_tcp_probe_as_a_connect_on_an_endpoint_with_no_path`              | A daemon whose relay table's health endpoint scopes no path reports it with an empty path list; an `http` probe on it is refused `health-path-not-scoped`; `activate` of a `tcp` probe reports `ready` with an empty `path`, `status` 0 and a `tcp:` status line                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `a_job_reaches_another_jobs_service_on_the_same_port`                               | Through the real socket, a spec that holds both `a` and `b` is refused at `create`; service S granted `b` and worker W granted `a` are both ready, and W reads S on 127.0.0.1:8091 and follows the absolute URL S returns. The fixture launcher unshares no network namespace, so it stands each job port on a free host port of that job's own                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `grant_host_a_job_follows_another_services_absolute_url_on_the_same_port`           | The grant-tier run of the same: the shipped `fastenv serve` and the installed `fastenv-ns` run S and W, each in its own network namespace, with job port 8091 used by both. Passed by hand on 25 November 2026 on the developer's grant host (kernel 6.8.0-147-generic, the `fastenv-ns` installed on 6 November 2026). It is advisory evidence, and CI does not run it                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `an_ingress_with_two_slots_carries_five_hundred_sequential_connections`             | Through the shipped daemon and the fixture launcher, an ingress of 2 pairs answers 500 HTTP requests, each on a new TCP connection                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `slots_bound_concurrent_connections_only`                                           | With 2 pairs and two connections open, a third waits and is carried once one closes. With two open again a further one is refused `slots-exhausted` after the wait                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `a_half_close_is_carried_and_the_pair_is_reused`                                    | A client that half-closes reads a 3 MB reply the server writes only after the half-close reached it, three times on one pair                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `an_egress_pair_is_reused_after_each_connection`                                    | A `database` endpoint of 1 pair carries 200 sequential connections to a loopback server, and the stats count 200                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `max_connections_and_a_bad_frame_still_spend`                                       | With `max_connections` 3 the fourth is `connections-exhausted`. A malformed frame, and then an unreadable open, each spend the pair they came on, and the other pair goes on                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `an_old_agent_keeps_spend_on_close`                                                 | A table with no wire version carries 64 connections on 64 pairs and refuses the 65th. The daemon picks the same behaviour for a launcher that does not list `relay-pair-reuse`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `grant_host_a_long_running_service_takes_a_thousand_connections`                    | The grant-tier run: the shipped `fastenv serve` and the installed `fastenv-ns` run an HTTP service on an ingress of 4 pairs, answer 1,000 sequential requests and keep reading it healthy. It ran on 26 November 2026 on the developer host with the installed launcher `b79584168b4972ff` (lists `relay-pair-reuse`): 6 of 6 runs passed (`fastenv-relay-pair-reuse-grant-host-proof`). It fails with FASTENV_HOST_GRANT=1 on a launcher without that feature                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| Unit suite (`relay.rs`)                                                             | Every protocol but TCP and every class-direction mismatch refused by name; the endpoint id as the incarnation and the whole declaration, so a changed destination is a different endpoint; a table refusing a duplicate name and a reused host port while allowing one number on each side, loading 256 endpoints and job-side ports that cross, and refusing 257; the job-side port rules and the 16 endpoint bound refused for one grant and not across two (`fastenv-relay-job-port-rules-per-grant`), with a defeat run that skips the grant check and carries an inbound connection out to the egress destination; setup making one pair per slot with no host destination in the agent's table, and refusing an undeclared name, a health name from a spec and a past expiry; an open frame's destination fields parsed only to be refused; a DNS answer refused whole when it moves; revocation and expiry closing the gate; a slot spent once; a frame bounded; the pump carrying both ways within its bound; loopback-only addresses; a health endpoint with no path admitted at load; a `tcp` probe of a TCP-only port ready with no byte sent and the job seeing its client close, and of a closed port `destination-unreachable`; an `http` probe refused by name on an endpoint with no path, ready on its scoped path and refused on another (`fastenv-daemon-tcp-probe-is-tcp`) |

Defeat runs, in `tests/network_relay.rs`. All four use one unauthorized
endpoint canary: a declared-to-nobody loopback service, as its own process,
that records every byte it is sent. Undefeated its record is empty in every
one of them.

| Mechanism removed                                                                                                    | Fixture and result                                                                                                                                                                                                                                                                                                                                                                                                             |
| -------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| The immutable destination (`relay::Defeat::CallerDestination`, `wire_server::Defeat::RelayCallerDestination`)        | The daemon honours the `host` and `port` the job put in its open frame, the way a SOCKS or HTTP CONNECT proxy does. The job then names the canary's address and the planted secret reaches it; undefeated the frame is refused as `caller-destination-refused` and the canary records nothing                                                                                                                                  |
| The descriptor invariant (`relay::Defeat::LeakControlDescriptor`, `wire_server::Defeat::RelayLeakControlDescriptor`) | Setup installs in the job a control descriptor for every endpoint the daemon declares, not only the granted ones — one leaked descriptor is the whole capability of that endpoint. The job drives the ungranted endpoint's pair straight to the canary; undefeated the job holds exactly the granted pairs, the ungranted endpoint has no id in this relay at all, and its guessed id on a granted slot is `endpoint-mismatch` |
| The slot-to-endpoint binding (`relay::Defeat::NoEndpointBinding`, `wire_server::Defeat::RelayNoEndpointBinding`)     | A slot no longer carries one endpoint, so one granted pair addresses every endpoint the daemon declares, which is the state a daemon serving many incarnations is always in. The canary is reached through the database endpoint's own slot; undefeated the same frame is `endpoint-mismatch`                                                                                                                                  |
| The per-open authority check (`relay::Defeat::NoExpiryCheck`, `wire_server::Defeat::RelayNoExpiryCheck`)             | The relay authorizes once at setup: revocation becomes a flag nothing consults and closes nothing. A pair opens on a revoked grant and carries a row to the database; undefeated the open is refused as `relay-revoked`                                                                                                                                                                                                        |

Defeat run for reuse, in `tests/network_relay.rs`:
`defeat_run_returning_a_pair_before_its_end_frame_mixes_two_connections` sets
the debug-only `relay::Defeat::ReturnBeforeEnd`, which frees a pair as soon as
the daemon's side stops sending. The next connection on it reads the reply to
the earlier one. On the real path it reads its own.

Defeat run, in the `relay.rs` unit suite: `defeat_run_a_tcp_probe_asked_for_http_never_finds_a_tcp_only_port_ready` turns on
`relay::Defeat::TcpProbeAsHttp`, which serves a `tcp` probe as an HTTP `GET /`
the way the daemon did before `fastenv-daemon-tcp-probe-is-tcp`. The same
TCP-only port the undefeated probe finds ready is never ready, and the job is
sent a `GET` it never asked for.

Not implemented by this feature, and not claimed:

- Any protocol but TCP on a stream class. UDP, QUIC and a unix destination are
  refused by name at declaration load on every class but `datagram`, which
  `fastenv-relay-quic-datagram-path` added, and `datagram_ingress`, which
  `fastenv-relay-carries-quic-into-a-job` added ("The datagram class, as
  implemented"). The per-workload protocol inventory is
  `fastenv-network-protocol-compat`, in "Protocol compatibility, as implemented"
  below. A TCP reachability result is never recorded as a datagram result.
- Name resolution inside the job. A job resolves nothing: it connects to a
  loopback port the operator declared, and the daemon resolves the destination.
  There is no DNS relay and no resolver endpoint class.
- A general outbound socket, a host route, a bridge, a veth pair, an address,
  an nftables or iptables rule, and any change to `melt-runtime`'s bridge tier
  (`melt/crates/melt-runtime/src/net.rs`), which stays the legacy root-tier
  consumer it was. Nothing here is a switch away from it.
- Egress names an operator lists in `Config::egress_endpoints` without a relay
  declaration. On a daemon with no relay table those are admitted and carry
  nothing, which is what this daemon did before this feature; a daemon with a
  relay table advertises that table's names instead, so a name it cannot carry
  is not advertised, and a spec naming an undeclared endpoint is refused by
  field.
- Relay telemetry. `Relay::stats` counts opens, refusals by reason, bytes each
  way and the destinations actually connected to, and nothing exports them
  (`fastenv-runtime-telemetry`).
- A relay that survives a restart. Pairs are the daemon's descriptors, so the
  next daemon has none: a prepared incarnation adopted at restart has no relay,
  and `relay_of` reports none for it rather than pretending one exists. The
  reservation of a relay whose holder is gone is freed by the ledger reconcile
  `Server::open` already runs.
- CCSD-brokered credentials over a relay. Nothing here delivers a secret.
  `fastenv-credential-activation` adds only the activation gate for `ccsd-proxy`.
- Grant-tier proof of the relay as a whole.
  `crates/fastenv/tests/network_relay.rs` runs real processes, real sockets,
  real `AF_UNIX` socketpairs and a real admission ledger as an ordinary uid,
  and it proves the protocol, the immutable ids, the destination and DNS
  validation, the bounds, the charge, expiry, revocation, the death of either
  half, and every refusal. It proves **no network containment**: the fixture
  launcher (`RelayHold`) unshares nothing, so the agent and the job share the
  host's network namespace. The containment claim belongs to
  `grant_host_relay_carries_a_job_in_its_own_network_namespace`, which needs the
  named host-grant prerequisites and reports itself not run without them. Until
  a protected grant runner executes it, the rest of the file is developer-host
  (advisory) evidence and no profile is supported because of this feature.

### Protocol compatibility, as implemented

Feature `fastenv-network-protocol-compat`. Code:
`crates/fastenv/src/protocol_compat.rs` (the inventory, `probe_relay`, `judge`,
`DATAGRAM_FOLLOW_ONS`), re-exported by `network.rs`. Evidence is
`crates/fastenv/tests/network_protocol_compat.rs` (3 tests, one a defeat run) and
a unit suite in the module (3 tests). This is a record and a judge. It enables no
protocol, adds no endpoint class and changes no relay behaviour.

**What the probes are.** `probe_relay` runs the relay's own
`Declarations::load` on a declaration of one transport and records whether it
accepted and the refusal it gave. The datagram probe is a real UDP exchange
between two loopback sockets, six packets, with a digest of the bytes that
crossed. The TCP probe is a real connect to a real listener. `judge` turns a need
and the evidence into a `Disposition`, and evidence that measured another
protocol than the one needed is never a pass.

**The inventory.** Each row is read from the code or canon in its `source`.

| Workload                  | Protocol | Disposition against the relay profile                                                                                                                                 |
| ------------------------- | -------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `platform-edge-to-worker` | QUIC/UDP | The relay refuses `quic` as `protocol-unsupported`, so the relay does not carry it (`NeedsDatagramExtension`). The recorded supported topology is co-location, below. |
| `platform-edge-ingress`   | HTTP     | `SupportedByRelay` as a declared `ingress` over TCP. The declaration loader accepts it.                                                                               |
| `melt-queue-api-in-job`   | QUIC/UDP | A stream class refuses `quic`. It is carried from host loopback into the job only by a declared `datagram_ingress` endpoint ("The datagram class, as implemented").   |
| `testpg`                  | TCP      | `SupportedByRelay` as a declared `database` endpoint. The declaration loader accepts it.                                                                              |
| `testmail`                | TCP      | `SupportedByRelay` as declared TCP endpoints. The declaration loader accepts it.                                                                                      |
| `ci-node-oci-registry`    | HTTP     | `SupportedByRelay` as a declared TCP endpoint. The declaration loader accepts it.                                                                                     |
| `job-name-resolution`     | DNS      | `Refused` as `no-dns-relay`. A job resolves nothing, the daemon resolves a pinned destination on connect.                                                             |
| `unix-socket-peer`        | unix     | `Refused` as `no-unix-relay`.                                                                                                                                         |

`SupportedByRelay` here means the relay profile accepts the declaration. It is
not a run of the workload. The relay's own carrying of TCP bytes is proven by
`network_relay.rs` and nothing in this feature repeats it.

**The Platform edge and worker topology.** The worker is the API process's child,
binds `127.0.0.1:0` (`platform/src/worker.rs`) and reports `READY <addr>` on its
stdout, and the API connects to that address (`platform/src/main.rs`). Both ends of
the QUIC flow are on one loopback. Placed in one job, the flow stays on that job's
own loopback and crosses no relay, so no datagram extension is needed to keep
today's startup and protocol behaviour. This is the supported topology, and it is
recorded from the code. Splitting the edge and the worker into separate jobs would
put the UDP flow across the relay boundary, which the relay refuses. That split is
not supported and not claimed.

**Not run, and not claimed.** The Platform binary and image were not started
under this feature. No QUIC handshake was exercised. No CLI or vendor-CLI endpoint
was probed: no vendor endpoint or protocol is recorded in canon, so no row exists
and none is invented. Per-host HTTPS egress to a vendor is outside the relay
(it needs a TLS-terminating or CONNECT-style destination the relay refuses by
design) and is an open owner decision, not a result. The co-location row is
recorded from code, and `platform/tests/git_roundtrip.sh` is the runtime proof a
Platform change owes. A TCP result is never promoted: `judge` refuses a TCP
connect for a QUIC or UDP need as `tcp-reachability-is-not-a-datagram-exchange`.

**Follow-on acceptance requirements** for a datagram path that must cross the
relay (`fastenv-network-datagrams`, `DATAGRAM_FOLLOW_ONS`). The owner decided on
5 November 2026 to build that path, and the relay's `datagram` class implements
each requirement ("The datagram class, as implemented"):

- A named datagram endpoint class the operator declares, one flow per granted
  endpoint and peer, never a caller-chosen address.
- A bounded packet size, packet count and idle timeout per flow, charged to the
  grant's admission ledger.
- Flow and endpoint ids immutable and bound at setup, as a relay slot is.
- Revocation and expiry end every live flow and the next packet is refused by name.
- No descriptor for a flow reaches the job beyond the agent. No general UDP socket,
  route or resolver is opened.
- A real QUIC handshake (melt-quic, mutual TLS) crossing the extension, traced,
  with a TCP-only run refused as its defeat run.

**Defeat run**, `defeat_run_tcp_reachability_is_refused_as_a_quic_result`: a TCP
listener is up on a port, nothing answers UDP there, and a datagram probe gets no
reply. The TCP connect to the same port succeeds, and that TCP result offered for
the QUIC need is refused by `judge`. A judge that accepted reachability would
pass it, so the run fails on that judge.

**Owner decision, 5 November 2026.** The datagram extension is built. Co-location
stays a supported topology for Platform's edge and worker, and a scaled native
worker in its own job reaches the API server's QUIC queue API across the relay's
`datagram` class (`fastenv-relay-quic-datagram-path`). Melt keeps QUIC as its
internal transport (`melt/docs/decisions.md`, 2026-10-01). The
`platform-edge-to-worker` row above is unchanged: it records Platform's own
topology, and `probe_relay` still finds `quic` refused on a stream class.

**Vendor-CLI endpoints, settled 1 November 2026.** The owner decided that fastenv
development continues until it can replace the Docker agent sandbox
(`docs/technical/runtime-architecture/10-ctl.md`, "Agent runtime decision"). A
replacement needs parity, so a native agent job may reach exactly the hosts the
Docker sandbox's egress proxy allows (`docs/engineering-strategy.md` section 5,
"Egress"): the claude login's own hosts, `api.anthropic.com`, `index.crates.io`,
`static.crates.io`, `registry.npmjs.org`, `github.com`,
`objects.githubusercontent.com` and `release-assets.githubusercontent.com`. Every
other host is refused by name. The relay still refuses per-host HTTPS egress, so
this needs a named CONNECT endpoint class, filed as `fastenv-vendor-egress`. It is
implemented as the relay's `vendor_connect` class: see "The vendor CONNECT class,
as implemented" below.

### The vendor CONNECT class, as implemented

Feature `fastenv-vendor-egress`. Code: `crates/fastenv/src/relay.rs`
(`Class::VendorConnect`, `Target::Connect`, `VENDOR_CONNECT_HOSTS`,
`serve_connect_slot`, `connect_target`, `connect_refusal_response`, the tunnel
bound in `pump_with`, `Defeat::ConnectAnyHost`, and the agent's HTTP refusal).
Evidence is `crates/fastenv/tests/vendor_egress.rs` (four cases and one defeat
run) and four unit tests in `relay.rs`.

**What an operator declares.** One relay endpoint of class `vendor_connect` with
a `connect` target: the hosts it admits, `max_tunnel_bytes` and
`idle_timeout_ms`, beside the ordinary `listen_port`, `slots` and
`max_buffer_bytes`. For example:

```json
{
  "name": "vendor",
  "class": "vendor_connect",
  "listen_port": 3128,
  "to": {
    "kind": "connect",
    "hosts": [
      "api.anthropic.com",
      "console.anthropic.com",
      "platform.claude.com"
    ],
    "max_tunnel_bytes": 1073741824,
    "idle_timeout_ms": 300000
  },
  "slots": 32,
  "max_buffer_bytes": 65536
}
```

Every host must be one of `VENDOR_CONNECT_HOSTS`, the settled list above and
nothing else: `api.anthropic.com`, `console.anthropic.com` and
`platform.claude.com` (the claude login's own hosts,
`ctl/crates/agent/src/presets.rs`), then `index.crates.io`, `static.crates.io`,
`registry.npmjs.org`, `github.com`, `objects.githubusercontent.com` and
`release-assets.githubusercontent.com` (the `--egress-host` list of
`docs/engineering-strategy.md` section 5). A host off that list, a wildcard, a
trailing dot, a port or an IP literal is `connect-host-not-settled` when the table
loads, so no declaration widens the class. The class takes only the `connect`
target and the target only the class (`class-flow-mismatch`). The bytes bound is
1 byte to 4 GiB and the idle bound 100 ms to one hour
(`connect-limit-out-of-range`). The port is not declared: it is 443.

**How a tunnel opens.** The endpoint is an egress name, so a spec grants it in
`network.egress` and the grant charges its setup-time pairs, both buffers of
each, and the agent pid to the admission ledger as every relay endpoint is
(`Kind::Relay`). The agent listens on the declared loopback port inside the job,
which the vendor CLI uses as its `HTTPS_PROXY`. Each accepted connection takes
one setup-time pair, and its open frame is admitted exactly as any egress open
is: the grant's expiry and revocation, no caller destination, the slot's own
endpoint id. The daemon then reads one HTTP request head off the slot (parsed by
`httparse`, imported under "Buy versus build" step 5), and refuses, in this
order: a method other than `CONNECT` (`connect-method-refused`), a target that is
not `host:port` (`connect-request-malformed`), an IP literal
(`connect-ip-literal-refused`), a port other than 443 (`connect-port-refused`),
and a host this endpoint does not declare (`connect-host-not-declared`). It
checks the grant again, resolves the host itself, connects, answers
`200 Connection established`, and carries the bytes. The job resolves nothing and
holds no socket but its loopback connection to the agent.

**Refused by name, never a fallback.** A refused CONNECT is answered with an HTTP
403 (a 502 for `destination-unreachable` and `dns-unresolved`) whose
`X-Fastenv-Refusal` header is `relay:<reason>` and whose body is the whole
refusal. The connection then ends: a reused pair is freed in band, and any other
is shut down. No other host, port or path is tried, the
request is never sent anywhere as plain HTTP, and the daemon has no direct
egress path to fall back to. A frame refused before the head is read, such as
`relay-revoked` or `relay-expired`, is answered the same way by the agent, so
the client reads the reason too.

**Bounded, and ended on revocation or expiry.** The setup-time pairs bound the
tunnels at once, or in all under a launcher without `relay-pair-reuse` ("Reused
stream pairs"). An operator bounds the count in all with `max_connections`. Bytes are counted both ways
together; at `max_tunnel_bytes` the pump reads nothing more, delivers what it
holds and ends the tunnel (`connect-bytes-exhausted`). A tunnel that moves
nothing either way for `idle_timeout_ms` ends (`connect-idle`). Revocation shuts
down every live pair, and the pump itself also reads revocation and the grant's
expiry every 100 ms, so a tunnel ends at expiry with nobody acting
(`connect-revoked`, `connect-expired`). The next CONNECT is refused as
`relay-revoked` or `relay-expired`. `Relay::stats` counts how every tunnel ended
in `tunnel_ends`, beside `connect-peer-closed` for a tunnel either side closed.

| Case                                                                                        | What it asserts                                                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `an_allowlisted_host_is_tunnelled_to_a_loopback_tls_fixture`                                | Through the forked agent's proxy port, `CONNECT api.anthropic.com:443` is answered 200 and a real TLS handshake with SNI `api.anthropic.com` completes against a loopback `rustls` server holding an `rcgen` certificate for that name, and two lines cross it; the agent's table names no host; the ledger holds the four pairs, their buffers and one pid, and nothing after `close` |
| `an_unlisted_host_a_non_443_port_an_ip_literal_and_a_bare_http_request_are_refused_by_name` | An unlisted host, a declared-elsewhere host, an allowed host on another port, two IP literals and a plain `GET` are each a 403 naming its reason in the header and the body; the canary routed for the unlisted host and the allowed host's own server record nothing; nothing is connected; a table naming an unsettled host is refused at load                                       |
| `revocation_ends_a_live_tunnel_and_the_next_connect_is_refused`                             | A live TLS tunnel reaches EOF when the grant is revoked, no byte written after it reaches the server, the end is `connect-revoked` and the next CONNECT is a 403 naming `relay-revoked` with no new connection; a grant whose window passes ends its live tunnel as `connect-expired` and refuses the next CONNECT as `relay-expired`                                                  |
| `a_tunnel_is_bounded_in_bytes_idle_time_and_count`                                          | A tunnel of a 32 KiB bound to an echo server carries no more than that both ways and ends as `connect-bytes-exhausted`; a tunnel left idle past 400 ms ends as `connect-idle`; under a table with no wire version, once the four pairs are spent the next connection is answered with nothing                                                                                          |
| `a_reused_pair_carries_tunnel_after_tunnel`                                                 | One reused pair carries a tunnel, a refused CONNECT and an idle tunnel, three times over, and none is `slots-exhausted`                                                                                                                                                                                                                                                                |
| Unit suite (`relay.rs`)                                                                     | The allowlist is exactly the Docker sandbox's nine hosts; every unsettled host form, an empty or repeated host, a crossed class and target and each out-of-range bound refused at load; every request form refused by its own name with its 403; the pump's tunnel bound ending at its bytes, its idle time and its stop signal                                                        |

Defeat run, in `tests/vendor_egress.rs`: `Defeat::ConnectAnyHost` widens the class
to any host, the way an open forward proxy behaves.
`defeat_run_a_class_widened_to_any_host_reaches_the_canary` then tunnels the same
`CONNECT example.com:443` the refusal case refuses: the canary completes a TLS
handshake for `example.com` and records the planted line. Undefeated, the refusal
case's 403 and empty canary hold, so the host check is what provides them. The
port and IP-literal checks stay in force under the defeat. On 1 November 2026 the
refusal case itself was also run once with the switch on, by hand and not
committed: it failed at its first case, `CONNECT example.com:443` answered
`200 Connection established`. Evidence is advisory.

Not implemented by this feature, and not observed:

- Vendor reachability. Every run routes a declared host to a loopback fixture
  through `FixedResolver::route`. No byte reached `api.anthropic.com` or any
  other vendor, and no fixture run is reported as one. A claude login and a model
  call through the relay are `ctl-agent-sandbox-on-fastenv`'s to show.
- Network containment. The fixture launcher unshares nothing, as in
  `network_relay.rs`, so the agent and the client share the host's network
  namespace. That a job in the grant namespace has no other way out is the
  grant-host relay run's claim, and that run needs the named host-grant
  prerequisites. All of `vendor_egress.rs` is developer-host (advisory) evidence.
- Address pinning. A vendor host is resolved by the daemon's resolver at connect
  time and is not pinned, as the Docker sandbox's egress proxy does not pin it.
  TLS to the declared name authenticates the peer, and the relay reads no TLS.
  Refusing a private or loopback answer for a vendor name is not implemented.
- Wiring into workctl, end to end. `ctl-agent-sandbox-on-fastenv` added
  ctl's side (`ctl/crates/sandbox/src/native_agent.rs`): a native agent job
  is granted only the `vendor` endpoint, sets `HTTPS_PROXY` to the loopback
  port 3128, and refuses a provider declaration of another class or of a host
  off the settled list. `ctl-native-agent-host-wire` added the three frames
  that read the endpoint declaration, the job's output and its descendant
  inventory ("The native agent host frames, as implemented" below). workctl
  still refuses a selected native agent sandbox by name, as
  `native-agent-turn-not-wired` (removed by `ctl-native-agent-turn-run`, which runs the turn), because no volume is mounted into a job
  (`ctl/docs/architecture.md`, "The native agent sandbox").
  `ctl-native-agent-volume-wire` added the frames that create, fill, remove and
  list the worktree copy and login home volumes ("The native agent volume
  frames, as implemented" below). No live claude login or model call has
  crossed the relay.
- A wire-level defeat switch. `Defeat::ConnectAnyHost` is a `relay::Defeat` in a
  debug build and has no `wire_server::Defeat` counterpart.

### The outside endpoint class, as implemented

Feature `melt-native-egress-outside-dns-host`. Code: `crates/fastenv/src/relay.rs`
(`Class::Outside`, `Target::Outside`, `outside_endpoint`, `outside_destination`,
`Defeat::OutsideAnyHost`). The Melt spec form is `melt/docs/design/deploy.md`,
"Egress to an outside host".

**What an operator declares.** One endpoint of class `outside` per outside host
and port. Its name is the `host:port` itself, lowercased, and its target names
the same host and port:

```json
{
  "name": "api.example.com:443",
  "class": "outside",
  "listen_port": 18443,
  "to": { "kind": "outside", "host": "api.example.com", "port": 443 },
  "slots": 8,
  "max_buffer_bytes": 65536
}
```

- The name is the destination, so a grant and a spec that name the endpoint name
  exactly what it reaches. A name that differs from its target is `name-invalid`.
  The class and the target take each other and nothing else
  (`class-flow-mismatch`).
- `outside_endpoint` is the one rule, used at load and by Melt's spec parser. A
  wildcard is `outside-wildcard-refused`. A bare IP, or a host whose last label is
  numeric, is `outside-ip-literal-refused`. Any other form is
  `outside-entry-malformed`.
- On every connect the daemon resolves the name itself and connects to the
  declared port at the first answer. The port in the answer is ignored. An answer
  holding an unspecified, multicast or broadcast address is refused whole as
  `outside-answer-refused`. No address set is pinned and no other range is
  filtered: the operator owns which names are declared.
- Everything else is the bounded relay's: setup-time slots per granted endpoint,
  immutable endpoint ids, and an open frame that names a host, port or address is
  `caller-destination-refused`.

**Evidence.** Unit tier, in `relay.rs`: the parse rule, the declaration rule, a
relay in-process with a fixture resolver that reaches the named host and is
refused on another host and another port of the same host, and the resolution at
the declared port. The defeat run
`defeat_run_an_outside_relay_that_allows_any_host_reaches_the_other_host`
honours the frame's host, and the other host is reached. No relay agent was forked,
no `fastenv serve` ran (this host has no AppArmor grant for `fastenv-ns`), and no
byte reached an outside host.

### The datagram class, as implemented

Feature `fastenv-relay-quic-datagram-path`, from the owner decision of
5 November 2026 ("Datagram disposition, as recorded"). Code:
`crates/fastenv/src/relay_datagram.rs`, a child of `relay.rs` (`Class::Datagram`,
`Target::Datagram`, `Relay::serve_datagram_slot`, the agent's `agent_flow`,
`job_datagram`, `Defeat::NoFlowBudget`), and `Evidence::RelayedDatagram` in
`protocol_compat.rs`. `fastenv-ns features` prints `relay-datagram` for a
launcher whose agent serves the class.

**What an operator declares.** One endpoint of class `datagram` per peer:

```json
{
  "name": "queue-quic",
  "class": "datagram",
  "protocol": "quic",
  "listen_port": 17443,
  "to": {
    "kind": "datagram",
    "addr": "10.0.0.5",
    "port": 7443,
    "max_packet_bytes": 1500,
    "max_packets": 1000000,
    "idle_timeout_ms": 60000
  },
  "slots": 1,
  "max_buffer_bytes": 65536
}
```

How each `DATAGRAM_FOLLOW_ONS` requirement is met:

| Requirement                                                                                        | As implemented                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| -------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A named class the operator declares, one flow per endpoint and peer, never a caller-chosen address | The class takes `udp` or `quic` and the `datagram` target, and nothing else does. The target is one literal peer address; an unspecified, broadcast or multicast address is `host-unsupported`. `slots` is 1, else `datagram-one-flow`. The open frame is the relay's own, so a frame naming a `host`, `port` or `addr` is `caller-destination-refused`. The daemon's UDP socket is `connect`ed to the declared peer, so it sends nowhere else and the kernel drops a datagram from any other source  |
| Bounded packet size, packet count and idle timeout, charged                                        | `max_packet_bytes`, `max_packets` and `idle_timeout_ms` are bounded at load (`datagram-limit-out-of-range`) and enforced per flow (`flow-packet-too-large`, `flow-packets-exhausted`, `flow-idle`). The flow's pair, one `max_buffer_bytes` buffer each way and the agent's pid are reserved from the ledger at setup like any pair, so a grant too narrow gets `relay-budget` and nothing. The packet bound is at most the buffer, so one packet in flight each way is what is charged               |
| Flow and endpoint ids immutable and bound at setup                                                 | The flow is the endpoint's one setup-time socketpair. Its endpoint id is the digest of the incarnation and the whole declaration, peer and bounds included, so a changed peer is a different id. An open naming another endpoint's id is `endpoint-mismatch`. The agent's table holds ids, ports and the packet bound, never the peer                                                                                                                                                                 |
| Revocation and expiry end every live flow, the next packet refused by name                         | The flow loop reads the grant every 20 ms and again before each packet leaves the host. On revocation, close or expiry it closes the peer socket, writes an end frame naming `flow-revoked` or `flow-expired`, and answers every later packet with an end frame naming `relay-revoked` or `relay-expired`. Nothing after the revocation reaches the peer. `revoke` leaves a datagram pair open for that answer; `close` shuts it                                                                      |
| No descriptor past the agent; no general UDP socket, route or resolver                             | No descriptor is sent on a pair (no `SCM_RIGHTS`, as for every class). The agent binds the declared loopback UDP port inside the job and takes the first local sender as the flow's one job-side peer; any other sender is dropped. The daemon opens one UDP socket per flow, connected to the declared peer, on loopback when the peer is loopback. The class resolves nothing: the peer is a literal address. No route, interface or resolver is made                                               |
| A real QUIC handshake, mutual TLS, traced, with a TCP-only defeat run                              | `melt/crates/melt-quic/tests/relay_datagram.rs`: a melt-quic `BlockingClient` calls a `BlockingServer` that requires client certificates, through the agent's port. The server sees the client's fingerprint and the trace id the client sent; the relay counts packets both ways; `judge` accepts the `RelayedDatagram` evidence for the QUIC need. The TCP relay offered for the same need completes no handshake, and its reachability is refused as `tcp-reachability-is-not-a-datagram-exchange` |

**On the pair.** After the open, each packet is one frame: a kind byte, a
two-byte length and the payload. Kind 0 is a packet and kind 1 is the end of the
flow with a `Refusal`. A packet keeps its edges and is never split or merged.

**Evidence.**

| Case                                                                                                 | What it asserts                                                                                                                                                                                                                                                                                                                                        |
| ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `network_datagrams.rs`: `a_datagram_endpoint_is_one_declared_peer_and_never_a_caller_chosen_address` | Every shape but the declared one is refused at load by name; an undeclared name is refused at setup; a frame naming the canary is refused and the canary hears nothing; the declared flow echoes; a packet the canary sends to the daemon's flow socket never reaches the job                                                                          |
| `a_flow_is_bounded_in_size_count_and_idle_time_and_charged_to_the_ledger`                            | An oversized packet is dropped and counted; four packets cross a flow bounded at four and it ends by name; an idle flow ends by name; the ledger holds one connection, both buffers and one pid and gives them back; a narrow grant gets `relay-budget`; the bounds are bounded at load                                                                |
| `flow_and_endpoint_ids_are_immutable_and_bound_at_setup`                                             | Another endpoint's id on a slot is `endpoint-mismatch`; a moved peer and another incarnation are different ids; the agent's table names no peer                                                                                                                                                                                                        |
| `revocation_and_expiry_end_every_live_flow_and_the_next_packet_is_refused_by_name`                   | Revocation and expiry each end a live flow by name, the next packet is answered `relay-revoked` or `relay-expired`, and the peer hears nothing after; an unspent flow on a revoked grant is refused at open                                                                                                                                            |
| `no_flow_descriptor_reaches_the_job_and_no_general_udp_socket_route_or_resolver_is_opened`           | No control message on any pair; the real forked agent carries a client's packets both ways and drops a second sender; it holds the pair and one UDP socket on the declared port; the daemon's socket is connected to the peer; the resolver is asked nothing                                                                                           |
| `melt-quic` `a_mutual_tls_quic_call_crosses_the_datagram_class_traced`                               | The QUIC call above, two calls on one flow, then revocation ends the flow and no later packet crosses                                                                                                                                                                                                                                                  |
| `melt-quic` `grant_host_quic_crosses_the_datagram_class_from_a_job_in_its_own_network_namespace`     | The grant-tier run: the client is exec'd by fastenv-ns inside a job with a loopback-only namespace, completes the call through the class, cannot reach the server by its address, and has no resolver. Named prerequisites; reports itself not run without them (`ci/not-run-in-ci.tsv`). Passed on this developer host at grant tier, 5 November 2026 |
| `protocol_compat.rs` unit `a_relayed_flow_passes_a_quic_need_only_with_a_handshake_both_ways`        | Relayed evidence passes a QUIC need only with a completed handshake and packets both ways, and never for another protocol                                                                                                                                                                                                                              |

Defeat runs:

| Mechanism removed                                            | Fixture and result                                                                                                                                                                                                                                                                                      |
| ------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The destination binding (`relay::Defeat::CallerDestination`) | `defeat_run_without_destination_binding_a_caller_chosen_peer_reaches_the_canary`: the job names the canary in its open frame and the planted secret reaches it; undefeated the frame is `caller-destination-refused` and the canary hears nothing                                                       |
| The flow budget (`relay::Defeat::NoFlowBudget`)              | `defeat_run_without_a_flow_budget_the_budget_check_fails`: the same budget check that passes undefeated reports an oversized packet at the peer, six packets across a flow bounded at four, and an idle flow that never ends                                                                            |
| The datagram path itself, with TCP offered for the QUIC need | `melt-quic` `defeat_run_a_tcp_only_relay_for_the_quic_need_is_refused`: `quic` on a `queue` endpoint is `protocol-unsupported`; over the TCP relay no handshake completes and the server sees nothing; the TCP connect succeeds and `judge` refuses it as `tcp-reachability-is-not-a-datagram-exchange` |

**Result at grant tier, 5 November 2026** (`fastenv-relay-datagram-grant-run`).
The operator reinstalled fastenv-ns at the grant path with
`scripts/fastenv-host-grant.sh`, and `fastenv-ns features` prints
`barrier map-user nest-scope nest-narrow relay pinned-root relay-datagram` with
the probe `ok`. With `FASTENV_HOST_GRANT=1` on this developer host,
`grant_host_quic_crosses_the_datagram_class_from_a_job_in_its_own_network_namespace`
ran and passed: the client exec'd inside the job's loopback-only namespace
completed the mutual-TLS call through the class and could not reach the server
by its address. The TCP-only defeat run passed at the same tier, its
reachability refused by `judge`. All four cases of `relay_datagram.rs` passed in
one run.

**Not run, and not claimed.** Everything but the grant-tier case runs in the
host's network namespace, so it proves the path, the bounds and the refusals and
no containment. The grant-tier run above is developer-host evidence:
`scripts/verify-runner-grant-profile.sh` reports this host `BLOCKED` as a
protected runner, so the case stays in `ci/not-run-in-ci.tsv`. Until a
protected grant runner runs it, containment of a datagram flow is not claimed.
Packet loss, reordering and amplification were not exercised beyond what QUIC's
own retries did on loopback. A `datagram` endpoint by DNS name is not
implemented: the peer is a literal address. Melt's deploy plan does not yet
declare a `datagram` endpoint for a scaled worker
(`melt-deploy-scaled-worker-credentials`).

#### Datagram ingress: QUIC into a job

Feature `fastenv-relay-carries-quic-into-a-job`. A server in a job, such as a
Melt app's QUIC queue API, is reached from host loopback. Code:
`Class::DatagramIngress` and `Target::JobDatagram` in `relay.rs`,
`Relay::start_datagram_ingress`, `agent_ingress` and `Defeat::OneJobSocket`.

```json
{
  "name": "queue-in",
  "class": "datagram_ingress",
  "protocol": "quic",
  "listen_port": 7443,
  "to": {
    "kind": "job_datagram",
    "port": 8443,
    "max_packet_bytes": 1500,
    "max_packets": 1000000,
    "idle_timeout_ms": 60000,
    "max_flows": 8
  },
  "slots": 8,
  "max_buffer_bytes": 65536
}
```

- **Declaration.** The class takes `udp` or `quic` and the `job_datagram` target,
  and nothing else takes that target (`class-flow-mismatch`, except on an
  `outside` endpoint, whose name rule refuses it first as `name-invalid`). The
  three flow bounds are the `datagram` class's. `max_flows` is 1 to 64
  (`datagram-limit-out-of-range`). Each flow has one setup-time pair, so `slots`
  equals `max_flows` (`datagram-flow-slots`). The pairs, one buffer each way for
  each, and the agent's pid are charged at setup. A spec names the endpoint in
  `network.ingress`. Melt's native mapping passes that name through with no new
  spec field.
- **Flows.** The daemon binds `127.0.0.1:<listen_port>` as a UDP socket. Each
  client source address and port is one flow. A new flow takes a free pair. The
  agent gives it a UDP socket of its own inside the job, connected to the job
  port, so the server sees one source port for each client. A reply goes to that
  flow's client only. Nothing a packet carries can change where it goes. A new
  client while every pair is busy gets no answer, and each such packet is counted
  `flows-busy`. A packet that finds its pair holding a whole buffer is dropped and
  counted `flow-pair-full`.
- **Bounds.** A packet over `max_packet_bytes`, from a client or from the job, is
  dropped whole and counted `flow-packet-too-large`, and its flow goes on.
- **End and reuse.** A flow ends on `flow-idle`, `flow-packets-exhausted`,
  revocation, expiry or the job's end. The daemon writes an end frame on the pair,
  the agent closes the flow's socket and writes one back, and only then does the
  pair take the next new flow, so no packet of one flow reaches the next client.
  After revocation or expiry every later packet is dropped and counted
  `flow-revoked` or `flow-expired`. `Relay::close` returns after the host port is
  free.
- **Launcher.** `fastenv-ns features` prints `relay-datagram-ingress` for a
  launcher whose agent serves the class
  (`HoldLauncher::serves_datagram_ingress`). Under any other launcher the
  capability report omits the endpoint from `ingress_endpoints`, and a `create`,
  `replace` or `prepare` that names it is refused on `network.ingress` as
  unsupported, naming the capability `relay-datagram-ingress`.
- **A second job** reaches the server through its own `datagram` egress endpoint
  aimed at `127.0.0.1:<listen_port>`.

| Case                                                                                  | What it asserts                                                                                                                                         |
| ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `relay::tests::a_datagram_ingress_declaration_loads_and_its_bad_forms_are_refused`    | The declared form loads with 8 flows; each bad form is refused by name                                                                                  |
| `three_clients_reach_a_job_udp_server_as_three_flows`                                 | Three clients exchange packets, each reply reaches its own client, the server sees three source ports                                                   |
| `a_flow_past_max_flows_waits_for_an_ended_flow`                                       | A third client of two flows is counted `flows-busy` and is carried after one flow ends `flow-idle`                                                      |
| `a_spent_flow_gives_its_pair_to_the_next_flow_and_nothing_of_it_crosses`              | An exhausted flow's pair takes the next client on a new socket, and a late reply to the old flow reaches nobody                                         |
| `revocation_ends_every_inbound_flow`                                                  | Every live flow ends, and the next packet of each client, old or new, is dropped as `flow-revoked`                                                      |
| `an_oversized_packet_is_dropped_both_ways_and_the_inbound_flow_goes_on`               | An oversized client packet and an oversized job reply are not delivered, both are counted, and the flow still carries both ways                         |
| `a_full_pair_drops_whole_packets_and_counts_them`                                     | A pair nobody reads drops later packets as `flow-pair-full`, and every frame on it is whole                                                             |
| `a_gone_agent_ends_its_inbound_flow_as_job_closed`                                    | A killed agent ends its live flow as `flow-job-closed`, and a later packet goes nowhere                                                                 |
| `an_expired_flow_is_ended_and_the_next_packet_follows_the_rule`                       | After `flow-idle` the next packet opens a new flow. After `flow-expired` it is dropped and counted. A late reply to the old flow reaches nobody         |
| `a_launcher_without_datagram_ingress_is_refused_by_name`                              | The capability report, and the `create`, `replace` and `prepare` refusals by name with no job started, with and without the launcher feature            |
| `grant_host_a_quic_server_in_a_job_answers_a_host_client_and_a_client_in_another_job` | Grant tier: `fastenv serve` runs a melt-quic server in a job that a host client and a second job call with mutual TLS. Listed in `ci/not-run-in-ci.tsv` |

The cases are in `tests/network_datagrams.rs` unless a module path names them.

Defeat runs: `defeat_run_one_job_socket_for_every_flow_breaks_the_second_handshake`
sends every flow from one job socket, and the second QUIC client's handshake
times out where both complete undefeated.
`defeat_run_a_tcp_connect_to_the_job_port_is_refused_as_a_quic_result` has
`judge` refuse a TCP connect to the job port as
`tcp-reachability-is-not-a-datagram-exchange`.

**The grant-tier runs** (`fastenv-relay-quic-grant-host-proof`). The case ran on
the developer host on 25 November 2026 with `FASTENV_HOST_GRANT=1`, as an
ordinary user, kernel `6.8.0-147-generic`, debug profile, against the root-owned
`/usr/local/libexec/fastenv/fastenv-ns`. The operator replaced that file during
the day's runs, so each set names its launcher by sha256 prefix.

Launcher `5b39241776c9c841`, built from main `302d4f0a2`. It listed
`relay-datagram` and `relay-datagram-ingress`, and not `relay-pair-reuse`.

- At head `13405b316`, 6 runs passed. The next run failed: `fastenv serve` had
  not bound its sockets after the 10 seconds the case then allowed. Right after
  it, `/proc/pressure/io` read `full avg10=47`. The failed start was not traced,
  so a busy disk as its cause is an inference. The case now allows 60 seconds and
  prints the time.
- With that change not yet committed, 6 of 6 runs passed. They bound after 70 ms
  to 3.5 s, the slowest under the most I/O pressure.
- At head `30e8896c3`, which holds the change, 8 of 8 runs passed.

Launcher `b79584168b4972ff`, installed at 21:59 UTC from main `13405b316`. It
lists `relay-datagram`, `relay-datagram-ingress` and `relay-pair-reuse`.

- At head `af5cb5be1`, 8 of 8 runs passed. They bound after 130 ms to 4.7 s.

This is advisory developer-host evidence at grant tier. The host is not a
protected runner, so the case stays in `ci/not-run-in-ci.tsv`. Without
`FASTENV_HOST_GRANT=1` the case prints `not run:` and passes, which is no
evidence. With it, a missing prerequisite fails the case.

**Not claimed.** Every other case runs in the host's network namespace and claims
no containment. The host side listens on loopback only: QUIC from outside the
host is not implemented. The host UDP port and the TCP ingress ports of one
table share one set of numbers.

### The native agent host frames, as implemented

Feature `ctl-native-agent-host-wire`. Code: `crates/fastenv/src/agent_wire.rs`, the dispatch in `wire_server.rs` (`agent_query`, `ServerAgentSource`, `Config::agent`), the gate entries in `socket_grant.rs`. The client is `ctl/crates/sandbox/src/native_agent_wire.rs`. Evidence: `crates/fastenv/tests/wire_agent.rs` (real server, real socket, no job) and the unit tests in `agent_wire.rs` (a scripted source and real cgroup files). Evidence is advisory.

- **Three read frames, on the existing authenticated channel.** `agent_endpoint` is `{protocol, query, name, token}` and names no scope, because the declaration is the operator's. `agent_output` and `agent_inventory` are `{protocol, query, scope, token}`. They are their own request family like `nest_inventory`: no `Mutation`, dispatched before the envelope is decoded. The gate lists all three in its read table, `agent_endpoint` is scope-less, and a grant must name the operation.
- **`agent_endpoint`** answers `{name, class, hosts}` from the operator's relay table, `hosts` being the CONNECT hosts of a `connect` target (empty for any other target). A name the table does not declare is `not_found`. Nothing a caller sends adds to it.
- **`agent_output`** answers `{scope, incarnation, bytes, sha256, output_hex}`. The bytes are the **redacted public stream** of the log pipeline, read to its end. The raw spool stays reachable only through the monitor: a reply is never the unredacted bytes, so a vendor reply that carries a planted secret shape arrives redacted. A daemon with no log capture has no output (`not_found`). Output over `MAX_OUTPUT_BYTES` (448 KiB, since hex doubles it under the 1 MiB frame bound) is refused `output-too-large`, output whose capture recorded a gap is refused `output-has-gaps`, and output whose stream has not ended is refused `output-incomplete`. Nothing is truncated.
- **`agent_inventory`** answers `{scope, incarnation, lifecycle, descendants, complete}`: every pid in the incarnation's cgroup and in every cgroup below it, read at call time. An unreadable file, a tree deeper than 64 and a list over 65536 pids are errors, never a short list. A cgroup directory that is gone is an empty list only for an incarnation the journal records as `removed`, so a job whose cgroup vanished while it was running or exited is `failed`, not "no descendants".
- **Scoped to the principal.** The journal's newest incarnation of the scope that belongs to the presenting principal is the one answered. An incarnation of another principal is `not_found: no such scope`, the same as one that does not exist.
- **Capabilities.** `Capabilities::operations` lists the three names only when the daemon is configured with `Config::agent`. Without it each is refused by name (`query:agent_output`) with no effect, and ctl's readiness names the first missing frame.

**What ran.** `wire_agent.rs`: the capability report with and without the switch, the declared endpoint over a real socket, an undeclared name, a scope with no job, a scope and an operation outside the grant, and the switch defeat run. `agent_wire.rs` unit tests: all three frames against a scripted source, other-principal and unknown-scope answers, malformed requests, oversize, incomplete and gapped output, an unreadable inventory, the recursive cgroup walk, and the defeat run in which a leaf-only inventory misses a nested survivor.

**What was not observed.** No job ran, so the output and inventory of a real incarnation through the real server are not observed. The cgroup tree here is files in a directory, not a kernel. The adapter was not run against this server in one process, because that needs ctl to link fastenv (rule 3). The volumes are the next section. No live claude login or model call crossed the relay.

### The native agent volume frames, as implemented

Feature `ctl-native-agent-volume-wire`. Code: `crates/fastenv/src/agent_volume_wire.rs`, the dispatch in `wire_server.rs` (`agent_volume_query`, `Config::agent_volumes`), the gate entries in `socket_grant.rs`. The client is `ctl/crates/sandbox/src/native_agent_volume_wire.rs`, a `VolumeProvider` for `ctl/crates/sandbox/src/native_agent_volumes.rs`. Evidence: `crates/fastenv/tests/wire_agent_volumes.rs` (real server, real socket, real directory, a client process that is killed), the unit tests in `agent_volume_wire.rs`, and `native_agent_volume_wire_tests.rs` on ctl's side (a server double). Evidence is advisory.

- **Four frames, on the existing authenticated channel.** Each is `{protocol, query, token, ...}` in the request family of `agent_endpoint`: no `Mutation`, dispatched before the envelope is decoded, named in the gate's read table, scope-less, and a grant must name the operation. A volume belongs to the presenting principal and to nothing else, so no scope is sent.
- **`agent_volume_create`** is `{name, quota_bytes}` and answers `{name, quota_bytes}`. A name must be `ctl-agent-` then letters, digits, `-` or `_` (`volume-name`). A quota of zero or over 4 GiB is `volume-quota`, never clamped. A volume that exists is `volume-exists`: a name is never reused. A principal holds at most 64 (`volume-limit`). A half-made volume is removed before the refusal returns.
- **`agent_volume_put`** is `{name, path, kind}` plus `offset` and `data_hex` for a `file`, or `target` for a `symlink`. It answers `{name, path, used_bytes, entries}`. A file arrives in chunks of at most 256 KiB, each at the length the file has reached (`offset-mismatch`, `chunk-too-large`), and a first chunk for a path that exists is `path-exists`. A directory comes before what is in it (`parent-absent`). The path is refused by name when it is absolute or has an empty, `.` or `..` component (`path-escape`), names a secret (`path-secret`: the list `native_agent_volumes.rs` keeps) or passes through a symlink already in the volume (`path-through-symlink`). Each parent is opened relative to the one before it with `O_NOFOLLOW`, and the entry is created or appended relative to its parent's descriptor. An append opens the file with `O_NOFOLLOW` and checks its type and length on the opened descriptor, so a symlink a live job swaps in is refused (`offset-mismatch`) and never written through. A symlink target is the worktree-relative path inside the volume. It is stored as a relative link and refused when it leaves the volume (`symlink-escapes-volume`) or names a secret. A byte total over the quota is `volume-quota-exceeded` and an entry count over 200000 is `volume-entries-exceeded`, each refused before the write.
- **`agent_volume_remove`** is `{name}` and answers `{name, removed}`. An absent volume, or one of another principal, is `removed: false`. A volume that cannot be removed is a `failed` error, never a clean answer.
- **`agent_volume_list`** is `{prefix}` and answers `{prefix, volumes, complete: true}` for the presenting principal's volumes under the prefix. The prefix must itself start with `ctl-agent-`. This frame with `agent_volume_remove` is the restart reaper (`reap_leftover_turn_volumes`). The client treats a list that is incomplete, malformed, off the prefix or for another prefix as an error, because an empty list reads as "nothing left".
- **Storage.** `<Config::dir>/agent-volumes/<sha256 of the principal>/<name>/` holds `meta.json` (quota, bytes used, entries) and `tree/`. Volumes are durable: a daemon restart finds them again.
- **Capabilities.** `Capabilities::operations` lists the four names only when the daemon is configured with `Config::agent_volumes`. Without it each is refused by name (`query:agent_volume_create`) with no effect. ctl's `volume_host_support` names the first missing frame.

- **The login home and the read-back, as implemented** (`native-agent-volume-login-and-readback`). `agent_volume_create` takes an optional `role`: `worktree` (the default) or `login` (`volume-role` for any other). The role is stored in the volume's `meta.json`, and a record without one is a worktree copy. In a `login` volume, and only there, `agent_volume_put` admits the vendor login as a `file` at the exact path `.claude/.credentials.json` (case-sensitive). The worktree copy refuses that path as `path-secret`, and every other secret path stays `path-secret` in both roles (including `.credentials.json` elsewhere, a `dir` or `symlink` at the login path, and a symlink that targets it). The server never reads a host credential file: the bytes arrive only in `agent_volume_put` frames from the owner-run delivery step. The login home is never read back (`read-login-volume`). The fifth frame `agent_volume_read {name, what}` serves the worktree copy back. `what: "tree"` answers a page (at most 1000 entries or about 512 KiB, `after` is the cursor, `next` the last path) of `{path, kind, size, mode, sha256}` sorted by path, with `complete`. `what: "file"` answers one chunk of at most 256 KiB at `offset`. Every read walks the whole copy first and refuses by name: a symlink (`read-symlink`), a special file (`read-special-file`), a secret path (`path-secret`), a name that is not UTF-8 or a path over 4096 bytes (`path-escape`), a copy over the volume's byte quota (`volume-quota-exceeded`) or entry bound (`volume-entries-exceeded`). Nothing is skipped or clamped. The walk and every file open go through directory descriptors with `O_NOFOLLOW`, and the regular-file check runs on the opened descriptor, so a symlink swapped in after the walk is refused as `read-symlink` and never followed (`a_symlink_swapped_in_between_check_and_open_is_refused`, with the defeat run `defeat_run_an_open_by_path_reads_the_host_file_through_a_swapped_symlink`). Modes are reported but still not carried on a put. Evidence is advisory: the unit tests in `agent_volume_wire.rs` (with `defeat_run_admitting_the_login_everywhere_breaks_isolation`, which admits the login in every volume and shows the isolation property fail) and `wire_agent_volumes.rs` (a synthetic login string over the real server, an edit in the copy read back with matching sha256, a symlink and an oversize tree refused). The client methods are `create_login_volume`, `deliver_login_file`, `read_tree` and `read_file` in `native_agent_volume_wire.rs`. The live login is the owner's supervised step and is not reported here.

**What ran.** `wire_agent_volumes.rs`: the capability report; both volumes created, filled, listed, read back from the disk and removed on a normal end; refusals by name over the wire (oversize quota, malformed frame, bad name, `..` and absolute paths, a secret, a symlink that leaves the volume, a byte total over the quota) with nothing written; an operation outside the grant; a client process killed with SIGKILL after it made both volumes, a new connection that lists and removes them, and the disk empty after. Defeat runs: `defeat_run_a_server_without_the_switch_lists_nothing_and_refuses_each_frame`, and `defeat_run_skipping_the_reaper_leaks_the_volumes_of_a_killed_client` (without the reaper both volumes stay on the disk). ctl side: every frame round trip, a file in ordered chunks, a file that changes after it was listed, refusals by name, malformed answers, a missing frame, cleanup on a completed, failed and cancelled end, a panic, a failed import, a removal that got no reply, and a dead turn reaped over a real unix socket with a defeat run.

**What was not observed.**

- ctl's adapter was not run against this server in one process, because that needs ctl to link fastenv (rule 3). The real-server tests send the same frames by hand.
- No volume is mounted into a job. Nothing observes a job reading or writing a volume, so the worktree copy and login home are created and removed but unused.
- File modes are not carried: a copied file is `0644` and the executable bit is lost.
- A quota is a byte count the server enforces before it writes. It is not a filesystem quota, so a writer that bypasses the frames is not bounded by it.
- A daemon that dies between `create` and the client's `finish` is covered only by the restart reaper, which a client must run. No daemon-side expiry exists.
- No live claude login or model call crossed the relay.

### The native agent turn, as observed

Feature `ctl-native-agent-turn-run`. Code: `crates/fastenv/src/wire_server.rs` (`ServerAgentSource::output` now publishes before it reads). Evidence: `crates/fastenv/tests/wire_agent_job.rs`, advisory developer-host evidence (real in-process server, real unix socket, a forked `/bin/sh` the server prepares, activates, stops and removes, the real redacting log pipeline; the cgroup tree and the launcher are fixtures with no isolation).

**Observed, for a running job.**

- `agent_endpoint` answers the declared `vendor` endpoint. `agent_inventory` lists the running job's pid. `agent_output` of a running job is refused `output-incomplete`. After the job's output stream ends, `agent_output` answers the printed line bound by length and `sha256`. After `stop` and `remove`, the process is gone and the inventory is empty.
- A scope the grant does not name is refused by the gate for both job frames. A server without `Config::agent` refuses both for a live job.
- Cancel mid-turn (stop, then remove) leaves no process. Defeat run `defeat_run_skipping_child_cleanup_on_cancel_leaks_the_process` skips the cleanup and shows the same leak check reports the live process and the non-empty inventory.

**A defect this run found and fixed.** Publication of the redacted public stream ran only for an open `logs` stream. With none open, a finished job's output stayed unpublished in the spool, and `agent_output` answered a complete reply of zero bytes. `ServerAgentSource::output` now publishes to the cut, until it stops moving, before it reads. `the_three_frames_answer_for_a_job_that_runs_prints_and_ends` failed on the old code and passes now.

**Found, not fixed (each blocks a real native turn from workctl).**

- **No receipt.** The server serves `attest` only for CCSD's lifecycle watcher, about credentialed prepared incarnations ("attest and the receipt frame, as implemented"). It issues no exit receipt for ctl's runner. ctl's runner reports a reply only for an exit bound to a receipt that verifies under an enrolled provider key. Against this server every turn is `Unknown`, never a reply. No operator command enrolls a provider key either. Resolved for the unkeyed case by `ctl-native-wire-limits-and-unattested-runner` (owner decision, 31 October 2026): with no provider key enrolled and no `attest` served, ctl accepts the observed exit as advisory evidence and labels it so. A served receipt is still checked, and with a key enrolled a missing receipt stays `Unknown`.
- **No natural exit (fixed by `fastenv-agent-job-mounts-and-exit`, below).** The server recorded an exit only through `stop`, so a job that exited by itself stayed `running` in `snapshot` with no `exit`.
- **ctl's job spec is refused.** `native_wire.rs` sent `limits.cpus: null`, which the real server refuses at `prepare` as `limits.cpus: unbounded-limit`. Fixed by `ctl-native-wire-limits-and-unattested-runner`: ctl sends every limit bounded, and `ctl_job_spec_with_bounded_limits_is_accepted_at_prepare` (`crates/fastenv/tests/wire_agent_job.rs`) drives ctl's pinned spec through create, prepare and activate on the real in-process server. Defeat run `defeat_run_ctl_spec_with_null_cpus_is_refused_at_prepare_by_name`.
- **A timed job needs a live domain watchdog.** ctl sends `limits.wall_clock_secs` above zero, which the real server refuses at `prepare` as `limits.wall_clock_secs: watchdog-unavailable` unless a domain watchdog holds the domain. The rig of `wire_agent_job.rs` runs none, so its ctl-spec tests send 0 there. Found by `ctl-native-wire-limits-and-unattested-runner`. `fastenv-throwaway-starts-domain-watchdog` added `fastenv watchdog` for a real server and a watchdog every throwaway server holds ("Starting the domain watchdog"). The in-process rig still runs none.
- **No agent volume is mounted into a job (fixed by `fastenv-agent-job-mounts-and-exit`, below).** `plan_mounts` bound only the operator's `Config::volumes`, and a name under `ctl-agent-` was `unknown-volume`. The agent volumes of the volume frames were created and removed but never reached a job.
- **The login cannot be delivered (resolved by `native-agent-volume-login-and-readback`, see "The login home and the read-back" above).** The volume frames refused `.credentials.json` as `path-secret` in every volume. Admitting that one file in a login volume is a decision about a secret-bearing frame.
- **No write-back (resolved by `agent_volume_read`).** No frame read a volume. Edits the agent makes in the worktree copy cannot return to the real worktree.

**What was not observed.** A mount of any volume inside a job, a real cgroup (a grandchild the job forks is not in the fixture's inventory), a live claude login and a model call through the relay.

### The workctl turn against the real server, as observed

Feature `ctl-native-agent-turn-run`. Evidence: `crates/fastenv/tests/wire_agent_job.rs::a_workctl_turn_runs_through_the_real_server_and_its_edits_read_back` (advisory developer-host evidence, same fixtures as above). It sends the frames ctl's `run_turn` sends, in its order, and the job argv `sh -c 'cd /workspace && exec "$@" < /workspace/.ctl-agent-prompt' ctl-agent-turn <vendor> ...`: a worktree copy, a login-role home, the prompt as a file, the synthetic login as the one admitted file, both volumes mounted, a scripted stand-in vendor that finds the login and reads the prompt on stdin, `agent_endpoint`, `agent_output` and `agent_inventory` for the ended job, the job's removal, the read-back of the edited copy through `agent_volume_read`, and both volume removals. Observed refusals by name: the login in the worktree copy and `.env` and `*.pem` (`path-secret`), `..` and an absolute path (`path-escape`), a symlink that leaves the volume (`symlink-escapes-volume`), and a read of the login home (`read-login-volume`). **Not observed:** a live claude login, a model call through the relay, a real mount namespace, and ctl's own client code against this server (ctl links no fastenv). The fixture launcher shares stdout and stderr in one stream.

### Agent job mounts and a job's own exit, as implemented

Feature `fastenv-agent-job-mounts-and-exit`. Code: `crates/fastenv/src/wire_server.rs` (`plan_mounts`, `check_volumes_named`, `attach_volumes`, `supervise_own_exit`, `record_own_exit`), `crates/fastenv/src/agent_volume_wire.rs` (`tree_dir`, `is_agent_volume_name`). Evidence: `crates/fastenv/tests/wire_agent_job.rs`, advisory developer-host evidence.

- **Agent volumes mount into a job.** A spec volume whose name starts with `ctl-agent-` is routed to the agent store only, never to the operator's `Config::volumes`. `plan_mounts` finds it under the presenting principal's own store (`tree_dir`) and binds its `tree/` at the spec's path, read-only exactly when the spec says so. The grant names the volume first: the gate refuses a `create` whose `volumes[].name` is not in the grant's `mounts`. A volume of another principal, a volume nobody made, a name under a daemon without `Config::agent_volumes` and a `tree` that is a symlink are each refused at `prepare` as `mount-refused: <name>: unknown-volume`. Nothing is charged and no code runs.
- **Not enforced.** Two live jobs of one principal that name the same writable agent volume are not fenced against each other. ctl creates each turn's volumes under names it never reuses. Operator volumes keep their exclusive-writer fence.

- **A job's own exit is recorded.** After `activate` a thread takes the job's reaper and blocks until the launcher's process ends. When the incarnation is still `running` it kills what the entrypoint left by cgroup and waits, bounded, for the cgroup to read empty (`recovery::confirm_members_gone`). Confirmed, it moves the incarnation to `exited` with `exit: {code: N}` (a signal death is code 128 plus the signal), closes the relay, releases the charge, detaches volumes and gives back the deadline. The data stays. Not confirmed (a kill error, or members that outlive the grace), it moves the incarnation to `uncertain` with the exit code and the reason, and keeps the charge, the volumes and the deadline. The empty cgroup directory stays for `remove`, so `agent_inventory` answers `exited` and `agent_output` answers the ended stream without a `stop`. A job `stop` is ending is recorded by `stop`, under the job's gate (see "The edges of that rule" under "A job ends with its server"). A `stop` that takes the gate before the exit is recorded records `unobserved`, so that exit code and its limit note are not kept. A `stop` that fails after it recorded `stopping` leaves the job `stopping` until a later `stop`. A stop after a self exit is refused by the journal as an incarnation state, and `remove` follows an exited job directly.

**What ran.** `wire_agent_job.rs`: a job that writes into the worktree copy and the login home and exits 3, with the principal's trees bound read-write, the files on disk, the exit recorded and both frames answering; a read-only bind; a volume the grant does not name; a volume of another principal and an absent one; a daemon without the volume frames; the earlier three-frame test now ending by itself and removed without a stop. Defeat run `defeat_run_recording_the_exit_only_through_stop_leaves_a_self_exit_running`: with the supervisor off the job stays `running` with no exit.

**What was not observed.** No mount happened. The launcher fixture records the binds and rewrites the target path in the job's argv to the host path. Mounting inside a real namespaced job needs a grant-tier host and was not run. On the fixture the cgroup file keeps the dead pid, so `agent_inventory` of an exited job lists it. A real cgroup lists nothing.

### Every release confirms cleanup, as implemented

Feature `fastenv-every-release-confirms-cleanup`. Code: `crates/fastenv/src/recovery.rs` (`CleanupProof`, `Cleanup`, `confirm_cleanup`, `confirm_members_gone`), `crates/fastenv/src/quota/admission.rs` (`Ledger::release`, `Ledger::release_uncgrouped`), `crates/fastenv/src/wire_server.rs` (`do_stop`, `record_own_exit`, `do_remove`, `abandon_prepared`, the failed launch in `do_prepare`, `reconcile_deadline`, `detach_volumes`, `kill_relay_agent`). Evidence: `crates/fastenv/tests/wire_lifecycle.rs` and `crates/fastenv/tests/release_confirms_cleanup.rs`, advisory developer-host evidence.

- **By type.** `Ledger::release` and the daemon's `detach_volumes` take a `CleanupProof`. Only `Cleanup::Confirmed` carries one, and only `recovery` builds it: the kill succeeded and a fresh read found the cgroup empty. A kill error, or members that outlive the grace, is `Pending` and carries none, so no incarnation's charge or volumes can be given back for it.
- **Empty is the whole subtree** (`fastenv-stop-waits-for-empty-cgroup-subtree`). After the kill, `recovery` waits until the cgroup and everything below it is empty (`ns::nest::cgroups::observe_subtree`), because `cgroup.procs` can read empty while a thread of a killed process is still exiting. A rmdir the kernel answers busy is asked again. The wait and the rmdir share one `CLEANUP_GRACE`. A failed rmdir is `Pending` as `could not be removed`, never as `could not be killed`. Tests: `cargo test -p fastenv --lib recovery`. The one on real cgroups needs a delegated subtree and is declared in `ci/not-run-in-ci.tsv`.
- **Holders with no cgroup** (replicas, relay budgets, stream slots, log spools, volumes) release through `Ledger::release_uncgrouped`. `release_confirms_cleanup.rs` names every file allowed to call it and every volume-store `detach` caller, and fails on any other. The docker backend's detach is listed there as exempt: it owns no cgroup, and the journal's liveness is its proof.
- **On `Pending`.** `stop` fails with the reason and moves the incarnation to `uncertain`. A job's own exit moves it to `uncertain` with the exit code and the reason. `remove` fails with the reason and leaves the incarnation as it was. In each case the charge, the volume attachments and the deadline stay, and a later `stop`, `remove` or restart sweep retries. A cgroup that does not exist reads empty, so a second cleanup is confirmed.
- **The relay agent** a launcher starts outside the job's PID namespace is reported as a pidfd the launcher opened while the agent was its unreaped child. The daemon kills it through that pidfd. No raw PID is signalled.

**What ran.** `wire_lifecycle.rs`: stop, natural exit and remove, each with the fixture host's kill failing and with its members surviving. The ledger still holds the incarnation and its lifecycle is unresolved. With the fault cleared the same step completes and frees the charge. **What was not observed.** A real `cgroup.kill` that leaves members: the fixture simulates both faults.

### An ended job holds no descriptor in the daemon

Feature `fastenv-serve-releases-job-pipes`. Code: `crates/fastenv/src/wire_server.rs` (`release_job`, called from `record_own_exit`, `do_stop`, `release_recovered` and the `activate` of a held job that is gone; `abandon_prepared` and the failed `launch` already dropped theirs). Evidence: `crates/fastenv/tests/wire_lifecycle.rs`, advisory developer-host evidence.

An ended job holds no descriptor in the daemon: once its end is recorded and its cgroup reads empty, the daemon closes its barrier pipe, the launcher's status pipe, its relay pairs and listeners and the relay agent's pidfd, whether or not a client later sends `remove`. `remove` after that still succeeds and finds nothing left to close. An `uncertain` job keeps them until a later stop, sweep or remove proves its cgroup empty. The journal record, the cgroup directory, the log spool and the exit code are unchanged. Before this feature only `remove` dropped them, and melt's launcher never sends `remove` after `stop`, so on carbonext staging the daemon held one pipe per job it had ever run and reached the 1024 descriptor limit.

| Case                                                                                | What it asserts                                                                                                                                                                                               |
| ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `a_long_running_server_frees_every_ended_jobs_descriptors`                          | One daemon process runs 200 jobs to their own exit and 200 ended by `stop`, none removed. Its pipe and socket entries in `/proc/<pid>/fd` return to the count before the first job, within 2, after each half |
| `a_failed_prepare_or_activate_frees_its_descriptors`                                | A `prepare` refused after the hold (`deadline-not-acknowledged`), an `activate` whose held job is gone, and an `activate` refused for its deadline then stopped each return the count to baseline             |
| `remove_after_the_descriptors_were_released_succeeds`                               | `remove` of a job that exited on its own succeeds and reads `removed`                                                                                                                                         |
| `defeat_run_keeping_job_descriptors_until_remove_the_daemon_leaks_one_pipe_per_job` | `wire_server::Defeat::KeepJobDescriptorsUntilRemove` keeps them until `remove`: 20 ended jobs leave at least 20 more pipes, so the first case fails                                                           |

**What was not observed.** The relay's sockets: the fixture daemon has no relay table, so the socket half of the count covers only the daemon's own connections. The fixture launcher hands no output pipe.

### Datagram disposition, as recorded

Feature `fastenv-network-datagrams`. **No datagram extension is implemented, and
none is required by the supported topology.** This is a recorded disposition, a
docs and decision outcome. It runs no code and claims no runtime proof.

**Why none is required.** The only QUIC/UDP workload the inventory found is
`platform-edge-to-worker`. The worker binds `127.0.0.1:0` as the API process's
child, so placed in one job both ends sit on that job's own loopback and the flow
crosses no relay (`platform/src/worker.rs`, `platform/src/main.rs`). The
`DATAGRAM_FOLLOW_ONS` requirements apply only to a datagram path that must cross
the relay. Nothing in the supported topology is such a path, and no other
workload in the inventory needs one.

**What stays refused, by name.** `udp` and `quic` remain `protocol-unsupported`
at declaration load with the `relay:protocol-unsupported` capability named. There
is no datagram endpoint class, no flow, no packet bound, no resolver and no
general UDP socket or route. Splitting the edge and the worker into separate jobs
is not supported. A TCP reachability result is never recorded as a datagram
result (`tcp-reachability-is-not-a-datagram-exchange`). The rootless host policy
is unchanged and no host privilege is added.

**Not run, and not claimed.** No real QUIC request/reply, packet loss or reorder,
peer spoofing, amplification budget, endpoint generation replacement or grant
expiry case was run, because no code exists to run them against. The Melt QUIC
worker transport (`melt/crates/melt-quic`) was not exercised across a relay. The
datagram defeat run (removing destination binding or a flow budget) does not
exist for the same reason. The scout's
`defeat_run_tcp_reachability_is_refused_as_a_quic_result` is the only defeat
evidence and it covers the judge, not a datagram path.

**Owner decision, 5 November 2026.** fastenv builds a relay-crossing datagram
path, so a scaled native worker in its own job reaches the API server's QUIC
queue API. Melt keeps QUIC as its internal transport (`melt/docs/decisions.md`,
2026-10-01). Co-location stays supported and is no longer the only topology.
This feature's follow-on requirements (`DATAGRAM_FOLLOW_ONS`) were the acceptance
criteria of `fastenv-relay-quic-datagram-path`, which implements them as the
relay's `datagram` class ("The datagram class, as implemented"). What this
section says stays refused and not run describes the record as it stood before
that feature; the datagram class section is current.

### Credential activation, as implemented

Feature `fastenv-credential-activation`. Code: `crates/fastenv/src/activation.rs` and the `Activation`
wiring in `crates/fastenv/src/wire_server.rs`. Tests: `crates/fastenv/tests/credential_activation.rs`. It is
the fastenv half of steps 3, 4 and 6 of the activation protocol (`docs/technical/runtime-architecture/07-credentials-ccsd.md`).
It is a gate and a record. It issues nothing, fetches no secret and sends nothing to CCSD.

| Piece                                 | Behavior                                                                                                                                                                                                                                                                                                                                                                                                              |
| ------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Config::activation`                  | The operator's enrollment: one receipt issuer id, key epoch, audience, domain and P-256 public key, the current policy epoch, the declared slots, the registered resources and the preparation bound. With none set, `ccsd-proxy` is refused as before and nothing changes                                                                                                                                            |
| `Server::bind_resource`               | Attaches a registered resource to a declared slot of a created generation. Unknown slot, unregistered resource, a slot already bound and a frozen generation are each refused by name. Durable before it returns                                                                                                                                                                                                      |
| `prepare` of a `ccsd-proxy` job       | Refused `slot-unbound` unless every declared slot is bound. Freezes the generation's attachments before any launch. After the job is held it records a fresh nonce, the spec digest and the identities a receipt must name, on disk, before the incarnation is `Prepared`                                                                                                                                             |
| `Server::prepared_activation`         | The record CCSD's own lifecycle watcher reads. The `attest` frame serves it                                                                                                                                                                                                                                                                                                                                           |
| `Server::present_receipt`             | Hands the daemon the receipt for the next `activate`, in process or from a `present_receipt` frame. Verifies and consumes nothing                                                                                                                                                                                                                                                                                     |
| `activate` of a `ccsd-proxy` job      | No receipt: `activation-receipt-required`. Otherwise the receipt is verified in full, the lifecycle moves to `Activating`, the receipt is consumed durably (fsynced), and only then is the barrier released. A refusal leaves the job `Prepared` and held, and consumes nothing                                                                                                                                       |
| `Server::present_receipt_with_env`    | The lower-security environment opt-in (`ccsd-env-delivery-opt-in`). Hands the daemon a receipt and an `activation::ReleaseEnv`: CCSD-set variables bound to one incarnation id and nonce. Refused `release-env-wrong-incarnation` unless both name this daemon's prepared record, and `release-env-unsupported` unless the launcher reads a release environment. Sets nothing                                         |
| `activate` with a release environment | The environment is taken from the authority, bound again to the verified receipt's incarnation and nonce, and written in the same pipe write that releases the barrier (`ns::BARRIER_RELEASE_ENV`), after the receipt is consumed. The held process never has it before. The result carries `release_env`: the names, `security: lower` and the exposure record, never a value. Held in memory only and wiped on drop |
| `Server::reap_abandoned`              | Kills every credentialed job still `Prepared` past the preparation bound, returns its charges, fails the incarnation and drops its record. A restart already kills an unactivated prepared process (`recovery`)                                                                                                                                                                                                       |
| `Server::unresolved_activations`      | Lists consumed receipts whose incarnation is `Prepared`, `Activating` or `Uncertain`. They are retained for the operator. This daemon never retries them                                                                                                                                                                                                                                                              |
| `credentials.mode` `none` and `file`  | Never wait on a receipt (`activation::requires_receipt`). `none` is credential free and gets no nonce. `file` is refused by the native server as before, because the version 1 launcher mounts no secret file. An unknown mode is gated, never skipped                                                                                                                                                                |

Receipt checks, each a named refusal on field `activation.receipt` and capability `activation-receipt`:
`unknown-issuer` (issuer id or key epoch), `bad-signature` (ES256 over `ccsd-activation-receipt-v1`, any
changed byte), `wrong-audience`, `wrong-domain`, `wrong-incarnation` (incarnation, nonce, digest, service,
deployment or generation), `stale-policy-epoch`, `expired`, `bad-lifetime` (issued in the future, or
longer than 30 s) and `replay` (nonce already consumed). A log that cannot be written refuses with
`consumption-not-durable`, and a log that cannot be read refuses `Server::open`.

Evidence, all advisory developer-host evidence (fixture signer, fixture cgroup host, in-process
daemon). `credential_activation.rs` runs a real forked job behind the real prepare barrier. Its
immediate-use entrypoint writes a marker the moment it runs, so a marker before a verified receipt is
an unauthorized access.

- `an_entrypoint_that_asks_for_its_credential_at_once_runs_nothing_until_a_verified_receipt`: binding is
  delayed, no code runs, a missing receipt is refused, the verified receipt releases the one process.
- `forged_and_mismatched_evidence_is_refused_by_name_and_the_job_stays_held`: every check above, and
  a tampered body. No code runs, no nonce is consumed, and the genuine receipt then still activates.
- `a_replayed_receipt_cannot_start_a_second_incarnation`, `bind_resource_slots_are_declared_registered_frozen_and_required_before_prepare`,
  `credential_free_and_file_modes_stay_distinct_and_never_wait_on_ccsd`,
  `consumption_survives_a_restart_and_a_corrupt_log_refuses_to_open`,
  `a_consumed_receipt_whose_activation_outcome_is_unknown_is_retained_for_reconciliation`,
  `an_abandoned_prepared_job_is_killed_and_its_charges_returned`,
  `a_daemon_that_dies_while_the_job_is_prepared_leaves_no_early_use_and_no_second_incarnation`.
- The environment opt-in: `an_opted_in_workload_sees_its_ccsd_variable_only_after_activation` (the held
  process's `/proc` environ lacks it before the release, the entrypoint sees it after, no state file and no
  result holds the value), `a_workload_without_the_opt_in_sees_no_variable`,
  `only_the_bound_incarnation_receives_the_variable`,
  `a_launcher_that_cannot_set_the_variable_at_release_is_refused_before_activation` and
  `a_release_environment_refuses_names_the_loader_owns_and_never_prints_a_value`. The policy half and its
  defeat run are CCSD's (`ccsd/crates/core/src/env_release_tests.rs`). `NsHold` claims the release
  environment only when the installed fastenv-ns prints `release-env`.
- The environment opt-in at grant tier (feature `fastenv-grant-runs-after-reinstall`). The `grant_tier_*`
  tests of `credential_activation.rs` hold the job in the installed fastenv-ns (`NsHold`, named by
  `FASTENV_THROWAWAY_NS`, else the grant path) instead of `PlainHold`, so the variable crosses the real
  barrier into `ns::hold_at_barrier_env`. An opted-in job's entrypoint has not run before activation, no
  host-readable environment in the held chain holds the value, and the entrypoint sees it after; the
  result and the state files never hold it. A job with no opt-in sees none, and a forged receipt
  releases nothing. Under fastenv-ns the held job and its fastenv-ns parents show the daemon's user an
  empty `/proc/<pid>/environ`, so the held-environment read `PlainHold` allows is not possible here: where
  the value came from is proven by the job. Defeat runs: the value put in the launch environment, before
  the barrier, is seen by a job whose release carried none, and the check catches it;
  `Defeat::ReleaseBeforeReceipt` hands the value to a job whose forged receipt is then refused. Run on 6
  November 2026 with the reinstalled launcher that lists `release-env` (main `958c1bb3`): every test
  passed. Advisory developer-host evidence, never protected-runner proof. Where the launcher's probe does
  not say `ok` or it does not list `release-env`, each test prints `not run:`.
- Defeat runs. `Defeat::ReleaseBeforeReceipt` releases the barrier before the receipt is verified: the
  immediate-use fixture records the access even though the activation is then refused, and the undefeated
  server records none. `activation::Defeat::MemoryOnlyConsumption` keeps consumption in memory, as
  CCSD's own verifier does: a restarted daemon accepts the same receipt again.

Not claimed, and the reason:

- A crash is a daemon dropped at a named boundary, so its barrier closes. It is not a SIGKILL of a
  separate process. The boundary between the durable consumption and the release is covered by
  consuming, then dropping the daemon, not by a crash hook in `do_activate`.
- Interoperability with a real CCSD, in this section's tests. The encoding is copied by hand from
  `ccsd/crates/core/src/binding.rs` and these tests use a fixture signer. Byte compatibility with CCSD's
  own `ReceiptSigner` is shown since by `ccsd/crates/core/src/fastenv_source_tests.rs` ("attest and the
  receipt frame, as implemented").
- `bind_resource` has no wire message. A real workload was bound by CCSD only against an in-process
  server with a fixture cgroup host, so `native-agent-proxy` is not supported.
- A durable denial on an observed exit, and the watcher's remote transport. Both stay CCSD's.
- Recovery of a nonce. A restart kills every unactivated prepared process, so the prepared record is
  written and never read back. A job that was `Activating` at restart is `Uncertain` and pinned, which is
  the recorded default of "Owner decision state".
- Mounting a bound resource into the job. `bind_resource` records the attachment and freezes it. The
  launcher still takes only argv, a barrier and relay descriptors, so nothing is mounted or delivered.
- Grant-tier proof. The entry barrier through `fastenv-ns` is `grant_host_the_prepare_barrier_holds_in_a_job`,
  which has not run.

### attest and the receipt frame, as implemented

Feature `fastenv-serves-attest-and-receipt`. Decided from canon, 6 November 2026: chapter 7 says the receipt
"is a new typed credential-protocol message" and that a dedicated CCSD lifecycle watcher "may query fastenv's
scoped attestation/snapshot interface without acquiring launch or exec authority". Code:
`crates/fastenv/src/attest_wire.rs`, its dispatch in `wire_server.rs`, the op names in `socket_grant.rs`, and
the message in `ccsd/crates/protocol/src/lib.rs`. The client is CCSD's (`ccsd/crates/core/src/fastenv_source.rs`).

| Frame             | Request                                                                             | Reply                                                                                                                                                                                                             |
| ----------------- | ----------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `attest`          | `{"protocol":1,"query":"attest","incarnation":"<uuid>"}`                            | The prepared record (domain, deployment, `service_id`, generation, digest, nonce, policy epoch, all hex where bytes), the journalled boot id, PID, start time and cgroup, the lifecycle `state`, `observed_at_ms` |
| `attest_snapshot` | `{"protocol":1,"query":"attest_snapshot"}`                                          | `seq` (the journal revision, never decreasing), `observed_at_ms`, and the state of every incarnation that holds a prepared record                                                                                 |
| `present_receipt` | `{"protocol":1,"query":"present_receipt","incarnation":"<uuid>","receipt":"<hex>"}` | The hex is one `ccsd-protocol` frame payload whose message is type 66, `ActivationReceipt`. It is handed to the next `activate` exactly as `Server::present_receipt` does. Nothing is verified or consumed        |

- Only a daemon with an enrolled receipt issuer (`Config::activation`) serves and advertises the three
  frames. Without one each is refused by name on field `query`.
- Authority is the socket grant op of the same name. A token for CCSD's watcher holds those three and
  nothing else: no launch, exec, signal or secret.
- An incarnation with no prepared record is `not_found`: a credential-free job, or a workload this daemon
  never prepared, such as one on Melt's legacy launcher.
- A `receipt` that is not hex is `receipt-not-hex`, one that does not decode is `receipt-malformed`, and one
  carrying another message type is `receipt-wrong-message`. A receipt for an incarnation with no prepared
  record is `no-prepared-record`. A receipt that names another incarnation is taken and then refused at
  `activate` as `wrong-incarnation`, and the job stays held.
- fastenv links `ccsd-protocol` and no other ccsd crate (`scripts/product-deps.toml`).
- Since 7 November 2026 (feature `ccsd-env-release-wire-message`) the `receipt` hex may instead carry type 71,
  `ActivationReceiptEnv`: the receipt, the incarnation id and nonce the variables are for, and `[name, value]`
  pairs CCSD released under the lower-security environment opt-in (ccsd ADR 0012). It is handed over exactly as
  `Server::present_receipt_with_env` does, with its refusals (`release-env-wrong-incarnation`,
  `release-env-unsupported`, `release-env-empty`), and a name the loader owns is `release-env-bad-name`. The
  decoded payload is wiped once decoded. The reply adds `release_env_names`, the names only, never a value.
  `decode_receipt` refuses type 71 as `receipt-wrong-message`, so no path drops the variables silently. CCSD's
  daemon sends it for a `WatcherSessionBindEnv` (type 72). Evidence: `ccsd/crates/core/tests/env_release_wire.rs`
  and the `attest_wire.rs` unit tests.
- Since 7 November 2026 (feature `melt-deploy-accepts-env-opt-in`, decided from canon) `melt deploy` reads `attest`
  too, through `WireBackend::attest`. A CCSD session is prepared for one prepared incarnation and names its
  activation nonce (runtime chapter 7, steps 2 and 5), and the only reader of that nonce is `attest`. So the
  operator adds the op `attest` to the deploy token's grant when a spec opts into `ccsd-env-lower-security`. It is
  a read: it launches, execs and signals nothing and returns no secret. CCSD's watcher still reads the record
  from fastenv itself and checks the caller's intent against it, so the caller's copy is never evidence.

Evidence, advisory, development host: `ccsd/crates/core/src/fastenv_source_tests.rs` runs a real server in
process with the fixture cgroup host, a forked job behind the real barrier and CCSD's own `ReceiptSigner` key
enrolled. It prepares, attests, binds, presents the type 66 receipt over the socket, activates, renews past
60 s while running, and sees the session lapse after `stop`. Defeat runs: a receipt for another incarnation is
`wrong-incarnation` at `activate`, and a watcher pinned to another peer is `NotEnrolled`. Unit tests in
`attest_wire.rs` cover the frame decoding refusals. Not run: a grant-tier host, and the `ccsd` daemon, which
does not start the client yet.

### The watcher token, as implemented

Feature `fastenv-issues-token-to-ccsd`. Code: `crates/fastenv/src/watcher_token.rs`, `socket_grant::watcher_grant`, the
`ccsd` section of `wire_serve::OperatorConfig` and `fastenv issue-watcher-token` in `main.rs`. Tests:
`crates/fastenv/tests/watcher_token.rs` and the `wire_serve` unit tests.

The token key lives only in the running server, so a token for another process can only be issued inside it. `fastenv
serve --wire-config FILE` reads an optional `ccsd` section: `issuer_id` (32 hex), `key_epoch`, `audience`, `domain`,
`public_key` (130 hex, the uncompressed point `ccsd-ctl receipt-key create` prints), `policy_epoch`, `slots`,
`resources`, `prepare_ttl_ms` and `watchers`. It becomes `Config::activation`, so the shipped server serves the three
watcher frames. With the section present, `serve` also opens the operator socket `<state_dir>/operator/operator.sock`
(mode 0600 in a 0700 directory). It answers one request line and closes:
`{"principal":"...","pid":N,"ops":[...],"ttl_secs":N}`. `fastenv issue-watcher-token --wire-config FILE --principal P
--pid N --out FILE [--op OP]... [--ttl-secs N]` is its client. It writes the token to `--out` with mode 0600 in one
rename, and prints only `token_id` and `expires_ms`.

Decided from canon, 6 November 2026 (the owner delegates technical calls). Each is the most conservative option chapter 9
supports:

| Choice         | Decision                                                                                                                                                      |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Process or UID | One named process, never a UID. The gate binds a token to the sending process, so a UID-wide token would be wider than the gate can hold                      |
| Identity       | fastenv reads the pid's uid, start time and cgroup from `/proc` itself, and enrolls it as a host controller                                                   |
| Scope          | `attest`, `attest_snapshot` and `present_receipt` only, no other grant field, no delegation. Another op, an empty list or a repeat is `watcher-scope-refused` |
| Principal      | Only a principal in the operator-owned record `ccsd.watchers` (`watcher-not-recorded`)                                                                        |
| Receipt issuer | A daemon with no `ccsd` section issues nothing (`no-receipt-issuer`)                                                                                          |
| Host account   | The target runs as the daemon's uid (`host-account-unauthorized`). A gone pid, or one in the daemon's job cgroup root, is refused (`watcher-process-refused`) |
| Who may ask    | The daemon's uid, outside the job cgroup root, by `SO_PEERCRED` (`operator-peer-refused`)                                                                     |
| Lifetime       | The socket grant's: 15 minutes by default, 60 at most (`ttl-invalid` past it). No silent renewal: the operator issues again                                   |
| Reissue        | Issuing to another process replaces the principal's enrollment, so the earlier process's tokens are refused                                                   |

Evidence, advisory, development host, fixture cgroup host, server in the test process, the shipped `fastenv` binary as
its own process for the command: `an_operator_issues_a_watcher_token_that_reads_attest_and_nothing_else`,
`a_wider_scope_is_refused_and_no_token_is_issued`, `a_token_issued_to_another_process_is_refused`,
`an_unrecorded_principal_or_a_daemon_with_no_receipt_issuer_issues_nothing`,
`a_workload_of_the_job_cgroup_root_neither_asks_for_nor_receives_a_token` and
`the_fastenv_command_writes_the_token_private_and_refuses_a_wider_scope`. Defeat run:
`defeat_run_without_the_scope_check_a_wider_token_admits_a_request_beyond_attest` turns off `watcher_grant`
(`watcher_token::Defeat::SkipScopeCheck`, debug builds only). The wider token is issued and the gate admits an
`operation` read, which the undefeated issuer refuses.

The ccsd side (feature `ccsd-refreshes-fastenv-token-end-to-end`, `ccsd/docs/architecture.md` "The daemon's fastenv
watcher and renewal", item 9): the operator issues the token to ccsd's pid after ccsd starts, and again before it ends.
`ccsd` rereads its token file every second and adopts a new token only when its claims grant the three ops and nothing
else and this server admits it from ccsd's process. Evidence, advisory, development host: the shipped `ccsd` against
this server in its own process (fixture cgroup host, the test binary re-executed) renews a deployed service's session
across token refreshes, in `ccsd/crates/core/tests/fastenv_token_refresh.rs`. Not claimed: the shipped `fastenv serve`
on a grant host. No grant-host run.

### The controller enrollment, as implemented

Feature `fastenv-operator-enroll-controller-by-pid`. Code: `enroll_controller` and `observe_target` in `crates/fastenv/src/watcher_token.rs`, the `controllers` record of `wire_serve::OperatorConfig`, `fastenv enroll-controller` in `main.rs`, and `NativeJobs::connect` in `melt/crates/melt-runtime/src/native_job.rs`. Tests: `crates/fastenv/tests/enroll_controller.rs`, the `wire_serve` unit tests and `melt/crates/melt-runtime/tests/native_job.rs`.

The worker starts before anything can know its pid. The operator socket answers a second line, `{"verb":"enroll-controller","principal":"...","pid":N,"ttl_secs":N}` (and `"renew":true` for a renewal, "The native deploy token, as implemented"), beside the watcher request (a line with no `verb` is still the watcher request). `fastenv enroll-controller --wire-config FILE --principal P --pid N --out FILE [--ttl-secs N]` is its client and writes the token to `--out` with mode 0600, then prints only the token ID and expiry. The operator file's `controllers` record maps each enrollable principal to the one grant its token carries (`ops`, and optionally `deployments`, `services`, `replica_families` ("Replica families and the token cap, as implemented"), `images`, `endpoints`, `mounts`, `profiles`, `ceilings`, `mutation_budget`, and `tiers`, which admits only `grant`). The request chooses no grant. `serve` binds the operator socket when `ccsd` is present or `controllers` is not empty.

| Choice      | Decision                                                                                                                                                                                                                                                                                                |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Principal   | Only a key of `controllers` (`controller-not-recorded`). A watcher principal cannot also be a controller: the operator file is refused at load                                                                                                                                                          |
| Process     | One pid, never a uid. The daemon reads its uid, start time and cgroup from `/proc` and enrolls it through `Enrollment::controller`                                                                                                                                                                      |
| Pid checks  | The watcher token's, one function (`observe_target`): a gone pid or one inside the job cgroup root is `controller-process-refused`, another uid is `host-account-unauthorized`                                                                                                                          |
| Who may ask | The daemon's uid, outside the job cgroup root, as for the watcher (`operator-peer-refused`)                                                                                                                                                                                                             |
| Lifetime    | The socket grant's: 15 minutes by default, 60 at most. No silent renewal: the operator enrolls again before it ends                                                                                                                                                                                     |
| Client      | `NativeJobs::connect` succeeds when the token file does not exist yet. Every job call is then refused as not sent, naming the file, and starts nothing. The first call after the file exists dials. A token file that exists and cannot be read, or an unreachable socket, is still an error at connect |

Re-enrollment, measured (the open question of the feature, `re_enrolling_a_principal_replaces_only_its_own_enrollment`). An enrollment is keyed by principal, so enrolling or unenrolling one principal never touches another principal's enrollment, and no other principal's live token is refused. The same principal at the same pid again keeps every earlier token usable. The same principal at another pid refuses the earlier process from then on, and the earlier tokens of that principal are then admitted from the new pid, because a token names the principal and the gate matches the peer to the enrollment. Two live jobs must therefore have two principals, never one. `enroll-controller` does not unenroll first, so a refused re-enrollment leaves the principal's earlier enrollment as it was. The watcher path still unenrolls before it enrolls.

Evidence, advisory, development host, fixture cgroup host with the server in the test process: a stand-in worker (this test binary re-executed) started first and enrolled afterwards by pid is admitted with exactly the record's grant, and the same token from a second process is `token-audience-mismatch`. The refusals (unrecorded principal, gone pid, a pid of another uid where the host shows one, a pid inside the job cgroup root, an unknown verb) each name their reason and enroll nothing. The shipped `fastenv enroll-controller` binary and the shipped `fastenv serve --wire-config` binary (on a host that delegates a cgroup subtree to the uid, else the test prints a named "not run") enroll a worker that started first. Defeat runs: `defeat_run_without_the_cgroup_check_a_workload_is_enrolled` (`watcher_token::Defeat::SkipCgroupCheck`, debug builds only) and, for the client, `defeat_run_without_a_dial_on_first_use_a_call_after_the_file_exists_still_fails` (`JobDefeat::NoReconnect`).

What is not proven: the enroll-by-uid defeat (the enrollment cannot express a uid-wide pin, so there is nothing to defeat there), a second host uid (only where the host shows one), the real Platform worker enrolled this way (Platform's `from_env` needs no change: it passes a token file path that may not exist yet, but no Platform test ran), a grant-host job run under this enrollment, token renewal for a worker that outlives 60 minutes, and the accepted boundary of 15 November 2026: a same-uid host process can enter the enrolled worker and is not isolated from it beyond pid and start time.

### The native deploy token, as implemented

Feature `fastenv-operator-native-deploy-token`. Code: the `tiers` field of a `controllers` entry in `wire_serve.rs`, `unenroll_controller`, `run_enrolled` and `check_operator_peer` in `crates/fastenv/src/watcher_token.rs`, the `not-enrolled` check in `Authority::verify` (`socket_grant.rs`), and `fastenv run-enrolled` and `fastenv unenroll-controller` in `main.rs`. Tests: `crates/fastenv/tests/enroll_controller.rs` and the `wire_serve` unit tests.

A deploy with `provider: fastenv` needs a token that names its deployment, every service and job, every image digest, endpoint and mount, the profiles, the ceilings, the lifecycle operations, and the `grant` tier, because every create and replace names that tier and the gate refuses a tier the grant lacks (`not-granted`). The operator records the deploy principal in `controllers` with those items and `"tiers": ["grant"]`. Any other tier value refuses the operator file at load, naming `controllers.<principal>.tiers`. `trusted` is never granted.

The deploy command reads its token when it connects, so enrolling its pid after it starts would race. `fastenv run-enrolled --wire-config FILE --principal P --out TOKEN [--ttl-secs N] -- COMMAND...` forks COMMAND and holds it before its first instruction on a pipe only fastenv writes. It enrolls the held pid through `enroll-controller`, writes the token to TOKEN with mode 0600, prints only `token_id <id> expires_ms <ms>`, and only then releases COMMAND, which execs in the same pid. COMMAND's exit code is fastenv's. A refusal, or a token file that cannot be written, closes the pipe: COMMAND exits before it runs and fastenv exits 1 naming the reason. The token is never in COMMAND's arguments or environment. The lifetime is the socket grant's: 900 seconds by default, 3600 at most. Without `--renew` nothing renews it, and every call after the expiry is refused `grant-expired`.

Renewal, `fastenv run-enrolled --renew` (feature `fastenv-run-enrolled-renews-its-token`, code `run_enrolled_renewing` and `request_renew` in `watcher_token.rs`):

- When two thirds of the lifetime has passed, fastenv sends `enroll-controller` for the same principal and the held command's pid, with `"renew": true`. It writes the new token to TOKEN, mode 0600, in one rename, so a reader sees a whole token. It logs `fastenv: run-enrolled: renewed token_id <id> expires_ms <ms>` on its stderr and never the token.
- A renewal never extends a token. Each new one has the same lifetime and the same 3600 second cap. The old one stays valid until its own expiry, so a call in flight is not cut.
- A renewal enrolls nothing. The daemon issues only if that exact process is the principal's enrollment now, else it refuses `not-enrolled`. So `unenroll-controller` stays in force, a restarted `fastenv serve` renews nothing, and an old command never takes the principal back from a later enrollment. `controller-not-recorded` and `controller-process-refused` (the pid is gone) apply as at enrollment.
- A renewal that fails (a refusal, an unreachable socket, a token file that cannot be written) is logged by name and tried again one interval (two thirds of the lifetime) later. The command keeps running with what it holds. By then that token may have expired.
- Renewal ends when the command exits, and fastenv exits with the command's code.
- A principal has one enrolled process. Two long-running commands, such as `melt deploy scheduler` and `melt deploy backup-worker`, need a principal each.
- The token is bound to the pid of COMMAND, so COMMAND must be the process that calls, or `exec` it.

The operator socket answers `{"verb":"unenroll-controller","principal":"..."}` with `{"ok":true,"unenrolled":"...","was_enrolled":B}`. `fastenv unenroll-controller --wire-config FILE --principal P` is its client. Only a principal of `controllers` is accepted (`controller-not-recorded`). Unenrolling twice is no error. From then on every call with any token of that principal is refused `not-enrolled`, from any process, until the principal is enrolled again. Another principal's enrollment and tokens are untouched. The gate now names a token whose principal has no enrollment `not-enrolled`, as the refusal table above says, where it used to say `token-audience-mismatch`. A token presented by a process other than the enrolled one is still `token-audience-mismatch`. Only the daemon's uid outside the job cgroup root may ask, as for every operator verb (`operator-peer-refused`).

Evidence, advisory, development host, fixture cgroup host with the server in the test process: a principal recorded with `"tiers": ["grant"]` through the real operator file loader and enrolled through the real `enroll-controller` verb creates, prepares and activates a job whose spec names tier `grant` (fixture launcher, a real child process). The same record without tiers is refused `not-granted`, and the same create without a tier passes the gate. The shipped `fastenv run-enrolled` runs a shell whose first instruction finds the token file present and mode 0600, prints one line of token ID and expiry, and the token is absent from the command's `/proc` cmdline and environ and from both output streams. For an unrecorded principal it exits 1 naming `controller-not-recorded` and the command never runs. After the shipped `fastenv unenroll-controller`, the principal's token is `not-enrolled` from its own process and from another, and a second principal's token is still admitted. A peer inside the job cgroup root is `operator-peer-refused` on the socket and through the shipped command, where the test process is not at its cgroup namespace root (inside the CI image it is, and the test prints a named "not run" for that half). The rule itself is asserted everywhere through `check_operator_peer`. Defeat runs: `defeat_run_dropping_the_recorded_tier_the_grant_tier_job_is_not_granted` (`watcher_token::Defeat::DropRecordedTiers`, debug builds only) and `defeat_run_releasing_before_the_token_is_written_the_command_finds_no_token` (`watcher_token::Defeat::ReleaseBeforeWrite`: the command is released first and the token is written after it exits).

What is not proven: a peer of another uid on the socket (this host cannot connect as one, so the test asks `check_operator_peer` with another uid directly), a real `melt deploy` run under `run-enrolled` against the shipped `fastenv serve` (no melt change is part of this feature), and a grant-host job under this token.

Renewal evidence, advisory, development host, CI image, fixture cgroup host with the server in the test process: the shipped `fastenv run-enrolled --renew --ttl-secs 6` runs a command that reads the token file at 1 s and at 9 s, gets two tokens, and the server admits each when it is read. Stderr names two renewed token IDs and holds no token. Without `--renew` the call at 9 s is `grant-expired`. After `unenroll-controller` the next renewal is logged `not-enrolled`, nothing is enrolled, and the command exits with its own code. `a_renewal_issues_only_to_the_process_enrolled_now` covers the daemon's rule. Defeat run: `defeat_run_renewal_writing_in_place_exposes_a_torn_token` (`watcher_token::Defeat::WriteInPlace`). melt's side is in `melt/docs/design/deploy.md`, "Worker scaling". Not run: a renewal against the shipped `fastenv serve`, and a grant host.

The CCSD destination (feature `fastenv-deploy-token-from-ccsd`, code `watcher_token::TokenDestination` and `ccsd_store.rs`). It exists so that no deploy token file is written.

- `run-enrolled` takes exactly one destination: `--out FILE`, or `--out-ccsd PATH` with `--ccsd-socket SOCKET`. Both, neither, and one of `--out-ccsd` and `--ccsd-socket` without the other are refused before anything is enrolled, naming the flags.
- With `--out-ccsd`, fastenv stores the token as a CCSD static secret at PATH (`SecretStore`, wire type 58, ccsd ADR 0012) for the uid that runs the command, and writes no file. It speaks to CCSD through `ccsd-protocol` only. The command is released only after the store succeeds. A refused store, or a socket that does not answer, ends the command before it runs, and fastenv exits 1 naming CCSD's refusal. The connect, and each read and write, give up after 10 seconds. No test covers a daemon that does not answer.
- With `--renew`, each new token is a new version of the same path. A refused renewal store is logged by name and the command keeps running, as every failed renewal does. The next try is a full renewal interval later, which is after the current token lapses.
- A store replaces whatever static secret PATH held, so each process needs a path that holds nothing else. fastenv does not check which process listens on SOCKET, so the path to it must be one only CCSD can bind.
- The token is never in the command's arguments or environment, a log, an error or a file. It leaves fastenv only in the store request.
- CCSD stores a secret for a configured administrator only, so the account that runs `run-enrolled --out-ccsd` must be one. An account that is not uses `--out`. The policy needs an `Allow` rule for action `Release` on PATH and that uid that names `socket-release`.
- Any process of that uid that reaches the CCSD socket and passes policy can release the token. The token stays bound to the enrolled process, so fastenv refuses it from another (`token-audience-mismatch`).

Evidence, advisory, development host. fastenv side: the shipped `fastenv run-enrolled` against a CCSD socket double in the test process that speaks `ccsd-protocol`, keeps no store and applies no policy (`run_enrolled_stores_the_token_in_ccsd_before_the_command_runs`, `run_enrolled_refused_store_never_runs_the_command`, `run_enrolled_renew_stores_each_new_token_in_ccsd`, `a_refused_renewal_store_is_logged_and_the_command_runs_on`, `run_enrolled_takes_exactly_one_token_destination`). melt's side, with the real `ccsd`, is in `melt/docs/design/deploy.md`, "The fastenv token source". Not run: the shipped `fastenv serve` with a real `ccsd`, and a grant host.

### The job grant, as implemented

Feature `fastenv-operator-grant-job-verb`. Code: `grant_job` in `crates/fastenv/src/watcher_token.rs`, `Authority::is_enrolled` and `Authority::job_has_tokens` in `socket_grant.rs`, the `job_prefix` and `job_max_ttl_secs` fields of a `controllers` entry in `wire_serve.rs`, and `fastenv grant-job` in `main.rs`. Tests: `crates/fastenv/tests/grant_job.rs`.

Platform names a job `op-<uuid>` at dispatch, so no operator can grant a name ahead of time. The operator socket answers a third line, `{"verb":"grant-job","principal":"...","job":"...","ttl_secs":N}`. `fastenv grant-job --wire-config FILE --principal P --job J --ttl-secs N --out FILE` is its client. It writes the token to `--out` with mode 0600 and prints only the token ID and expiry. The grant is the principal's `controllers` grant with `services` replaced by exactly `[job]`, no `replica_families`, and `tiers` set to `["grant"]`, the one native tier. A job spec names its tier and the gate refuses a tier the grant lacks, so a controller token without it could not start a job. `trusted` is never granted. A token for one job never names another. The request may also carry `volumes`, the registered volumes the token may mount ("The volume registration, as implemented").

| Choice      | Decision                                                                                                                                                                                                           |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Policy      | Per principal, in the operator file: `job_prefix` (such as `op-`) and `job_max_ttl_secs` (1 to 3600), both or neither. A principal with neither is refused `job-policy-not-recorded`                               |
| Name        | Exactly the prefix and then 36 characters of `[0-9a-f-]`, the shape Platform's `dispatch.rs` checks. A wrong prefix is `job-prefix-mismatch`. A pattern, a list, a path or any other shape is `job-name-malformed` |
| Principal   | Recorded in `controllers` (`controller-not-recorded`) and enrolled now (`not-enrolled`). The verb enrolls nothing and unenrolls nothing                                                                            |
| Duplicate   | A name that any token of this service generation was issued for is `job-already-granted`, even after revocation. The check and the issue share one lock                                                            |
| Lifetime    | `ttl_secs` is required and is the job deadline: zero is `ttl-invalid`, above the cap is `ttl-above-cap`. The token expires then (`grant-expired`). Nothing renews it                                               |
| Second job  | Another token for the same principal leaves every earlier token valid, because the verb never touches the enrollment. Revoking one token (`Authority::revoke`, or `end_job` at job end) leaves the others          |
| Who may ask | The daemon's uid, outside the job cgroup root, as for the other operator verbs                                                                                                                                     |

Two live jobs under one principal are two tokens of one principal, as decided on 15 November 2026. The token names the principal, never the pid. Revocation at job end is the wire verb `revoke-job` (feature `platform-task-grant-then-run`, `watcher_token::revoke_job`, `Authority::end_job_of`): `{"verb":"revoke-job","principal":"...","job":"..."}` revokes every token of that job issued to that principal and answers `{"ok":true,"revoked":N}`. The name is held to the shape `grant-job` accepts (`job-prefix-mismatch`, `job-name-malformed`, `controller-not-recorded`, `job-policy-not-recorded`), so a pattern reaches no other job. The principal need not be enrolled now. Revoking twice is no error, and the name stays spent (`job-already-granted`). Evidence: `revoke_job_ends_one_jobs_token_by_name_and_leaves_every_other` in `crates/fastenv/tests/grant_job.rs`. The Platform caller is `OperatorGrants` in `platform/src/task_executor.rs`, through `melt_runtime::native_job::JobGrantClient`.

Evidence, advisory, development host, fixture cgroup host and a fixture launcher with the server in the test process, this test process enrolled as the controller through the real `enroll-controller` verb: a token for job A creates, prepares and activates job A (a real child process) and the same token is `scope-denied` for job B. Each refusal (prefix, shape including `op-*` and a comma list, unrecorded principal, not enrolled, no policy, ttl above the cap, ttl zero, a missing ttl, an extra field, a duplicate) names its reason and issues nothing. A token for B beside A's leaves A's valid, and revoking A leaves B's valid. A one-second token is `grant-expired` after its deadline. The shipped `fastenv grant-job` and the shipped `fastenv serve --wire-config` (on a host that delegates a cgroup subtree, else a named "not run") grant two jobs and deny the other's scope. Defeat run: `defeat_run_granting_the_recorded_name_list_lets_a_token_start_another_job` (`watcher_token::Defeat::GrantRecordedServices`, debug builds only) shows the token for A admitted for B.

What is not proven: a job run under this token on the installed grant-tier launcher (`FASTENV_HOST_GRANT=1`), a completed Platform task under the verb (Platform's real-server tests stop at admission, see `platform/docs/architecture.md`), a restart of the server (the duplicate check reads the live token table, so what a restart does to it was not tested), and the accepted boundary of 15 November 2026: a same-uid host process can enter the enrolled worker and use its tokens.

### Replica families and the token cap, as implemented

Feature `fastenv-grant-token-fits-long-holds`. Code: `Grant::admits_service`, `Grant::within` and `body_that_fits` in `crates/fastenv/src/socket_grant.rs`, the `replica_families` field of a `controllers` entry in `wire_serve.rs`, and `enroll_controller` and `grant_job` in `watcher_token.rs`. Tests: the `socket_grant::tests` unit tests, `crates/fastenv/tests/enroll_controller.rs` and `crates/fastenv/tests/grant_job.rs`.

A scaled service's replicas are named `<service>-r<seq>`, and a long run reaches ever higher sequences (`melt/docs/design/scheduler.md`). The token carries the whole grant, two token bytes for each grant byte, so a list of those names outgrows the 16 KiB cap. A grant names them as one family instead, in the optional field `replica_families`:

- A family `F` admits exactly the service names `F-r<seq>`, where `<seq>` is 1 to 10 ASCII digits with no leading zero. It does not admit `F`, `F-r0`, `F-r01`, `F-rx` or `F-r12345678901`.
- A name is in scope when `services` lists it or a family admits it. The scope check, the hand-over check and the check of an incarnation-scoped request all apply that one rule.
- A child grant is within its parent when the parent holds each of the child's names by that rule, and lists each of the child's families. A list of names never covers a family.
- A `grant-job` token holds no family: its only service is the job.
- A grant without families signs to the same claims bytes as before the field existed.
- **Rollback.** The grant and a `controllers` entry refuse unknown fields, so a `fastenv serve` older than this field refuses an operator file whose entry holds `replica_families`. Remove the field before running an older binary.

A grant whose token cannot fit is refused when it is issued, as `token-too-large` on field `grant`: `token would be <n> bytes, over the 16384 byte cap; name scaled services' replicas with replica_families`. Nothing is written to the journal. `fastenv enroll-controller`, `fastenv run-enrolled` and `fastenv grant-job` print that line and exit 1, and the held command of `run-enrolled` never runs. `enroll-controller` checks the size before it changes the enrollment, so a refused one enrolls nothing and leaves an earlier enrollment as it was. The cap is unchanged. Before this check, enrollment succeeded and every later request was refused `token-invalid`.

### The volume registration, as implemented

Feature `fastenv-operator-volume-register-verbs`. Code: `register_volume` and `unregister_volume` in `crates/fastenv/src/watcher_token.rs`, the `volume_prefixes`, `volume_max_bytes` and `volume_max_inodes` fields of a `controllers` entry in `wire_serve.rs`, and `fastenv register-volume` and `fastenv unregister-volume` in `main.rs`. Tests: `crates/fastenv/tests/register_volume.rs`.

The server mounts only volumes in its operator registry (`Config::volumes`, `quota/volume.rs`), and a name outside it is `unknown-volume`. Platform stages `src-<hash>` and `out-<operation id>` per task, so the operator socket answers two more lines: `{"verb":"register-volume","principal":"...","id":"...","scope":"...","shared_readonly":false,"byte_budget":N,"inode_budget":N}` and `{"verb":"unregister-volume","principal":"...","id":"..."}`. `fastenv register-volume` and `fastenv unregister-volume` are the clients. Both act on the server's one live `Arc<Volumes>` (`server.config().volumes`), never on a reopened `volumes.json`. Register calls `Volumes::create`, which stores the owner and budgets, reserves the bytes in the admission ledger (`Volumes::holder`) and makes `<volumes.dir>/data/<id>`. Unregister calls `Volumes::delete`, which removes the record, the data and the reservation.

| Choice           | Decision                                                                                                                                                                                                                                                                                                                                                 |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Policy           | Per principal, in the operator file: `volume_prefixes` (such as `src-` and `out-`), `volume_max_bytes` and `volume_max_inodes`, all three or none, and a `volumes` section. A principal with none is refused `volume-policy-not-recorded`                                                                                                                |
| Id               | A recorded prefix and then letters, digits and `. _ - :`. Another prefix is `volume-prefix-mismatch`. Any other shape (a path, a space, a wildcard, over 128 characters) is `volume-id-malformed`                                                                                                                                                        |
| Budget           | Above the principal's ceiling is `volume-bytes-above-ceiling` or `volume-inodes-above-ceiling`. Zero is `unbounded-budget`. A budget the ledger cannot hold is the ledger's refusal, and nothing is made                                                                                                                                                 |
| Principal        | Recorded in `controllers` (`controller-not-recorded`) and enrolled now (`not-enrolled`). It owns the volume. The verb enrolls nothing                                                                                                                                                                                                                    |
| Retention        | Every registered volume is `delete-on-request`, and the disk guarantee is `observed`, because this host proves no hard bound                                                                                                                                                                                                                             |
| Order            | Register first, then populate: `Volumes::create` fails when `data/<id>` exists. Unregister only after output is collected: it removes the data. A volume still attached is `attached`, another principal's is `foreign`, one the operator made with `retain` is `retained-by-policy`, an unknown id is `unknown-volume`. Nothing is removed on a refusal |
| Shared read-only | An identical second register (same owner, scope, budgets, `shared_readonly` true) is accepted and reports `created false`. It reserves nothing and leaves the data alone. A different record under the id, or a non-shared repeat, is `already-exists`                                                                                                   |
| Mounting         | The token's grant must name the volume in `mounts` (`not-granted` otherwise). `grant-job` takes `volumes` (`--volume`, repeatable): each must be registered and owned by the principal (`volume-not-grantable`) and is added to the token's `mounts` by exact name, with the recorded `mounts`                                                           |
| Who may ask      | The daemon's uid, outside the job cgroup root, as for the other operator verbs                                                                                                                                                                                                                                                                           |

Evidence, advisory, development host, fixture cgroup host and a fixture launcher with the server in the test process, this test process enrolled as the controller through the real `enroll-controller` verb: register `out-<id>`, see the record, the reservation and the data directory, populate it, start a real child process through the server that names the volume and writes a file there, read the file, see unregister refused `attached` with nothing removed, stop the job, unregister, and see the data, the reservation and the `volumes.json` entry gone. A job whose token named the volume and was dispatched after the unregister is `unknown-volume`. Every refusal named above (prefix, shape, both ceilings, zero, over the ledger, unrecorded, not enrolled, no policy, malformed request, unknown id, `foreign`, `retained-by-policy`, duplicates) leaves the registry, the ledger and the data as they were. The shipped `fastenv register-volume` and `unregister-volume` commands work against the operator socket, and the shipped `fastenv serve --wire-config` (on a host that delegates a cgroup subtree, else a named "not run") registers and unregisters on its live registry and agrees with `volumes.json`. Defeat run: `defeat_run_registering_through_the_file_leaves_the_server_refusing_unknown_volume` (`watcher_token::Defeat::RegisterThroughTheFile`, debug builds only) writes the record into `volumes.json` as a verb that reopened the file would, and the server still refuses the volume `unknown-volume` and reserves nothing.

What is not proven: a job under the installed grant-tier launcher that mounts a registered volume (a real job needs an admitted image root, and the one tried exited 127 for want of `/bin/sh`), the real Platform worker using the verbs for a completed task (`platform-task-register-staged-volumes` ran its registration, populate, dispatch, collection and unregister against the real server, with the rename of a staged tree onto the empty registered directory, in `platform/src/task_executor/tests.rs`, but the job exited 127 for want of a task image: see `platform/docs/architecture.md`), a restart of the server with registered volumes, a `volumes.json` write failing after the data directory is made, and the accepted boundary of 15 November 2026: a same-uid host process can enter the enrolled worker and use its tokens. Platform must register `PLATFORM_TASK_VOLUME_ROOT` as the registry directory plus `/data`, and the rename of a staged tree onto the empty registered directory was not run here (Platform's tests ran it).

### The operator list and stop, as implemented

Feature `fastenv-operator-lists-and-stops-any-incarnation`. Code: `list_incarnations` and `stop_incarnation` in `crates/fastenv/src/watcher_token.rs`, `Server::operator_incarnations` and `Server::operator_stop` in `wire_server.rs`, and `fastenv list-incarnations` and `fastenv stop-incarnation` in `main.rs`. Tests: `crates/fastenv/tests/operator_incarnations.rs`.

The v1 wire `stop` and `status` are scoped to the principal of the presenting job token, so no one could see or end a job that another principal started. After a CCSD journal fault the replica `worker-workflow-r104` ran for 13 hours as a child of `fastenv serve`, `melt deploy stop` could not see it, and the operator ended it with `kill` outside the journal, the pidfd identity check and the cgroup cleanup. The operator socket now answers two more lines: `{"verb":"list-incarnations"}` and `{"verb":"stop-incarnation","id":"<incarnation id>","grace_secs":N}`.

| Choice      | Decision                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ----------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Who may ask | The daemon's uid, outside the job cgroup root, on the operator socket, as for every operator verb. The socket exists only when the operator file has a `ccsd` section or a `controllers` record, and the command reads that file (`--wire-config`). A job token has no path to either verb: the wire socket reads neither as an operation or a query, and a token's own `stop` still resolves only its principal's scope                                                                                             |
| List        | `{"ok":true,"incarnations":[{id, principal, deployment, service, generation, image, state, pid}]}` from the journal, every incarnation of every principal, ordered by id. `image` is `repository@digest` read from the generation's stored spec, `null` when it cannot be read. `pid` is shown only while the incarnation may still own a process                                                                                                                                                                    |
| Stop        | `Server::operator_stop` builds the wire `stop` for the owning principal and scope, under a session made for that one request, and runs it through the same `mutate` path: durable intent, the incarnation's recorded state, `Stopping`, the pidfd identity check (`identity-mismatch` signals nothing), SIGTERM, then SIGKILL after the grace (default 10 s, at most 600 s), the cgroup kill and its empty-read, and the release of the reservation, volumes, relay and deadline. Nothing is a second implementation |
| Audit       | The incarnation's recorded end (its `lifecycle` event note) reads `stopped by the operator (uid U pid P) through the operator socket`, with the peer the kernel reported for the socket connection, and `tracing` logs the same. The intent record names the session and request made for it. The note is written when the stop ends the incarnation. A stop that fails or leaves it `uncertain` is named only in the `tracing` log. A job a principal stops itself has no such note                                 |
| Refusals    | A malformed id is `incarnation-id-malformed`. An unknown id is `unknown-incarnation`. An incarnation already ended is the wire stop's `incarnation-state`. A request with an extra field is `request-malformed`. Each leaves every other incarnation running                                                                                                                                                                                                                                                         |

Evidence, advisory, development host, fixture cgroup host and a fixture launcher with the server in the test process: two principals each run a real child process and the list shows both with principal, scope, image, state and pid. A stop by id ends the first (its process gone, its state exited, its reservation released, the journal note naming the operator) and the second keeps running and is then stopped the same way. The shipped `fastenv list-incarnations` and `stop-incarnation` print and act the same, and are refused (exit 1) when no operator socket answers and do not parse (exit 2) without `--wire-config`. Defeat run: `a_job_token_cannot_list_or_stop_and_the_operator_socket_refuses_a_workload_peer` presents a principal's job token for both verbs in every shape the wire reads and for a stop of another principal's job, all refused with the target still running, and shows the operator socket refuses a peer inside the job cgroup root or of another uid. Changing the stop so it records no actor makes `the_operator_lists_both_principals_and_stops_one_by_id` fail.

What is not proven: a stop under the installed grant-tier launcher with a real cgroup through this verb (the stop code is the wire stop's, which `tests/grant_host.rs` runs there), a stop or list of an incarnation adopted after a restart (both settle recovered jobs as a wire read does, with no test), and the listing of an incarnation whose stored spec was lost (the image reads `null`; no test builds that case). The second principal in the test is answered by `Server::answer` as that principal, because one peer process is one principal and the test process is the first.

### Policy tightening, as implemented

Feature `fastenv-policy-tightening-transaction` implements the versioned transaction of prd.md section 4.6 ("Policy tightening is a versioned transaction") over the native nested scopes. The code is `crates/fastenv/src/ns/nest/tighten.rs` with the mediated adapters in `crates/fastenv/src/tighten_planes.rs`. Its evidence is `crates/fastenv/tests/policy_tightening.rs`, `crates/fastenv/tests/policy_tightening_planes.rs` and one test in `crates/fastenv/src/reservations.rs`.

What it does:

- **Requested, effective and pending are three states.** A request names the scope's whole narrower policy. A request that widens anything is refused (`Widens`) and journals nothing. Its version is the committed one plus one. `Tightener::view` returns the committed `effective` policy (still the previous one until the commit is durable), the `requested` policy, the pending transaction and phase, the residual authority, and whether the scope tree holds a fence.
- **The fence is durable and in the scope tree.** `ScopeTree::fence_policy` writes the fence to the tree's journal before it returns. A fenced scope admits no `reserve`, and a prepared child under it is refused at `activate` and cancelled, so a held child is never released while a transaction is open. `NestRuntime::launch_child` refuses with `policy-fenced`. Each plane fences its own mediated operations: the socket-grant authority refuses any issue, delegation or request for a fenced job (`policy-fenced`), a relay refuses opens (`relay-policy-fenced`), the activation authority refuses to verify or consume a receipt (`PolicyFenced`), and the reservation store refuses acquire, renew and every reservation mutation for a fenced deployment.
- **Descendants are narrowed in place where that is possible, deepest first.** Cgroup ceilings are lowered and the scope's spawner replaces its pinned policy with `Order::Narrow` (launcher feature `nest-narrow`; `ParentAuthority::narrow`). Approvals made against the old version are then stale at the spawner (`stale-policy`), and a wider request is refused at the spawner on the narrower pinned ceilings, so layer 2 is narrowed too, not only the host's layer 1.
- **What cannot be narrowed in place is ended.** A scope that holds a grant whose access the new boundary removes or lowers, a delegable bind its parent grant no longer allows, or a depth past the new maximum, is ended with its subtree and observed empty by the kernel's recursive view. A narrowing the runtime cannot do is escalated to the same ending and never skipped: a cgroup driver that cannot lower a ceiling, or a spawner whose launcher does not list `nest-narrow`. Usage already above a new ceiling is not a narrowing: that scope is ended and observed.
- **Mediated authority that cannot be narrowed in place is revoked for the scopes whose policy changed.** A signed token, a relay grant, a prepared credential record and a controller lease are withdrawn for the narrowed, the ended and the tightened scope, and the owner issues new ones under the new version. The `child-tokens` plane attempts every selected job before it reports the ones whose revocation records were not written. Each plane then reads the authority back. The four planes are named `child-tokens`, `relays`, `credentials` and `controller-expiry`. The `relays` plane reports a relay clean only when it is revoked and no pair is live (`Relay::live_pairs` is zero), never on the revoked flag alone. A request that requires a plane which is not wired is refused as unsupported (`PlaneUnsupported`), and a transaction that recorded a plane stays pending if a restart no longer wires it.

- **Verification reads the enforcing parts, not the enforcing call.** The spawner's pinned version comes from a ping, the ceilings and usage come from the cgroup files, a scope that was ended must be `Closed` in the tree and recursively empty in the kernel's view, and each plane reports the authority it still sees. Anything not observed is pending with the residual named, the fence up and the previous policy in force. A retry (`Tightener::retry`) runs the same transaction again.
- **A restart keeps the fence and says what is left.** `Tightener::recover` re-fences every unresolved transaction first, then ends every open scope (the runtime adopts nothing), then commits only what it observes. A scope that cannot be observed ended leaves the transaction pending with that scope in the residual list. The commit and the release of the fence are separate durable records, so a crash between them leaves a committed policy with the fence still up until recovery releases it.

What is not claimed:

- Data a descendant already copied out and effects it already completed are not revoked. Each plane reports what it does not withdraw (`TightenReport::not_claimed`).
- A credential receipt already consumed released a credential to the workload. Revoking it at the destination needs destination-side evidence this transaction does not have, so it is listed, not claimed.
- Replica reservations the ended controller epoch made stay until the next controller reconciles them.
- The mount narrowing is not kernel evidence at fixture tier. The fixture scopes are not in mount or PID namespaces. The grant-tier test `grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty` ran against the installed launcher on 30 October 2026. That launcher lists `barrier map-user nest-scope` and not `nest-narrow` or `relay`, so only the ending path ran there for real. In-place narrowing of a real spawner has not executed anywhere: it needs a root reinstall of the launcher built from this branch.
- Mediated operations are fenced per job, not per operation: every mediated request of a fenced job is refused for the length of the transaction, which is stricter than the retiring policy version strictly needs.

Tests (all fixture tier and advisory except the last):

| Test                                                                                                               | What it shows                                                                                                                                                                                                                                                   |
| ------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tightening_resource_ceilings_narrows_every_descendant_in_place_and_commits_after_observation`                     | Ceilings on disk and each spawner's reported version are the new ones, no scope is ended, the effective policy is version 2                                                                                                                                     |
| `a_tightened_parent_refuses_what_its_old_policy_allowed_at_both_layers`                                            | Admission refuses a wider child, a stale approval is refused by the spawner (`stale-policy`), and a right-version wider approval is refused on the spawner's narrowed ceilings                                                                                  |
| `tightening_a_delegation_ends_the_descendants_that_hold_it_and_nothing_else`                                       | The holder is ended and observed empty, a sibling is untouched                                                                                                                                                                                                  |
| `tightening_a_mount_ends_the_scope_that_holds_it_with_its_subtree_and_commits`                                     | A lowered grant ends the scope and its subtree                                                                                                                                                                                                                  |
| `usage_above_the_new_ceiling_is_not_enforcement_the_scope_is_ended_and_observed`                                   | A ceiling write over live usage is not a success                                                                                                                                                                                                                |
| `a_driver_that_cannot_lower_ceilings_ends_the_workload_instead_of_skipping_it`                                     | An unsupported narrowing escalates to ending the workload                                                                                                                                                                                                       |
| `unobserved_enforcement_stays_pending_with_the_fence_up_and_the_old_policy_in_force`                               | Requested, effective and pending are separate, the fence refuses a launch and a reservation, a retry commits once the plane clears                                                                                                                              |
| `a_termination_that_is_not_observed_is_pending_with_the_scope_named_and_commits_once_observed`                     | An ending the observer cannot confirm is pending with that scope named                                                                                                                                                                                          |
| `killing_the_controller_at_every_durable_boundary_of_a_resource_tightening_keeps_the_fence_and_never_overstates`   | A real SIGKILL at every boundary the run names. After each, the journals show the fence and the previous policy until the commit, no narrower policy is advertised while a live scope exceeds it, and recovery commits only after every scope is observed ended |
| `killing_the_controller_at_every_durable_boundary_of_a_delegation_tightening_keeps_the_fence_and_never_overstates` | The same for a tightening that must end descendants                                                                                                                                                                                                             |
| `a_restart_with_a_scope_that_cannot_be_observed_ended_keeps_the_fence_and_names_the_residual`                      | A restart with a blind observer keeps the fence and the old policy and exposes the residual                                                                                                                                                                     |
| `defeat_acknowledging_the_new_policy_before_enforcement_leaves_a_descendant_with_forbidden_authority`              | Defeat run: with `Defeat::AckBeforeEnforcement` the transaction commits and a descendant still runs holding the delegation, and with it off the holder is gone                                                                                                  |
| `defeat_acknowledging_before_enforcement_leaves_ceilings_wider_than_the_committed_parent`                          | Defeat run: the ceilings stay at the old value                                                                                                                                                                                                                  |
| `defeat_dropping_the_fence_lets_a_scope_be_admitted_mid_transaction_that_the_transaction_never_sees`               | Defeat run: with `Defeat::DropFence` a scope is admitted under the scope being tightened and sits Active after the commit                                                                                                                                       |
| `defeat_a_dropped_fence_leaves_admission_open_after_a_crash`                                                       | Defeat run across a real crash: without the persisted fence a reservation under the pending scope is admitted                                                                                                                                                   |
| `the_token_plane_fences_revokes_and_reads_back_the_authority_left` and the credential, relay and controller tests  | Each plane over its real authority: fence, revoke, read back, release, and the not-claimed list                                                                                                                                                                 |
| `grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty`                                            | Grant tier. Needs `FASTENV_HOST_GRANT=1` and an installed launcher that lists `nest-scope`. Listed in `ci/not-run-in-ci.tsv`                                                                                                                                    |

### Capability and refusal matrix

`Capabilities::admit` runs first in every adapter, before any side effect.

| Request field                           | Refused when                                                                                                                                                                                                                                 | Field named              | Missing capability named             |
| --------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------ | ------------------------------------ |
| `protocol`                              | The version is not in `protocol_versions`                                                                                                                                                                                                    | `protocol`               | `protocol-version`                   |
| `op`                                    | The provider does not list the mutation                                                                                                                                                                                                      | `op`                     | `op:<name>`                          |
| `incarnation`                           | `activate`, `stop`, `signal`, `exec` or `remove` names none                                                                                                                                                                                  | `incarnation`            | none                                 |
| `expected_generation`                   | The provider keeps no generations                                                                                                                                                                                                            | `expected_generation`    | `generations`                        |
| `tier`                                  | `trusted` (always), or any tier the provider does not list                                                                                                                                                                                   | `tier`                   | `tier:<name>`                        |
| `profile`                               | The provider does not list it                                                                                                                                                                                                                | `profile`                | `profile:<name>`                     |
| `credentials.mode`                      | The provider does not list it, including `ccsd-proxy` on a daemon with no enrolled issuer and `file` on the native server                                                                                                                    | `credentials.mode`       | `credentials:<mode>`                 |
| `bind_resource`                         | Unknown slot, unregistered resource, slot already bound, generation frozen or not created                                                                                                                                                    | `bind_resource`          | `bind_resource`                      |
| `prepare`, `ccsd-proxy`                 | A declared slot is unbound                                                                                                                                                                                                                   | `credentials.slots`      | `bind_resource`                      |
| `activate`, `ccsd-proxy`                | No receipt presented, or the receipt fails any check (see "Credential activation")                                                                                                                                                           | `activation.receipt`     | `activation-receipt`                 |
| `network.egress`                        | A name the provider has not declared. The collector is never added                                                                                                                                                                           | `network.egress`         | `egress:<name>`                      |
| `network.ingress`                       | `network_admission: none`: the provider exposes nothing at all                                                                                                                                                                               | `network.ingress`        | `ingress`                            |
| `readiness`                             | `network_admission: none`: the provider probes nothing at all                                                                                                                                                                                | `readiness`              | `readiness`                          |
| `network.ingress`                       | `relay`: a name the provider has not declared. Exposing a job is never automatic                                                                                                                                                             | `network.ingress`        | `ingress:<name>`                     |
| `readiness`                             | `relay`: `kind: exec` always: running a command inside the job has no server                                                                                                                                                                 | `readiness`              | `readiness:exec`                     |
| `readiness`                             | `relay`: no readiness endpoint is declared for the port                                                                                                                                                                                      | `readiness`              | `health:<port>`                      |
| `readiness`                             | `relay`: an `http` probe path the endpoint does not scope                                                                                                                                                                                    | `readiness`              | `health:health-path-not-scoped`      |
| `limits.disk_bytes`                     | The provider declares neither `hard` nor `observed`                                                                                                                                                                                          | `limits.disk_bytes`      | `disk`                               |
| `image.digest`                          | Not `sha256:` and 64 hex characters                                                                                                                                                                                                          | `image.digest`           | none                                 |
| `image` (native server)                 | The pinned tree no longer matches its manifest when the root is chosen, or the pin is lost                                                                                                                                                   | `image`                  | `image-admission`                    |
| `volumes` (native server)               | A mount point is not a plain directory of the image, the data directory is missing, or a path is not clean                                                                                                                                   | `volumes`                | `volumes`                            |
| `launcher` (native server)              | The launcher mounts no job root or volume (an installed fastenv-ns without `pinned-root` included) and the job has an admitted image or a volume                                                                                             | `launcher`               | `job-root-and-volume-mounts`         |
| release record (`conformance::release`) | Wrong head, stale base, skipped prerequisite, failed or relabeled case, tier label above the evidence, an unbacked protected label, self-granted gate, or a complete-support claim. Advisory-or-better evidence is accepted at its true tier | `ReleaseRefusal` variant | none (a record check, not a request) |
| `activate` (native server)              | A volume grant was superseded or revoked since `prepare` (`grant-revoked`)                                                                                                                                                                   | `volumes`                | `volumes`                            |

`network.ingress` and `readiness` are the only two fields whose rule depends on
`Capabilities::network_admission`. Under `provider` the shared `admit` reads
neither and the provider's own matrix is the whole rule, so neither field
appears here for it
(`ingress_and_readiness_are_admitted_only_in_the_model_the_provider_declares`).

The optional org VM profile (`profile: org-vm`) is refused by the first rule for every provider
today. Its own refusals are in [ext-vm-design.md](ext-vm-design.md), section 4. The host-side ones are
enforced by `fastenv::org_vm` and `fastenv::org_vm_guest` against a stand-in VMM only (advisory). The
`HostGuestTransport`, `Kvm` and `OperatorConfiguration` refusals stay in force on every host,
because no guest has booted and both owner decisions are open ([ext-vm-design.md](ext-vm-design.md),
section 7). None is wired into `Capabilities::admit`.

An adapter reports the tiers, profiles and modes it has passed. An empty list is
a valid report. `LocalProvider` reports empty lists because the launcher has a
root tier and the contract has none.

The journal adds these refusals. Each is a `Refusal` with a field and a reason,
and each writes a `denial` record except `persistence-failed`.

| Field                 | Reason                            | Refused when                                                                   |
| --------------------- | --------------------------------- | ------------------------------------------------------------------------------ |
| `session`             | `session-unknown`                 | The session was never opened                                                   |
| `session`             | `session-expired`                 | The session is closed or older than the retry window                           |
| `session`             | `session-foreign`                 | Another principal owns the session                                             |
| `request`             | `request-owned-by-other-session`  | The request ID was first used under another session                            |
| `request`             | `changed-body`                    | The request ID is known with another body digest                               |
| `expected_generation` | `stale-generation`                | It is not the current generation, or not the named incarnation's generation    |
| `scope`               | `already-exists`, `unknown-scope` | `create` over a service, or any other operation on a service that is absent    |
| `incarnation`         | `unknown-incarnation`             | No such incarnation in this principal and scope, or none named                 |
| `incarnation`         | `incarnation-state`               | The lifecycle state does not take the operation (exited, uncertain, and so on) |
| `incarnation`         | `incarnation-live`                | `prepare` while a live incarnation of the generation exists                    |
| `incarnation`         | `identity-not-durable`            | `activate` before a process identity is durable                                |
| `journal`             | `persistence-failed`              | A record cannot be written. New work is refused                                |

The independent domain watchdog adds the `limits.wall_clock_secs` refusals of
"The independent domain watchdog, as implemented". Each names the `deadline`
capability, and none of them is a static `Capabilities` field: a wall-clock
deadline holds only while a live domain watchdog has acknowledged it.

The log pipeline adds these refusals (`log_pipeline::PipelineError::refusal`).
Each is a `Refusal` with a field, a reason and, where one applies, the missing
capability. The ones a public read can reach — the unknown segment of either
space, the offset out of range, `public-pruned`, `redaction-version-mismatch`
and the incarnation states — are served by the `logs` stream
(`fastenv-wire-event-log-streams`); the monitor's own refusals are reachable
only in process, because no wire operation subscribes to the raw stream.

| Field                      | Reason                                                                           | Refused when                                                                                                                             | Missing capability  |
| -------------------------- | -------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- | ------------------- |
| `monitor`                  | `monitor-not-authorized`                                                         | The presented enrollment value is not the configured one                                                                                 | `monitored-capture` |
| `policy_epoch`             | `policy-epoch-stale`                                                             | An enrollment, a subscription or an acknowledgment presents an epoch the source is not at                                                | none                |
| `position.segment`         | `unknown-raw-segment`                                                            | A cursor names a segment this incarnation's raw index does not hold. A public cursor presented to the monitor lands here                 | none                |
| `position.segment`         | `unknown-public-segment`                                                         | A cursor names a segment the public index does not hold. A raw cursor presented to the public reader lands here                          | none                |
| `position.segment`         | `segment-generation-mismatch`                                                    | The segment was written by another capture generation, so a rotated or reused file is not read as old content                            | none                |
| `position.offset`          | `raw-offset-out-of-range`, `public-offset-out-of-range`                          | The offset is past that segment's durable length                                                                                         | none                |
| `position`                 | `raw-pruned`, `public-pruned`                                                    | The position is behind the start of the retained stream                                                                                  | none                |
| `redaction_version`        | `redaction-version-mismatch`                                                     | A public cursor's offsets belong to another redaction version                                                                            | none                |
| `through`                  | `ack-backwards`                                                                  | The acknowledgment is behind the durable cursor                                                                                          | none                |
| `through`                  | `ack-past-frontier`                                                              | The acknowledgment is past what capture has reached                                                                                      | none                |
| `stored`                   | `incidents-not-durable`                                                          | The receipt does not say the incidents reached durable storage first                                                                     | none                |
| `stored.scan_digest`       | `scan-not-of-raw-bytes`                                                          | The receipt was not computed over the raw bytes of exactly the range it acknowledges                                                     | none                |
| `stored.incidents`         | `incident-out-of-range`                                                          | An incident is outside the range and the overlap the batch covered                                                                       | none                |
| `stored.gaps_acknowledged` | `gap-not-acknowledged`                                                           | A recorded loss the range passes is not named by its record id                                                                           | none                |
| `stored`                   | `receipt-changed`                                                                | The same position was already acknowledged with another receipt                                                                          | none                |
| `profile`                  | `source-paused`                                                                  | A required-monitor profile whose monitor is past the lag threshold takes no new credentialed work. Resumable, and not an incident freeze | `monitored-capture` |
| `profile`                  | `capture-restart`, `monitor-not-enrolled`, `no-capture`                          | Monitoring is lost, so a required-monitor profile takes no new credentialed work                                                         | `monitored-capture` |
| `profile`                  | `unmonitored-output-declared`                                                    | A profile that declares the unmonitored-output gap takes no credentialed work                                                            | `monitored-capture` |
| `admission.records`        | `cleanup-headroom`                                                               | The headroom pool cannot hold this capture's own gap and terminal records, so the capture is refused and charges nothing                 | `cleanup-headroom`  |
| `incarnation`              | `already-capturing`, `capture-closed`, `capture-released`, `unknown-incarnation` | The capture is in no state for the call                                                                                                  | none                |
| `spool`                    | `persistence-failed`, `corrupt`, `locked`, `io`                                  | The spool's own state cannot be read or written                                                                                          | none                |

A full spool is not in this table. In a required-monitor profile it is not a
refusal and not a loss: `append` returns `Backpressure`, nothing is written and
nothing is discarded, and the writer blocks on its own pipe. In a profile that
declares the gap it is a `spool-full` gap record and coverage stops being
complete.

The bounded TCP relay adds these refusals ("The bounded TCP relay, as
implemented", and for the `connect-` rows "The vendor CONNECT class, as
implemented"). Each is a `Refusal` on the field `network.relay` whose reason
starts with the name below, and each names the capability `relay:<name>`. A
refusal is the whole answer: there is no second path to try and no weaker
destination substituted.

| Reason                          | Refused when                                                                                                                                                                                                                                                                                                                                                                                          |
| ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `protocol-unsupported`          | A stream declaration names any protocol but `tcp`, or a `datagram` or `datagram_ingress` declaration names any but `udp` or `quic`. UDP and QUIC cross the relay only on a declared endpoint of those two classes ("The datagram class, as implemented"); a unix destination has no relay                                                                                                             |
| `host-unsupported`              | A destination is neither a literal address nor a plain DNS name, or its port is 0, or an egress or ingress endpoint names no loopback port, or two inbound endpoints of a table share a host port, or one grant holds two egress listeners on one job port, two health endpoints on one job port, or one job-side port that is both an egress listener inside the job and another endpoint's job port |
| `class-flow-mismatch`           | The class's direction does not take the declared target, a health endpoint declares a listener, a non-health endpoint scopes paths, or an open frame carries a path on a non-health slot                                                                                                                                                                                                              |
| `name-invalid`                  | An endpoint name is not 1 to 64 of `[A-Za-z0-9_-]`, is declared twice, or the table is unreadable                                                                                                                                                                                                                                                                                                     |
| `too-many-endpoints`            | A table declares more than 256 endpoints, or a grant holds more than 16, its health endpoint included                                                                                                                                                                                                                                                                                                 |
| `too-many-slots`                | An endpoint, or a grant's whole set, names more than 64 setup-time pairs                                                                                                                                                                                                                                                                                                                              |
| `buffer-out-of-range`           | `max_buffer_bytes` is outside 4 KiB to 1 MiB                                                                                                                                                                                                                                                                                                                                                          |
| `dns-not-pinned`                | A DNS destination names no allowed address, which would make the resolver the authority                                                                                                                                                                                                                                                                                                               |
| `endpoint-not-declared`         | A spec names an endpoint the operator's table does not hold, or the daemon has no table at all                                                                                                                                                                                                                                                                                                        |
| `health-not-declared`           | A spec names a health endpoint, which only the daemon reaches, or a probe names an endpoint this incarnation has none of                                                                                                                                                                                                                                                                              |
| `relay-expired`                 | The grant is opened with an expiry in the past, or an open arrives past it                                                                                                                                                                                                                                                                                                                            |
| `relay-revoked`                 | An open arrives after the grant was revoked. Pairs already carrying bytes were closed by the revocation itself                                                                                                                                                                                                                                                                                        |
| `relay-closed`                  | An open arrives after the relay was closed by `stop` or `remove`                                                                                                                                                                                                                                                                                                                                      |
| `caller-destination-refused`    | An open frame names a `host`, `port` or `addr`. The destination is the operator's declaration for the endpoint the slot is bound to                                                                                                                                                                                                                                                                   |
| `endpoint-mismatch`             | An open frame names an endpoint id that is not the one this slot was bound to at setup, on either half                                                                                                                                                                                                                                                                                                |
| `endpoint-not-granted`          | An in-process `RelayAuthority` call names another relay grant, or an endpoint id no endpoint of this grant holds                                                                                                                                                                                                                                                                                      |
| `slots-exhausted`               | No pair of the endpoint is free: every one is spent, or on a reused endpoint every one stayed busy for 5 seconds. Nothing grows the pair count                                                                                                                                                                                                                                                        |
| `connections-exhausted`         | The endpoint has carried its `max_connections`                                                                                                                                                                                                                                                                                                                                                        |
| `connection-limit-out-of-range` | `max_connections` is 0                                                                                                                                                                                                                                                                                                                                                                                |
| `dns-not-declared`              | A declared name resolves to any address the operator did not pin. The answer is refused whole                                                                                                                                                                                                                                                                                                         |
| `dns-unresolved`                | A declared name does not resolve, or resolves to nothing                                                                                                                                                                                                                                                                                                                                              |
| `destination-unreachable`       | The declared destination did not accept, or nothing in the job accepts on the declared job port, or a readiness path answered nothing                                                                                                                                                                                                                                                                 |
| `health-path-not-scoped`        | A health endpoint scopes a path that is not an absolute path without a query, or an `http` probe asks for a path outside the scoped set (an endpoint that scopes none refuses every `http` probe)                                                                                                                                                                                                     |
| `listen-not-loopback`           | A declared ingress port cannot be bound on `127.0.0.1`. The relay binds no other address                                                                                                                                                                                                                                                                                                              |
| `relay-budget`                  | The grant chain cannot hold the pairs, their buffers and the agent process, or a setup-time socketpair or relay thread cannot be made. Nothing is created and nothing charged                                                                                                                                                                                                                         |
| `agent-gone`                    | The relay agent in the job answered nothing. The job has no network, and no weaker path stands in                                                                                                                                                                                                                                                                                                     |
| `connect-host-not-settled`      | A `vendor_connect` declaration names no host, or a host that is not one of the nine settled hosts exactly. Refused at load, so no declaration widens the class                                                                                                                                                                                                                                        |
| `connect-limit-out-of-range`    | A `vendor_connect` declaration's `max_tunnel_bytes` is outside 1 byte to 4 GiB, or its `idle_timeout_ms` is outside 100 ms to one hour                                                                                                                                                                                                                                                                |
| `connect-method-refused`        | A request on a `vendor_connect` slot is not `CONNECT`, such as a plain `GET`. It is answered 403 and sent nowhere                                                                                                                                                                                                                                                                                     |
| `connect-request-malformed`     | A request head is not HTTP/1.x, is incomplete, is longer than 4 KiB, or names a target that is not `host:port`                                                                                                                                                                                                                                                                                        |
| `connect-ip-literal-refused`    | A CONNECT names an IPv4 or IPv6 literal. A CONNECT names a declared host                                                                                                                                                                                                                                                                                                                              |
| `connect-port-refused`          | A CONNECT names any port but 443                                                                                                                                                                                                                                                                                                                                                                      |
| `connect-host-not-declared`     | A CONNECT names a host the endpoint does not declare. A caller-chosen host is never admitted, and no declared host is substituted                                                                                                                                                                                                                                                                     |
| `outside-wildcard-refused`      | An `outside` endpoint or a Melt egress entry names a wildcard host                                                                                                                                                                                                                                                                                                                                    |
| `outside-ip-literal-refused`    | An `outside` endpoint or a Melt egress entry names a bare IP, or a host whose last label is numeric                                                                                                                                                                                                                                                                                                   |
| `outside-entry-malformed`       | An `outside` endpoint or a Melt egress entry is not `host:port` with a DNS name of two or more labels and a port from 1 to 65535                                                                                                                                                                                                                                                                      |
| `outside-answer-refused`        | An `outside` name resolves to an unspecified, multicast or broadcast address. The answer is refused whole                                                                                                                                                                                                                                                                                             |
| `datagram-one-flow`             | A `datagram` declaration names more than one slot. One endpoint is one flow to one peer                                                                                                                                                                                                                                                                                                               |
| `datagram-limit-out-of-range`   | A `datagram` declaration's `max_packet_bytes` is outside 1200 to 65507 or above `max_buffer_bytes`, its `max_packets` is outside 1 to 2^24, or its `idle_timeout_ms` is outside 100 ms to one hour                                                                                                                                                                                                    |
| `flow-packet-too-large`         | A packet either way is larger than the flow's `max_packet_bytes`. It is dropped whole and counted in `Stats::packets_dropped`; the flow goes on                                                                                                                                                                                                                                                       |
| `flow-packets-exhausted`        | A flow has carried `max_packets` packets both ways together. The flow ends with an end frame naming it, and every later packet is answered by name and never sent                                                                                                                                                                                                                                     |
| `flow-idle`                     | A flow carried nothing either way for `idle_timeout_ms`. It ends as above                                                                                                                                                                                                                                                                                                                             |
| `flow-revoked`                  | The grant was revoked or the relay closed while the flow was live. The peer socket closes, the job is sent an end frame naming it, and the next packet is answered `relay-revoked`                                                                                                                                                                                                                    |
| `flow-expired`                  | The grant's expiry passed while the flow was live. As above, and the next packet is answered `relay-expired`                                                                                                                                                                                                                                                                                          |

### Runtime telemetry, as implemented

Feature `fastenv-runtime-telemetry` implements the fastenv half of chapter 8 of `docs/technical/runtime-architecture/08-telemetry-anomaly.md` as a library, `crates/fastenv/src/runtime_telemetry.rs`. Its evidence is `crates/fastenv/tests/runtime_telemetry.rs`.

What it does:

- **Attribution comes from enrollment.** `Attribution` carries principal, incarnation, tier, tenant, project, deployment and service. The service builds it from authenticated enrollment. The `trusted` tier is not an attribution. Every log, span and gauge carries `fastenv.principal`, `fastenv.incarnation`, `fastenv.tier` and `fastenv.service`, and the resource is the enrolled one.
- **A caller cannot spoof them.** `check_caller_attributes` refuses more than 16 attributes, an over-long key or value, a key that is reserved (the registry resource keys, `fastenv.*`, `container.*`, `exception.*`), and a key that would name a destination (`endpoint`, `collector`, `otlp`, `destination`, `otel.*`, `url.*`, `server.*`). `attribute_program_span` replaces a program span's resource with the enrolled one, refuses the same keys, and keeps the program's trace id for correlation.
- **Collector egress is explicitly granted.** `CollectorPolicy::resolve` returns a destination only when the deployment's egress lists `collector` and the `collector_id` is enrolled by the operator. A `collector_id` that is a URL is refused. There is no default and no fallback.
- **The program environment is injected.** `program_env` adds `TRACEPARENT` and `OTEL_EXPORTER_OTLP_ENDPOINT` from verified state. A caller that sets `TRACEPARENT`, `TRACESTATE` or any `OTEL_*` variable is refused. The relay address must be loopback.
- **Signals.** `lifecycle` (started, stopped with a cause, `unknown` stays `unknown`), `usage` (one span plus a gauge per readable cgroup file, an unreadable file is named in `container.usage.missing` and never a zero gauge), `admission_refused` (field and missing capability), `launch_native` and `docker_stat`.
- **Docker never masquerades.** `fastenv.start.duration` is emitted only by `launch_native`. `docker_stat` accepts a closed list of five statistics, each under `fastenv.docker.`, and refuses anything else, including every start duration.
- **Bounded export.** `BoundedExporter` has a fixed queue and one writer thread. `submit` takes a short lock and never touches the network. A full queue drops the oldest row and counts `dropped_full`. A failed batch is dropped and counted (`dropped_failed`, `failed_batches`). `stop(wait)` returns within about `wait`: a writer stuck in a network write is detached and its rows are counted in `dropped_on_stop`. `span_sink` hands the cgroup `Sampler` a sink that never blocks, so a sampler join cannot wait on the collector. `shutdown` reports the dropped counter as `fastenv.telemetry.dropped` first.

What it does not do:

- **It is not wired in.** No wire server operation, launcher or daemon constructs a `RuntimeTelemetry` yet. The `create` field `collector_id` and the incarnation grant record that holds the `collector` grant are not read by this module. A caller builds it from an `Attribution` and a `Request`.
- **No native clone-to-exec timer exists here.** `launch_native` only carries a duration the launcher measures. The launcher does not call it. Until it does, no `fastenv.start.duration` is exported.
- **No revocation hook.** Revoking the grant stops export only when the caller drops or shuts down the `RuntimeTelemetry`.
- **Relay, wire stream and watchdog counters are not exported.** `Relay::stats`, the stream frame counts and the log pipeline counters stay where they are.
- **No retry.** A failed batch is dropped, so a down collector cannot grow memory or hold a stop.
- **No profile is supported because of it.** The evidence is developer-host (advisory): a real loopback collector, a real `/bin/sh` program and fixture cgroup files as an ordinary uid. The grant-tier run of a program emitting through the relay needs the native launcher and is not run.

Refusals this module adds to the matrix below:

| Request field          | Refused when                                                                          | Missing capability named |
| ---------------------- | ------------------------------------------------------------------------------------- | ------------------------ |
| `network.egress`       | Telemetry is enabled and `collector` is not listed                                    | `egress:collector`       |
| `collector_id`         | The id is not enrolled, or is a URL or address                                        | none                     |
| `telemetry.attributes` | A key is reserved or names a destination, or a count or length bound is exceeded      | none                     |
| `trace`                | The `traceparent` is not a valid W3C header                                           | none                     |
| `env`                  | The caller sets `TRACEPARENT`, `TRACESTATE` or `OTEL_*`, or the relay is not loopback | none                     |
| `docker.stat`          | A Docker statistic is off the closed list, which includes any start duration          | none                     |

### Efficiency benchmark, as implemented

Feature `runtime-efficiency-bench` implements the benchmarks of `docs/technical/runtime-architecture/11-testing.md` ("Benchmarks") in `crates/fastenv/src/efficiency.rs` with the driver `crates/fastenv/src/bin/efficiency-bench.rs`. The measured numbers and their tier are in chapter 11 ("Measured baseline, 31 October 2026").

What it does:

- **Independent clocks.** The coordinator owns one `Instant` per stage plus one end to end. A child's timestamps are never subtracted from them. Telemetry is a side sink and the coordinator numbers do not depend on it.
- **Three measures, three conditions.** `launch` (spawn to first byte of the program), `prepare_to_ready` (admission, credential stage, application start, readiness line) and `queue_to_first_useful_work` (enqueue, 5 ms poll recovery, capacity reservation, readiness, first task result). Conditions are `warm` (a running worker), `cold` (a fresh copy of the program binary per attempt) and `concurrent8` (eight admitted workers at once).
- **Every attempt is a record.** A failed or censored attempt is kept. In a percentile it counts as slower than every success, and a rank that lands on one reports `censored`. Dropped telemetry flags the record and never removes it. A phase with no independent observation is `None`, never zero.
- **Uncertainty.** Percentiles are pooled across runs with a bootstrap 95 percent interval, and the spread of per-run percentiles is reported. A condition meets the sample floor only with at least 1000 successes in total and across three runs.
- **SLO verdicts.** `LAUNCH_SLO` is p50 300 ms and p99 1 s (chapter 1). `FULL_PATH_SLO` is p50 500 ms and p99 2 s and is a proposal, an open owner decision. The two are reported separately.
- **Defeat run.** `defeat_run` delays the credential and readiness stages while exec stays fast. The launch-only SLO passes and the full-path SLO fails. Failed attempts stay in the denominator when the telemetry sink is down.
- **Overhead.** `idle_overhead` reports the resident memory, process and thread counts of the harness and its warm worker. `storage_overhead` reports logical and physical bytes for ten services that share a layer, with writable layers, raw and redacted logs, the journal and volumes separate.
- **Energy** is `Unproven`. No documented power method exists for this host.

What it does not do (recorded, never reported as measured):

- **Cold image or unpack.** No OCI image is unpacked and the page cache is not dropped (no root). The `cold` condition is a fresh program copy.
- **Credential activation is a fixture stage.** It is not CCSD activation, and the queue is an in-process queue, not the Melt scheduler queue.
- **Disk pressure.** The concurrent condition adds CPU and process pressure only.
- **Relay, monitor, API request rate and shared-controller idle cost.** None of those run in this harness. The idle report names them under `not_measured`.
- **Idle CPU reads zero** in the 5 s window. The harness is mostly asleep and `/proc` ticks are 10 ms, so the real idle CPU is below that resolution. It is not a claim of zero.
- **Protected tier.** All numbers are advisory developer-host results (decision of 31 October 2026, "Protected proof is not required"). No protected run exists.

The grant-host tier ran through the installed `fastenv-ns` with `FASTENV_HOST_GRANT=1` as an ordinary uid. Cases that need newer launcher features report `not run: reinstall`.

### Docker backend, as implemented

Feature `fastenv-docker-backend`. Code: `crates/fastenv/src/docker/` (the adapter,
the engine seam, an in-memory engine for tests) and
`crates/fastenv/src/conformance/docker.rs` (its harness). Evidence is
`melt/crates/melt-runtime/tests/docker_provider.rs` (in-memory engine, every lane)
and `docker_conformance.rs` (a real engine through `DOCKER_HOST`). Both run in
repository CI because melt-runtime is a CI package and fastenv is not.

What it is. `fastenv::docker::DockerBackend` implements `Backend` over the `docker`
command line client. It sits behind the cargo feature `docker`, which is off by
default, and a caller selects it explicitly. Nothing selects it when the native
backend refuses, and a refusal never falls back to it. It is the supported
alternative to the rejected `trusted` tier (`prd.md`, section 0): a local run on a
host without the fastenv host grant.

What it is not. A Docker container shares the host kernel behind a daemon that is
root-equivalent. The backend adds no isolation to that and reports none. Anyone with
authority over the Docker daemon is outside its boundary. Three consequences are
kept visible:

- `Capabilities::tiers` lists `grant`, because that is the one tier name the contract
  admits (the journal fixture does the same). It is an admission name, not a claim.
  The conformance report labels Docker evidence `docker`, and `Report::validate`
  rejects a Docker subject that claims `grant` evidence or grant proof.
- It lists the profile `local-app` so that a `local-app` spec is admitted. Its report
  for that profile is `incomplete`, because four required cases have no code (below).
  Listing a profile here is not a claim that the suite passed it. The report's verdict
  is the claim.
- The backend never pulls. An image must already be in the engine by its digest. No
  repository authorization is wired to it, so "image admission" stays uncovered.

How it keeps the contract.

| Rule                 | Docker mapping                                                                                                                                                                                                                                                                                                                                     |
| -------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Intent before effect | `fastenv::journal` records intent, then the adapter calls the engine, then the result is journaled. A restart turns an unfinished operation into `unknown`                                                                                                                                                                                         |
| Immutable identity   | `prepare` runs `docker create` and journals the 64 hex container ID in its result. The container carries the labels `fastenv.owner` (a per-root secret-free ID), `fastenv.request`, `fastenv.incarnation`, `fastenv.deployment`, `fastenv.service`, `fastenv.generation`, `fastenv.spec`                                                           |
| Prepare and activate | `prepare` creates a stopped container, so no application code runs. `activate` starts it. There is no trusted entry barrier: pre-exec workload binding is unsupported                                                                                                                                                                              |
| Adoption             | After a restart the adapter lists containers by `fastenv.owner`. It binds one only when its labels match the journal's incarnation, scope and generation, and its ID is the one the journal recorded. A copied label, a matching name or a different ID is left alone and never touched                                                            |
| Lost reply, death    | A `prepare`, `activate`, `stop`, `remove`, `create` or `replace` whose effect the engine can prove is resolved from the container's label and state, with an audit record (`docker-adapter`). A `signal` or an `exec` is never resolved and never run again: it stays `unknown`                                                                    |
| Engine truth         | A snapshot first reconciles. A container that exited is `exited` with the engine's exit code. A container that vanished is `uncertain`, never `removed`. Health is the image health check's state, or `unobserved` when it has none                                                                                                                |
| Truthful limits      | Memory, cpus and pids go to the engine. After `create` the adapter inspects the container and fails the `prepare` if the engine applied something else, or a network, privilege, bind or added capability nobody requested                                                                                                                         |
| Fixed hardening      | `--pull never`, `--security-opt no-new-privileges`, and `--network none` unless the spec declares ingress, in which case `--network bridge` and one `--publish 127.0.0.1:host:container` per entry. Never a privileged flag, a host namespace, a device or a bind (`create_args` is a pure function with a test). These are not an isolation claim |
| Environment          | Delivered through a private 0600 file. A value is visible to anyone with daemon authority, so credentials mode stays `none`                                                                                                                                                                                                                        |

Refusals specific to Docker. Each is by field, before any side effect, with the
missing capability named. They add to the shared matrix above.

| Request                                                                                                       | Field                    | Missing capability       | Why                                                                                                                                                                                                                                                       |
| ------------------------------------------------------------------------------------------------------------- | ------------------------ | ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `credentials.mode: ccsd-proxy`                                                                                | `credentials.mode`       | `credentials:ccsd-proxy` | A host uid does not establish activation and liveness binding, and there is no entry barrier                                                                                                                                                              |
| `credentials.mode: file`                                                                                      | `credentials.mode`       | `credentials:file`       | The version 1 spec has no file or mount object to carry the files                                                                                                                                                                                         |
| Any `network.egress`, including `collector`                                                                   | `network.egress`         | `egress:<name>`          | Bridge membership restricts traffic to no endpoint. A container has `--network none`                                                                                                                                                                      |
| `network.ingress` that is not `127.0.0.1:host:container`, including a bare endpoint name or any other address | `network.ingress`        | `ingress`                | The backend declares `network_admission: provider` and admits only a loopback publish it can make itself. A name needs a relay the Docker backend has none of, and a non-loopback address would expose the container off the host (`parse_ingress_entry`) |
| `limits.disk_bytes`                                                                                           | `limits.disk_bytes`      | `disk`                   | No hard or observed disk bound is implemented                                                                                                                                                                                                             |
| `limits.wall_clock_secs`                                                                                      | `limits.wall_clock_secs` | `deadline`               | A deadline held by this controller dies with it, and this adapter enrolls with no watchdog                                                                                                                                                                |
| `exec` with limits                                                                                            | `limits`                 | `exec-limits`            | They are not enforced                                                                                                                                                                                                                                     |
| `pull`                                                                                                        | `op`                     | `op:pull`                | No image admission is wired                                                                                                                                                                                                                               |
| Warm fork (`fork`)                                                                                            | not a version 1 mutation | none                     | Refused by name as an unknown operation                                                                                                                                                                                                                   |
| Delegated socket identity (a token)                                                                           | not a request field      | none                     | The adapter is a trusted controller client. The wire refuses the field by name                                                                                                                                                                            |
| Log stream                                                                                                    | `logs`                   | `logs`                   | Not implemented                                                                                                                                                                                                                                           |

Evidence, and what it does not cover.

- Against an in-memory engine (`docker_provider.rs`), every lane. It proves the
  adapter's decisions, and its report is labeled `fixture`: durable intent,
  reconciliation of a lost create, start, exec and signal reply, death after the
  engine created a container, lookalikes (a name, copied labels, copied labels with
  the owner), the refusal matrix, and the two defeat runs.
- Against a real engine (`docker_conformance.rs`), labeled `docker`, advisory. On a
  developer host with a rootful daemon, 15 of 19 `local-app` cases ran (280
  assertions) and the four uncovered ones are named. In the `docker_api` lane the
  proxy refuses `exec`, so the five cases that run a command in a service skip by
  name (declared in `ci/skips.tsv`) and the report is `incomplete` with those open too.
  Unknown-exec recovery is therefore asserted on a real engine only on a host that
  allows `exec`, and always against the in-memory engine.
- Defeat runs. `DockerDefeat::AdoptByName` binds a container by incarnation label or
  name with no owner and no ID check. The Docker-specific case fails by name because
  the copied-label lookalike is adopted. `DockerDefeat::BridgeAsCollectorPolicy`
  offers a `collector` endpoint on Docker's ordinary bridge. Both the Docker-specific
  case and `egress-collector-is-never-automatic` fail. Both defeats run against the
  in-memory engine and a real one.
- The `docker-provider-specific-signals` case needs `Harness::signals`. A harness that
  gives none reports it `not covered`, as before.

Still open for `local-app`, each named in the report as `not covered` with its owner:
image admission (`fastenv-registry-authorized-cache`), group OOM, CPU and pid
enforcement observed under load (`fastenv-seam-services`), readiness and ingress
(`melt-runtime-fastenv-provider`), and the four reconciled inventories
(`fastenv-seam-services`). Not implemented, and so refused or absent: file mounts,
explicit local-app networking, a log stream, a hard disk bound, a deadline, a trusted
entry barrier, CCSD binding.

Decisions respected, none changed here. The `trusted` tier is rejected. The socket
grant is a job-scoped signed token. Collector egress is always explicitly granted, and
this backend can grant none. Sibling placement versus native nested scopes is open: no
case runs a container-originated launch request, and this backend decides nothing about
it.

Admission and volumes add these refusals. Each is a `Refusal` from
`AdmissionError::refusal` or `VolumeError::refusal`, raised before any side effect.

| Field                                                                                             | Reason                                     | Refused when                                                                          |
| ------------------------------------------------------------------------------------------------- | ------------------------------------------ | ------------------------------------------------------------------------------------- |
| `limits.memory_bytes`, `limits.cpus`, `limits.pids`, `limits.disk_bytes`, `admission.<dimension>` | `budget-exhausted`                         | A grant or ancestor lacks room. The grant and the dimension are named                 |
| `admission.<dimension>`                                                                           | `headroom-exhausted`                       | The cleanup pool lacks room                                                           |
| `limits.*`                                                                                        | `unbounded-limit`                          | A workload omits a memory, pids, cpu or disk limit, or sets zero                      |
| `limits`                                                                                          | `cgroup-unavailable` (cgroup-controllers)  | A needed controller is not delegated, or the controller list cannot be read           |
| `limits.disk_bytes`                                                                               | `unsupported-disk-guarantee` (`disk:hard`) | A hard guarantee is asked and the host has proven only `observed`                     |
| `grant`                                                                                           | `wider-than-parent`                        | A child grant exceeds its parent in any dimension                                     |
| `holder`                                                                                          | `holder-conflict`                          | A holder is reserved again with different terms                                       |
| `reconcile`                                                                                       | `inventory-incomplete`                     | A reconcile runs without a complete live inventory                                    |
| `volume.generation`                                                                               | `stale-generation`                         | `exclusive-write` attach names a generation that is not current                       |
| `volume`                                                                                          | `writer-attached`                          | A writer holds the volume and is live or unknown, or detaches before it is terminated |
| `volume`                                                                                          | `stale-writer`                             | A write token's generation or incarnation is no longer the writer's                   |
| `volume`                                                                                          | `foreign`                                  | Another principal, or a service scope that may not use that access                    |
| `volume.access` (`volume:access`)                                                                 | `unsupported`                              | `multi-write` or any access except `exclusive-write` and `read-only`                  |
| `volume`                                                                                          | `retained-by-policy`, `attached`           | A delete of a retained volume, or of a volume that is still attached                  |

The launcher adds these refusals (`fastenv-launcher-from-melt`). Each is a `Refusal` raised before any side
effect. The mapping refusals come from `launcher::mapping::resolve`, before a launch. The barrier refusals come
from `ActivationGrant::authorize` and `Barrier::release`, and leave the barrier held.

| Field                        | Reason                      | Missing capability | Refused when                                                              |
| ---------------------------- | --------------------------- | ------------------ | ------------------------------------------------------------------------- |
| `host.uid`, `host.gid`       | `root-host`                 | `user:root`        | The invoking identity is root (RL-1)                                      |
| `image.config.user`          | `root-user`                 | `user:root`        | No user (the OCI default is root), uid 0, or `root`                       |
| `image.config.user`          | `root-group`                | `user:root`        | gid 0 or `root`                                                           |
| `image.config.user`          | `implicit-group`            | `user:named`       | A uid with no gid. runc gives gid 0 when the image's passwd lacks the uid |
| `image.config.user`          | `named-user`                | `user:named`       | A user or group by name. Names are not resolved from the image            |
| `image.layers`               | `multi-user`                | `user:multi`       | A file owner other than root or the image identity                        |
| `image.config.exposed_ports` | `privileged-port`           | `port:privileged`  | A port below 1024                                                         |
| `incarnation`                | `unknown-incarnation`       | none               | The journal does not know the incarnation                                 |
| `incarnation`                | `identity-not-durable`      | none               | No identity is journaled, or none is bound to the barrier                 |
| `incarnation`                | `activation-not-authorized` | none               | The journal does not hold the incarnation in `activating`                 |
| `incarnation`                | `identity-mismatch`         | none               | The observed or bound identity is not the journaled one                   |
| `incarnation`                | `wrong-incarnation`         | none               | A grant for one incarnation is presented to another's barrier             |
| `incarnation`                | `barrier-closed`            | none               | The barrier was released or aborted already, or the held process is gone  |

### Owner decision state

| Decision                                  | State                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| ----------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Collector egress                          | Decided 25 October 2026: always explicitly granted, never automatic (chapter 8)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| Socket grant form                         | Decided 25 October 2026: job-scoped signed tokens, per-connection capabilities rejected (chapter 9). Implemented as a library and gated connection by `fastenv-socket-grant`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `trusted` tier                            | Decided 25 October 2026: rejected (`prd.md` section 0). The Docker backend is the supported alternative                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Sibling placement versus native nesting   | **Resolved.** Confirmed owner requirement of 23 October 2026 (`prd.md`, nesting paper; reconciled 27 October 2026): native nesting requires recursive hierarchical containment, parent-owned lifetime and independent non-escalation enforcement. Sibling placement (peer services started with parent labels) is explicitly distinct and cannot satisfy native nested acceptance. Engineering mechanism feasibility belongs to the bounded prototype without weakening RL-1 through RL-9 or payload I-5.                                                                                                                                                                                                                                                 |
| Activation in flight at restart           | **Implementer default, accepted under the owner delegation of 25 October 2026 (most conservative option: never signal a process the journal cannot prove, so it stays pinned and the owner can resolve it).** An `Activating` incarnation becomes `Uncertain`, stays pinned and keeps running. Killing it instead is the alternative. Chapter 4 does not say                                                                                                                                                                                                                                                                                                                                                                                              |
| Timed-job deadline origin and loss policy | **Implementer defaults, taken as the conservative options and not owner decisions.** Chapter 4 says a wall-clock deadline is enrolled "before job activation" and chapter 3 says "job policy can require termination", without fixing either. `fastenv-runtime-watchdog` measures the deadline from `prepare`, because the job runs no code until it activates so the bound can only fire early, never late; and at restart it terminates a timed job no live watchdog will acknowledge, rather than adopt it on a bound nobody holds. Adopting instead, and measuring from the barrier release, are the alternatives. Renewal is not implemented at all, so chapter 3's "misses renewal" is not a kill condition: deadlines are absolute from enrollment |
| Receipt wire message and `attest`         | **Decided from canon, 6 November 2026** (the owner delegates technical calls). `07-credentials-ccsd.md` says the receipt is "a new typed credential-protocol message", so it is `ccsd-protocol` message type 66, the next free number. fastenv's version 1 wire serves `attest`, `attest_snapshot` and `present_receipt` with an enrolled receipt issuer. See "attest and the receipt frame, as implemented"                                                                                                                                                                                                                                                                                                                                              |
| Slot declaration                          | **Implementer default, not an owner decision.** The version 1 spec has no slot field and `deny_unknown_fields` keeps it that way. Slots are declared by the operator in `Config::activation` and apply to every `ccsd-proxy` service. A per-service slot list needs a spec change and is not made here                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| Service id in a receipt                   | **Implementer default, not an owner decision.** fastenv labels a service and CCSD names it with 16 bytes. The id is the first 16 bytes of SHA-256 over `fastenv-service-id-v1\0` and the label. CCSD derives it the same way, which `ccsd/crates/core/src/broker_supervisor_tests.rs` checks                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `file` credentials mode                   | **Unchanged, unsupported.** The native server refuses `credentials:file` because no secret file is mounted. It never waits on CCSD, and enrolling CCSD does not change it                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| ctl agent runtime migration               | Decided 25 October 2026: allowed only after CI parity. Docker stays the default. It needs its own explicit operator switch, and a request before the conditions hold is refused by name (chapter 10)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| A Native job across a server death        | Decided 6 November 2026: a Native job ends with its server and the next server never adopts it. See "A job ends with its server"                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |

This contract reflects the confirmed canonical owner requirements. Mechanism
feasibility is prototyped under bounded tasks without weakening security invariants.

### CCSD baseline

CCSD implements five operations today: `Ping`, `KeyCreate`, `KeyInspect`,
`KeySign` and `KeyDelete` (`ccsd/crates/protocol`, `ccsd/crates/core/src/keys.rs`).
Each UID may hold 64 keys, and keys live in memory only, so a restart destroys them. They serve
proof of possession with a local peer identity. Workload leases, execution
proxies, activation binding, provider adapters and container-log monitoring are
not implemented. `credentials.mode: ccsd-proxy` is therefore refused. Features
reuse these key operations and do not rebuild them. The replies are `Pong`,
`KeyInfo`, `Signature`, `ControlOk` and `Error`.

### The immediate-procs defeat run flake, pinned

Feature `fastenv-containment-defeat-test-flake`. The grant-tier test `grant_host_runtime_defeat_immediate_procs_calls_a_live_subtree_empty_and_the_inventory_catches_it` (`crates/fastenv/tests/recursive_containment.rs`) failed intermittently with `l3 is an orphan the observer missed`.

- **Cause: a test timing assumption, not an inventory gap.** The test cancels `l1` with a `Subtree` whose `terminate` does nothing, then expects the real nested processes to still be alive when the inventory runs. They are not. `cancel` drops the host's ends of every scope, and the nested launchers then end the rest of their PID namespaces within a few milliseconds. Sampled every 2 ms after `cancel`, `l3` went from `Live { processes: 2..4 }` to `RecursivelyEmpty` between the first and second sample. When the inventory read `l3` after that, it correctly reported a terminal scope with an empty cgroup, and there was no orphan to find. `Inventory` (`ns/nest/runtime.rs`) reads the kernel's recursive view and reported what the kernel held. No change to `src/` was needed.
- **Fix.** The test still asserts the real nested `l3` subtree is `Live` before the cancel. It then places a process the test owns (`Survivor`, a `sleep`) in the leaf cgroup of `l1`, `l2` and `l3`. Those processes sit outside every PID namespace, so no teardown ends them. The assertions after the cancel are unchanged: the naive observer reports the cancel complete, the kernel's recursive view says `Live`, and the inventory names `l1`, `l2` and `l3` as orphans. The test waits on no sleep.
- **Loop, host `6.8.0-146-generic`, installed launcher listing `barrier map-user nest-scope`, `FASTENV_HOST_GRANT=1`, a parallel `cargo build --workspace --tests` running (machine load average above 30).** The named test, 50 runs alone: before the fix 24 passed and 26 failed (21 `l3`, 4 `l2`, 1 on the live check after the cancel). After the fix 50 passed and 0 failed. The defeat run is the "before" loop: the old check reproduces the failure.
- **Whole suite, 18 tests, 50 runs.** First attempt: 49 passed, 1 failed. The failure was two other tests (`grant_host_runtime_clusters_repeat_ports_nest_one_pid_level_and_cancel_by_subtree`, `grant_host_runtime_daemon_recovery_adopts_nothing_and_ends_the_real_subtree`) whose real kill did not settle within 20 s in a 190 s run at load average 36 to 41. The named test passed in that run. Second attempt without extra build load: 50 passed, 0 failed. The first-attempt failure is recorded, not explained: it is a settle timeout under extreme host load.

### The nesting frames of the version 1 wire, as implemented

Feature `fastenv-wire-nesting-frames`. Code: `crates/fastenv/src/nest_wire.rs`, the dispatch in `wire_server.rs` (`nest_mutation`, `nest_query`), the gate entries in `socket_grant.rs`, and `NestRuntime::prepare_child`, `activate_child`, `cancel_child` and `scope_processes` in `src/ns/nest/runtime.rs`. Evidence: `crates/fastenv/tests/wire_nesting.rs`. Advisory evidence (owner decision, 31 October 2026: protected proof is not required, honesty rules stay).

- **Seven frames, on the existing authenticated channel.** Mutations `nest_prepare`, `nest_activate`, `nest_cancel`, `nest_stop`, `nest_narrow` use the version 1 envelope (protocol, session, request, scope, expected generation, incarnation, body, token). Queries `nest_inventory` and `nest_ready` use `{protocol, query, scope, name, token}`. They are their own request family, like the controller operations: they carry no `Mutation`, so they are dispatched before the envelope is decoded. The answer to a mutation is the operation view the lifecycle mutations return (`request`, `digest`, `state`, `result`), with the same body digest, so a client checks it the same way.
- **Capabilities.** `Capabilities::operations` lists a nesting operation only when the server serves it. A server with no `NestService` lists none and refuses each by name (`op:nest_prepare`, or `query:nest_inventory`) with no effect. A server whose spawners cannot narrow in place lists six and not `nest_narrow`. The conformance rule that operations are contract names now reads "mutation names or nesting names" (`backend::conformance`). The five lifecycle names are unchanged.
- **Bound to the parent scope and the caller.** A scope belongs to the principal that registered it (`NestService::register_root`, in process) or prepared it. A frame that names another principal's parent is answered `wrong-parent`, a query or stop on another principal's scope "no such scope". The client's scope names are labels. The runtime's id for a child is the envelope's service id, which the grant must name (`services`).
- **Independent parent-policy enforcement.** `nest_prepare` takes the approval as a claim. The server compares its parent incarnation (`wrong-parent`) and policy version (`stale-policy`, reason `pinned=N`) with the policy the runtime holds. It then runs layer 1 itself from the request in the approval, never from the approval's verdict. The parent's own spawner runs layer 2 against the policy it pinned. Refusals carry ctl's stable codes in the refusal `field`: `wrong-parent`, `stale-policy`, `depth-exceeded`, `outside-grant`, `not-delegable`, `access-widening`, and `widens` for a bound, network, privilege or representability refusal. A refused frame starts no process.
- **No default further delegation.** A child gets a spawner only when its approved request asks for `nest_depth` above zero. A child asked for none is refused `depth-exceeded` when it is named as a parent.
- **Prepare holds, activate releases.** `nest_prepare` ends with the child held at its barrier and the claim on the parent unspent. `nest_activate` releases it inside the scope tree's critical section, so a parent that closed or a fence refuses it. `nest_cancel` of a prepared child spends the claim and releases nothing. `nest_stop` ends the scope with everything below it and answers success only when every scope in the closure is observed recursively empty, else it fails naming the scopes not observed. A second stop of a closed scope succeeds.
- **Queries.** `nest_inventory` answers `{scope, immediate, descendants}` from the scope's cgroup files at call time: its leaf, and every cgroup below its aggregate except the leaf. `nest_ready` is true only for an activated scope the tree holds `Active` whose leaf lists a process.
- **`nest_narrow`.** The server checks the new policy is strictly narrower (same scope, next version, same depth, no deeper maximum, no larger ceiling, only grants already held with no wider access and no new delegation) and answers `narrow-widens` otherwise. It then lowers the cgroup ceilings and narrows the spawner's pinned policy (`NestRuntime::narrow_scope`). The descendants-ending side of a tightening is the transaction in `tighten.rs`, which is not a wire frame.
- **Replays.** The reply to a request id is kept in memory. The same id with the same body gets the same answer. The same id with another body, or from another session, is refused. The record is not durable: the runtime adopts nothing after a restart (`NestRuntime::recover`), so no replayed request could refer to a live scope.
- **The gate.** The nesting operations are in the socket grant's operation table. The gate refuses the key `source` everywhere as a host path. A `nest_prepare` approval names each bind's `source` as a path in the parent scope's own view, so that one key is set aside in `body.approval.request.binds` of a `nest_prepare` and nowhere else. A `source` anywhere else on the frame, and every host hook key, is still refused.

**Paired ctl side.** The ctl adapter `ctl/crates/sandbox/src/native_nest_wire.rs` runs unchanged: `tests/wire_nesting.rs` writes the same literal JSON (`Approval::to_wire`, `ParentPolicy::to_wire`, the `submit_at` envelope, `body_digest`) and checks the replies with the same rules the adapter applies. No paired ctl feature is needed. ctl links no fastenv code (rule 3). The adapter was not run against this server in one process, because that needs ctl to link fastenv. Divergences found and how each was settled:

| Divergence                                                                                                                                      | Settled                                                                                                                                                                         |
| ----------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The gate refused every `nest_prepare` for the `source` key in a bind                                                                            | Server side: the one exemption above                                                                                                                                            |
| ctl lists nest names in `operations`, the conformance rule allowed mutation names only                                                          | Server side: the rule allows nesting names, and a server lists a name only when it serves it                                                                                    |
| The grant's `services` must name each nested scope's service id                                                                                 | Open. An operator issuing a nesting grant must know the scope labels, or the grant needs a prefix form. Recorded, not changed                                                   |
| ctl derives the service id from the scope id by hash (`scope_label`). The server uses the envelope's service id and does not recompute the hash | Open. ctl links no fastenv, so the server cannot share the function. A client that sends a label unrelated to the scope id is served. The grant still limits which labels exist |
| The spawner's refusal reason is a sentence, ctl's fixture sends the bare path or grant name                                                     | The server sends the bare value for refusals it decides itself and the spawner's sentence for refusals only the spawner decides. ctl reads the reason only as a label           |
| `attest`                                                                                                                                        | Decided from canon, 6 November 2026 (see "Owner decision state"). The nesting frames do not depend on it                                                                        |

**What ran.** Fixture tier (`wire_nesting.rs`, tests not named `grant_host_`): every frame, the capability report, name refusals, replay, wrong-parent, stale-policy, wider-child cases at each layer, no default delegation, subtree inventory, narrowing, the gate exemption and its limits, and the two defeat runs. The scopes there are `/bin/sh` processes in no namespace over a directory-of-files cgroup tree, so they are not evidence of containment.

**What was not observed.** The grant-host test `grant_host_the_served_frames_run_real_children_with_the_installed_launcher` needs `FASTENV_HOST_GRANT=1`, an installed launcher that lists `nest-scope`, and a delegated cgroup subtree. It ran on 31 October 2026 as an ordinary user with `FASTENV_HOST_GRANT=1`, kernel `6.8.0-146-generic`, installed launcher `/usr/local/libexec/fastenv/fastenv-ns` (built 30 October 2026, sha256 prefix `62d8502031002d98`, root-owned) listing `barrier map-user nest-scope`, against code head `207378a7` plus the fixes in the next commit. Real children: a root, `l2` prepared, activated, ready and listed by the kernel through the frames, a wider child refused with `widens`, a child asking two more levels refused with `depth-exceeded`, and `l2` stopped with the subtree observed empty. The whole file passed 9 consecutive runs (17 tests). The installed launcher lists `barrier map-user nest-scope` and not `nest-narrow`, `relay` or `pinned-root`. Therefore `nest_narrow` against a real spawner, network-relay children and pinned-root children report not run: reinstall, and stay unsupported. No protected-tier claim is made anywhere.

### The wire streams tests under load, pinned

Feature `fastenv-wire-streams-three-tests-fail-under-load`. Tests in `crates/fastenv/tests/wire_streams.rs`. Host kernel `6.8.0-147-generic`, 16 cores, run as an ordinary user with `FASTENV_HOST_GRANT=1`, debug profile, twelve busy-loop processes added to the host's own load. Advisory evidence on a shared host.

- **Cause of the defeat-run failure, confirmed by reading the test and not by reproducing it.** `defeat_run_without_the_mid_flight_recheck_a_revoked_token_keeps_reading` read for a fixed 6 s after the revocation and then asked whether the literal `line-30` had arrived. The workload prints one line per 100 ms, so `line-30` needs about 2.7 s of workload time after the early read, and the 6 s budget also covers the stream's own scheduling, the capture pipeline and the reader thread. A loaded host that delays any of them ends the window before line 30 is served. The server was never the cause: the stream's mid-flight recheck is unchanged and the undefeated half of the same test passed.
- **The capture change does not alter these tests.** The job-output capture (`fastenv-ns-job-output-capture`) changed how a real launcher's pipe feeds `logs`. These tests run the fixture host and the daemon re-executed from the test binary, so their output reaches `logs` the way it did before. That feature touched `wire_streams.rs` by one line.
- **Fix, tests only.** A shared `read_until_progress` waits for a named line, with an idle bound that moves out each time bytes arrive (60 s without a byte) and a hard cap (300 s to 600 s). `one_stalled_reader_is_bounded_while_another_completes` (second reader, `line-990`) and `a_stalled_reader_costs_no_processor_time_while_it_holds_its_stream` (`line-400`) use it. The defeat run records the highest line served when the token was revoked and waits until the stream has carried 20 lines beyond it (more than the stream's buffer of 8, so it cannot be a queue left over from before the revocation), or ends, or goes idle. Failure messages carry the highest line reached and the load average. The processor-time assertion (`spent < window / 4` over a 3 s window), the 2 s deadline, the end-reason assertions and the byte bound are unchanged.
- **Defeat run.** With the mid-flight check removed in `src/wire_streams.rs` (the `checked` branch forced to `Ok(())`), `defeat_run_without_the_mid_flight_recheck_a_revoked_token_keeps_reading` fails at "undefeated, the stream ends as revoked" (left `None`, right `Some(Revoked)`). Restored, it passes.
- **Counts, each test alone through the test binary with `--exact`, load average at each start 13 to 30 (the host's own load plus the added loops).** Before the change: 10 of 10 for each of the three tests. After the change: 10 of 10 for each. Whole file, 13 tests, at the default parallelism, load average 24 to 29 at start: before 3 of 3 passes, after 3 of 3 passes.
- **A second load defect, found by the 20-run loop and fixed the same way.** In 20 runs alone of `a_stalled_reader_costs_no_processor_time_while_it_holds_its_stream` at load 27 to 32, one failed ("there is output to stall on (reached line 62...)", 81 s). The draining reader's own stream had a 10 s deadline: the stream ended at its deadline while the loaded host had served 62 of 500 lines, and the wait, which was already on progress, then idled out. The three tests' reading streams (10 s, 20 s and 30 s deadlines) now have a 120 s deadline. The stalled streams under test keep their short deadlines, and the processor-time bound is unchanged.
- **Twenty-run counts.** Each test alone, 20 consecutive runs, load average at start 13 to 34, 12 busy loops added, kernel `6.8.0-147-generic`. Merged head before the deadline fix (`ad55e9e4c`): defeat run 20 of 20, `a_stalled_reader_costs_no_processor_time_while_it_holds_its_stream` 19 of 20 (the failure above), `one_stalled_reader_is_bounded_while_another_completes` 20 of 20, whole file 3 of 3. With the deadline fix: 20 of 20 for each of the three, whole file (13 tests) 3 of 3 more at load 20 to 21.
- **The flake audit `fastenv-wire-streams-stalled-end-past-grace` stays open.** `python3 ci/flake-grade.py --test wire_streams::one_stalled_reader_is_bounded_while_another_completes --package fastenv --repeats 10 --tree candidate=<this worktree> --tree trunk=main` recorded four runs as `infra` (exit 0, no result line matched for the test) and was stopped, so there is no receipt for `forgectl flake-audit grade`. The test itself passed 10 of 10 alone and 3 of 3 in the whole file after the change (counts above). The grader's result-line match against the captured output of this test binary is the open question.
- **Not reproduced, so not proven.** The failures the feature recorded (2 of 3 for the defeat run at load 24 to 30, the other two only in the full parallel run) did not occur on this host in this session, before the change or after it. The old fixed window is therefore replaced for the reason above and not shown to fail again by restoring it. Twenty consecutive runs alone per test were not run: ten were.

### The nested kill settle under load, pinned

Feature `fastenv-nested-kill-settle-under-load`. Host `6.8.0-146-generic`, installed launcher listing `barrier map-user nest-scope`, `FASTENV_HOST_GRANT=1`, run as an ordinary user. Advisory evidence on a shared host.

- **Not reproduced as a slow teardown.** The old 20 s settle never expired. About 440 runs of the suite or of the two named tests ran at load average 25 to 164 (CPU burners started and stopped by exact PID, parallel `cargo build --workspace --tests`, 12 mount-namespace churn loops, 8 to 16 suites in parallel, a probe that logged any settle over 100 ms). All the named tests passed and no settle took over 100 ms: a healthy kill settles in milliseconds, and the suite takes 0.5 s idle and 5 s at load 140. The recorded 190 s suite run was a host stall, not a slow nested launcher, so `src/ns/nest` is unchanged.
- **Cause and fix: the budget.** A fixed 20 s budget fails when the host stalls longer than that, whatever the teardown does. `CgroupSubtree` already waits on the observable state (the subtree reads empty). The grant tests now bound that wait at `REAL_SETTLE` (180 s), spent only when something is stuck. On expiry the assertion names what was alive through `cgroups::describe_live` (pid, command, state, cgroup). The assertions keep their meaning.
- **Defeat run.** `grant_host_runtime_a_slow_teardown_is_waited_for_and_an_expired_budget_names_what_was_alive` delays the real kill by 4 s. A 180 s budget waits and closes. A 300 ms budget is not complete and names the live processes, and a retry closes it. With the old 20 s budget and a 25 s delay the same test failed: `cancel of l1 left scopes not observed empty within 20s ... still alive: pid ... fastenv-ns state S ...`.
- **A second flake found and fixed.** The fixture test `unobserved_cancellation_stays_failed_across_a_restart_and_keeps_its_fence` failed on the unchanged code with `Failed("Invalid argument (os error 22)")`, about 3 of 320 runs under load. `LinuxProbe::pin` (`src/recovery.rs`) treated EINVAL from `pidfd_open` as an error. The kernel returns EINVAL for a pid that is now a non-leader thread id, which is what a recorded pid becomes once it is reused. It is not the recorded process, so it is now absent, as ESRCH is. `a_recorded_pid_reused_as_a_thread_id_is_absent_not_an_error` fails without the fix.
- **Loop result.** The whole 20-test suite, 50 consecutive runs, one at a time, with 32 CPU burners, 12 mount-churn loops and other projects' load: 50 passed, 0 failed, load average 56 at the start and 47.8 at the end (the host was at 50 to 80 from other projects). The immediately earlier 50-run attempt was invalidated by my own overlapping runs and a rebuilt binary, and is not counted.

### The same-uid join of a job user namespace, pinned

Measured 15 November 2026 on 6.8.0-147-generic (Yama `ptrace_scope` 1) against the installed launcher `/usr/local/libexec/fastenv/fastenv-ns` (sha256 `3ac27b39...`, installed 6 November), with `FASTENV_HOST_GRANT=1`. Feature `fastenv-same-uid-process-can-join-job-user-namespace`. The installed launcher is not stale for this finding: the cause is kernel behaviour that no launcher source change reaches.

The handoff's hypothesis was that the kernel makes the job dumpable again at `execve`. That is refuted by a control. The same job whose payload (python3) calls `PR_SET_DUMPABLE 0` after its own exec is still joined by a same-uid process, with `CapEff 0x1ffffffffff`.

| Moment                                      | Same-uid `open` of `/proc/<pid>/ns/user` | Why                                                                                                                                                                                                                                                    |
| ------------------------------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Launcher, before and after the job's exec   | EACCES                                   | Its memory map was built before `unshare(CLONE_NEWUSER)`, so `mm->user_ns` is the host namespace. Non-dumpable then needs `CAP_SYS_PTRACE` there, which the caller lacks.                                                                              |
| The launcher's PID 1                        | EACCES                                   | It forked from the launcher and inherits that memory map and the dumpable 0.                                                                                                                                                                           |
| Job payload after its exec, dumpable or not | allowed, then `setns` succeeds           | `execve` builds a new memory map in the job user namespace. `ptrace_may_access` waives the dumpable check for a caller holding `CAP_SYS_PTRACE` in `mm->user_ns`. The invoking uid owns the job namespace, so the caller holds every capability there. |
| A nested scope                              | not measured                             | The nested spawner and child scopes are created the same way (`ns/mod.rs`). Nothing in them changes the owner. Measuring it needs the nest-scope harness and is outstanding.                                                                           |

What lets the process in is the capability gain: ownership of the job namespace by the invoking kuid. The open passes because of it, and `setns(CLONE_NEWUSER)` passes because the owner holds `CAP_SYS_ADMIN` in it. `PR_SET_DUMPABLE 0` cannot protect any process whose memory map is created inside the job namespace, so no change to the launcher's dumpable handling closes the gap. It holds for a launcher or payload nested deeper too: an owner of an ancestor namespace holds every capability in its descendants.

**Owner decision, 2026-11-25, verbatim:** "I'm not going to set a uidmap", then "you need to refactor whatever is
asking for a second userid". This host, which is also the CI host, gets no second user id for jobs and no second
login account. The boundary accepted on 15 November 2026 is final, and no fix is planned.

#### The kernel rules (Linux 6.8)

1. A user namespace's owner is its creator's euid (`kernel/user_namespace.c`, `create_user_ns`).
2. `cap_capable` (`security/commoncap.c`) gives a process every capability in a namespace whose parent is the
   process's own namespace and whose owner is the process's euid, and so in every descendant namespace.
3. `setns` into a user namespace needs `CAP_SYS_ADMIN` in it (`userns_install`). `setns` through a pidfd reaches
   the same check.
4. Opening `/proc/<pid>/ns/user`, `/proc/<pid>/root` or `/proc/<pid>/mem` goes through `ptrace_may_access`
   (`kernel/ptrace.c`). A matching uid passes its credential step. Its dumpable step is waived for a caller with
   `CAP_SYS_PTRACE` in `mm->user_ns`, and `execve` builds the payload's memory map in the job namespace. So
   `PR_SET_DUMPABLE 0` cannot protect any process that execs inside a job.
5. Yama `ptrace_scope` 1 limits only `PTRACE_MODE_ATTACH`, and it waives the descendant rule for a tracer with
   `CAP_SYS_PTRACE` in the tracee's user namespace (`security/yama/yama_lsm.c`).
6. AppArmor tracee rules skip an unconfined tracer (`profile_tracee_perm`).
7. `hidepid` filters `/proc` by the same ptrace check.

So the join is blocked only when the job namespace's owner differs from the invoking kuid. An unprivileged creator
can map only its own uid. A different owner needs a process with `CAP_SETUID` in the initial namespace that switches
euid before `unshare`: a second host uid, handed out by a setuid-class helper or by file capabilities on
`fastenv-ns` that pick ids itself. RL-6 ([prd.md](prd.md)) and `blueprint/rules/blueprints/arch.yaml` forbid that
helper, and it leaves job files owned by an id the invoking user cannot delete. The installed launcher has no file
capabilities (`getcap` prints nothing, 25 November 2026).

Also rejected: a pidfd-only design (rule 3), and a launcher that holds the namespace and exposes no joinable process
(every exec inside the job builds a joinable memory map). A VM whose monitor never execs job code would close the
join without a second uid. The VM tier is unsupported ([ext-vm-design.md](ext-vm-design.md)) and the invoking user
on this host cannot open `/dev/kvm`, so it is out of scope.

#### Measured 25 November 2026

Host `6.8.0-147-generic`, Yama `ptrace_scope` 1, installed launcher sha256 `3ac27b39...` (installed 6 November),
`FASTENV_HOST_GRANT=1`, ordinary user, advisory tier. The launcher is started through `setsid -f`, so the probing
process is not its ancestor.

| Probe from a same-uid host process | Job payload                    | The job's PID 1 |
| ---------------------------------- | ------------------------------ | --------------- |
| `open` of `ns/user`, then `setns`  | joined, `CapEff 0x1ffffffffff` | EACCES          |
| `PTRACE_ATTACH`                    | returns 0                      | EPERM           |
| `open` of `/proc/<pid>/mem`        | opens                          | EACCES          |

A planning probe of the same day also listed `/proc/<payload>/root`. The tests, all in
`crates/fastenv/tests/grant_host.rs`:

- `grant_host_a_same_uid_process_joining_a_job_namespace` pins the three payload answers. If the kernel refuses any
  of them it fails and says the boundary changed. Pointed at the job's PID 1 it fails with that message and the
  PID 1 answers above, so it reads real kernel answers.
- `grant_host_the_launcher_and_its_pid1_are_unreachable_to_a_same_uid_process` and
  `grant_host_ptrace_attach_during_setup_fails` hold the launcher and its PID 1.
- `grant_host_a_job_cannot_reach_another_jobs_payload`: with job B running, job A's `/proc` lists no process of B,
  opening B's payload `ns/user` from A fails with ENOENT, and A's `PTRACE_ATTACH` of that pid number fails with
  ESRCH.

The boundary: a job is isolated from other jobs and from other host uids, and it is not isolated from processes of
the uid that started it. The other-uid half follows from rules 2 to 4 and is not tested here, because this host has
no second account to test it with. The `fastenv doctor` verb and its advisory `same_uid_job_boundary` exist only in a build
with the cargo feature `redesign-pending` ([architecture.md](architecture.md) section 13).
