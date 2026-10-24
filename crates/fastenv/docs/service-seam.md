# The fastenv service seam

Status: implemented in `crates/fastenv/src/service.rs`. Feature
`fastenv-service-seam`.

Platform and Melt call fastenv through this seam. They link no fastenv crate.
The contract is this document and nothing else, so a caller in any language
can speak it. `scripts/product-deps.toml` gives fastenv and its callers no
link to each other.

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
