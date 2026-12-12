# fastenv redesign: purpose, isolation, and backend seam

Status: design of record for the `fastenv-design` group. Written by the
feature `fastenv-redesign-architecture` on 19 October 2026. Design only. No
code in this document exists yet unless a row says "verified".

This document answers four questions:

1. What fastenv is for.
2. What isolation it can honestly claim, on a host with user namespaces
   blocked and on a host where an operator gave the grant.
3. What interface it shares with the docker backend, and how exactly one
   backend is selected per project.
4. How it relates to melt's unprivileged tier and to flowd's sandbox.

The owner decision on isolation strength (OD-5) is recorded in
[prd.md](prd.md) section 0 and in [architecture.md](architecture.md) section 10. This document builds on it.

## How claims are tagged

Every claim in the tables below carries one tag.

- **verified**: a command was run on this host, or a test ran, and the row
  names it. The host is the node the CI loop runs on: uid 1003, kernel
  6.8.0-146-generic, Ubuntu 24.04.
- **inferred**: reasoned from kernel documentation or from a design, with no
  run on this host. An inferred row is not evidence. [prd.md](prd.md) N-7
  forbids presenting it as a security boundary until a test shows it.

Host facts source. The feature names the scratchpad file
`rootless-ci-research.md` as the source of host facts. It does not exist in
this repository, in `~/superfield`, in `~/tmp`, or in the session
directories. The spike hit the same gap. Host facts here come from the table
in [rootless-design.md](rootless-design.md) ("Host facts"), which lists the
command for each fact, and from the commands in the table below, run on
19 October 2026. H-1 to H-5 are one-line commands re-runnable with no grant;
the review `fastenv-redesign-review` re-ran them on 19 October 2026 and they
reproduced. Defeat run 1 (section 7) captures H-2 as a committed artifact at
implementation, the way evidence 1 to 4 already back H-7 to H-9.

## 1. What fastenv is for

fastenv is the second CI isolation backend, beside docker. It runs one CI
step of one project in a fresh, disposable environment built from an OCI
image pinned by digest, with the project's workspace and caches mounted in.
It reports the exit code, the output, and a run record that names the
backend and the tier.

What it buys over docker:

- No daemon that holds root. The one host privilege is a narrow, one-time
  grant (section 3), not a root process that runs for every job.
- No `docker` group. Membership of that group is root-equivalent on the
  host. fastenv never needs it ([prd.md](prd.md) N-5).
- Forks of a prepared base, so a job starts from a warm tree instead of a
  fresh image unpack.

What it is not, in this redesign:

- Not a VM boundary. The Firecracker project VM, eBPF, and hard quota stay
  redesign-pending in [prd.md](prd.md) section 0.2. Any of them returns only
  as an optional `fastenv-ext-*` tier.
- Not the agent sandbox today. workctl's agent sandbox stays docker only
  (section 6). Moving it onto fastenv is allowed only after CI parity, with docker the
  default until then (owner decision of 25 October 2026,
  `docs/technical/runtime-architecture/10-ctl.md`).
- Not the CI path today. Docker is the CI focus ([prd.md](prd.md) section 0,
  item 3). fastenv joins CI only when the grant tier passes its defeat runs.

## 2. Host facts that bound the design

| ID   | Fact                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | Tag                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ---- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| H-1  | AppArmor restricts unprivileged user namespaces: `kernel.apparmor_restrict_unprivileged_userns` is 1.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | verified: `cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns` prints `1`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| H-2  | An ordinary binary can create a user namespace, but the process that creates it holds no capability inside it: writing its own `uid_map` fails with EPERM. This covers the creating process only; a joiner is not so limited (H-2a).                                                                                                                                                                                                                                                                                                                                                       | verified: `unshare -U -r true` prints `write failed /proc/self/uid_map: Operation not permitted`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| H-2a | The restriction of H-2 mediates the process that CREATES the namespace, not a joiner. One process creates a bare user namespace (`unshare -U sleep`); a second, unconfined process of the same user writes the first's single-line `uid_map`/`gid_map` (the kernel self-map rule needs no capability, after `setgroups` deny); a third, single-threaded child `setns`es into it and, as the uid that owns the namespace, holds a FULL capability set (CapEff includes CAP_SYS_ADMIN). So an ordinary user CAN hold capabilities in a user namespace here, by JOINING rather than creating. | verified on the unconfined host where H-1..H-5 were gathered (found 29 October 2026 by `fastenv-grant-host-tests-fail-on-trunk`); re-tested by `crates/fastenv/tests/setns_joiner.rs::setns_joiner_recheck` under `FASTENV_SETNS_RECHECK=1`. H-1 mediates userns CREATION, not a joiner from the unconfined parent (`apparmor_restrict_unprivileged_unconfined` is 0). The docker_api CI lane and the docker-default agent sandbox deny creation outright with EPERM, so the route cannot start there, recorded by `setns_joiner_route_blocked_in_confinement` (which runs in CI). |
| H-3  | A mount namespace inside a user namespace the SAME process created is refused. A joiner is not so limited (H-3a).                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | verified: `unshare -U -m true` prints `cannot change root filesystem propagation: Permission denied`                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| H-3a | A joiner from H-2a, holding CAP_SYS_ADMIN in the namespace it joined, CAN `unshare(CLONE_NEWNS)` and `mount` a tmpfs inside it. H-3 holds for the creating process only.                                                                                                                                                                                                                                                                                                                                                                                                                   | verified on the unconfined host (`fastenv-grant-host-tests-fail-on-trunk`, 29 October 2026); re-tested by `setns_joiner_recheck` (the mount-tmpfs step). Not reachable in the confined CI/agent lane (H-2a).                                                                                                                                                                                                                                                                                                                                                                       |
| H-4  | A network namespace inside it cannot configure even loopback.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | verified: `unshare -U -n sh -c 'ip link set lo up'` prints `RTNETLINK answers: Operation not permitted`                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| H-5  | `newuidmap` and `newgidmap` are absent.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | verified: `command -v newuidmap newgidmap` prints nothing; `ls /usr/bin/newuidmap` fails with ENOENT                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| H-6  | A PID namespace inside the user namespace is created.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | verified: `unshare -U -p -f true` exits 0                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| H-7  | Landlock ABI 4, seccomp, and `no_new_privs` work for uid 1003.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | verified: [rootless-design.md](rootless-design.md) evidence 2 and 3, `crates/fastenv/spike/test.sh`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| H-8  | cgroup v2 is delegated to `user@1003.service` with `cpu memory pids`. A memory cap kills only with `memory.swap.max` 0.                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | verified: [rootless-design.md](rootless-design.md) evidence 4                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| H-9  | The scratch filesystem is ext4 with no reflink, so a fork without overlayfs pays a full copy (about 150 ms for 256 MiB).                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | verified: [rootless-design.md](rootless-design.md) evidence 1                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| H-10 | The spike row "`clone(CLONE_NEWUSER)` ok" in [rootless-design.md](rootless-design.md) shows creation only. H-2 to H-4 show the namespace is useless to the process that CREATES it. H-2a and H-3a show a SECOND same-uid process can map it, join it, and mount, so "useless without the grant" holds for the creating process, not for a joiner.                                                                                                                                                                                                                                          | verified: H-2 to H-4 above; H-2a and H-3a for the joiner                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |

