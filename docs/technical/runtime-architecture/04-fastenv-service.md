# 4. The fastenv service

## Responsibility

One service per trust domain admits images, reserves resources, starts supported OCI workloads, and supervises their complete lifecycle. It provides bounded, authorized operations over a Unix socket. It keeps unpacked layers shared within the domain and uses copy-on-write workspaces. Those mechanisms are intended to reduce cost; chapter 11 measures the result. The extended service described here is proposed, while today's smaller `fork`/`exec` seam already exists. Implementation state: `fastenv-wire-lifecycle-server` serves a bounded subset of version 1 — `capabilities`, `create`, `prepare`, `activate`, `status`, `operation`, `stop` and `remove` — on the real socket behind the socket grant, with the durable journal, the admission ledger, a real `inc-<id>` cgroup, the prepare barrier and restart reconciliation. `credentials.mode` is `none` only. Every other operation here has no server and is refused by field with the capability it lacks. `crates/fastenv/docs/service-seam.md` ("The version 1 lifecycle server, as implemented") says exactly what ran, what is a fixture, and what is not claimed.

## Protocol and identities

The versioned protocol uses bounded JSON lines. A connection negotiates a supported major version before sending operations. Unknown versions or fields are refused; old clients cannot accidentally omit new authority fields. Version 1 of the extended contract is a new negotiated interface, not an implicit reinterpretation of today's unversioned requests. Its initial bounds are 1 MiB per request, 64 control connections per principal, and 16 log/event streams per principal; operator policy can lower them. Oversize frames are rejected before allocation beyond the bound.

Every mutation has a caller-generated request UUID and a canonical request digest. Service identity is `(principal_id, deployment_id, service_id)`; names are labels. A deployment has a monotonically increasing generation, and each process start gets a fresh incarnation UUID. Every mutation of an existing process names the incarnation and expected generation. Queue task IDs and claim tokens remain separate identifiers.

The service journals accepted operation intent and resource reservations before a side effect, then journals the result before replying. The same request ID and body returns the stored result or operation state; a changed body is refused. Request IDs belong to a durable client session, with a default 24-hour retry window. The server rejects every request from an expired session, including unseen IDs. Session closure is durable; an old operation cannot be retried under a new session as though its uncertain effect were new. Clients must resolve an uncertain operation or explicitly abandon it with an audited application decision. Terminal results remain queryable for at least the retry window; live or uncertain operations are retained until reconciled.

`exec` and `signal` are not inherently idempotent. A crash between an external side effect and its result record can leave an operation `Unknown`. Such an operation is never automatically re-executed. This contract prevents retry-induced execution, not duplicate business effects across independently issued commands.

## Operations

| Operation                                                   | Contract                                                                                                                                                        |
| ----------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `capabilities`                                              | Supported protocol, provider/tier/profile, bounds, and refusal fields                                                                                           |
| `pull`                                                      | Repository plus manifest digest, authenticated grant, and expansion budget; authorize before cache or registry access                                           |
| `create`                                                    | Reserve an immutable service generation, image, volumes, endpoint names, limits, credential mode, and activation requirements; return resolved identity mapping |
| `bind_resource`                                             | Attach an admitted mount/proxy capability to a declared slot while created; freeze attachments before prepare                                                   |
| `acquire_controller`, `renew_controller`, `reserve_replica` | Enforce deployment epochs and atomic capacity reservations from chapter 6                                                                                       |
| `attest`                                                    | Read prepared/running incarnation evidence for an enrolled lifecycle watcher; no launch, secret or exec authority                                               |
| `prepare`                                                   | Allocate a new incarnation and launch a trusted entry barrier with the sandbox installed; no application or pre-start code runs yet                             |
| `activate`                                                  | Release that incarnation's entry barrier after all required bindings are acknowledged; success means the entrypoint exec was observed, not readiness            |
| `operation`                                                 | Query a request ID as pending, succeeded, failed, or unknown                                                                                                    |
| `replace`                                                   | Compare-and-swap the desired service generation; allocate a separate immutable spec; never mutate a running incarnation                                         |
| `stop`, `signal`, `exec`                                    | Target an exact incarnation and controller generation; stop drains, then kills its entire cgroup after the grace                                                |
| `status`, `list`, `adopt`                                   | Authorized snapshot, with revision/event cursor, health and identity; adoption never guesses from a name                                                        |
| `events`                                                    | Authorized durable stream from a cursor, at-least-once delivery, explicit gap on retention loss                                                                 |
| `logs`                                                      | Redacted stream addressed by incarnation, log segment, and byte offset; rotation produces explicit boundaries/gaps                                              |
| `remove`                                                    | Remove a stopped, reconciled generation after releasing attachments; reject running or uncertain ownership                                                      |
| `gc`                                                        | Operator-scoped collection of unpinned content and expired terminal records                                                                                     |
| `fork`, `diff`, `du`                                        | Workspace operations with the same caller scope, request identity, and aggregate accounting                                                                     |

