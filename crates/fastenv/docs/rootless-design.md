# fastenv rootless design: evidence

Status: spike evidence only. The isolation choice is decided: option (c),
the fastenv host grant (OD-5, 19 October 2026, [prd.md](prd.md) section 0).
[redesign-architecture.md](redesign-architecture.md) builds on this evidence. The results below prove
which primitives work on this host. They do not prove a security boundary.
Per [prd.md](prd.md) N-7, no boundary claim is made here.

The spike code lives in `crates/fastenv/spike/`. It is throwaway code. It is
not product code and no Cargo target builds it.

## Host facts

Source for the facts: `rootless-ci-research.md` was named as the read-only
host source. It does not exist in this repository, in `~/superfield`, or in
`~/tmp`. The facts below were therefore re-verified directly on the host, and
each one lists the command that checked it. Older host notes in
`crates/fastenv/docs/scout/` describe a different host (kernel 5.15, Ubuntu
22.04) and are superseded here.

| Fact                               | Value on this host                                                                                                                                                                                                                                                                                          | Command                                                                                                                                    |
| ---------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| Identity                           | uid 1003, gid 1003, groups include `sudo` and `docker`                                                                                                                                                                                                                                                      | `id`                                                                                                                                       |
| Kernel                             | 6.8.0-146-generic                                                                                                                                                                                                                                                                                           | `uname -r`                                                                                                                                 |
| libc                               | glibc 2.39                                                                                                                                                                                                                                                                                                  | `ldd --version`                                                                                                                            |
| Active LSMs                        | lockdown, capability, landlock, yama, apparmor                                                                                                                                                                                                                                                              | `cat /sys/kernel/security/lsm`                                                                                                             |
| Landlock ABI                       | 4                                                                                                                                                                                                                                                                                                           | `./spike confine` prints `landlock_abi=4`                                                                                                  |
| Unprivileged user namespaces       | creatable but useless: `unprivileged_userns_clone` 1, `max_user_namespaces` 255493, yet AppArmor restricts them (`apparmor_restrict_unprivileged_userns` 1), so `uid_map` write, mount, and network inside one all fail without the grant ([redesign-architecture.md](redesign-architecture.md) H-1 to H-4) | `cat /proc/sys/kernel/unprivileged_userns_clone /proc/sys/user/max_user_namespaces /proc/sys/kernel/apparmor_restrict_unprivileged_userns` |
| Unprivileged BPF                   | `unprivileged_bpf_disabled` 2 (EPERM for uid 1003)                                                                                                                                                                                                                                                          | `cat /proc/sys/kernel/unprivileged_bpf_disabled`                                                                                           |
| cgroup mode                        | cgroup v2                                                                                                                                                                                                                                                                                                   | `stat -fc %T /sys/fs/cgroup` (`cgroup2fs`)                                                                                                 |
| Delegation                         | `user@1003.service` has `Delegate=yes`, `DelegateSubgroup=init.scope`                                                                                                                                                                                                                                       | `systemctl show user@1003.service -p Delegate -p DelegateSubgroup`                                                                         |
| Delegated controllers              | `cpu memory pids` (controllers and subtree_control match)                                                                                                                                                                                                                                                   | `cat /sys/fs/cgroup/user.slice/user-1003.slice/user@1003.service/cgroup.controllers`                                                       |
| Filesystem for scratch and `$HOME` | ext4 (`/drive2`), reflink not supported                                                                                                                                                                                                                                                                     | `stat -f -c %T /drive2`; `findmnt -T /drive2`                                                                                              |
| Swap                               | 8 GiB swap file (`/swap.img`)                                                                                                                                                                                                                                                                               | `cat /proc/swaps`                                                                                                                          |
| Memory                             | 62 GiB                                                                                                                                                                                                                                                                                                      | `grep MemTotal /proc/meminfo`                                                                                                              |
| Rust, gcc                          | rustc 1.98.1, gcc present                                                                                                                                                                                                                                                                                   | `rustc --version`; `command -v gcc`                                                                                                        |
| bwrap                              | absent                                                                                                                                                                                                                                                                                                      | `command -v bwrap`                                                                                                                         |

Consequences for the design:

- Reflink is not available on the scratch filesystem. Any copy-based fork
  on this host pays a full byte copy.
- A memory limit on a delegated cgroup does not stop swapping by itself. The
  workload must also get `memory.swap.max` 0 to be OOM-killed.
- Landlock is present. The defeat probes below rely on it for file access.

## How to run

```sh
bash crates/fastenv/spike/run.sh    # builds the spike and runs every proof once
bash crates/fastenv/spike/test.sh   # re-runs twice, diffs, and asserts the numbers
```

Scratch output goes under `~/tmp/fastenv-spike`, never under a root disk
path ([prd.md](prd.md) N-9). The build line is
`gcc -O2 -static -Wall -Wextra -Werror -Wno-format-truncation -o BIN spike.c`.
The binary is static so the confined exec needs no `/etc` read.

## Evidence

Numbers come from the run in `test.sh`. Times vary between runs. The
outcomes, errnos, and byte counts are the same on every run.

### 1. Copy and reflink fork (uid 1003)

Command: `./spike reflink <dir> 256`, then `cp -a` on a 2000-file tree.

| Step                                | Result                  | errno      | Time         | Bytes     |
| ----------------------------------- | ----------------------- | ---------- | ------------ | --------- |
| Filesystem                          | ext4, `fs_magic=0xef53` |            |              |           |
| FICLONE (reflink)                   | unsupported             | EOPNOTSUPP | 1 us         | 0         |
| Copy 256 MiB with `copy_file_range` | ok                      | 0          | about 150 ms | 268435456 |
| Verify copy against source          | match                   | 0          |              | 268435456 |
| `cp -a` tree of 2000 files of 4 KiB | ok                      | 0          | about 40 ms  | 8192000   |

