# Unprivileged service launch

Status: design approved by the owner on 13 October 2026 with the decisions below. Built by `melt-runtime-unprivileged` (13 October 2026): `Runtime::open` probes the tiers, and the unprivileged launcher is `crates/melt-runtime/src/unpriv.rs` with `landlock.rs`. See "What was built".

## Why

A stock host (Ubuntu 24.04, uid 1003, no sudo) gives an ordinary binary no user namespace. `unshare --user --map-root-user` fails because AppArmor restricts unprivileged user namespaces. Melt must still run services there with zero admin setup.

## Tiers

`Runtime::open` probes in this order and uses the first that works. It never requires one.

1. Root. Today's launcher: namespaces, cgroup, overlayfs, seccomp.
2. Rootless. Namespaces inside a user namespace (`melt-runtime-rootless`). Used only when the host already allows user namespaces and `newuidmap` exists.
3. Unprivileged. This design: a plain process of the invoking user.

`Runtime::open` records the tier it chose. A service that asks for isolation the tier cannot give is refused by name, never run weaker without the caller saying so.

## The unprivileged tier

For each service the launcher:

1. Unpacks the digest-verified image layers into the user's cache (`$XDG_CACHE_HOME/melt`, default `~/.cache/melt`). The unpack code is shared with the other tiers.
2. Merges the layers into one directory tree by copy or hard link. No overlayfs, because mounting needs a namespace.
3. Starts the entry binary with the image's own dynamic loader and `--library-path` into the tree, so the host libc is never mixed in.
4. Before `exec`: sets `no_new_privs`, installs the existing seccomp filter, and applies a Landlock ruleset. Landlock ABI v4 on kernel 6.8 restricts files and TCP.
5. Moves the child into a cgroup under the user's delegated subtree (`user@UID.service`) and writes `memory.max`, `pids.max`, `cpu.max`.

## Landlock rules

- Files: read and execute on the unpacked tree and the loader. Read and write on the service's data directory and declared volumes. Nothing else.
- TCP: bind only the declared ports (port 0 for a random port on 127.0.0.1 is declared, then reported). Connect only to declared ports. A service with no network declaration may not bind or connect.
- The ruleset is built from the same service spec the other tiers read, so a spec means the same thing in every tier.

## What isolation is lost against namespaces

- No PID namespace. The service can see other processes of the same user in `/proc`. It cannot signal them if seccomp denies `kill` on foreign pids, but it can read their `/proc` entries.
- No mount namespace. The service sees the host filesystem paths that Landlock allows, at their real paths. It does not get its own `/`, so absolute paths in the image's config need rewriting or an environment hook.
- No network namespace. Landlock limits TCP bind and connect by port, not by address. UDP, Unix sockets and ICMP are not covered by ABI v4 network rules. Seccomp denies what it can.
- No UTS or IPC namespace. Host names and SysV/POSIX IPC are shared.
- No user remap. The service runs as the invoking user, so it can read that user's files wherever Landlock allows. Images that insist on a different uid or on dropping privileges must be run directly, as `testpg` does.
- Cgroup limits depend on the user's delegation. Where cpu, memory and pids are not delegated, limits are absent and `Runtime::open` says so.
- Resource and escape bounds rest on seccomp and Landlock, which are kernel features with their own bugs. This tier is a confinement aid, not a security boundary against a hostile image.

## What it keeps

`no_new_privs`, the vendored seccomp filter, filesystem confinement, port-level TCP confinement, memory, process and CPU limits, digest-verified images, and no network exposure beyond 127.0.0.1.

## Order of work

1. `melt-testpg-unprivileged` proves the unpack, loader and direct-start path for Postgres.
2. This feature generalises it into the service launcher: tree merge, Landlock builder, tier probe, refusal messages.
3. `melt-runtime-rootless` stays as the optional second tier.

## Owner decisions (13 October 2026)

- Untrusted images are allowed on this tier with a warning. `melt` prints that isolation is weak (no namespaces, a confinement aid and not a boundary). The tier is recorded in the run record and the service state.
- `melt deploy` works on this tier. Untrusted images get the same warning.
- Merged layers must never let a service corrupt the cache. Landlock makes the merged root read-only except the service's own data and volume directories. A test has the service try to write a root file and shows it refused. The defeat run removes that rule and shows the write lands. Files that a service may write are copied, not hard-linked, as a second line of defence.