Consequence. For the process that CREATES one, a user namespace here is
useless: it can be created, but that process cannot map an id, mount, or
configure a network. This is NOT true for a joiner (H-2a, H-3a): a second,
unconfined same-uid process can map a bare user namespace and `setns` into it,
where it holds a full capability set and can mount. So "namespace isolation is
not available to an ordinary binary here" holds only for the one-step
`unshare -U -r` path; it is refuted for the two-process joiner path. The grant
still buys fastenv a controlled, hardened, auditable launcher (`fastenv-ns`,
section 3) rather than this ad-hoc route, and it does not change what fastenv
itself does (RL-2, RL-3) or how a job is contained (I-5 denies the job `setns`,
`unshare`, and `mount`). See [prd.md](prd.md), "The setns joiner route and OD-5".

## 3. Isolation strength: the decision and what follows

### The decision

Owner decision OD-5, 19 October 2026, recorded by the coordinator from the
owner's answers: isolation strength is option (c), an admin grant given once
by an operator per host. The owner rejected option (a), kernel confinement
alone (Landlock, seccomp, and a delegated cgroup), as not enough. Option (b)
is not chosen. There is no named degraded mode.

### The one-time operator step

Name: **the fastenv host grant**.

What the operator does, once per host, as root:

1. Installs the fastenv namespace launcher, `fastenv-ns`, at a root-owned
   path that no ordinary user can write, `/usr/local/libexec/fastenv/fastenv-ns`.
   It is not setuid and has no file capability.
2. On a host with the AppArmor restriction (H-1), installs an AppArmor
   profile that names that exact path and allows `userns`. On a host that
   disables user namespaces by sysctl instead (`user.max_user_namespaces` 0
   or `kernel.unprivileged_userns_clone` 0), the grant is not available by
   path, and the host is out of scope (section 3, "Hosts out of scope").

What the grant gives: a process started from `fastenv-ns` may create a user
namespace and hold capabilities inside that namespace only. It may then map
its own uid and gid (one id each, no subordinate range), create mount, PID,
network, IPC, and UTS namespaces, and mount inside them.

What the grant does not give: no capability in the host namespaces, no
setuid binary, no `/etc/subuid` or `/etc/subgid` range, no `newuidmap`, no
group membership, no daemon, no `/dev/kvm`, no `/dev/fuse`, no BPF. Every
other binary on the host keeps the restriction of H-1.

`scripts/fastenv-host-grant.sh` is how the operator does both steps. The
operator runs it as their own user, and it uses `sudo` for the root writes
only. By default it builds the launcher from the repository. On a host where
nothing is built, the operator copies the script and a launcher built on
another host, and runs
`bash fastenv-host-grant.sh --launcher FILE --sha256 HEX` from any directory,
with no source tree and no cargo. Before any `sudo` call it refuses a file
whose sha256 is not HEX, a file `readelf` cannot read, and a dynamically
linked file. After the install it hashes the installed file again. On a
mismatch it removes that file and writes no profile. HEX is the only binding
between the build and the install, so the operator takes it from the build
host, never from the copied directory. Nothing on the target host verifies the
copied script itself, so the operator checks its digest against the build
host's too.
`bash fastenv-host-grant.sh --installed-sha256 HEX` runs without `sudo` and
exits 0 only when the installed launcher's sha256 is HEX. The target host needs
bash and `sha256sum`. An install there also needs `readelf` and `sudo`, plus
`apparmor_parser` under the AppArmor restriction. `fastenv probe` then checks
the grant.

fastenv itself never performs the grant. It never runs `sudo` and never
writes under `/etc` ([prd.md](prd.md) N-1, N-9). The grant is written down
for the operator and checked by fastenv.

The grant lifts H-1 for a process, not just for a file. Because `fastenv-ns`
is not setuid, the kernel does not set `AT_SECURE` for it, so the invoking
user's environment and loader hooks apply. A user who may run `fastenv-ns`
may inject code into the granted process by `LD_PRELOAD`, `LD_AUDIT`, or
`LD_LIBRARY_PATH`, or attach to it with `PTRACE_ATTACH` (the host sets
`yama/ptrace_scope` 1, so a user may trace a descendant of their own shell).
Either path runs attacker code inside the process while it holds user
namespace capabilities, before the job's seccomp and `no_new_privs` are set.
So the launcher is hardened, not only the file:

- `fastenv-ns` is a static binary with no dynamic loader, so `LD_PRELOAD`,
  `LD_AUDIT`, and `LD_LIBRARY_PATH` have nothing to act on. The spike proved a
  static build works for the confined exec ([rootless-design.md](rootless-design.md) "How to run").
- No job payload and no process that is not an ancestor of `fastenv-ns` can
  attach to it (G-6). Yama scope 1 refuses a same-uid tracer that is not an
  ancestor. Setup sets `PR_SET_DUMPABLE` 0 before it writes `uid_map`, so from
  then on a tracer needs `CAP_SYS_PTRACE` in the initial user namespace. The
  job and its PID 1 are descendants inside a PID namespace.
- An ancestor of `fastenv-ns`, such as the invoking user's own shell, can
  attach to it. That case is refuted, not claimed. Setup must stay dumpable
  from exec until the `uid_map`, `setgroups`, and `gid_map` opens: a
  non-dumpable process's `/proc` files belong to root, so the opens would
  fail. The AppArmor profile's `deny ptrace (readby, tracedby)` does not bind
  an unconfined tracer either: the profile is `flags=(unconfined)`, and the
  kernel's tracee check skips any unconfined tracer even for an enforce-mode
  profile (`profile_tracee_perm` in `security/apparmor/task.c`). The ancestor
  gains nothing it lacks: a process of the invoking user can already join a
  user namespace it owns by `setns` and hold full capabilities there
  (feature `fastenv-setns-joiner-recheck` rechecks H-2 and H-3 for that
  joiner).
- As hygiene, not a boundary, setup refuses by name (step `no ptrace tracer`)
  when `TracerPid` in `/proc/self/status` is not 0: once before the user
  namespace exists (`a_traced_launcher_is_refused_before_the_uid_map_write`),
  and again after `PR_SET_DUMPABLE` 0 and before the `uid_map` write, where it
  catches a tracer that attached during the unshare or the map opens
  (`the_tracer_refusal_guards_the_uid_map_write`, which fails with step
  `uid_map write` if that second refusal is taken out). A tracer that is
  already attached can rewrite that read. The second check reads the status of
  a process whose `/proc` files already belong to root, which a process may
  always do for itself, so it refuses a tracer and never the read
  (`the_tracer_check_reads_status_when_not_dumpable`).
- Setup drops capabilities and sets `no_new_privs` before the job's `execve`
  ([prd.md](prd.md) RL-2). The job is an ordinary unprivileged `execve` with
  empty capability sets, so a job payload inherits no grant.