There is no caller-supplied host command. Legacy `post_exit` is refused. Cleanup is a service-owned state machine with fixed actions: deny activation, terminate the cgroup, detach volumes and mounts, close relays, release reservations, and record outcomes. Caller-supplied pre-start commands run only after activation requirements are satisfied, inside the sandbox with the workload's limits and authority. Their failure prevents the main entrypoint and initiates cleanup.

## State and recovery

```text
created -> preparing -> prepared -> activating -> running -> stopping -> exited -> removed
                       |               |             |
                       +---- failed / uncertain ----+
```

Health (`starting`, `healthy`, `unhealthy`) is orthogonal to lifecycle. A service can be running but unhealthy. Replacing a service creates a new generation; rollout policy in Melt determines when to stop the previous one. A stopped generation may prepare another incarnation, which requires fresh activation evidence and a fresh credential session.

The journal is append-only, checksummed, and fsynced at intent/result and authorization boundaries. Atomic snapshots compact only committed records; recovery ignores an incomplete final record and refuses a corrupt history. Disk space is reserved for terminal events, denial records, and cleanup intent before admission. If persistence fails, new work and activation stop; killing unsafe work remains allowed and its outcome is reported as not yet durable until reconciled.

A launcher creates processes inside a previously reserved cgroup and holds the entry barrier until its boot ID, PID/start time, cgroup identity, and request/incarnation binding are durable. On daemon restart, reserved cgroups are enumerated, recorded identities are verified and pinned with pidfds, and unmatched prepared processes are killed without releasing their barrier. Processes that were already activated may be adopted. A reused PID is never signalled. An exit missed while the daemon was down is `Exit::Unobserved`, following Melt's existing recovery contract, not an invented exit code. Wall-clock deadlines are enrolled with the independent domain watchdog before job activation and survive serving-process restart; a host reboot terminates its old incarnations and requires fresh activation. The daemon and watchdog acknowledge deadline enrollment durably before accepting a timed job. Losing either acknowledgment leaves the job behind its barrier for cleanup. A serving-process failure cannot silently disable the deadline; loss of all supervision is reported as an availability failure as described in chapter 3.

Events are journal-derived, carry a domain sequence number and incarnation, and are replayable for at least 24 hours, subject to the reserved event budget. Live and unresolved terminal states are not discarded with stream history. A subscriber lagging past retention gets `gap { snapshot_revision, earliest_cursor }`, then reconciles a snapshot and resumes. A slow consumer cannot block process supervision. Clients persist their cursor only after applying the event durably; duplicate delivery must be harmless. Credential cleanup never relies solely on receiving `exited` (chapter 7).

## Service specification

An abbreviated spec is below. IDs are opaque identifiers allocated under the authenticated principal. The digest is illustrative; admission requires a full valid digest.

```json
{
  "protocol": 1,
  "request_id": "b827906d-b0cd-493d-a436-1e307de05c64",
  "op": "create",
  "deployment_id": "shop",
  "service_id": "render",
  "generation": 1,
  "image": { "repository": "acme/render", "digest": "sha256:<64 hex>" },
  "command": ["/usr/bin/render"],
  "env": { "RUST_LOG": "info" },
  "files": [{ "mount_id": "config-17", "target": "/app/config.json" }],
  "volumes": [
    {
      "volume_id": "data-17",
      "target": "/var/lib/render",
      "access": "exclusive-write"
    }
  ],
  "network": { "egress": ["queue-api", "collector"], "ingress": [] },
  "limits": {
    "memory_bytes": 536870912,
    "cpus": 2.0,
    "pids": 256,
    "disk_bytes": 1073741824,
    "wall_clock_secs": 0
  },
  "health": {
    "kind": "tcp",
    "port": 8080,
    "interval_secs": 5,
    "grace_secs": 30
  },
  "tier": "grant",
  "profile": "native-worker",
  "credentials": { "mode": "none" },
  "telemetry": {
    "collector_id": "collector",
    "traceparent": "00-<trace>-<span>-01"
  }
}
```

Targets are container paths. Host files, sockets, and mounts live under approved XDG roots and are represented by registered mount IDs. Registration resolves paths beneath an authorized directory using descriptor-relative, no-symlink traversal and pins the object; no request can smuggle a different host object through a later path replacement. Mounts default read-only. Reserved trace/identity variables are injected from verified configuration, and conflicting user env entries are refused. No ambient host or unapproved image environment is inherited.

