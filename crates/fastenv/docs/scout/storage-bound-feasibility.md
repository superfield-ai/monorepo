# Storage Bound Feasibility: Rootless Confinement and Headroom Findings

**Feature:** `fastenv-storage-bound-feasibility` (dev-scout)
**Scout date:** 2026-10-27
**Canonical docs:** `crates/fastenv/docs/prd.md`, `docs/technical/runtime-architecture/04-fastenv-service.md`, `crates/fastenv/docs/service-seam.md`
**Downstream feature:** `fastenv-runtime-storage-quota`

---

## Executive Summary

FastEnv native execution is strictly rootless (OD-5, RL-1 through RL-9). Under
these invariants, FastEnv processes run with a non-zero effective UID, empty
capability sets, no setuid helpers, and no root mode. The existing admission
ledger (`fastenv-runtime-admission-storage`) accounts for storage reservations
and observes volume usage post-facto (`StorageCapability::Observed`). However,
polling cannot stop a hostile writer from overrunning its budget between polling
intervals and exhausting shared storage.

This scout evaluated candidate storage mechanisms under RL-1 through RL-9 to
determine whether and how hard byte and inode confinement can be achieved,
produced actual hostile-writer vs control-plane headroom evidence, verified
defeat behavior, and established the concrete implementation handoff for
`fastenv-runtime-storage-quota`.

---

## 1. Candidate Storage Mechanisms & Capability Matrix

| Mechanism                      | Authority required          | Byte bound          | Inode bound              | Persistence | Volume capability             | Spool capability | Supported under RL-1..RL-9      | Status / Notes                                                                                                                                                                                                                                                                                                        |
| ------------------------------ | --------------------------- | ------------------- | ------------------------ | ----------- | ----------------------------- | ---------------- | ------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Rootless Tmpfs**             | RootlessNative (host grant) | Hard (VFS `size=N`) | Hard (VFS `nr_inodes=N`) | Ephemeral   | Ephemeral scratch / workspace | Bounded spool    | **Yes**                         | Approved for native scratch, task workspace and spool directories. Enforced synchronously by kernel VFS (`ENOSPC`). Zero extra host privilege.                                                                                                                                                                        |
| **Project Quota (`prjquota`)** | ExistingProvisioning        | Hard (kernel quota) | Hard (kernel quota)      | Durable     | Durable retained volume       | Bounded spool    | **Yes (static only)**           | Supported on ext4/xfs partitions mounted with `prjquota`. Directory project ID assignment (`FS_IOC_FSSETXATTR`) is unprivileged. Dynamic quota setting via `quotactl(Q_SETPQUOTA)` requires `CAP_SYS_RESOURCE` on host, so dynamic core quota setting is refused without an optional extension (`fastenv-ext-quota`). |
| **Loopback Image**             | UnsupportedHostPrivilege    | Hard                | Hard                     | Durable     | Durable volume                | Bounded spool    | **No (Rejected)**               | Mounting block device images inside user namespaces requires root authority in standard Linux (not `FS_USERNS_MOUNT`). Violates RL-1, RL-2, RL-3.                                                                                                                                                                     |
| **FUSE Daemon**                | UnsupportedHostPrivilege    | Hard                | Hard                     | Durable     | Durable volume                | Bounded spool    | **No (Rejected)**               | Requires `/dev/fuse` access and privileged daemon setup. Explicitly forbidden by N-2 and scout criteria.                                                                                                                                                                                                              |
| **Observed Polling**           | RootlessNative              | Soft                | Soft                     | Durable     | None                          | Unbounded spool  | **No (Rejected as hard bound)** | Current baseline (`StorageCapability::Observed`). Permits hostile writer to overshoot budget between polling intervals. Cannot protect shared disk or control-plane headroom.                                                                                                                                         |

---

## 2. Distinguishing Provisioning from Privileged Extensions

Under RL-7 and RL-9, native FastEnv requires only the one-time admin host grant
(`fastenv-ns` at `grant::GRANT_PATH` with AppArmor `userns` profile) and zero
host root or privileged helpers at runtime:

1. **Native Rootless Core (Zero new authority):**
   - Uses `RootlessTmpfs` inside the user namespace created by `fastenv-ns`.
   - The user namespace allows `mount -t tmpfs -o size=<bytes>,nr_inodes=<count> tmpfs <target>` without host root or setuid helpers.
   - Provides synchronous hard byte (`size`) and inode (`nr_inodes`) limits. Attempts to exceed limits immediately fail with `ENOSPC`.
   - Suitable for task scratch, compiler/build workspaces, ephemeral state, and capture spools.
   - **Trade-off:** Data is ephemeral and backed by page cache charged to cgroup memory (`memory.current`). Under RL-5 (`memory.swap.max = 0`), tmpfs allocations must be bounded within the memory budget to avoid triggering cgroup OOM.