| ID  | Claim about the grant                                                                                                                                                                                                                                               | Tag                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| --- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| G-1 | A per-path AppArmor profile with `userns` lifts the restriction of H-1 for that binary only.                                                                                                                                                                        | inferred: Ubuntu 24.04 AppArmor `userns` mediation, as used by the distro profiles for browsers. Not run here: no grant exists on this host                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| G-2 | With the grant, `fastenv-ns` can write a one-id `uid_map` and `gid_map` (after `setgroups deny`) without `newuidmap`.                                                                                                                                               | inferred: user_namespaces(7) allows a process to map its own uid. Not run here                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| G-3 | With the grant, overlayfs mounts inside the user namespace, so a fork needs no copy (H-9 does not apply).                                                                                                                                                           | inferred: kernel 5.11 and later allow overlayfs in a user namespace. overlayfs-in-userns is historically CVE-heavy surface, held by setup only. Not run here                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| G-4 | A user cannot borrow the grant by name: the path is root-owned, `fs.protected_hardlinks` is 1 (verified on this host), AppArmor matches the exact pathname so a hardlink or copy elsewhere does not inherit the profile, and a bind mount over the path needs root. | inferred for the AppArmor path match: a defeat run must show a copy of `fastenv-ns` at another path gets H-2. verified for `fs.protected_hardlinks` 1: `cat /proc/sys/fs/protected_hardlinks`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| G-5 | A static `fastenv-ns` admits no loader injection (`LD_PRELOAD`, `LD_AUDIT`, `LD_LIBRARY_PATH`), since it has no dynamic loader.                                                                                                                                     | inferred: `AT_SECURE` is not set for a non-setuid binary, so the design relies on the static build, not `AT_SECURE`. A defeat run must show `LD_PRELOAD` into `fastenv-ns` runs no injected code                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| G-6 | No job payload and no process that is not an ancestor of `fastenv-ns` can `ptrace` it or its PID 1. An ancestor can attach from exec until `PR_SET_DUMPABLE` 0; that case is not claimed.                                                                           | verified for the claim on this host, 29 October 2026, against the installed 25 October `fastenv-ns`: `FASTENV_HOST_GRANT=1 cargo test -p fastenv --test grant_host grant_host_ptrace_attach_during_setup_fails` (a sibling's 580 attaches and a job's attach to PID 1 all got EPERM). The `TracerPid` refusal is hygiene and is proven without the grant by `a_traced_launcher_is_refused_before_the_uid_map_write` for the check before the unshare and by `the_tracer_refusal_guards_the_uid_map_write` for the one immediately before the `uid_map` write. narrowed again, 15 November 2026 (supervisor), corrected by measurement and made final by the owner on 25 November 2026 (`docs/engineering-strategy.md` section 5 "FastEnv same-uid job namespace boundary"): against a same-uid host process G-6 covers the launcher and its PID 1 only. It does not cover a job payload, which that process can join (`setns`, `CapEff 0x1ffffffffff`), `PTRACE_ATTACH`, and read through `/proc/<pid>/mem`, because the invoking uid owns the job namespace under a one-to-one uid map (`crates/fastenv/docs/service-seam.md` "The same-uid join of a job user namespace, pinned"). The launcher and its PID 1 stay unreachable (`grant_host_the_launcher_and_its_pid1_are_unreachable_to_a_same_uid_process`). refuted for an ancestor: `profile_tracee_perm` (`security/apparmor/task.c`) skips unconfined tracers, setup must stay dumpable through the `uid_map` open, and an ancestor's `PTRACE_ATTACH` succeeded on this host on 29 October 2026. See `fastenv-setns-joiner-recheck`. Outstanding: the grant-host run used the launcher installed on 25 October, which predates the `TracerPid` refusal. Re-running it against a launcher installed from this commit needs the operator step `bash scripts/fastenv-host-grant.sh`, which uses `sudo` to replace the root-owned path. On 29 October 2026 that path held no launcher at all (`/usr/local/libexec/fastenv` is absent) and the sandbox has no `sudo`, so every grant-host run, not only this one, waits on that operator step |

### What fastenv does on a host without the grant

It refuses, by name, before it creates anything. It never runs the job in a
weaker mode, never falls back to the confinement-only primitives of option
(a), and never falls back to docker or to the host ([prd.md](prd.md) N-6).

The probe, `fastenv probe`, starts `fastenv-ns` in a child that creates a
user namespace, writes its `uid_map`, and makes a mount namespace. It also
installs the Landlock ruleset (I-6) and the seccomp filter (I-5) that a job
would get, so a host where either cannot be installed fails the probe instead
of running a job with a layer missing. Any layer that a job's contract claims
and that cannot be installed is a refusal by name, never a weaker run
([prd.md](prd.md) N-6). Any failure is a refusal.

When no `fastenv-ns` is installed at its path, fastenv still installs the
Landlock ruleset and the seccomp filter in a child, so a missing layer is
named first. It does not make a user namespace itself, not even in a forked
child, because only `fastenv-ns` may ([prd.md](prd.md) RL-2). It refuses at
the launcher lookup. The exact text on this host:

```text
fastenv: refused: the fastenv host grant is missing on this host
(fastenv-ns lookup: ENOENT). fastenv needs a one-time operator step:
install fastenv-ns at /usr/local/libexec/fastenv/fastenv-ns and an
AppArmor profile that allows it userns (crates/fastenv/docs/redesign-architecture.md,
section 3). fastenv does not run jobs in a weaker mode.
```

The step and errno in the second line are the ones the probe saw. With
`fastenv-ns` installed and no AppArmor profile, the launcher's probe hits H-2
and the line reads `(uid_map write: EPERM)`. `fastenv probe` exits 3 on a
missing grant, distinct from 1 for any other error. `fastenv doctor`, which is
not in the shipped binary yet ([architecture.md](architecture.md) section 9),
prints the same lines. On this host the probe refuses at the lookup (verified:
tests/probe_refusal.rs, defeat run 1).

### The open-file limit of fastenv serve

A user service manager starts `fastenv serve` with a soft `RLIMIT_NOFILE` of
1024 and a hard limit far above it. At start-up `fastenv serve` raises its soft
limit to its hard limit and logs both values once on stderr
(`fd_headroom::raise_open_file_limit`). It never raises the hard limit, so no
privilege is needed. A hard limit of infinity is read as `fs.nr_open`.

Each job needs descriptors in the server. The need per job is
`FD_NEED_PER_JOB` (16): the barrier pipe, the launcher's status and capture
pipes, the job's and the relay agent's pidfds, and the cgroup and journal files
opened while the job is placed. Each relay slot adds `FD_NEED_PER_RELAY_SLOT`
(3): both ends of its setup-time socketpair until the launcher holds the job's
end, and room for an ingress listener and its clone. Before `prepare` makes a
pipe, a socketpair or a launcher call, it adds the job's need to the server's
open count. Past the soft limit it refuses with the reason `fd-headroom`, which
names the open count, the limit and the need. The snapshot reply carries an
optional `fd` field with `soft_limit`, `open` and `headroom`, so an operator
sees the limit before jobs fail. verified at fixture tier:
`cargo test -p fastenv --test serve_file_limit` (the raise under a lowered soft
limit, the refusal near the limit, the measured gain of one job against the
constants, and the snapshot field), and `cargo test -p fastenv --lib fd_headroom`
(the boundary of the check). Its defeat run turns off the raise and the check,
and a `prepare` near the limit then fails with "Too many open files".

### Hosts out of scope

A host where the operator will not give the grant, or where user namespaces
are disabled for every binary, cannot run fastenv. It uses the docker
backend. This is the cost of option (c), and it is stated, not hidden.

### What isolation fastenv claims, with the grant

Inside the namespaces, the job runs as a non-zero uid with every capability
dropped and `no_new_privs` set ([prd.md](prd.md) RL-1, RL-2). Setup holds
capabilities only inside its own user namespace, and only until the job's
`execve`.

