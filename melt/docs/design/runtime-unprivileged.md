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
3. Points every program of the tree at the image's own dynamic loader and libraries, and starts the entry binary from the tree, so the host libc is never mixed in. A program the service starts gets the same ("Starting other programs of the image").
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
- No user remap. The service runs as the invoking user, whatever user the image names, so it can read that user's files wherever Landlock allows. A program that insists on switching uid or dropping privileges fails at that step, because the invoking user cannot.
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

## Owner decisions (18 October 2026)

- A program in a container can start another program of that same container. On this tier, every program the service starts runs with the image's own loader and libraries, never the host's. The mechanism is a design choice for `melt-runtime-unprivileged-exec`, such as small static shims in the tree that start each program through the image loader. Allowing the host loader is ruled out.
- The tier never assumes it starts with root. Root inside the container would change nothing on this tier.
- A root container user is a bad pattern. An image that names a non-root user is the normal case, and the tier must run it rather than refuse it.

## Starting other programs of the image

Design and build of `melt-runtime-unprivileged-exec` (18 October 2026), under the owner decisions above.

### The problem

There is no mount namespace, so a path inside the image is not a path the kernel sees. A dynamic program names its loader by an absolute path in its `PT_INTERP` header, such as `/lib64/ld-linux-x86-64.so.2`. When a service starts a program of its image, the kernel opens that path on the host. Landlock refuses the host's loader, so `execve` fails with `EACCES`. Platform's first `git --exec-path` failed this way. Starting the entry binary as `ld.so --library-path <tree libs> <entry>` fixed only the entry, and it made the entry's own path wrong: `/proc/self/exe` and `current_exe()` name the loader, not the program. Platform starts its worker with `Command::new(current_exe())`, so that path would also fail.

### Choices weighed

1. **Static shims.** Each dynamic program in the tree is replaced by a small static binary that runs `<loader> --library-path <libs> --argv0 <argv0> <program>.real`. It keeps `argv[0]`. It cannot keep `/proc/self/exe`: the process that runs the program was started from the loader, so `current_exe()` names the loader, and Platform's worker start runs `ld.so` with the worker's arguments. Melt would also have to build and ship a static binary for each CPU. Refused.
2. **The host loader.** Ruled out by the owner.
3. **Rewrite each program's loader path and library path, in a copy in the tree.** Chosen. The kernel then starts the program itself and loads the image's loader from the tree. `/proc/self/exe` is the program in the tree, `argv[0]` is what the caller passed, and a program that runs `current_exe()` or `$ORIGIN` paths starts again the same way.
4. **`LD_LIBRARY_PATH` with a rewritten loader path.** Every child inherits it, including a host program that an image program starts. `initdb` runs `postgres` through `popen`, which runs the host's `/bin/sh`. That shell would load the image's libc under the host's loader. Refused as the library path. Option 3 puts the library path inside each program instead.

### The mechanism

After the layers are merged (`unpriv::merge`), `retarget::tree` walks the tree once. It reads the head of each regular file. It changes no file in place: a file it changes is written as a new file next to it and renamed over the tree's entry. The tree's entry is a hard link into the layer cache, so the rename replaces only the link, and the cache's inode is never written. Files that were one inode in a layer, such as the many names of `git` under `git-core`, stay one new inode, so a rewritten copy is made once.