2. **Existing Filesystem Provisioning (Static Quotas):**
   - Host filesystem formatted with ext4/xfs and mounted with `prjquota`.
   - If the operator pre-provisions static project quota buckets during initial host provisioning, FastEnv can assign project IDs to empty directories via `FS_IOC_FSSETXATTR` unprivileged.
   - Requires no runtime privileges.

3. **Optional Privileged Extension (`fastenv-ext-quota`):**
   - Dynamic per-workload runtime quota allocation via `quotactl(Q_SETPQUOTA, ...)` requires `CAP_SYS_RESOURCE`.
   - Under RL-9, this capability must live exclusively in an optional extension crate (`fastenv-ext-quota`). Native core must never depend on it.

---

## 3. Hostile-Writer vs Control-Plane Headroom Evidence

In a shared storage environment, an adversarial workload attempting to fill the
disk can exhaust bytes and inodes before the control plane can commit journal
records. If the journal cannot persist records (`denial`, `terminal-event`,
`cleanup`, `state-transition`), the service enters `PersistenceFailed`, wedging
the control plane.

The admission domain partitions storage into three explicit pools:
$$\text{Total Capacity} = \text{Control-Plane Reserve} + \text{Cleanup Headroom} + \text{Workload Budget}$$

### Test Scenario Findings (`crates/fastenv/tests/storage_bound_feasibility.rs`)

1. **Simultaneous Byte and Inode Exhaustion (Hard Bound Mode):**
   - Workload limit: 6.0 MiB bytes, 100 inodes.
   - Control-plane reserve: 2.0 MiB, 50 inodes.
   - Cleanup headroom: 2.0 MiB, 50 inodes.
   - Hostile writer attempted 30.0 MiB (5x budget) and 500 files (5x budget).
   - **Result:** Synchronous hard refusal (`ENOSPC`).
     - Bytes written: 6.0 MiB (100% of budget, 0 overshoot).
     - Inodes created: 96 (bounded by byte chunk exhaustion).
   - **Control-plane verification:** Control plane journal successfully wrote commit records into its reserve without error.
   - **Unrelated small work:** Independent benign task allocated scratch and completed successfully without starvation.
   - **Cleanup:** Hostile files were removed and storage usage returned to 0 B and 0 inodes.

2. **Defeat Run (Observed Polling Defeat):**
   - Hard bounds were removed while still advertising hard storage capability, falling back to periodic observation.
   - Workload limit: 1.0 MiB bytes, 60 inodes.
   - Hostile writer wrote 1.5 MiB across 12 files between observation points.
   - **Result:** The hostile writer exceeded the declared byte budget by 50% without receiving an error at write time.
   - Polling detected `over_bytes: true` only after the disk overrun had already occurred.
   - In an unpartitioned storage pool, this overrun encroaches on the control plane's journal reserve and cleanup headroom, proving why observed polling cannot pass for hostile-writer profiles.

---

## 4. Restart and Recovery Behavior

1. **Ephemeral Scratch (`RootlessTmpfs`):**
   - Scratch directories are tied to container/namespace lifecycle.
   - On daemon restart or process termination, unmounted tmpfs instances are discarded by the kernel.
   - Fresh launches allocate clean bounded scratch instances with 0 B / 0 inode baseline.
   - Unsaved hostile data does not persist and cannot leak into subsequent incarnations.

2. **Durable Volumes (`ProjectQuota`):**
   - Files persist on the underlying ext4/xfs storage.
   - Fenced exclusive-writer ownership (compare-and-swap on generation in `fastenv::quota::volume`) prevents concurrent mutation across restarts.

---

## 5. Concrete Implementation Handoff for `fastenv-runtime-storage-quota`

The downstream feature `fastenv-runtime-storage-quota` must implement the
following contract based on this scout's findings:

1. **Scratch & Spool Layer:**
   - Wire `fastenv-ns` to mount a dedicated bounded `tmpfs` for ephemeral workspace and scratch paths using `-o size=<bytes>,nr_inodes=<count>` whenever a workload requests a hard scratch bound.
   - Ensure the declared tmpfs byte size is accounted against the workload's memory reservation if swap is disabled (`RL-5`).

2. **Storage Capability & Admission Reporting:**
   - Keep `StorageCapability::Observed` as the default for unadorned directory trees.
   - Advertise `StorageCapability::Hard` only when running under verified bounded storage (`RootlessTmpfs` for scratch/spool, or verified `ProjectQuota` partition).
   - Continue refusing `DiskGuarantee::Hard` when only `StorageCapability::Observed` is available (`AdmissionError::UnsupportedDiskGuarantee`, missing capability `disk:hard`).

3. **Strict Profile Rejection:**
   - Refuse profiles requiring FUSE (`N-2`) or host root (`RL-1`).
   - Keep any dynamic `quotactl` management strictly isolated in `fastenv-ext-quota`.