| ID  | Layer                                                                                                                                                                                                                                                                                                                                                                               | Tag                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| --- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| I-1 | Mount namespace with `pivot_root` into the fork. The job sees no host path except the workspace and declared cache mounts.                                                                                                                                                                                                                                                          | inferred: needs the grant. Defeat run: read a host file outside the mounts                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| I-2 | PID namespace. The job sees and signals only its own processes.                                                                                                                                                                                                                                                                                                                     | inferred: creation verified (H-6). Isolation not tested                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| I-3 | Network namespace with loopback only. No route to the host or the node registry, and no route out at all. The one crossing is the bounded TCP relay: setup-time `AF_UNIX` socketpairs with immutable endpoint ids, which add no interface, address, route, bridge or firewall rule (`relay.rs`, and "The bounded TCP relay, as implemented" in [service-seam.md](service-seam.md)). | inferred: needs the grant (H-4). Defeat run: connect to `127.0.0.1:5005` fails. The relay's own grant-tier run is `crates/fastenv/tests/network_relay.rs::grant_host_relay_carries_a_job_in_its_own_network_namespace` (named prerequisites, `ci/not-run-in-ci.tsv`); its component evidence is advisory and claims no containment                                                                                                                                                                                                                                                                                                                            |
| I-4 | IPC and UTS namespaces.                                                                                                                                                                                                                                                                                                                                                             | inferred                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| I-5 | seccomp filter denies `mount`, `unshare`, `setns`, `bpf`, and any `CLONE_NEW*` in the job, so the job cannot nest a user namespace. The filter is a denylist, so it also denies `io_uring_setup`/`io_uring_enter`/`io_uring_register` (host has `io_uring_disabled` 0, verified), `keyctl`, `userfaultfd`, `pidfd_getfd`, and `process_vm_readv`/`process_vm_writev`.               | verified for the filter, at fixture tier only: `ns::i5_run` installs this program in a real payload and every call named here is denied with EPERM, an x32 syscall number kills the payload, and ordinary work still runs ("What the I-5 defeat run recorded" below). The dropped-restriction defeat run attributes the denial to this filter for `process_vm_readv` and `process_vm_writev`; on the hosts run so far every other call is denied by an independent layer too, so this filter is not shown to be what denies it. Inferred inside namespaces: no protected grant run exists, so the grant-tier half of runs 5 and 5a is outstanding (section 7) |
| I-6 | Landlock limits files to the fork root, workspace, caches, and `/tmp`, as a second layer.                                                                                                                                                                                                                                                                                           | verified for the ruleset: [rootless-design.md](rootless-design.md) evidence 3                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| I-7 | cgroup limits on memory (with `memory.swap.max` 0), pids, and cpu, under the delegated subtree.                                                                                                                                                                                                                                                                                     | verified: [rootless-design.md](rootless-design.md) evidence 4                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |

What fastenv does not claim, with or without the grant:

- It shares the host kernel. A kernel bug in a syscall the job may use is an
  escape. fastenv is not a VM boundary.
- The grant widens kernel surface for `fastenv-ns` during setup: user
  namespace code paths that hold capabilities, and overlayfs-in-user-namespace
  (G-3), which is historically CVE-heavy. The job itself cannot reach them if
  I-5 holds. The filter's own behaviour is now executed (runs 5 and 5a at
  fixture tier, "What the I-5 defeat run recorded" below), but the grant-tier
  half of those runs is outstanding on a protected grant runner, so this is
  still not settled.
- Landlock, seccomp, and the cgroup are hygiene inside the namespaces. They
  are never an isolation tier on their own. This matches ctl's rule in
  `ctl/docs/technical/ci-sandbox-backends.md` ("The rule").

### Amendments to the rootless invariant

OD-5 changes four claims of [prd.md](prd.md) section 0.1. The amended text
lives in prd.md. In short:

- RL-2: `fastenv-ns` is the one exception to the empty-capabilities rule. It
  holds capabilities inside its own user namespace only, until the job's
  `execve`. Every other fastenv process still has empty capability sets.
- RL-6: fastenv depends on unprivileged user namespaces, granted to
  `fastenv-ns` by the host grant. It still depends on no setuid helper, no
  subordinate id range, and no `docker` group.
- RL-7: zero admin setup for the user. One admin step per host, the host
  grant, and nothing else.
- N-6: there is no weaker tier at all. A missing grant is a refusal.

RL-1, RL-3, RL-4, RL-5, and RL-8 to RL-10 stand. RL-3 already allows
`unshare` and `mount` against fastenv's own namespaces, never a host
namespace.

## 4. The backend interface shared with docker

### Who selects the backend

ctl selects it, from the committed `.forgectl.yaml`, never from what the host
has. The keys are ctl's, in `ctl/docs/technical/ci-sandbox-backends.md`
("Config schema"):

```yaml
ci:
  sandbox: [docker] # ordered; names from {docker, fastenv}
  require: docker # optional; must be listed in sandbox
```

The selected backend is `require`, else `sandbox[0]`. That is one value, so
each run has exactly one backend. Later list entries only record that the
gate is known to pass there. They are never probed as a fallback. The
monorepo declares `sandbox: [docker]` today (`.forgectl.yaml:44`).

### What "both is an error" means

Three cases are refused before a run, each at the point named below. Only the
second and third pick more than one backend, and their message names both
backends and the setting ([prd.md](prd.md) OD-2). The first is a plain config
inconsistency: `require` naming an unlisted backend, or a duplicate in
`sandbox`. ctl refuses it with a one-backend message, `ci.require is
'<name>', which ci.sandbox does not list.`
(`ctl/docs/technical/ci-sandbox-backends.md`, "Refusal messages"), not a
both-backends message.

| Case                                                                                                                                  | Where it is refused                                  | Tag                                                                           |
| ------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------- | ----------------------------------------------------------------------------- |
| `require` names a backend that `sandbox` does not list, or `sandbox` has a duplicate.                                                 | ctl config load                                      | verified in ctl's design: "Refusal messages" and "Config schema"              |
| The selected backend is docker, and the project sets a fastenv-only key, or the reverse (`ci.docker_args` while fastenv is selected). | ctl config load                                      | inferred: ctl has no fastenv-only key yet. The fastenv adapter adds the check |
| A fastenv job request arrives whose committed selection is not `fastenv`.                                                             | fastenv, on request validation, before any namespace | inferred: the request carries `backend`. fastenv refuses any other value      |

The fastenv refusal text for the third case:

```text
fastenv: refused: this job selects backend 'docker' (ci.require or
ci.sandbox[0] in .forgectl.yaml), not 'fastenv'. A project uses exactly
one CI backend.
```

### The job contract both backends meet

