# CI cost accounting for the distributed fleet

## Purpose

Distributed CI needs two facts before it can place work honestly: what a step
usually occupies, and what each candidate node can supply. This document is
the profiling contract for the first half. It measures only; admission control
and fleet placement consume these records in later features.

The unit of identity is `(workflow, workflow_hash, step, image)`. A sha and a
feature id are intentionally absent, so observations survive the feature that
produced them. The workflow hash changes with the executed step and its
declared environment/Docker arguments. A `dockerfile:` image is resolved to
its content-derived tag before it enters the key. Cost logs remain node-local,
so two hardware classes do not silently pool raw counters.

## Measurement boundary

Every authored `run:` command reaches `forge_ci::exec::run_commands_env`.
Confined steps run one command-container at a time. For each container the
executor:

1. gives it a unique `forgectl.cost.run=<token>` label and omits `--rm`;
2. runs a fixed shell epilogue after the authored command, even on non-zero
   exit;
3. reads final CPU usage and peak memory from that container's cgroup;
4. asks Docker for `SizeRw` while the stopped container still exists;
5. removes the container before returning the slot.

Stopped labeled containers left by an interrupted earlier process are swept
before the next measured command. Active labeled containers are never swept:
another slot can own one. A removal failure is surfaced in stderr and leaves
the label available for the later sweep.

The cgroup sources are:

- v2 CPU: `/sys/fs/cgroup/cpu.stat`, field `usage_usec`;
- v1 CPU: `cpuacct.usage` under either `cpuacct/` or the common
  `cpu,cpuacct/` combined mount, converted from nanoseconds to microseconds;
- v2 memory: `/sys/fs/cgroup/memory.peak`;
- v1 memory: `/sys/fs/cgroup/memory/memory.max_usage_in_bytes`.

These are read inside the container's cgroup namespace. No host `/proc`
sampling is used, so a neighboring job cannot be charged to this one. If a
file, field, storage-driver size, or whole container is unavailable, that
measurement is `null`. Missing is never converted to numeric zero.

Worktree disk is the positive growth in allocated filesystem blocks beneath
the one bind-mounted worktree, measured before and after the whole step.
Container disk is the sum of Docker `SizeRw` readings. Total disk is known only
when both components are known. Deletions are not treated as negative cost:
this metric answers how many new bytes the run left behind.

For a list of commands, the step sample is aggregated as follows:

| Measurement | Step aggregation |
|---|---|
| wall time | monotonic elapsed time across execution and container cleanup |
| CPU time | sum of final per-container cgroup usage |
| average CPU occupancy | summed CPU time divided by step wall time, in millicores |
| peak memory | greatest per-container cgroup peak |
| worktree disk | one after-minus-before positive-growth reading |
| container disk | sum of per-container writable-layer sizes |

The baseline and final filesystem walks are profiling overhead and are outside
the wall interval. An unconfined library call records wall/worktree values and
leaves container-only values unknown; `run-ci` and `ci-exec` themselves refuse
to run without confinement.

## CPU across heterogeneous nodes

Raw CPU microseconds are retained for audit, not treated as a universal work
unit. A CPU-second, cycle, instruction, clock frequency, or logical core does
not imply equal completed work across ARM/x86, microarchitectures, VM types,
or throttling policies.

The cross-node work unit is instead one successful execution of the exact
keyed CI step. `forgectl ci cost` derives two different CPU views:

- average millicores is the observed node-local occupancy used to decide how
  many similar jobs fit concurrently on that node;
- successful steps per CPU-hour is workload-normalized efficiency, allowing
  two nodes that have both executed the same key to be compared.

Neither number licenses copying a sample from one hardware class to an unseen
class. Fleet placement must use destination-local history (or an explicitly
calibrated hardware class). This is deliberate: a synthetic benchmark can be
portable yet still predict a compiler/test workload poorly. The CI step is the
reference workload that actually matters.

## Storage and estimates

Each completed run appends one versioned, self-contained `kind: "ci_cost"`
event to its existing file under:

```text
<state>/<repo>/logs/ci/<YYYY>/<MM>/<DD>/<run-id>.jsonl
```

The event carries `format_version`, the full key, the success/failure
conclusion, and nullable measurements. Keeping the verdict and key on the same
line avoids a join to `run_start`. Existing whole-day compression and
retention therefore apply without another store or cleanup policy. Cost never
enters plan YAML or shared result records.

`forgectl ci cost <step>` scans retained plain and gzip logs, groups by the
full key, and reports sample count, median, and nearest-rank p90. Nulls are
excluded per metric and have their own smaller sample count. Successful-step
CPU efficiency excludes red runs because fail-fast work is not one completed
reference step. An unseen step prints `no data`; malformed or unsupported cost
records make the answer partial/failing rather than masquerading as no data.

## Relationship to fleet placement

The next scheduling layer can publish each node's local estimate beside its
available CPU/memory/disk capacity. Placement should use p90 occupancy/peaks
for safety, sample count as confidence, and the exact workflow/image key as a
cache boundary. It must not average raw CPU time across nodes. When a node has
no local or calibrated-class sample, the correct estimate is unknown and the
policy must decide how cautiously to probe; this profiler never invents a
default.
