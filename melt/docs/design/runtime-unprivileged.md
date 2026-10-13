# Unprivileged service launch

Status: design approved by the owner on 13 October 2026 with the decisions below. Not built yet.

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