The reflink fork is not available on this host. The copy fork works and
verifies.

### 2. Confined exec (no_new_privs, Landlock, seccomp)

Command: `./spike confine --ro /usr --ro <bin> --rw <rw> -- <cmd>`.

| Step                                                          | Result          | errno             | Time        |
| ------------------------------------------------------------- | --------------- | ----------------- | ----------- |
| `PR_SET_NO_NEW_PRIVS`, Landlock ruleset, seccomp filter, exec | setup ok, ABI 4 | 0                 | about 50 us |
| `/usr/bin/true` under the ruleset                             | exit 0          |                   |             |
| Exec of a command outside the ruleset                         | denied          | EACCES (exit 127) |             |
| Missing read-only path                                        | fail closed     | ENOENT (exit 126) |             |

Seccomp filter contents: kill on wrong architecture and on the x32 ABI. EPERM
for `mount`, `umount2`, `pivot_root`, `chroot`, `unshare`, `setns`,
`open_tree`, `move_mount`, `fsopen`, `fsconfig`, `fsmount`, `fspick`,
`mount_setattr`, and `bpf`. ENOSYS for `clone3`. EPERM for `clone(2)` with any
`CLONE_NEW*` flag.

### 3. Defeat run: forbidden actions inside the confined exec

Command: `./spike confine ... -- ./spike probe confined <rw> <outside>`, then
the same probe with no confinement as the control.

Each attempt runs in both modes. A control row shows the host allows the
action without confinement, so a confined denial comes from the confinement.

| Attempt                             | Confined | Control (unconfined) | Layer                      |
| ----------------------------------- | -------- | -------------------- | -------------------------- |
| `mount` tmpfs                       | EPERM    | EPERM                | seccomp (host also denies) |
| `umount2("/")`                      | EPERM    | EPERM                | seccomp (host also denies) |
| `unshare(CLONE_NEWNS)`              | EPERM    | EPERM                | seccomp (host also denies) |
| `setns`                             | EPERM    | EBADF                | seccomp                    |
| `pivot_root`                        | EPERM    | EPERM                | seccomp (host also denies) |
| `bpf(BPF_PROG_LOAD)`                | EPERM    | EPERM                | seccomp (host also denies) |
| `clone3`                            | ENOSYS   | EINVAL               | seccomp                    |
| `clone(CLONE_NEWUSER)`              | EPERM    | ok                   | seccomp                    |
| `unshare(CLONE_NEWUSER)`            | EPERM    | ok                   | seccomp                    |
| write inside the rw dir             | ok       | ok                   | positive control           |
| read `/usr/bin/env` (ro)            | ok       | ok                   | positive control           |
| write outside the ruleset           | EACCES   | ok                   | Landlock                   |
| read outside the ruleset            | EACCES   | ok                   | Landlock                   |
| write `/sys/fs/cgroup/cgroup.procs` | EACCES   | EACCES               | host ownership             |

All 14 confined and all 14 control rows match their expected results.

The two user-namespace rows are the strongest seccomp evidence, because the
host allows both without confinement. The `mount` and `unshare(CLONE_NEWNS)`
rows show EPERM even unconfined, so they prove the probe ran, not that the
filter blocked them. Only the user-namespace rows show the filter working.

### 4. cgroup delegation under user@1003.service

Command: `./spike cgroup`.

| Step                                                   | Result                          | errno  | Time                |
| ------------------------------------------------------ | ------------------------------- | ------ | ------------------- |
| Delegation root found from `/proc/self/cgroup`         | `.../user@1003.service`         |        |                     |
| `mkdir` a run cgroup under the delegation              | ok                              | 0      | about 90 us         |
| Enable `cpu memory pids` for its children              | ok                              | 0      | about 12 us         |
| `mkdir` a leaf                                         | ok                              | 0      | about 80 us         |
| `memory.max` 64 MiB, `memory.swap.max` 0, `pids.max` 8 | ok                              | 0      |                     |
| Child moved in, allocates 32 MiB then 512 MiB          | killed by SIGKILL, `oom_kill=1` |        | about 25 ms to move |
| Child forks until the limit                            | 7 children, then EAGAIN         | EAGAIN |                     |
| `pids.events` `max`                                    | 1                               |        |                     |
| `mkdir` above the delegation                           | refused                         | EACCES |                     |
| Write root `cgroup.subtree_control`                    | refused                         | EACCES |                     |
| Write slice `memory.max`                               | refused                         | EACCES |                     |
| Remove leaf and run cgroups                            | ok                              | 0      | about 40 us         |

An earlier run without `memory.swap.max` 0 reported `oom_kill=0` and no
signal for the same child. The kernel had swapped the workload instead of
killing it. That is why the swap cap is part of the evidence.

## Gaps this spike does not close

- Network. RL-4 needs a check that the confined exec cannot open a socket.
  Landlock ABI 4 has a network part, which the spike does not set up.
- `/proc` and `/sys` exposure beyond the probed paths.
- Overlayfs in a user namespace. The copy fork is measured here, not an
  overlay fork.
- Namespace isolation (option (b) in [prd.md](prd.md) section 0). The spike
  does not test a user namespace that is entered on purpose.
- Degraded modes. Nothing here measures what happens when Landlock is absent.
  The spike fails closed in that case.
- The `docker` group is present on this host. Core fastenv must not use it
  ([prd.md](prd.md) RL-6). The spike does not touch Docker.