- **A dynamic program.** An ELF64 little-endian file with a `PT_INTERP` header and no `DT_SONAME`. Its copy gets one new read-write `PT_LOAD` segment at the end of the file. The segment holds a new program header table, a new loader path, a new dynamic section, and a new library path. `PT_PHDR`, `PT_INTERP`, and `PT_DYNAMIC` point into it. `e_phoff` is moved to it, and its file offset is chosen so that the old rule for `AT_PHDR` and the kernel's current rule give the same address. The loader path is the program's own `PT_INTERP` resolved inside the tree. When the tree has no file there, it is the loader `plain::find_loader` finds in the tree. When the tree has no loader, it is a tree path that does not exist, so the start fails with `ENOENT` and never reaches the host's loader. The dynamic section gets one `DT_RPATH`: the program's own entries first (`$ORIGIN` entries unchanged, absolute entries moved into the tree), then the image's library directories. Those are the directories of the image's `/etc/ld.so.conf` and `/etc/ld.so.conf.d/*.conf`, then `/lib/<triple>`, `/usr/lib/<triple>`, `/lib`, and `/usr/lib`, each resolved in the tree. A `DT_RUNPATH` becomes this `DT_RPATH`. A `DT_RPATH` of the program applies to every library loaded for it, and a `DT_RUNPATH` applies only to the program's own direct needs.
- **A shared library with `DT_RPATH` or `DT_RUNPATH`.** It gets the same new segment, with no loader path. Its own entries are kept and moved into the tree, and they become one `DT_RPATH`. The loader then also searches the program's `DT_RPATH` for that library's needs. A library with neither is not changed. It stays a hard link.
- **A script.** A file with an execute bit whose first line is `#!/<path>`, where the path resolves to a file in the tree. Its copy names the tree's interpreter instead, which is itself a rewritten program. A line longer than the kernel's 255 bytes is left alone.
- **Anything else** stays a hard link: static programs, data, and 32-bit or big-endian ELF files. Landlock refuses the host loader that one of the last two would ask for.

The image's loader never reads a host library. It searches the program's `DT_RPATH` before `LD_LIBRARY_PATH` and before `/etc/ld.so.cache`. On this tier Landlock refuses the host's cache and the host's library directories, so a library that is missing from the image fails by name ("cannot open shared object file"). It never falls back to the host. No variable is needed, so a program that clears its children's environment still starts them correctly.

The entry binary uses the same path. The launcher runs the rewritten entry directly, not through `ld.so`.

### What a program sees

- `argv[0]` is what the starter passed. For the entry, an image `argv[0]` with a slash becomes the entry's path in the tree, so a program that finds itself through `argv[0]` finds the tree's copy. A bare name stays as written, and the in-tree `PATH` resolves it.
- `/proc/self/exe` and `current_exe()` are the program's path in the tree, such as `<container>/root/usr/local/bin/platform`. Running it again starts the same rewritten program with the image's loader. Platform's worker start and its Git hook path (`HOOK_EXE_ENV`) work.
- `$ORIGIN` is the program's directory in the tree.
- The rewritten program is a different file from the image's. Its size and its checksum differ. A program that hashes itself sees the copy.

### The image user

The service runs as the invoking user. An image's `User` and a spec's `user` do not change that, and neither is refused, so neither needs `weak_isolation_ok`. This follows the owner decision: the tier never assumes root, and a non-root image user is the normal case. A private network still needs `weak_isolation_ok`. A writable root is still refused.

### testpg

`plain::image` uses the same `retarget::tree` on the flattened image, once per digest. `initdb` and `postgres` are started directly. `initdb` starts `postgres` through the host's `sh`, and `postgres` then gets the image's loader and libraries from its own headers. The hand-written `postgres` script and `postgres.real` are gone. The rewritten image is unpacked to `rootfs/<digest>.exec`, so a `rootfs/<digest>` that an older build made and still uses is left alone. For a uid with no passwd entry, the image's `libnss_wrapper.so` is preloaded by name (`LD_PRELOAD=libnss_wrapper.so`). An image program finds it in the image through its `DT_RPATH`. The host's `sh` that `initdb` starts looks the name up among host libraries, so it loads the host's own copy or none, never the image's.

### Not covered by this mechanism