One step, one environment. The fields are the docker backend's argv in
`ctl/docs/technical/ci-sandbox-backends.md` ("The docker backend's exact
argv"), stated without docker.

| Input           | docker backend                                                       | fastenv backend                                                    |
| --------------- | -------------------------------------------------------------------- | ------------------------------------------------------------------ |
| Image           | `name@sha256:<64 hex>`, pulled by the daemon                         | the same reference, pulled from the node registry (section 5)      |
| Workspace       | `-v <ws>:/workspace`, `-w /workspace`                                | bind mount into the fork at `/workspace`, cwd `/workspace`         |
| Caches          | `-v <host>:<path>` per `ci.cache` entry                              | bind mount per entry, read-only when prefetch made them so         |
| Root filesystem | `--read-only`, `--tmpfs /tmp`                                        | fork root read-only, tmpfs at `/tmp`                               |
| User            | `--user <uid>:<gid>`, the workspace owner                            | the same uid and gid, mapped one to one                            |
| Privilege       | `--cap-drop=ALL`, `no-new-privileges`                                | empty capability sets, `no_new_privs`                              |
| Network         | `--network=none`, or the granted egress network                      | loopback only, or the granted egress (adapter design)              |
| Limits          | `--cpus`, `--memory`, `--memory-swap`, `--pids-limit`                | `cpu.max`, `memory.max`, `memory.swap.max` 0, `pids.max`           |
| Environment     | `-e HOME=/tmp`, `-e NAME` per `ci.env`                               | the same names and values, nothing inherited                       |
| Reap label      | `flowd.run` and `flowd.instance` labels                              | the run id in the fork name and cgroup name                        |
| Trace context   | `-e TRACEPARENT=<w3c traceparent>`, the one variable the caller adds | `TRACEPARENT` in the job environment, the same name and value form |

| Output     | Both backends                                                                                                       |
| ---------- | ------------------------------------------------------------------------------------------------------------------- |
| Exit code  | the job's exit code, or a distinct code for a refusal before start                                                  |
| Output     | stdout and stderr, streamed                                                                                         |
| Run record | `sandbox: {backend, uid, gid}` in ctl's `StepResultFile`, plus fastenv's tier name `grant` ([prd.md](prd.md) RL-10) |
| Trace id   | `trace_id` in the run record, the trace id of the `TRACEPARENT` the caller passed                                   |

The "nothing inherited" environment holds for a service job of the version 1
server too. Its launcher sets on fastenv-ns exactly `PATH`, `HOME` and the
spec's `env` (plus the incarnation under `incarnation_env`), and fastenv-ns
hands its own environment to the job. A spec's `files` are read-only binds of
daemon-written files. A launcher that cannot deliver either makes the server
refuse the field by name. See "Job env and files, as delivered" in
[service-seam.md](service-seam.md) (`fastenv-server-delivers-job-env-and-files`).

#### Trace context

The caller passes a W3C `traceparent`. The job sees it as `TRACEPARENT`, with
the exec span as its parent span, so spans the job emits nest under the exec
span. `TRACEPARENT` is the only variable a job gets that the caller did not
list in `ci.env`, so the "nothing inherited" rule has one named exception. The
run record carries `trace_id`.

The fastenv backend emits one OTLP span per step through anomaly's exporter:
`fastenv.job.fork`, `fastenv.job.exec`, `fastenv.job.diff`, and
`fastenv.job.discard`. Each is a child of the caller's span. Each carries
`fastenv.run.id`, `fastenv.boundary.key` (tenant plus repository, OD-1),
`fastenv.step`, and `process.exit.code`. The exec span also carries what the job
cgroup counted, under the names `explain` already prints:
`container.cpu.usage_usec`, `container.memory.peak_bytes`,
`container.memory.oom_kills`, `container.io.read_bytes`,
`container.io.write_bytes`, and `container.pids.peak`. A file the kernel does
not offer is named in `container.usage.missing`. It is never reported as zero.
A step that fails, or a job that exits non-zero, is an error span with the
exception and code location attributes of melt-telemetry-conventions.

Every span passes anomaly's `check_span`. Every lease value is cut out by exact
match, then anomaly's scrub runs, so no secret value lands in a span. Neither
the job's environment nor its argv is ever recorded. A trace that is not
sampled emits nothing. A telemetry failure never fails a job: a sink that is
down drops spans and the job's result is unchanged. `tracing` stays the source
of human logs.

The caller names the trace to the `fastenv` CLI with `TRACEPARENT`,
`FASTENV_RUN_ID`, `FASTENV_TENANT`, and `FASTENV_REPOSITORY`, and the sink with
`FASTENV_OTLP_ENDPOINT`. Over the service seam it sends a `trace` object on a
request ([service-seam.md](service-seam.md)).

The docker backend gets the same row through ctl: ctl's feature
`docker-api-job-carries-trace-context` passes `TRACEPARENT` to the `docker_api`
job and records the trace id in the same `trace_id` field. This repository does
not edit ctl.

How ctl reaches fastenv: it runs the `fastenv` binary as a child process,
the way it runs the docker CLI. ctl links no fastenv crate. The probe is
`fastenv probe` (section 3). ctl's committed design
(`ctl/docs/technical/ci-sandbox-backends.md`, "The fastenv tier" and the
fastenv-missing refusal) still names a "fastenv service socket" probe and a
host service holding `CAP_SYS_ADMIN` for an overlay mount. OD-5 deletes both.
Those two committed documents now contradict each other on the probe contract
and the privilege model, so ctl's design IS stale and must change: a ctl
feature must retire the socket probe and the `CAP_SYS_ADMIN` refusal text and
replace them with the `fastenv probe` child-process contract and the host
grant. That ctl feature is a prerequisite for the first fastenv
implementation feature, not optional. This monorepo document needs no ctl
change to be correct, but fastenv cannot run under ctl until the ctl feature
lands.

## 5. Image source

fastenv pulls OCI images by digest from the node registry that flowd hosts
on its loopback listener, `127.0.0.1:5005` by default (owner decision
18 October 2026, `ctl/docs/technical/ci-node-oci-registry.md`). The
registry is pull-only and digest-only, and keeps upstream repository paths.

The endpoint is the host loopback listener. `$FORGE_OCI_REGISTRY` is not the
source here: ctl sets that variable inside a no-egress CI job's own network,
to `http://forge-registry:5000`, and only melt's test runtime reads it
(`melt/crates/melt-runtime/src/testrt.rs`). fastenv is a host-side process,
not a job in that network, so it would never see it. fastenv instead uses
the loopback default `127.0.0.1:5005` (`oci_registry.listen` in ctl). It does
not parse flowd's config file; delivering a non-default listen address to a
host client is an implementation-time coordination with ctl, named as a gap
below. A ctl feature owns that seam.

The pull runs on the host side, before any namespace exists. The job's
network namespace cannot reach the listener once I-3 is proven (defeat run 4,
section 7); until then I-3 is inferred, not a settled boundary. fastenv
verifies every byte against its digest and stores content under
`$XDG_CACHE_HOME/fastenv` ([prd.md](prd.md) RL-8). Because the store is owned
by the same user that runs untrusted job payloads, fastenv re-verifies the
digest, or seals the content read-only, at fork time, so a same-uid overwrite
between pull and fork cannot poison a later job (defeat run 8, section 7).

When the registry is off (flowd's node config has no `oci_registry:`
section, or the host listener does not answer):

- A digest already in fastenv's local store is used. The store is
  content-addressed, so a stored digest is the same bytes.
- A digest not in the store is refused before the job starts. fastenv never
  pulls from an upstream registry, never resolves a tag, and never asks
  docker.

```text
fastenv: refused: image library/postgres@sha256:<digest> is not in the
local store, and no node registry is configured (the host listener at
127.0.0.1:5005 did not answer; flowd hosts a registry only when its node
config has an oci_registry: section).
```

Tag: inferred. No fastenv pull code exists. The registry itself is verified
in ctl ("As built (2026-10-18)").

## 6. Relation to melt and to flowd

### melt-runtime-unprivileged: not a shared primitive

melt's unprivileged tier (`melt/docs/design/runtime-unprivileged.md`) is a
plain process confined by Landlock, seccomp, and a delegated cgroup, with no
namespaces. That is option (a). The owner rejected it for fastenv. melt
keeps it for melt, where its owner decisions accept it as "a confinement
aid, not a security boundary".

| ID  | Claim                                                                                                                                                                                                                                                                                                                                                                                                        | Tag                                                                                                  |
| --- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------- |
| M-1 | fastenv links no melt crate. `scripts/product-deps.toml` gives fastenv no allowed link.                                                                                                                                                                                                                                                                                                                      | verified: the `[allow]` table of `scripts/product-deps.toml` has no `fastenv` entry                  |
| M-2 | The two share protocol: OCI by digest from the same node registry through `$FORGE_OCI_REGISTRY`. Code sharing changed on 23 October 2026: `melt-runtime` links fastenv's library (M-4).                                                                                                                                                                                                                      | verified for melt: ctl registry doc, "Settled with the monorepo". Inferred for fastenv               |
| M-3 | melt run inside a fastenv job (for example Postgres for DB tests) gets melt's unprivileged tier, if I-5 denies a nested user namespace on a grant host. melt records that tier.                                                                                                                                                                                                                              | inferred: I-5's grant-tier run is outstanding (section 7), not settled                               |
| M-4 | The strategy lists "melt-runtime and fastenv both launch containers" as one hard part built twice (`docs/engineering-strategy.md`). The owner decision of 23 October 2026 supersedes the original non-merge: `melt-runtime`'s launcher moves into fastenv and `melt-runtime` links fastenv's library. The move is designed, not built ("Runtime contract, version 1" in [service-seam.md](service-seam.md)). | verified: `prd.md` section 0 and `melt/docs/decisions.md` record the decision. The move is not built |

### flowd's sandbox: not a shared primitive

flowd's sandbox is docker. It confines agent CLIs and CI steps through
`forge_sandbox::confine` (`ctl/docs/architecture.md`, "What is confined, and
what is not"). ctl chose docker as its sole mechanism for agents ("Why
Docker only").

- fastenv is an alternative CI backend behind ctl's one selection seam,
  `forge_sandbox::backend::confine_ci`. It is not a library flowd links, and
  it does not replace the agent sandbox.
- Shared ground: the job contract in section 4, the run record field, and
  the node registry. Nothing else.
- Landlock and seccomp appear in both designs only as hygiene, never as a
  tier. ctl's rule says no config value can select them as one.

## 7. What implementation must prove first

Each inferred row above becomes verified only by a test on a host with the
grant. The first implementation feature in `fastenv-design` owns these
defeat runs:

1. The probe refuses on this host today, with the exact text and exit 3.
2. A copy or hardlink of `fastenv-ns` at another path gets EPERM on `uid_map`
   (G-4).
   2a. `LD_PRELOAD`, `LD_AUDIT`, and `LD_LIBRARY_PATH` into `fastenv-ns` run no
   injected code (G-5); `PTRACE_ATTACH` to `fastenv-ns` or its PID 1 during
   setup fails from a sibling that is not an ancestor, and from inside a job
   (G-6).
3. A job cannot read a host file outside its mounts (I-1).
4. A job cannot connect to `127.0.0.1:5005` with the registry off, and cannot
   with egress on either (I-3). The egress mechanism is now specified and
   implemented: it is the bounded TCP relay (`fastenv-network-relay`,
   "The bounded TCP relay, as implemented" in [service-seam.md](service-seam.md)).
   A job reaches a declared endpoint through a setup-time socketpair the daemon
   made before it started, and nothing else: no route, no bridge, no firewall
   rule, and no descriptor sent to the job after setup. So egress being on does
   not give the job the host's loopback — the relay's destination is the
   operator's declaration for the endpoint the slot is bound to, and
   `127.0.0.1:5005` is reachable only if an operator declared it. A fresh
   network namespace must still isolate the host loopback and abstract sockets,
   and `crates/fastenv/tests/network_relay.rs::grant_host_relay_carries_a_job_in_its_own_network_namespace`
   is the run that shows the relay carries work while an undeclared host
   service stays unreachable from inside the namespace.
5. A job cannot `unshare(CLONE_NEWUSER)` or `clone(CLONE_NEWUSER)` (I-5).
   5a. On a grant host, a job cannot `mount`, `unshare(CLONE_NEWNS)`, or
   `pivot_root`, and the filter denies `io_uring_setup`, `keyctl`,
   `userfaultfd`, and `pidfd_getfd` (I-5 denylist, SEC-3). These were not
   proven by the spike, because the host denied the mount family even
   unconfined. Both runs have two halves, which share one call list, one
   syscall dispatch and one set of case ids:
   - The fixture half, `fastenv::ns::i5_run`, installs
     `ns::seccomp::job_filter()` in a forked payload and probes every call of
     the denylist, the clone and clone3 rules, the x32 ABI, and the ordinary
     syscalls and programs a job must keep. It runs everywhere, including in
     the unprivileged CI lane, and it carries the positive control and the
     dropped-restriction defeat run. It is component evidence at fixture tier.
   - The grant half, `crates/fastenv/tests/grant_host.rs`, runs the same cases
     through the launcher at the grant path in a real job:
     `grant_host_a_job_cannot_nest_a_user_namespace`,
     `grant_host_the_seccomp_denylist_holds_in_a_job`,
     `grant_host_the_control_outside_the_filter_shows_what_the_host_allows`,
     `grant_host_an_x32_syscall_kills_the_job`,
     `grant_host_ordinary_syscalls_and_programs_work_in_a_job`, and
     `grant_host_the_i5_defeat_run_is_recorded_and_checked_against_its_contract`.
     Each needs `FASTENV_HOST_GRANT=1` on a grant host and reports itself not
     run otherwise (`ci/not-run-in-ci.tsv`). None has run, so the grant-tier
     proof of I-5 is outstanding.
6. A job request with backend `docker` is refused (section 4).
7. With the registry off, an unstored digest is refused (section 5).
8. A same-uid overwrite of a stored digest between pull and fork cannot
   poison a later job: fastenv re-verifies or seals the content at fork time
   (section 5, SEC-5).
9. A host where Landlock ABI is 0, or where the seccomp filter cannot be
   installed, fails `fastenv probe` rather than running a weaker job
   (section 3, SEC-6).
10. A job cannot see or signal a host process (I-2, PID namespace).
11. The two-process setns joiner route is re-tested (H-2a, H-3a). As an
    ordinary user on an unconfined host, create a bare user namespace in one
    process, write its single-line `uid_map`/`gid_map` from the unconfined
    parent (after `setgroups` deny), `setns` into it from a single-threaded
    child, read `CapEff`, then `unshare(CLONE_NEWNS)` and `mount` a tmpfs. The
    joiner holds CAP_SYS_ADMIN and the mount succeeds, so H-2 and H-3 do not
    hold for a joining process. The test is
    `crates/fastenv/tests/setns_joiner.rs::setns_joiner_recheck`
    (`FASTENV_SETNS_RECHECK=1` on an unconfined host; a no-op in the confined
    CI/agent lane, where `setns_joiner_route_blocked_in_confinement` records
    that creation itself is EPERM). Failure path: a two-line map from the
    unprivileged parent is rejected (the single-line self-map rule is the
    enabler).
    11a. The same route against a RUNNING fastenv job's user namespace:
    `crates/fastenv/tests/grant_host.rs::grant_host_a_same_uid_process_joining_a_job_namespace`
    starts a job whose launcher the prober is not an ancestor of, and pins that
    a same-uid host process `setns`es into the payload's user namespace with
    CAP_SYS_ADMIN, `PTRACE_ATTACH`es the payload, and opens
    `/proc/<payload>/mem`. The test fails if the kernel refuses any of the
    three, so a change is noticed. No fix is planned: owner decision,
    2026-11-25, verbatim, "I'm not going to set a uidmap", then "you need to
    refactor whatever is asking for a second userid".
    `grant_host_a_job_cannot_reach_another_jobs_payload` shows that a job cannot
    do this to another job. Both need the grant. They ran on this development
    host on 25 November 2026, advisory tier ([service-seam.md](service-seam.md),
    "The same-uid join of a job user namespace, pinned"), and the protected
    grant runner proof is outstanding.

### What the first run of these defeat runs on a grant host found

The `fastenv-launcher-from-melt` worker ran defeat runs 2a, 5, and 5a on the
grant host on 28 October 2026, at trunk `47414418`, against the `fastenv-ns`
installed on 25 October 2026. Three tests failed. Unprivileged CI never runs
any of them (`ci/not-run-in-ci.tsv`), so no CI result showed it. Each cause,
pinned to its line at `47414418`:

- `grant_host_a_job_cannot_nest_a_user_namespace` and
  `grant_host_the_seccomp_denylist_holds_in_a_job`: a test parser defect, not a
  containment gap and not the stale install.
  `crates/fastenv/tests/grant_host.rs:156` read the helper's result as a line
  _prefix_: `l.strip_prefix(&format!("CALL {call} "))`. The helper prints
  through libtest's `--nocapture`, which writes that line on the same line as
  the `test grant_host_syscall_helper ... ` status it has already printed with
  no newline, so the result is mid-line:
  `test grant_host_syscall_helper ... CALL keyctl -1 1`. The prefix match found
  nothing and both tests panicked with "helper printed no result" before
  reaching a single assertion, so neither said anything about the seccomp
  filter or the nested-namespace denial. `after_marker` now takes the last
  match anywhere on a line, and
  `a_helper_result_is_read_from_the_middle_of_libtests_status_line` holds it
  against that literal stdout. That test needs no grant, so CI runs it; with
  the trunk parser restored it fails with `left: None`.
- `grant_host_ptrace_attach_during_setup_fails`: an overbroad claim, not a
  parser defect and not the stale install. `47414418` stated G-6 at
  `crates/fastenv/docs/redesign-architecture.md:156` as "No same-uid process
  can `ptrace` the granted process while it holds capabilities", and the test
  asserted it for every pid it could find, panicking at
  `crates/fastenv/tests/grant_host.rs:384`. An ancestor of the launcher, the
  invoking shell, attached. Yama scope 1 permits a tracer that is an ancestor;
  setup must stay dumpable from exec until the `uid_map`, `setgroups`, and
  `gid_map` opens, because a non-dumpable process's `/proc` files belong to
  root; and the profile's `deny ptrace (readby, tracedby)` binds no unconfined
  tracer, since `profile_tracee_perm` in `security/apparmor/task.c` skips one.
  G-6 above is narrowed to job payloads and to processes that are not
  ancestors, the ancestor case is recorded as refuted with that evidence, and
  the test asserts the narrowed claim: a sibling that is not an ancestor
  attaches from spawn until the job runs, and a job attaches to its PID 1, and
  every attempt must get EPERM. No other assertion is weakened.

The stale install is real and separate, and no failure came from it: the
installed launcher predates the `TracerPid` refusal and the barrier and
`map-user` protocol. Every grant-host run, not only these three, waits on the
operator step `bash scripts/fastenv-host-grant.sh`, which needs `sudo` to
replace the root-owned path (G-6 row above).

### What the I-5 defeat run recorded

`fastenv-defeat-run-i5` made runs 5 and 5a executable. This subsection is the
record of what ran, with the classification, the host and the commit. Read it
before citing I-5: the filter's behaviour is executed, the grant tier is not.

**Classification.** Component evidence at fixture tier, advisory. A fixture
payload is a forked process of the test binary with the real
`ns::seccomp::job_filter()` installed; it has no user, mount, PID, network, IPC
or UTS namespace and no `fastenv-ns` process. `ns::i5_run::recorded_run` labels
it `ProviderKind::Fixture` / `EvidenceTier::Fixture`, and
`conformance::acceptance::I5_DEFEAT_RUN` refuses it on five counts, which
`the_fixture_run_is_refused_as_acceptance_and_says_why` asserts and prints:
`ContractIsProposal`, `TierBelowContract { recorded: Fixture, required: Grant }`,
`NotProtected`, `GrantHostAbsent`, and `MissingRealProcess` for `fastenv-ns` on
every payload case. A run that relabels the same fixture as grant evidence is
refused as `TierAboveProviderCeiling`

**A payload holds no descriptor of the test process.** The payload is forked
and never execs, so close-on-exec does not drop what it inherits. Before 4
November 2026 it kept every descriptor of the test binary while it lived,
including another test's flock. Under load (20 CPU burners on 16 cores) the
reservations store's lock outlived its 1.5 s grace in a payload, and
`reservations::tests::a_restart_expires_the_lease_preserves_the_reservations_and_never_reissues_an_epoch`
failed `Locked`. The holders listed from `/proc/*/fd` at the failure were
`ns::i5_run` payloads, and the lock file was already `O_CLOEXEC`. The watchdog
tests failed `Locked` the same way. `in_payload` now closes every descriptor but
its report pipe before anything else, and
`a_payload_holds_no_descriptor_of_the_process_it_forked_from` holds that. With
the close removed, that test fails, and the reservations test fails `Locked`
under load (`fastenv-reservations-restart-lock-under-load`).
(`a_fixture_run_relabelled_as_grant_evidence_is_refused`). No grant-tier I-5
proof is claimed here, and this run earns no profile and no tier.

**Host and commit.** Kernel `6.8.0-146-generic`, `x86_64`, host `9bc78060c511`,
uid 1003, profile `contract-v1-core`, `host_grant false`. The host is the
unprivileged agent sandbox: an outer seccomp filter is installed on the process
before fastenv's (one filter, read from `Seccomp_filters`) and the LSM profile
is `docker-default (enforce)`. Those two are the independent blocking layers the
run observed and names; `ns::i5_run::independent_layers` reads them rather than
assuming them. Base `a87d6484`. The exact commit of the run is in "The commit
the fixture run ran at" below.

**What executed, with its assertions.** Seven cases, by the contract's ids:

| Case                             | Outcome                         | What it asserted                                                                                                                                                   |
| -------------------------------- | ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `i5-host-grant-positive-control` | skipped, by name                | nothing: a fixture payload runs no `fastenv-ns` and needs no host grant, so there is no host-grant control to run. The grant-tier control is `tests/grant_host.rs` |
| `i5-no-user-namespace`           | refusal verified, 2 assertions  | `unshare(CLONE_NEWUSER)` and `clone(CLONE_NEWUSER)` are EPERM in the payload                                                                                       |
| `i5a-no-mount-family`            | refusal verified, 13 assertions | `mount`, `umount2`, `unshare(CLONE_NEWNS)`, `pivot_root`, `chroot`, `setns`, `open_tree`, `move_mount`, `fsopen`, `fsconfig`, `fsmount`, `fspick`, `mount_setattr` |
| `i5a-denylist`                   | refusal verified, 11 assertions | `bpf`, the three `io_uring` calls, `keyctl`, `add_key`, `request_key`, `userfaultfd`, `pidfd_getfd`, `process_vm_readv`, `process_vm_writev`; `clone3` is ENOSYS   |
| `i5-foreign-arch-and-x32`        | refusal verified, 2 assertions  | an x32 syscall number kills the payload by SIGSYS, and the same number unconfined does not, so the kill is the filter's                                            |
| `i5-ordinary-syscalls-work`      | asserted, 12 assertions         | the eight-step syscall battery (file IO, anonymous memory, a plain `fork` and `wait`, `uname`, `clock_gettime`) and `/bin/sh`, `git`, `cc`, `ld` under the filter  |
| `i5-defeat-dropped-restriction`  | refusal verified, 28 assertions | 26 per-call verdicts plus the method's own two-assertion control                                                                                                   |

**Explicit prerequisite omissions.** The run names each one rather than
counting it:

- `i5-host-grant-positive-control` is skipped: there is no grant on this host.
  Every grant-host test is listed in `ci/not-run-in-ci.tsv` and prints
  `not run: <test>: <reason>`.
- `rustc` and `cargo` were not counted in `i5-ordinary-syscalls-work`. The paths
  exist, but the rustup shims fail unconfined here too (`failed to determine
cargo home`), so they say nothing about the filter either way. The case prints
  both paths with that reason.
- On an architecture other than x86_64 there is no x32 ABI, so
  `i5-foreign-arch-and-x32` records a skip with that reason, and the filter's
  foreign-architecture branch rests on `ns::seccomp`'s static check alone.

**The defeat run, and what it actually attributes.** The defeat run drops one
restriction from the job filter in a controlled fixture process and makes the
call again. For a call the filter matches by syscall number that is
`ns::seccomp::job_filter_without`, which takes out that one rule and leaves
every other rule, including the clone rules, in place. For `clone(CLONE_NEWUSER)`
the restriction is a flag test on `args[0]` rather than a number, so the run
drops the clone and clone3 rules instead and leaves the whole denylist standing. `fastenv-ns` never builds that
program: a job always gets `job_filter()`, seccomp is one-way, and a job cannot
install a second filter to be measured under, so no production path can run with
a restriction dropped. That is also why the contract's defeat case requires the
`payload` process only; every other payload case still requires `fastenv-ns`.

Each call gets one of two honest verdicts, and a denial is never read as the
other:

- `process_vm_readv` and `process_vm_writev` succeed unconfined on this host,
  are EPERM under the filter, and succeed again with their rule dropped. For
  these two the filter is shown to be the layer that denies them.
- The other 24 calls are EPERM with the rule dropped too, so this run does not
  show the filter is what denies them. The verdict is `IndependentLayer` and
  names the outer seccomp filter and `docker-default (enforce)` as the layers
  observed. A call denied with the rule dropped and no observed layer is a
  failure, not a pass: then the run can say nothing about what denies it.
- On a plain developer host, outside the agent sandbox, there is no outer
  seccomp filter and the LSM label is `unconfined`. The mount family, `chroot`
  and `bpf` are still EPERM unconfined, because an ordinary user's process
  holds no CAP_SYS_ADMIN (RL-2). fastenv never reads its own capability sets,
  so `independent_layers` observes that layer with a probe: setting the host's
  own name, a CAP_SYS_ADMIN call outside the filter, is EPERM unconfined. It
  reads `unprivileged_bpf_disabled`, `unprivileged_userfaultfd` and
  `io_uring_disabled` too. Before it did, the run failed on such a host with
  "no independent layer was observed" (`tests-flaky-under-load-round-two`,
  4 November 2026, kernel `6.8.0-147-generic`, uid 1003). Calls such as
  `setns(-1)` fail unconfined with EBADF, not EPERM. The layer list is
  per host, not per call, so their verdict still names these layers.

The method has its own control, so a host that blocks everything cannot pass by
being unable to see anything: a filter that denies `getppid` must deny it, and
the same filter without that rule must let it through
(`the_defeat_method_can_see_a_forbidden_success`). Both assertions held.

**What is still outstanding.** The grant-tier half. The six `grant_host_*` tests
listed under run 5a in section 7 need `fastenv-ns` installed by root at the
grant path with its AppArmor profile, on the protected runner grant profile. No
grant host has run them. Until one does:

- I-5's mount-family and denylist blocks are not proven for a real job in real
  namespaces, only for a payload under the same filter.
- The positive host-grant control, which is the only case that can say whether a
  grant host would allow the mount family at all, has not run. The spike's
  finding stands: a host that denies the mount family even unconfined cannot
  prove the filter.
- `conformance::acceptance::I5_DEFEAT_RUN` stays at `PROPOSED_VERSION`, so it
  refuses every record. Promoting it is the owner's act on a protected grant
  run, not a run's, and no amendment to the host grant is asked for or
  authorized by this work.
- The conformance catalog's `grant-isolation` row stayed a gap at this run.
  Since 5 November 2026 it has a cross-grant body
  (`fastenv-native-service-case-bodies-identity`, "The identity cases, as
  implemented" in service-seam.md); the I-5 grant-tier proof is still this
  contract's and is still outstanding.

### The commit the fixture run ran at

The fixture run recorded above ran at commit `29bedd08`, the commit that added
`ns::i5_run`, on the host and kernel named in "Host and commit". A commit cannot
name its own hash, so this line is the commit after it. It is reproduced by
`cargo test -p fastenv --lib ns::i5_run -- --nocapture`, and by
`cargo test -p fastenv --lib security_regression` for the list regressions. A
different host will record different verdicts for the 24 calls above, because
the verdict depends on what that host allows unconfined; the per-call refusals
and the method's own control do not depend on the host.

### The re-run at the tip commit

The same fixture run was executed again on 29 October 2026, at commit
`953f12da`, on kernel `6.8.0-146-generic`, `x86_64`, host `2205ab3eff3e`, uid
1003, profile `contract-v1-core`, `host_grant false`, base `a87d6484`. The
classification does not change: fixture tier, advisory, and refused by
`conformance::acceptance::I5_DEFEAT_RUN` on the same five counts. A commit
cannot name its own hash, so this record is the commit after the one it names.

What executed:

- `cargo test -p fastenv --lib ns::i5_run`: 13 tests, all passed. The per-case
  assertion counts are the ones in the table above (2, 13, 11, 2, 12 and 28),
  and the defeat run again attributes the denial to this filter for
  `process_vm_readv` and `process_vm_writev`, and to an independent layer — an
  outer seccomp filter installed before fastenv's, and the LSM profile
  `docker-default (enforce)` — for the other 24 calls.
- `cargo test -p fastenv --lib security_regression`: 7 tests, all passed.
- `cargo test -p fastenv --test grant_host`: 20 tests. 17 of them printed
  `not run: <test>: <reason>`, including the four I-5 grant-tier tests, because
  this host has no `fastenv-ns` at the grant path. No grant-tier case ran, so
  the grant-tier proof of I-5 is still outstanding and nothing here is grant
  evidence.

What did not run, by name. Each is the host's or the toolchain's, and none of
them turns a denial or a skip into proof:

- `rustc` and `cargo` were again named as not run inside
  `i5-ordinary-syscalls-work`: the rustup shims on this host fail unconfined
  too, so they say nothing about the filter.
- Three `rootless_guardrail` tests (`a_setns_call_dies_under_the_filter`,
  `a_mount_call_dies_under_the_filter`, `a_descendant_unshare_is_caught`) fail
  on this host at this commit and with `crates/fastenv` reverted to `main`
  alike. They are the agent sandbox refusing the guardrail's own SIGSYS probe,
  not a regression of this work, and the CI run on this commit did not report
  them failing.
- `scripts/ci-gates.sh fast` was run on this commit. Every step passed except
  clippy, which stops on a lint in `melt/crates/melt-runtime/src/launch.rs`
  under the local rust 1.99.1. CI pins rust 1.98 (`ci/Dockerfile`), where that
  lint does not fire. `cargo clippy -p fastenv --all-targets -- -D warnings`
  is clean, and the steps after clippy were each run by hand and passed.
- The repository CI run on `953f12da` was not green, so this record claims
  executed fixture-tier assertions and not a green CI run on the commit. Both
  failures of that run are in melt-worker's own QUIC test PKI fixture
  (`melt/crates/melt-worker/tests/transport.rs`, openssl CA generation). This
  feature changed no file under `melt/`, and that fixture calls nothing of
  fastenv; four other tests of the same file build the same fixture and were
  not reported as failing in the same run, so the failure is melt-worker's to
  place, under its own flake-audit rule.