## What was built

- `Runtime::open` calls the tier probe. Root (euid 0) wins. Otherwise rootless is tried, and then unprivileged. The rootless launcher (`melt-runtime-rootless`) is not part of this build, so its probe says so and the order falls through to the unprivileged tier. `Runtime::tier`, `Runtime::notes` (why a better tier was not used, and limits the host cannot give) and `Runtime::warning` report the choice. `MELT_RUNTIME_TIER` (`root`, `rootless`, or `unprivileged`) caps the tier. It only lowers the choice. The tests use it to run this tier as root in the privileged CI image.
- The unprivileged probe needs Landlock ABI 4 (Linux 6.7, for TCP rules) and a seccomp filter for the CPU. An older kernel makes the tier unavailable, and `Runtime::open` names that.
- Layers are unpacked once per digest into `<cache>/layers/<hex>` (`$XDG_CACHE_HOME/melt`, as `testpg` does), with whiteouts kept as marker files. The merged tree is `containers/<id>/root`. A file is a hard link into the cache, and a file under an image volume (`Volumes` in the image configuration) is copied. When the file system refuses a link the file is copied.
- Landlock handles every file right and both TCP rights. The tree gets read and execute only. Write rights go to `containers/<id>/data` (also `HOME`), `containers/<id>/tmp` (`TMPDIR`), the image's volume paths, and read-write mounts. A read-only mount gets read. `/proc` is readable and four `/dev` files are usable. Ports are the health probe's port and `ServiceSpec::tcp_ports` (0 allows a random port), for bind and connect alike.
- Mounts are not remapped to their target path, because there is no mount namespace. The service reads the host source path from `MELT_MOUNT_<TARGET>` (`/run/secrets` is `MELT_MOUNT_RUN_SECRETS`).
- A spec the tier cannot honour is refused by name: a private network, a `user` override, or an image user other than root. `ServiceSpec::weak_isolation_ok` accepts them. `melt deploy` sets it, and prints the warning. A writable root (`read_only_root: false`) is always refused, because the tree shares inodes with the cache.
- The tier is in `services/<name>.json` and in the container record (a runtime of another tier does not adopt it), in `ServiceStatus::tier`, and in each `deployments.jsonl` line of `melt deploy` (`tier`). `melt deploy` and `melt deploy status` print `launcher tier:` and the weak-isolation warning. The deploy spec takes `ports: [..]` for `tcp_ports`.
- The cgroup is a child of the user's delegated cgroup, joined before Landlock and seccomp are applied. When it cannot be made, services run without limits, and `Runtime::notes` and the warning say `no cgroup limits`.
- `put_file` and `read_file` are refused on this tier, because they go through `/proc/<pid>/root`, which is the host's root here.

Postgres as a workload (`melt-deploy-postgres-workload`, 14 October 2026): `ServiceSpec::entrypoint` replaces the image entrypoint on every tier. On this tier the entry command is built by `plain::Image` (the code `testpg` uses): loader, `--library-path`, and the nss preload for a uid with no passwd entry. `ServiceSpec::wrap` makes a program that another program starts use the image's loader, and widens the policy to read and run `/bin`, `/usr`, `/lib`, `/lib64`. `ServiceSpec::host_read` adds read access to named host paths. `/etc/passwd`, `/etc/group`, and `/etc/nsswitch.conf` are always readable. Arguments and environment values that name a mount target or an image volume are rewritten to the host directory behind them. The service sweep skips cgroups whose container directory is not in this runtime's root, because every root of the user shares one delegated cgroup (a second root's service of the same name and image was killed before). See `deploy.md`.

Not covered: a dynamic binary that starts another program of the image gets the host loader unless the spec lists that program in `wrap`. A script entry point is not run through the image's loader. UDP, Unix sockets, and ICMP are not limited by Landlock ABI 4. The tier was run on Ubuntu 24.04 (Linux 6.8, Landlock ABI 4, cgroup v2 with cpu, memory and pids delegated) as uid 1003 and as root with the tier capped.
