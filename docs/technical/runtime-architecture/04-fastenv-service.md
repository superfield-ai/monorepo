# 4. The fastenv service

## In one hundred words

fastenv is Superfield's container runtime. It starts any OCI image by digest, verified blob by blob, on a stock Linux host. One service per trust domain owns the layer store, launches containers with namespaces, cgroups, and an overlay root, enforces memory, CPU, disk, pid, and wall-clock limits, and reports state over a unix socket in JSON lines. It forks a warm workspace from a prepared base, so a start costs milliseconds, not an image unpack. It has no daemon that holds root. One admin grant per host gives it real isolation. Melt links its library. ctl and Platform speak its socket.

## Core features

1. **Images.** Pull by digest only, from the node registry. Tags are refused everywhere. Every blob is hashed on read. One layer store per trust domain, with each layer unpacked once into `layers/<hex>/`.
2. **Launch.** Namespaces, cgroups v2, an overlay root, seccomp, Landlock. No `crun`, no Docker. Three tiers, named in every record (chapter 3).
3. **Workspaces.** Fork a prepared base with copy-on-write. `diff` and `du` on the result. A job starts from a warm tree instead of a fresh unpack.
4. **Limits.** Memory with swap at zero, CPU, disk, pids, wall clock. Over a limit means stopped, and the record says which limit.
5. **Service seam.** A unix socket, mode 0600, JSON lines. Any language can speak it. The `fastenv` library wraps it in a typed Rust client, `fastenv::Backend`, with an optional Docker backend behind the `docker` feature.
6. **Hooks.** Files mounted read-only before start, named env, a command inside the container before the entrypoint, a command on the host after exit. The hooks are how callers fuse credentials and telemetry without fastenv knowing what they are.
7. **Events and logs.** A subscription stream of lifecycle events, and a log stream from an offset.
8. **Identity.** Every connection carries a caller identity, and every request is checked against that caller's grant (chapter 9).

## The seam contract

Same transport as today's seam. One JSON line per request, one per reply, in order. `exec` blocks its connection until the command ends, so a caller opens one connection per `exec`. Every operation is idempotent on its name: sending `create` twice with the same name and the same body is one create, and a different body is refused.

Replies keep today's shape and kinds: `bad_request`, `refused`, `not_found`, `failed`.

### Operations

| Op                   | What it does                                                                                                                                                                                                                                      |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `pull`               | fetch a digest from the node registry into the store, verify every blob, reply with the resolved manifest. When the registry's blob directory is on the same node, read it by path instead of over HTTP                                           |
| `create`             | define a service: name, digest, command, env, read-only files, volumes, network policy, limits, health probe, tier wanted, hooks, resource attributes for telemetry, OTLP endpoint, `traceparent`. Replies with the uid the container will run as |
| `start`              | start a created service. Replies when PID 1 has `execve`d                                                                                                                                                                                         |
| `stop`               | send `SIGTERM`, wait the spec's grace, then `SIGKILL`. Delete the tmpfs mounts                                                                                                                                                                    |
| `signal`             | send a named signal                                                                                                                                                                                                                               |
| `status`             | state, PID, tier, cgroup usage, last health result, start timestamp, trace id                                                                                                                                                                     |
| `logs`               | stream from the service's log file from an offset, scrubbed                                                                                                                                                                                       |
| `exec`               | run a command inside a running service, as today's `exec` does in a fork                                                                                                                                                                          |
| `events`             | a subscription: `started`, `healthy`, `unhealthy`, `exited` with code, `killed` with the limit name. `started` carries container id, host pid, uid, cgroup path, digest                                                                           |
| `gc`                 | drop layers no service names and no record pins                                                                                                                                                                                                   |
| `fork`, `diff`, `du` | unchanged, for agent workspaces                                                                                                                                                                                                                   |

`create` accepts any digest the store holds, not only agent CLI images.

### The `create` body

```json
{
  "op": "create",
  "name": "render-1",
  "digest": "sha256:...",
  "command": ["/usr/bin/render"],
  "env": { "RUST_LOG": "info" },
  "files": [
    { "source": "/run/ccsd/leases/abc/key", "target": "/run/secrets/key" }
  ],
  "volumes": [{ "name": "data", "target": "/var/lib/render" }],
  "network": { "egress": ["collector"] },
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
  "hooks": { "pre_start": [], "post_exit": [] },
  "telemetry": {
    "endpoint": "http://collector:4318",
    "traceparent": "00-...-...-01",
    "resource": {
      "tenant.id": "acme",
      "project": "shop",
      "service.name": "render",
      "deployment.id": "d-42"
    }
  }
}
```

`wall_clock_secs: 0` means a long-lived service. Any other value is a job that is killed at the limit, as fastenv jobs are today.

`network.egress` names destinations the service may reach. `collector` is a symbolic name the service resolves to the domain's OTLP endpoint. The default is `["collector"]` and nothing else (chapter 8). An empty list is loopback only.

### Hooks

The service does not know what telemetry or credentials are. It runs what `create` names. `files` are bind-mounted read-only before start. `env` is set and nothing else is inherited. `pre_start` commands run inside the container before the entrypoint, under the same limits. `post_exit` commands run on the host side after exit, as the caller's uid, with the exit record on stdin. The caller fills these from its own crates. The seam stays small.

## The image store and the node registry

The store stays split on purpose. ctl's node registry (`ctl/crates/oci`) is the blob store with access rules that decide which repository may serve which digest. The fastenv service keeps only unpacked layers, which overlay needs on disk anyway. When both sit on one node, `pull` reads the registry's `blobs/sha256/<hex>` by path, so no compressed blob is stored twice. When the registry is off, the service uses a digest already in its store and refuses any other by name, as fastenv does today.

## What moves from melt-runtime

The launcher (`launch.rs`, `rootless.rs`, `unpriv.rs`, `landlock.rs`, `retarget.rs`, `translate.rs`, `seccomp*.rs`, `users.rs`, `net.rs`, `cgroup.rs`), the image store and unpack (`store.rs`, `registry.rs`, `unpack.rs`, `reference.rs`), the health probe (`health.rs`), and the cgroup sampler (`usage.rs`). About 15k lines, with their tests. `testpg`, `testmail`, and `testrt` stay in melt and move onto the provider.

## Where this chapter's facts will live

The seam contract goes into `crates/fastenv/docs/service-seam.md` when the seam feature is filed. The tiers go into `crates/fastenv/docs/redesign-architecture.md` section 3. This chapter then points there.