- A program started by an absolute image path, such as `/usr/bin/git`, is the host's file at that path, because there is no mount namespace. Landlock refuses it. Programs found through `PATH` work.
- A program that runs `/bin/sh` by its absolute path, such as `system()` and `popen()` in glibc, gets the host's shell, which Landlock refuses.
- A library with an absolute `DT_RPATH` entry is moved into the tree, but a library loaded by `dlopen` with an absolute host path is the host's file, and Landlock refuses it.
- A symbolic link in the image with an absolute target names the host's file, so a library reached through one fails with "cannot open shared object file". Distribution images write relative links. Platform's deploy test writes its image that way (`platform-deploy-test-unprivileged`, 18 October 2026).
- A file a program reads by an absolute image path is the host's file. Git reads `/etc/gitconfig`. Where the host has one, Landlock refuses it and Git stops with "unknown error occurred while reading the configuration files". Platform's worker sets `GIT_CONFIG_NOSYSTEM=1`.
- Git starts its helpers from its compiled-in exec path, which `git --exec-path` prints as `/usr/lib/git-core`. That is the host's directory. Platform runs `git-http-backend` from that path (`platform/src/worker.rs`, `run_backend`), so the start fails with `EACCES`, and Platform's deploy test cannot pass on this tier (`platform-deploy-test-unprivileged`, blocked 18 October 2026).

## What was built

- `Runtime::open` calls the tier probe. Root (euid 0) wins. Otherwise rootless is tried, and then unprivileged. The rootless launcher (`melt-runtime-rootless`) is not part of this build, so its probe says so and the order falls through to the unprivileged tier. `Runtime::tier`, `Runtime::notes` (why a better tier was not used, and limits the host cannot give) and `Runtime::warning` report the choice. `MELT_RUNTIME_TIER` (`root`, `rootless`, or `unprivileged`) caps the tier. It only lowers the choice. The tests use it to run this tier as root in the privileged CI image.
- The unprivileged probe needs Landlock ABI 4 (Linux 6.7, for TCP rules) and a seccomp filter for the CPU. An older kernel makes the tier unavailable, and `Runtime::open` names that.
- Layers are unpacked once per digest into `<cache>/layers/<hex>` (`$XDG_CACHE_HOME/melt`, as `testpg` does), with whiteouts kept as marker files. The merged tree is `containers/<id>/root`. A file is a hard link into the cache, and a file under an image volume (`Volumes` in the image configuration) is copied. When the file system refuses a link the file is copied.
- Landlock handles every file right and both TCP rights. The tree gets read and execute only. Write rights go to `containers/<id>/data` (also `HOME`), `containers/<id>/tmp` (`TMPDIR`), the image's volume paths, and read-write mounts. A read-only mount gets read. `/proc` is readable and four `/dev` files are usable. Ports are the health probe's port and `ServiceSpec::tcp_ports` (0 allows a random port), for bind and connect alike.
- Mounts are not remapped to their target path, because there is no mount namespace. The service reads the host source path from `MELT_MOUNT_<TARGET>` (`/run/secrets` is `MELT_MOUNT_RUN_SECRETS`).
- A spec the tier cannot honour is refused by name: a private network. `ServiceSpec::weak_isolation_ok` accepts it. A `user` override and an image user other than root are not refused (owner decisions, 18 October 2026; `melt-runtime-unprivileged-exec`): the service runs as the invoking user. `melt deploy` sets it, and prints the warning. A writable root (`read_only_root: false`) is always refused, because the tree shares inodes with the cache.
- The tier is in `services/<name>.json` and in the container record (a runtime of another tier does not adopt it), in `ServiceStatus::tier`, and in each `deployments.jsonl` line of `melt deploy` (`tier`). `melt deploy` and `melt deploy status` print `launcher tier:` and the weak-isolation warning. The deploy spec takes `ports: [..]` for `tcp_ports`.
- The cgroup is a child of the user's delegated cgroup, joined before Landlock and seccomp are applied. Every runtime of the user shares that cgroup, so the sweep of a service's leftovers touches only cgroups whose container directory is under the runtime's own root (`melt-runtime-unprivileged-exec`). Before that, a deploy killed another runtime's service of the same name. When it cannot be made, services run without limits, and `Runtime::notes` and the warning say `no cgroup limits`.
- `put_file` and `read_file` are refused on this tier, because they go through `/proc/<pid>/root`, which is the host's root here.

Not covered: the cases listed under "Not covered by this mechanism" above. UDP, Unix sockets, and ICMP are not limited by Landlock ABI 4. The tier was run on Ubuntu 24.04 (Linux 6.8, Landlock ABI 4, cgroup v2 with cpu, memory and pids delegated) as uid 1003 and as root with the tier capped.