A zero wall-clock limit means a service rather than a timed job; it does not mean an infinite credential lease. A `credentials.mode: none` workload uses the same prepare/activate path but needs no CCSD binding. Preparation expires after 30 seconds by default and releases its reservation after cleanup; the grant may permit a larger bounded timeout.

A `tcp` or `http` `readiness` probe may carry `deadline_secs`, the seconds `activate` waits for that service to answer. It is left out of the serialised spec when unset, so the spec digest of a service without it does not change. Without it the daemon waits its default of 10 s (`readiness_wait_ms`). A deadline of 0 reads as none. The maximum is 600 s, and a larger value is refused at admission by name (`readiness.deadline_secs`). `melt deploy` always sends its `health.deadline_secs` (default 30). Feature `melt-deploy-carries-health-deadline-to-fastenv`.

## Admission and quotas

Implementation state: the reservation ledger, volume registry and cgroup limit semantics below are implemented as libraries by `fastenv-runtime-admission-storage`, with no hard disk bound. The version 1 lifecycle server's `prepare` takes the workload reservation through the ledger and `stop`/`remove` release it; the volume registry is still called by no server. The controller lease, its fenced epochs and the replica reservations of chapter 6 are implemented by `fastenv-controller-reservations` (`crates/fastenv/src/reservations.rs`) and served on the same version 1 connection; a replica reservation and `prepare`'s workload reservation are two separate charges until the scheduler integration joins them. `crates/fastenv/docs/service-seam.md` ("Admission and volumes, as implemented") says exactly what ran and what is simulated.

Reservations are atomic across concurrent clients, counted for prepared, starting, running, and stopping incarnations, and charged to the entire grant ancestry. A child cannot create extra capacity by delegation. The domain reserves control-plane memory and disk before admitting workloads. Each grant bounds total requested memory/CPU, live processes, prepared containers, pull concurrency, expanded image bytes, writable bytes, retained logs, records, streams, connections, and network buffers. A refusal identifies the exhausted budget. No admission succeeds when required cgroup controllers or storage enforcement are absent.

| Resource      | Enforcement and observed result                                                                                       |
| ------------- | --------------------------------------------------------------------------------------------------------------------- |
| Memory        | `memory.max`, swap zero, group OOM policy; OOM terminates the workload group and records the cause                    |
| CPU bandwidth | `cpu.max` throttles; it does not kill on a quota-period boundary                                                      |
| PID count     | Kernel refuses excess creation; report the event without inventing a container exit                                   |
| Job deadline  | Persisted wall-clock deadline; stop/kill the whole cgroup on expiry                                                   |
| Disk          | Explicit `hard` or `observed` capability; observed usage polling has declared overshoot and never claims a hard bound |
| Logs/events   | Reserved bounded storage, rotation and gaps; monitoring guarantees in chapter 8 govern fail-closed cases              |

Native core currently has no proven hard disk quota. Profiles requiring a hostile writer to be unable to fill the shared disk require a quota extension or dedicated bounded filesystem before admission. Merely polling every few milliseconds is not enough. Image extraction is bounded by expanded bytes, file count and time, validates archive paths and links, and stages data outside published layers until integrity checks pass.

Volumes have an owner principal, durable ID, byte/inode budget, attachment generation, and retain/delete policy. Only explicitly shared read-only volumes may cross service scopes. `exclusive-write` attachment is compare-and-swap fenced; the old incarnation must be stopped and detached before a replacement writes. Multiwriter volumes are unsupported initially. Removing a service never implicitly deletes retained data. Rollback restores images and configuration, not prior database contents; schema/data policy remains the existing master-seed and offline-worker policy.

## Registry and cache

The node registry remains the compressed blob store. Every pull names a repository and manifest digest and checks both the caller's digest grant and registry repository reachability, including on a cache hit. For local reads a checked registry API returns authorized descriptors; reading an arbitrary `blobs/sha256/<hex>` path is forbidden. HTTP and local access use the same policy evaluator and policy revision. Offline cached use requires an explicit unexpired offline authorization; an unavailable authorizer is not permission.

Layer publication is atomic after hash and safe-unpack checks. Expanded trees have a verified manifest of content and metadata, are immutable to workloads, and are checked before use if their integrity cannot be established. The daemon and operator identity remain trusted; same-uid host compromise is outside the isolation claim. Launch atomically pins layers before GC can select them; active, prepared, retained-volume, and rollback references remain pinned. GC deletes only unreferenced objects and journals its progress for restart. Decompression and disk consumption are charged before publication, even for a digest already known elsewhere.

## Migration boundary

Move reusable launcher, image, health, and sampler code from Melt with its applicable tests. Do not activate its root tier, ambient network behavior, or unsupported user mappings in native core. `testpg`, `testmail`, and `testrt` remain Melt clients. Chapter 12 gates each client's switch on actual compatibility and recovery evidence before deleting its old path.
