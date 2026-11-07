# Runtime: the OCI launcher

Status: built in four features, `melt-oci-launcher`, `melt-runtime-hardening`, `melt-runtime-restart-recovery`, and `melt-runtime-rootless`. Pattern source: fastenv (`crates/fastenv`, read when the launcher was written, not linked then). Crate: `melt-runtime`.

Direction change, 23 October 2026 (`docs/decisions.md`): `melt-runtime` links fastenv's library and starts containers through a provider. The owner decision of 1 November 2026 (`docs/decisions.md`, 2026-11-01) amends it: Melt keeps both launchers. The launcher described below is the legacy launcher and stays the default. The native fastenv provider is opt-in and experimental, chosen only by `provider: fastenv` in a spec. "Provider contract" at the end is the interface between them. `LocalProvider`, the native deployment client and the scheduler's `NativeLauncher` implement it, with advisory evidence against a test double.

This document is the product of plan M1. One agent should be able to rewrite `melt-runtime`'s launcher from it in one day.

## Rule

`melt-runtime` starts an OCI image as a service on a Linux host. It uses Linux namespaces, cgroups v2, and an overlay root filesystem, and nothing else. There is no daemon, no Docker, and no crun. Melt keeps two protocols: the OCI image spec (layout, manifest, index, config, layers) and the OCI distribution spec (pull by digest). The OCI runtime spec is the model for what a container gets, but melt writes no `config.json`, because nothing else reads it.

An image is named by its digest. A tag alone is refused everywhere, so what runs is always what was verified.

## What a launch does

The host process that links `melt-runtime` runs as an ordinary user (rootless mode) or as root (root mode, the explicit opt-in). "Rootless mode" below says what differs. One call, `Runtime::deploy`, does all of this:

1. Resolve the digest in the local image store. An image index is narrowed to the `linux` manifest for the host architecture. Every manifest and config blob is hashed again when it is read.
2. Unpack each layer once, into `layers/<hex>/`, hashing the compressed bytes while reading them. A digest mismatch stops the launch before any file lands.
3. Make a cgroup `<cgroup_root>/<container id>` and write `memory.max`, `pids.max`, and `cpu.max`.
4. `clone(2)` a child with new mount, PID, UTS, IPC, and (unless the service asks for the host network) network namespaces. The parent writes the child into the cgroup, then releases it through a pipe.
5. The child, now PID 1 of its namespace, does the following and then `execve`s the image's entrypoint:
   - enters a new cgroup namespace, so its own cgroup is its root;
   - sets the hostname to the service name;
   - makes every mount private;
   - mounts overlayfs at `containers/<id>/rootfs`, with the layer directories as `lowerdir` (top layer first) and a fresh `upper` and `work`;
   - mounts `/proc`, a small `/dev` tmpfs with `null`, `zero`, `full`, `random`, `urandom`, and `tty`, a private `devpts` instance at `/dev/pts` with `/dev/ptmx` linked to it, a read-only `/sys`, a read-only cgroup2 at `/sys/fs/cgroup`, and tmpfs at `/tmp`, `/run`, and `/dev/shm`;
   - `pivot_root`s into the overlay, detaches the old root, and remounts `/` read-only;
   - brings up `lo` in a private network namespace;
   - sends stdout and stderr to `containers/<id>/log`, and stdin to `/dev/null`;
   - sets `no_new_privs`, drops every capability outside the default set from the bounding set, switches to the image's `User` with its supplementary groups (see Users below), and for a root user lowers the effective, permitted, and inheritable sets to the default set;
   - installs the default seccomp filter (see Seccomp below), last, so that nothing before `execve` runs under it.
6. Wait for the health probe. A healthy new container replaces the old one. An unhealthy one is stopped, and the old one keeps running.

The child does no heap allocation between `clone` and `execve`. The test harness and the host process are multi-threaded, and a raw `clone` skips glibc's fork handlers, so an allocation there could deadlock on a lock another thread held. Every path, argument, and environment string is prepared before `clone`. For the same reason the child switches user with the raw `setgroups`, `setresgid`, and `setresuid` system calls. glibc's wrappers signal every thread they believe exists, and after a raw `clone` they still believe the parent's threads exist, so they wait forever. The first privileged test run hung exactly there. The child reports a failure as a fixed eight-byte record (step, errno) on a close-on-exec pipe. End of file on that pipe means `execve` succeeded.

The child's first step closes every inherited descriptor from 3 up, except its sync pipe, its error pipe, and the log file, with `close_range(2)`. The runtime opens every descriptor close-on-exec, but a host library may not. The child also runs for a while before `execve`, and it must not hold copies of the parent's files that long. The test `a_container_inherits_no_descriptor_but_its_stdio` leaves a descriptor open without close-on-exec, deploys a container, and checks that PID 1 holds only stdio and its own sockets. `close_range` needs Linux 5.9. The launcher already needs 5.4 for `waitid(P_PIDFD)`.

The default capability set is Docker's default set, kept so that ordinary images run: `CHOWN`, `DAC_OVERRIDE`, `FSETID`, `FOWNER`, `MKNOD`, `NET_RAW`, `SETGID`, `SETUID`, `SETFCAP`, `SETPCAP`, `NET_BIND_SERVICE`, `SYS_CHROOT`, `KILL`, `AUDIT_WRITE`.

## Rootless mode

`Runtime::open` picks the tier (see "Privileges"): root mode when the process is root, then rootless mode when the host meets its prerequisites, then the unprivileged tier. `MELT_RUNTIME_TIER` caps the choice lower. Everything above runs in both container modes. Rootless mode changes these steps:

- **User namespace.** The `clone` adds `CLONE_NEWUSER`. The child waits on the sync pipe with no ids mapped. The parent writes the maps with `newuidmap` and `newgidmap` (the `uidmap` package, setuid helpers), then releases the child. Container id 0 maps to the host user. Container ids 1 to 65535 map to the first 65535 ids of the user's subordinate range in `/etc/subuid` and `/etc/subgid`, so an image's `postgres` (uid 999) is host id `start + 998`. PID 1 of a container belongs to the host user.
- **cgroup.** The cgroup root is below the nearest cgroup, at or above the process's own, that the user may write and that holds the `memory`, `pids`, and `cpu` controllers (or holds no process, so they can be enabled). On a systemd host that is `user@<uid>.service`. A relative `cgroup_root` goes under it. An absolute path outside it keeps only its last part there. Nothing outside the user's subtree is written.
- **Overlay.** The child mounts overlayfs inside the user namespace with `userxattr` (Linux 5.11), so the opaque marker is `user.overlay.opaque`. The runtime root must be on a file system that holds `user.*` extended attributes (ext4, xfs, tmpfs on Linux 6.6 or later).
- **Device nodes.** `mknod` is refused in a user namespace, so each node in `/dev` is the host's, bind-mounted onto an empty file.
- **sysfs.** A new sysfs needs a network namespace the user namespace owns. On the host network the child bind-mounts the host's `/sys` and remounts it read-only (best effort).
- **Helper process.** Files the host user does not own (subordinate ids) cannot be written, chowned, read, or deleted by the host process. A short-lived helper, a plain `fork`, enters a user namespace (a new one with the same maps for unpacking a layer and deleting a tree, the container's for `put_file` and `read_file`), does the one job, and exits. Unpacking in a new user namespace is what lets `lchown` give a file to a subordinate id.
- **Network.** The host network only. A private network needs `setns` into a network namespace, which needs `CAP_SYS_ADMIN` in the caller's own user namespace, so `Runtime::deploy` refuses `Network::Private` in rootless mode with `Error::Unsupported`. `publish_loopback` and the in-namespace probes are for root mode. A private network for rootless mode needs `passt` or `slirp4netns`. Neither is built, and neither is required.

`testpg` and `testmail` on a rootless runtime use the host network. Postgres is started with `-c port=<free port> -c listen_addresses=127.0.0.1`, so nothing listens beyond loopback, and no port is published. The image's entrypoint still starts as root inside the user namespace and drops to `postgres`, now a subordinate id. Greenmail keeps its fixed ports (3143 and 3025) and binds `127.0.0.1`, so one `TestMail` runs per host at a time.

## Seccomp

Every container runs under a default seccomp filter. The source is moby's default profile, the profile the OCI runtime spec's `linux.seccomp` field is usually filled from: <https://github.com/moby/profiles/blob/6fe7deb1b9fb7c0397a4593480d7d22b9ee8caef/seccomp/default.json>, commit `6fe7deb` of 17 September 2026. The OCI runtime spec defines the field and its format, not a default list, so that profile is the documented default every OCI runtime ships.

The filter is that profile as it applies to a melt container, which holds the default capability set above and never `CAP_SYS_ADMIN`:

- An allow list. A call not on it fails with `EPERM`, the profile's default action. The list is the profile's unconditional group, its group for kernels from 4.8 (`ptrace`, `process_vm_readv`, `process_vm_writev`), its group for this architecture, and `chroot`, the only capability-gated group whose capability melt keeps. So `mount`, `umount2`, `unshare`, `setns`, `pivot_root`, `keyctl`, `add_key`, `bpf`, `perf_event_open`, the module calls, `kexec_load`, `reboot`, the new mount API (`fsopen`, `open_tree`, `move_mount`), `io_uring_setup`, `userfaultfd`, and the NUMA policy calls are refused.
- `socket` only for the address families the profile lists, `personality` only for its five personas, and `clone` only when its flags carry none of the namespace bits (`0x7E020000`).
- `clone3` fails with `ENOSYS`, as in the profile. Its flags sit behind a pointer that seccomp cannot read, and `ENOSYS` makes glibc fall back to `clone`, whose flags the allow list checks. A test starts a thread inside the filter to prove the fallback works.

An allow list, not a deny list, was chosen because it refuses what it has never heard of: a system call added to the kernel later, and every x32 call number on x86_64, which a deny list keyed on x86_64 numbers would let through.

`seccompiler`, the rust-vmm crate that Firecracker uses, compiles the two programs to BPF before `clone`. It is pure Rust with `libc` as its only dependency, so no C toolchain or `libseccomp` is needed. The child installs them with `seccompiler::apply_filter`, which makes no allocation. Syscall numbers come from seccompiler's generated tables, plus the four `*xattrat` calls of Linux 6.13 (463 to 466), which those tables predate. The filter, its list and its tests moved into fastenv with the launcher (feature `fastenv-launcher-from-melt`): `crates/fastenv/src/launcher/seccomp.rs` compiles the programs, and this launcher installs them through `melt-runtime/src/seccomp.rs`, unchanged. The list in `crates/fastenv/src/launcher/seccomp_profile.rs` is generated, never edited by hand. The generator is `crates/fastenv/scripts/gen-seccomp-profile.py`. Its inputs are local:

- `crates/fastenv/seccomp/moby-default.json`, a vendored copy of the profile at <https://github.com/moby/profiles/blob/6fe7deb1b9fb7c0397a4593480d7d22b9ee8caef/seccomp/default.json>, commit `6fe7deb1b9fb7c0397a4593480d7d22b9ee8caef`. The profile is Apache-2.0, like the rest of moby. The generator refuses a copy whose SHA-256 is not `6416b47770785a41ac59073cdc77d9fe98517df2799dc83ef207e622de3053f6`.
- `crates/fastenv/seccomp/syscall-numbers.json`, the syscall numbers for x86_64 and aarch64, taken from seccompiler 0.5.0's generated tables (`src/syscall_table/` in the crate source) plus the four `*xattrat` calls of Linux 6.13. The generator refuses a copy whose SHA-256 is not `c164fc0f52beb15de63a7e3bd559d56a09854c0a05b485ddb0efa531b5f6d663`.

Run it from the repository root: `python3 crates/fastenv/scripts/gen-seccomp-profile.py` rewrites the file, and `--check` fails when the file differs from what the generator outputs. Both read only the two vendored files and need `rustfmt`, so they work in a CI container whatever its cargo cache holds. The numbers file is rewritten by hand with `python3 crates/fastenv/scripts/gen-seccomp-profile.py --refresh-numbers --tables <seccompiler source>/src/syscall_table`, which prints the new hash to pin in the generator and here. `scripts/ci-gates.sh` runs `--selftest` and `--check` in the `fast` and `ci` gates, so a hand edit to the list, or to the vendored profile, fails CI. Nothing is fetched from the network. To move to a newer profile, replace the vendored copy, update the commit and hash in the generator and here, and run the generator. To move to a newer seccompiler, refresh the numbers file the same way. A name with no number on the architecture, such as the 32-bit `fcntl64`, is left out, because no such call exists there. x86_64 and aarch64 are supported. Another architecture is refused at launch by name.

## Users

The image `User` field is resolved against the image's own `/etc/passwd` and `/etc/group`, never the host's. The files are read from the unpacked layers, top layer first, as the overlay would show them. The first layer that has the file wins. A whiteout of the file or of `etc`, or an opaque `etc`, hides every layer below it. A symlinked passwd file is refused rather than followed. The rules follow runc's `GetExecUser`, so an image runs as it does under Docker:

- empty means uid 0 and gid 0;
- `name` or `uid`, then optionally `:group` or `:gid`;
- a name the image does not define refuses the launch as `Error::Refused` at the step "resolve the image user", before any cgroup or process exists;
- a numeric uid need not be in the file. Its gid is the entry's gid when it is there, and 0 when it is not. The first slice gave such a uid a gid equal to the uid. It now gets 0, as under runc and Docker, because an image must run as it does under Docker;
- the supplementary groups are every group in `/etc/group` that lists the user's name;
- `HOME` comes from the passwd entry when the image and the spec do not set it, and is `/` when there is no entry.

## Images

### The store

The store is itself an OCI image layout: `blobs/sha256/<hex>` under the runtime root. A blob enters the store only through one function. It streams the bytes to a temporary file in the same file system, checks the length against the descriptor, checks the SHA-256 against the digest, and only then renames the file into place. A blob that fails either check never appears under `blobs/`.

Two sources fill the store:

- `ImageStore::import_layout(dir, reference)` copies one image out of an OCI image layout directory, such as the output of `docker save`, `skopeo copy oci:`, `buildah push oci:`, or `umoci`. It starts from the digest in the reference, not from `index.json`, so a tag in `index.json` cannot pick the image.
- `ImageStore::pull(registry, reference)` fetches the manifest and every blob from an OCI distribution registry with `GET /v2/<repository>/manifests/<digest>` and `GET /v2/<repository>/blobs/<digest>`, through `ureq`. The anonymous bearer-token challenge that public registries send is answered. Every response body goes through the same verifying writer.

A registry is reached over TLS with one trust authority given as PEM, following the melt rule for TLS. A test serves the registry over TLS with a certificate signed by a test authority, and pulls through it. Another authority is refused at the handshake, and plain HTTP to the TLS registry fails rather than downgrades. A registry on a trusted network may be reached over plain HTTP, but only by asking for it by name (`Trust::PlainHttp`). Plain HTTP cannot change what runs, because every byte is checked against its digest, but it shows image names and contents to the network.

### References

`ImageRef::parse` accepts `[registry/]repository[:tag]@sha256:<64 hex>` and a bare `sha256:<64 hex>`. A reference with no digest is `RefError::TagOnly`. A tag next to a digest is kept for display and never used to fetch. Only `sha256` is accepted, the algorithm every registry and builder uses.

### Layers

Layer media types accepted: the OCI `tar` and `tar+gzip` layer types, and the Docker `rootfs.diff.tar.gzip` type. A `zstd` layer is refused by name. OCI whiteouts become overlayfs whiteouts at unpack time: `.wh.<name>` becomes a 0:0 character device `<name>`, and `.wh..wh..opq` sets `trusted.overlay.opaque=y` on its directory. Owners, modes, and modification times are kept. Character devices, block devices, and FIFOs are made with `mknod`. Every path is checked against the layer directory after its parent is resolved, so a symlink in a layer cannot place a file outside it.

The runtime root must sit on a file system that overlayfs accepts as an upper directory, such as ext4, xfs, or tmpfs. `Runtime::open` refuses a root on overlayfs with a message that says so.

## Services

A `ServiceSpec` names the service, the image digest, optional arguments and environment, the limits, the network (`Private` or `Host`), the health check, the stop grace period, and whether the root is read-only (the default).

- `Runtime::deploy(spec)` starts the new digest beside the old container, waits for health, then stops the old one and records the new digest as `current` and the old one as `previous` in `services/<name>.json`.
- `Runtime::rollback(name)` deploys `previous` with the last spec. Rolling back twice returns to where you started.
- `Runtime::restart(name)` deploys `current` again with the last spec, for a service whose container died, was stopped, or whose record was refused.
- `Runtime::stop(name)` sends `SIGTERM` to the container's PID 1 through its pidfd, waits for the grace period, then writes `cgroup.kill` (and sends `SIGKILL` as a fallback). It reaps PID 1 when it is this process's child, removes the cgroup and the container directory, clears the container from the state file, and reports how PID 1 ended. An adopted PID 1 is not this process's child, so its exit is `Exit::Unobserved`.
- `Runtime::detach()` ends the runtime and leaves its containers running, for an upgrade of the host process or a `melt deploy` command that returns. Dropping a runtime stops its containers instead.
- `Runtime::gc()` deletes blobs and unpacked layers that no service's `current` or `previous` image uses. The previous image always survives, so a rollback never needs the network.

A service on the host network starts its new container while the old one still holds the port, so its replacement fails the health check and the old one keeps serving. A private network has no such conflict. Per-container network policy belongs to `melt deploy`.

`ServiceSpec::user` replaces the image's `User` when set. It takes the same forms (`name[:group]`, `uid[:gid]`), is resolved against the image's own files, is refused at "resolve the image user" when the name is undefined, and is kept in the state file, so a restart runs as the same user. A state file written before the field existed reads as no override.

## Published loopback ports

`Container::publish_loopback(container_port)` gives a service in a private network a port on the host's `127.0.0.1`, and on nothing else. The launcher binds a random loopback port and runs one accept thread. For each connection a new thread `setns(2)`s into the container's network namespace, connects to `127.0.0.1:<container_port>` there, and copies bytes both ways until either side closes. There is no veth, no bridge, no NAT, and no firewall rule, so a published port needs nothing from the host's network configuration, and the container's own listening sockets never appear in the host's namespace. The returned `Published` handle owns the listener. Dropping it closes the host port and leaves the container running. A connection to a port nothing listens on is accepted and then closed. This is the smallest thing the test helpers need. It is not `melt deploy`'s network model, which adds a real network and per-container policy.

`Container::put_file` and `Container::read_file` write and read one file in a running container's root through `/proc/<pid>/root`, as the launcher. They exist for test setup, such as handing a server a TLS key. The path must be absolute, with no `..`, and must not cross a symlink, because the host kernel resolves it. Use them only on trusted images.

## Test helpers

`melt_runtime::testpg` and `melt_runtime::testmail` start Postgres 16 and Greenmail. `melt_runtime::testreap` ties what a test starts to the test process's life. Neither runs a Docker CLI. Each image is named by tag and digest in the helper (`IMAGE`), and only the digest is used. The helper picks its path from the tier `Runtime::open` would choose. Root takes the container path. An ordinary user on a host that meets the rootless prerequisites ("Host requirements") takes the container path too, rootless, on the host network with Postgres told a free 127.0.0.1 port. Any other user takes the plain path. Melt must work on a stock host with no admin setup, and on such a host an ordinary binary cannot make a user namespace, so the plain path never needs one.

**Container path (root, the CI image).** A test process opens one `Runtime` on a persistent root, `target/melt-test-runtime` of its own build (or `MELT_TEST_RUNTIME_ROOT`), with cgroups under `/sys/fs/cgroup/melt-test-runtime`. The root holds the lock for the life of the process, so a second test process waits for the first. When a process opens the root it removes every container and cgroup a dead process left behind. The first run pulls each image by digest from Docker Hub over TLS. The helper reads the host's CA bundle and gives it to the registry client as the explicit authority, so the client itself still has no system roots. Later runs find the image in the store. **In the CI lane (`ci-local-oci-registry`):** when `FORGE_OCI_REGISTRY` is set, both paths pull from that host instead, over plain HTTP (`Trust::PlainHttp`), with the same repository and digest. That is the node registry a docker_api CI job reaches, since the job has no egress. Plain HTTP cannot change what runs, because every blob is checked against its digest. When the variable is unset, the pull goes to the image's own registry as above. Postgres starts as the image's root entrypoint and drops to `postgres` itself, as under Docker (starting as `postgres` fails, because `/run` is an empty tmpfs and the entrypoint's own `psql` ignores `PGHOST`). The host reaches it on a published loopback port. `TestPg::enable_tls` puts the server's key in the container with `put_file`. The container path needs root and cgroup v2, like the other launcher tests.

**Plain path (any other user).** The service is a plain process of the invoking user. The cache is `MELT_TEST_RUNTIME_ROOT`, else `$XDG_CACHE_HOME/melt`, else `~/.cache/melt`. It holds `images/` (the same digest-verified store, filled by the same pull), `rootfs/<digest>/` (the image's layers applied in order into one directory: blobs are hashed first, whiteouts delete, ownership and device nodes are skipped), and `run/<pid>-<n>/` (one service). The unpack happens once per digest. Every program of the unpacked image is pointed at the image's own loader and libraries by the unprivileged tier's mechanism (`retarget::tree`, `runtime-unprivileged.md`, "Starting other programs of the image"), and is started directly, so the host's libc is never mixed in, also in a program that another program starts. The rewritten image is `rootfs/<digest>.exec/`. Unpack, prepare, retarget and the ready marker run under an exclusive `flock` on `rootfs/<digest>.exec.lock`, and the marker is checked again once the lock is held. Two threads or two processes that start one image at once then share one finished tree, and neither rewrites it while the other does. Docker's entrypoint and its user switch are skipped. Postgres runs `initdb` and then `postgres` directly, with `--locale=C.UTF-8`, `--auth-host=scram-sha-256`, the superuser password in a pwfile that is deleted after `initdb`, `listen_addresses=127.0.0.1`, a random free loopback port (retried when it is taken before Postgres binds), no Unix socket, and a data directory inside the run directory. `initdb` starts `postgres` itself, through the host's `sh`, and `postgres` gets the image's loader from its own headers. Greenmail runs the image's JVM the same way, with its SMTP, IMAP, and API ports on random loopback ports. When the invoking uid has no passwd entry (`docker run --user N`, a CI sandbox that maps the host uid), `initdb` and `postgres` would stop at `getpwuid(geteuid())` with "could not look up effective user ID". Then the run directory gets a one-line `nss-passwd` and `nss-group` for that uid and gid, and the pinned image's own `libnss_wrapper.so` is preloaded by name (`LD_PRELOAD=libnss_wrapper.so`: an image program finds the image's copy through its `DT_RPATH`, and the host's `sh` finds the host's own copy or none, never the image's) with `NSS_WRAPPER_PASSWD` and `NSS_WRAPPER_GROUP` set. Nothing comes from the host. An image without the library makes testpg fail loud, naming `libnss_wrapper.so`. A uid that has an entry takes the path above unchanged. The CI image gives the job's uid no entry of its own, so this is the only one there. An entry the job's own process gets from a preloaded nss_wrapper is not seen by `initdb`, whose environment is cleared, yet it would make testpg skip this step (`ci-testpg-nss-wrapper-uid`, `ci/docker-entrypoint.sh`). `MELT_TEST_NO_IDENTITY=1` turns the fix off, for the defeat run. `TestPg::enable_tls` writes its keys in the run directory.

**Hand runs share one cache.** CI sets `MELT_TEST_RUNTIME_ROOT`, so every test process and every child test process uses one store and pulls each image once. A hand run without it still shares one cache: `testchild::in_child` gives a child the cache its parent resolves (`$XDG_CACHE_HOME/melt`, else `~/.cache/melt`) as `MELT_TEST_RUNTIME_ROOT` when the parent has none. A child that gets a fresh `XDG_CACHE_HOME` (`runtime_spans`, stage5's lifecycle test) then finds Postgres where the parent keeps it and does not pull it again from Docker Hub. A test that needs an isolated cache sets `MELT_TEST_RUNTIME_ROOT` for its child itself, or removes it with `Command::env_remove`, as `unprivileged.rs` does. To share the store between plain and container runs on a host, set `MELT_TEST_RUNTIME_ROOT=$HOME/.cache/melt` for the whole run (`melt-test-in-child-shares-runtime-cache`).

The plain path stays inside the user's delegated cgroup. It finds the `user@<uid>.service` ancestor of its own cgroup, makes a child `melt-test-<pid>-<n>` there with `memory.max` 4 GiB and `pids.max` 2048, and the shell joins that cgroup before it `exec`s the program, so every child of the service is inside it. If the child cgroup cannot be made, the error says why and names `MELT_TEST_ALLOW_NO_CGROUP`. Setting it to `1` runs the service without limits. Nothing else turns the limits off. When a process first uses the cache it removes the run directories and cgroups of dead processes and kills a leftover `postgres` named by its `postmaster.pid`. The drop of a service kills its cgroup (or its process group when it has none), waits, removes the cgroup, and removes its run directory. The `testreap` watchdog of `run/` (below) kills a service whose test process was killed, so it does not wait for the next process.

**Processes that outlive a killed test (`testreap`).** `melt deploy` exits and leaves its services running (`deploy.md`, "Commands"), and a plain test service is not its test's child either. A test stops them when it unwinds, and a killed test process never unwinds. `melt_runtime::testreap` ties them to the test process instead, and touches nothing else on the host. A test keeps each run in `<runs>/<pid>-<tag>`, where `<pid>` is the test process, and every process of a run names that directory on its command line: `melt` gets the run's spec, a service's program is a path in the run's tree, and Postgres gets its data directory. `guard(runs)` starts one watchdog per runs directory per test process: a `sh` in a process group of its own that checks the test process once a second by pid and start time. Once it is gone, by any means including `SIGKILL`, the watchdog kills every process whose command line names `<runs>/<pid>-`, with its process group when it leads one, and removes those runs. `reap(pattern)` does the killing at once, and a test's own teardown calls it after `melt deploy stop`. `sweep(runs, stop)` is for a test process that starts: each run whose process is gone is stopped, reaped, and removed. `MELT_TEST_NO_REAPER=1`, or set to one runs directory, starts no watchdog, for a test that leaves orphans on purpose and for the defeat run. `tests/testreap.rs` kills a child test process and checks both, with stand-in services. `melt-cli`'s and Platform's deploy tests use it on their runs, and Platform's `tests/deploy.rs` proves it after a real deploy.

**Only a cluster the harness started.** `shared()`, `TestDb`, `TestPg`, and `SharedPg::psql` refuse any Postgres the harness did not start itself, in both tiers. At start, `TestPg` makes a random token and writes it into the cluster as the superuser's role setting `melt.harness_token` (`alter role postgres set ...`, because `alter system` refuses a custom name the server has not seen). The token lives in memory in `TestPg` and `SharedPg`. Every connection reads it with `current_setting` before it is used. A cluster with no token (the demo's Postgres, or any plain cluster) and one with another process's token are refused, and the error names which. No environment variable (`DATABASE_URL`, `PGPORT`, `PGHOST`) and no port can point testpg at a cluster, because testpg reads none and always starts its own. The plain-process tier stays supported. The no-root rule is honoured by that tier, so testpg does not refuse to run outside a container. It refuses to use a Postgres it did not start. `tests/testpg_harness_marker.rs` covers the refusals and the environment.

**Other pinned Postgres images.** `IMAGE` is plain Postgres 16. `PGVECTOR_IMAGE` is Postgres 16 with the `vector` extension, pinned by digest, for a caller whose schema needs pgvector (Superfield's master seed does). It is the same Debian build of Postgres 16, so the programs sit in the same directory. `TestPg::start_image(image)` and `start_image(image)` start one, as `start` does with `IMAGE`. `shared_image(image, cluster_roles)` is the shared cluster of a test binary for that image, keyed by image and roles. `cluster_roles` names the roles a seed creates for the whole cluster the same way every time; the shared cluster tolerates those and still refuses any other role, so a test that creates a role of its own keeps calling `start_image`. `server_programs(image)` returns the image's Postgres program directory, unpacked and retargeted as on the plain path, with the nss_wrapper variables of a uid that has no passwd entry, for a test whose subject starts Postgres itself from a bin directory. It refuses root, which `initdb` refuses to run as. A reference without a digest is refused by every one of them. Superfield's `sf_db::testdb` is the consumer (docs/architecture.md at the repository root, "How a test gets a database").

**Native backend selection, as implemented (`melt-runtime-testhelpers-native`).** `MELT_TEST_BACKEND` selects the backend of `TestPg::start_selected` and `TestMail::start_selected` (`TestPg::start_on(backend, image)` and `TestMail::start_on(backend)` take it directly). Unset or `legacy` is the launcher described above and stays the default. `fastenv` asks for the native provider. Any other value is an error. `start`, `start_image` and the `shared` helpers do not read the variable, so every existing consumer is unchanged. A native request is judged by `testrt::native_refusals` against `NATIVE_OBSERVED`, the recorded observation of the native client, and refused before any pull or process, with each field named and no fallback to the legacy launcher. Result today: both helpers are `unsupported` on the native provider. Postgres is refused for `user` (its entrypoint starts as root and drops to `postgres`, and the native job runs as the invoking user), `image` (the image tree is held and fenced but not mounted), `volumes` (`PGDATA`), `ingress` (loopback publication) and `health` (a login probe is not a version 1 health kind). Greenmail is refused for `image`, `ingress` and `health` (a tcp probe against the real server is unobserved). The verdict comes from the helper's own needs, so a trivial image or a bypassed startup user does not change it, and even a profile whose fields were all claimed supported starts nothing, because melt-runtime has no native server start. Evidence: `tests/testhelpers_native.rs`, advisory, no container and no fastenv server. The TLS, auth, seed, per-suite-role and readiness cases of the real helpers ran only on the legacy launcher. Not done, and owner decisions still open: which image-user and mount profile the native tier will support for Postgres, and whether any helper's default ever switches. Neither is decided here.

**Native default gate (`melt-runtime-native-default`).** `melt native-default-gate` evaluates the consumer matrix that must pass before any default change, and refuses today: every native consumer has an unsupported profile field and no native proof reaches the minimum tier. The default stays the legacy launcher. Under the owner decision of 1 November 2026 (`decisions.md`), native stays the non-default experimental provider. The matrix, the rules and the result are in [deploy.md](deploy.md), "Native default gate".

Neither path needs a `psql` on the host. `TestPg::psql` and the readiness check go through `melt-pg`, and `TestPg::enable_tls` makes its keys with the host's `openssl` in a scratch directory. The tests fail with a message that says what is missing when neither path can run.

## Restart recovery

A runtime process that restarts, crashes, or is upgraded finds the containers the last one started and manages them again. `Runtime::open` does it before it returns.

### What is persisted, and where

`services/<name>.json` under the runtime root holds, for each service:

- `current` and `previous`, the digests that deploy and rollback use;
- `spec`, the whole `ServiceSpec` of the last deploy (image, arguments, environment, limits, network, health check, read-only root, stop grace), so a new runtime can health-check, roll back, and restart without being told again;
- `container`, while one runs: its id, PID 1 as the host sees it, PID 1's start time (field 22 of `/proc/<pid>/stat`, in clock ticks since boot), the boot id from `/proc/sys/kernel/random/boot_id`, and its network;
- `note`, why no container runs when a runtime found it dead or refused its record.

The record names no path. The cgroup is `<cgroup_root>/<id>` and the container directory is `containers/<id>`, both derived from the id under the runtime's own roots, and an id holds only `[a-z0-9-]`. A forged record therefore cannot point the runtime at another cgroup or directory.

`services/` is 0700, and each file 0600, owned by the runtime's user (root). A file is written to a fresh temporary file in `services/` (`create_new`, mode 0600), synced, and renamed over the old one, and the directory is synced, so a crash leaves the old file or the new one, never half of either. Older state files with only the two digests still read.

### How a recorded container is verified

A PID alone proves nothing: after PID 1 dies, the number can come back as any process. A record is adopted only if all of these hold:

1. The boot id is this boot's. Otherwise the host rebooted, every container is gone, and the record is reported dead.
2. The PID is listed in the container's own `cgroup.procs`.
3. The PID's start time equals the recorded one. A reused number has a later start time.
4. A pidfd opened on the PID passes checks 2 and 3 again, and has not exited. The pidfd then names that one process for its whole life, so every later signal (`pidfd_send_signal`), exit check (pidfd readability and `waitid(P_PIDFD)`), and network namespace lookup goes through it and can never reach a reused number.

When a check fails, the runtime decides between two outcomes:

- Dead: the cgroup holds no process, or the boot changed. The empty cgroup and the container directory are removed, the record is cleared, and the note says "PID 1 ended while the runtime was down". `Runtime::restart` starts the service again.
- Refused: the cgroup still holds processes, but the PID is not among them or its start time differs. The record named a reused or foreign PID. The record is cleared and the note says so. The named process is never signalled. The container's own cgroup is left alone until `Runtime::restart` or `Runtime::deploy` sweeps it.

A sweep kills and removes only cgroups under the runtime's own cgroup root whose name is `<service>-<12 hex>-<hex>`, the shape the runtime gives its own containers. It never touches a process outside them.

### Forged or stale state files

A state file is refused, and the service reported with the reason, when it is not a regular file (a symlink, for example), belongs to another user, is writable by group or others, holds a field this version does not know, or holds the spec of another service. A refused file stops only its own service. Every other service is still adopted.

### One runtime per root

`Runtime::open` takes an exclusive POSIX record lock (`fcntl(F_SETLK)`) on `<root>/lock` for the runtime's life. A second runtime on the same root is refused, so two processes never adopt the same containers. The kernel releases the lock when the process dies, so a killed runtime never blocks its successor.

The lock is a POSIX lock, not a `flock`, because a `flock` belongs to the open file. Every fork copies the open file, and the copy keeps the lock until the child calls `execve`. The host and the test harness are multi-threaded. Another runtime may be launching a container, or a library may be spawning a process. So a dropped runtime kept its root locked until some unrelated child exec'd, and under load that took long enough to refuse the next runtime. A POSIX lock belongs to the process and is never inherited. It has two costs. A process never conflicts with its own POSIX locks, so the runtime keeps a set of the lock files this process holds and refuses a second runtime in the same process from that set. Closing any descriptor of the file releases the lock, so the runtime opens the lock file once and checks the set before it opens the file. The test `a_child_forked_while_the_runtime_ran_does_not_keep_its_root_locked` holds a forked child between fork and exec, drops the runtime, and opens the root again.

### What an adopted container cannot report

An adopted PID 1 was reparented to the nearest subreaper or to init when the old runtime died, so its exit status goes to that process. The runtime still sees the exit through the pidfd, and reports `Exit::Unobserved`. Health, replacement, rollback, and stop work as for a container the runtime launched.

## Bridge network

`Network::Bridge` puts a container on a private bridge, with `ServiceSpec::peers` naming the services it may reach. The code is `crates/melt-runtime/src/net.rs`, and the test is `tests/bridge.rs` (root tier).

- One Linux bridge per runtime root, named from a hash of the containers directory. It has no IPv4 address and no IPv6, so the host has no route into the subnet. Each root's subnet is `10.a.b.0/24`, from the same hash. The bridge has no gateway, and a container has no route out.
- Each bridged container gets a veth pair. The host end joins the bridge. The peer moves into the container's network namespace before the child is released, and it becomes `eth0` with a deterministic MAC and the next free host address. The lease (name, address, peers) is `containers/<id>/net.json`.
- Two containers are linked when either one names the other in `peers`. A linked pair is allowed both ways, because a connection needs both directions. Name resolution is the same rule: each container's `upper/etc/hosts` lists its own name and each linked peer's name.
- The policy is an nftables bridge-family chain for that bridge only. It accepts ARP, accepts each linked ordered pair by MAC, and drops every other frame that enters that bridge. Other bridges keep their own policy.
- The policy and every hosts file are rewritten after a bridged container starts and after a container is cleaned up.
- A `peers` list on any network other than `Network::Bridge` is refused, and the unprivileged tier refuses the bridge, because it needs root.
- Host programs do the kernel work: `ip`, `nsenter`, and `nft`. Each is the kernel's own tool, and no netlink library is linked (`docs/decisions.md`, 2026-10-19).
- While a service is replaced, two containers hold its name. Each lease has a serial, one more than the highest held, and a peer's hosts file names the oldest container of that name that is not retiring. So a replacement that is still starting gets no traffic. When `Runtime::deploy` has the new container healthy, it marks the old lease retiring and rewrites the hosts files, so the name moves to the new one. The old one keeps its links, and gets `SIGTERM` half a second later (`NAME_SETTLE`), so a request a peer resolved just before the move still connects. A lease from before the serial existed reads as the oldest.
- Not built: a DNS server. Name resolution is the hosts file alone, and an IPv6 address is not given. Egress to the internet and access from the host are refused by design.

## Health

The contract is one probe per service:

- `Probe::Http { port, path }`: an HTTP/1.1 `GET` to `127.0.0.1:<port><path>` inside the container's network namespace. A 2xx status is healthy. Anything else, including a timeout, is not.
- `Probe::Tcp { port }`: a TCP connect to the same address.
- `Probe::Postgres { port }`: a Postgres startup handshake to the same address. The server must answer with an authentication request. An error response, such as `57P03` while it starts up, is unhealthy. No credentials are sent.

The launcher runs the probe on a short-lived thread that `setns(2)`s into the container's network namespace, so a service needs no published port to be checked. `HealthCheck` holds the probe, the per-attempt timeout, the interval, and the start deadline. `Health` is `Healthy`, `Starting`, `Unhealthy`, or `Stopped`. A container whose PID 1 has exited is `Stopped`, whatever its probe says.

The probe kinds, `HealthCheck`, `Health` and the dispatch of one attempt moved into fastenv (`crates/fastenv/src/launcher/health.rs`, feature `fastenv-launcher-from-melt`) and are re-exported here unchanged. How a probe reaches the container stays with this launcher: `Container` implements fastenv's `ProbeTarget` with the thread above. The deadline, refusing an unhealthy container and rollback stay in `service.rs`, because Melt owns health policy.

## Host requirements

Both container modes need Linux 5.9 or later (`close_range`), cgroup v2 mounted at `/sys/fs/cgroup`, overlayfs, and a runtime root off overlayfs. `Runtime::open` checks each and fails with `Error::Host` naming every missing one. Tests never skip for a missing prerequisite.

### Root mode

The process is root with `CAP_SYS_ADMIN`. The `memory`, `pids`, and `cpu` controllers are delegated to the cgroup root it is given. Root mode is the explicit opt-in: a process that wants it runs as root. The CI image never runs as root, so the root-mode tests run as root on a host that opts in (`sudo -E cargo test -p melt-runtime --test launcher --test restart`).

### Rootless mode

The process is an ordinary user. The host needs all of these. When one is missing, the rootless tier is skipped, and the notes name each one with its fix. When no tier works, `Runtime::open` fails with all of them together:

1. **`uidmap`.** `newuidmap` and `newgidmap` installed (`apt install uidmap`).
2. **Subordinate ids.** A range of at least 65536 ids for the user in both `/etc/subuid` and `/etc/subgid` (`usermod --add-subuids 100000-165535 --add-subgids 100000-165535 <user>`).
3. **User namespaces.** The kernel makes one with capabilities in it. On Ubuntu 24.04, `kernel.apparmor_restrict_unprivileged_userns=1` gives an unconfined process a user namespace with no capabilities. The runtime probes this with a forked process that makes a user namespace and reads its capabilities. The fix is an AppArmor profile that grants `userns,` to the binary (below).
4. **Kernel.** Linux 5.11 or later, which mounts overlayfs inside a user namespace, with `overlay` listed in `/proc/filesystems`.
5. **cgroup delegation.** A cgroup the user can write with the three controllers for its children. systemd gives `user@<uid>.service` this. Otherwise start the process under `systemd-run --user --scope -p Delegate=yes`.

### The AppArmor profile and the one stable test-runner path

An AppArmor profile names a binary by path. Cargo puts a test binary at `target/<profile>/deps/<name>-<hash>`, and the hash changes with every build, so no profile could name it. The rootless tests therefore run from one fixed directory, `MELT_TEST_RUNTIME_BIN`, which defaults to `$HOME/tmp/melt-test-runtime-bin`. `melt/scripts/test-rootless.sh` builds the tests, copies each test binary into that directory, and runs it from there. The profile names the directory once. For the user `lucas` on the demo host the directory is `/drive2/home/lucas/tmp/melt-test-runtime-bin`, and the profile is:

```
abi <abi/4.0>,
include <tunables/global>

profile melt-test-runner /drive2/home/lucas/tmp/melt-test-runtime-bin/** flags=(unconfined) {
  userns,
}
```

Load it with `apparmor_parser -r` as root, once. A production `melt` binary needs the same profile naming its installed path. The error from `Runtime::open` names the running binary and this directory.

## Telemetry

The runtime emits one span per lifecycle step of a workload: `pull`, `unpack`, `start`, `healthy`, `stop`, `restart`, and `rollback`. A plain deploy adds a `deploy` span that parents its steps. The spans, the seam, and the attributes are in `docs/design/telemetry.md`, section The runtime. The code is `crates/melt-runtime/src/telemetry.rs`.

- `Runtime::with_telemetry` turns it on. A runtime without it emits nothing and adds no variable.
- `start` gives the workload a `TRACEPARENT` environment variable that names the `start` span, so a service that speaks OTLP joins the trace. The variable is added to the copy of the spec that launches, never to the persisted spec.
- `unpack` is its own step: `start` unpacks the layers first, and the launcher finds them ready.
- A telemetry failure never fails or slows a deploy. See the design for how.
- `stop`, `restart` and `rollback` add the container's cgroup usage to their spans, and a sampler emits usage metrics while it runs. See telemetry.md, Resource usage.
- The cgroup reader, the sampler, `SpanSink` and `TelemetryConfig` moved into fastenv (`crates/fastenv/src/launcher/sampler.rs`, feature `fastenv-launcher-from-melt`) and are re-exported here unchanged, with the resource name `melt-runtime`. The lifecycle spans stay in `telemetry.rs`.

## Privileges

There are three launcher tiers (`docs/design/runtime-unprivileged.md`). `Runtime::open` uses the first that works: root, then rootless (only if the host already allows it, see "Host requirements"), then unprivileged. It never requires the first two, and the unprivileged tier needs no root, no namespace, and no admin setup.

The root tier needs root with `CAP_SYS_ADMIN`, cgroup v2, and the `memory`, `pids`, and `cpu` controllers delegated to the cgroup root it is given. `Runtime::open` checks each and fails with a message that names the missing one. The CI image never runs as root, so the root-tier tests run as root on a host that opts in. They never skip.

Root mode needs root. Rootless mode needs none, and it never writes outside the user's own files, the user's delegated cgroup subtree, and the id maps that `newuidmap` and `newgidmap` agree to. Inside the container, PID 1 is root of its user namespace. Its capabilities cover only ids the namespace maps, so it cannot change host files, devices, or the host network. The default capability set, `no_new_privs`, and the seccomp filter apply in both modes.

## Bounded jobs on the native provider, as implemented

Feature `platform-task-request-executor`. Code: `melt-runtime/src/native_job.rs`. Fixture: `melt-runtime/src/native_job_fixture.rs`. Tests: `melt-runtime/tests/native_job.rs`.

`JobHost` is Melt's seam for a job that runs to completion: `capabilities`, `start`, `observe`, `logs` and `stop`. Its types name no fastenv type, so a caller links `melt-runtime` only (Platform's task executor is the first). `NativeJobs` implements it over a `fastenv::backend::Backend`, and `NativeJobs::connect` builds the real wire client from a socket and a job-token file. A job is one provider service. `start` admits the whole plan (`Capabilities::admit`) before any side effect, then sends create, prepare and activate with request IDs derived from the session, the job and the step, so a retry resends the same requests. An unproven field is `JobError::Unsupported` naming the field and the missing capability. An `unknown` outcome is `JobError::Unknown` and is never retried as new work. Every stop names the exact incarnation. A credential mode other than `none` is refused (`credentials.activation`) because this client runs no activation. A source mount is a read-only volume, which the native server does not mount yet.

Evidence is advisory. `native_job_fixture::FixtureProvider` is a stateful `Backend` double and `serve` speaks version 1 lines over a unix socket, so one test drives the real `WireBackend` against it. Defeat runs in `native_job.rs`: a skipped stop leaves the child running, and a weakened profile shows in what the provider received. No container ran and the real fastenv server was not used.

## Application services on the native provider, as implemented

Feature `platform-customer-deploy-executor`. Code: `melt-runtime/src/native_app.rs`. Fixture: `melt-runtime/src/native_job_fixture.rs`. Tests: `melt-runtime/tests/native_app.rs`.

`AppHost` is Melt's seam for a service that runs until it is stopped: `capabilities`, `admit`, `start`, `observe`, `logs` and `stop`. It is `JobHost`'s sibling, shares `NativeJobs`' request IDs, admission and exact-incarnation stop, and names no fastenv type, so a hosting product links `melt-runtime` only (Platform's deployment executor is the first). An `AppSpec` carries the image by digest, the command, the profile, `egress` and `ingress` endpoint names, bounds, writable volumes and a readiness probe, and no credential mode: the seam admits mode `none` only, because this client runs no activation. `admit` checks a spec against the provider's capabilities and sends nothing, so a caller admits a whole plan before the first side effect. `observe` reports the phase and the provider's health (`Starting`, `Healthy`, `Unhealthy`, or `Unobserved` when no probe is declared, never healthy by default). The fixture models a relay-style ingress and readiness table (`set_relay`), health (`set_health`, and the command words `unhealthy` and `starting`), declared egress (`set_egress`), and one writer per writable volume.

Evidence is advisory. The fixture is a stateful `Backend` double. No container ran and the real fastenv server was not used. The native server mounts no volume into a service yet, so a spec with a volume is refused by the real server and reported unsupported.

## What was reused from fastenv, what was written, and why

The owner decided on 9 October 2026 that melt may link Superfield libraries listed in `scripts/product-deps.toml` (`docs/decisions.md`). fastenv was read in full for this design. No library piece of it fit at the time, so this feature added no link. The owner's decision of 23 October 2026 supersedes that outcome: the launcher moves into fastenv and `melt-runtime` links fastenv's library. The `product-deps.toml` entry lands with the feature `fastenv-backend-trait`. The table below records the original comparison.

| fastenv piece                                                                     | Fit                                                                                                                                                                                                                                                                                                 | What melt did                                                                                                      |
| --------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `container_runtime::CrunBackend` (`crates/fastenv/src/container_runtime.rs`)      | No. It runs the `crun` binary. Plan M1 says no crun.                                                                                                                                                                                                                                                | Wrote the launch in `melt-runtime` on `libc`.                                                                      |
| `container_runtime::YoukiBackend` (optional `libcontainer`)                       | No. It is a whole OCI runtime that keeps its own container state, with optional C `libseccomp` and systemd support by default. Step 1 of the buy-versus-build procedure refuses it. Step 3 agrees: isolation is a hard part melt builds (`docs/decisions.md`, 2026-10-09, melt-runtime's launcher). | Kept as the reference for the order of the child's setup steps.                                                    |
| `exec::build_oci_config` (private)                                                | No. It writes a runtime-spec `config.json` for crun. Nothing in melt reads one.                                                                                                                                                                                                                     | Took its namespace set and mount list as the pattern.                                                              |
| `fork::fork_base` overlay mount (`crates/fastenv/src/fork.rs`)                    | No. It is bound to fastenv's fork registry and is not a library function.                                                                                                                                                                                                                           | Took the lower, upper, work, and merged arrangement.                                                               |
| `build_base` content store `content/blobs/sha256/<hex>`                           | No OCI manifests, indexes, configs, or registry code exist in fastenv.                                                                                                                                                                                                                              | Wrote an OCI image layout store and a distribution client.                                                         |
| `deployment::HealthProbe` and `HealthStatus` (`crates/fastenv/src/deployment.rs`) | The shape fits, but it is two small enums in a binary crate. Linking it pulls fastenv's whole tree (clap, chrono, serde_yaml, tracing-subscriber, and more) and would add `core` to melt's allow list, which opens every crate under `crates/`.                                                     | Mirrored the probe kinds (`Tcp`, `Http`) and the four health states, with the same names. `Exec` is not built yet. |

A shared OCI library that fastenv and melt-runtime both link would remove the duplication. That is a fastenv feature, filed in fastenv's plan group, not a melt workaround.

## Crates bought

Each has a line in `docs/deps.md`.

- `seccompiler`: compiles the seccomp filter to BPF. Pure Rust, from rust-vmm. melt writes no BPF.
- `libc`: the system calls (`clone`, `mount`, `pivot_root`, `setns`, `unshare`, `prctl`, `capset`, `mknod`, `setxattr`). Already bought by `melt-cred` and `melt-worker`. Each call is wrapped once in `sys.rs`.
- `oci-spec` (image feature only): the OCI image manifest, index, configuration, and descriptor types.
- `tar` and `flate2`: reading layer archives.
- `sha2`: digests. A named exception.
- `ureq` with `rustls`: the registry client. `anomaly`, which melt already links, uses the same crate.
- `serde` and `serde_json`: the service state file and reading untyped manifests.

## What was dropped from the pattern source, and why

- Firecracker microVMs, the jailer, and eBPF monitoring: melt runs services on hosts it owns. Isolation is namespaces and cgroups.
- Per-fork copy-on-write workspaces and project quotas: a service's writable state is a mount, not a fork.

## Not built in this slice

- AppArmor or SELinux labels.
- A per-service seccomp profile. Every container gets the default.
- Exec probes.
- A bridge on the rootless or unprivileged tier. `melt deploy` names `network: bridge` and its peers on the root tier (`docs/design/deploy.md`), and refuses them on any other tier, so services there still talk over the host network. Published loopback ports are built (above), without a veth.
- Rootless private networks (`passt`, `slirp4netns`). Rootless services use the host network. The rootless tier and the unprivileged tier are built (`rootless.rs`, `unpriv.rs`, `landlock.rs`).

## Unprivileged tier

A service on this tier is a plain process of the invoking user: the merged layers are hard links into the user's cache, the entry binary runs under the image's own loader when it is dynamic, and `no_new_privs`, the same seccomp filter, a Landlock ruleset (files and TCP ports from the service spec) and a child cgroup of the user's delegated subtree confine it. The merged root is read-only to the service, because its files share inodes with the cache. The tier is a confinement aid, not a boundary, and `melt` prints that warning. `ServiceStatus::tier`, the service state file and `melt deploy`'s run record name the tier. See `docs/design/runtime-unprivileged.md`, "What was built", for the rules, the refusals, and `MELT_RUNTIME_TIER`.

## Mounts

`ServiceSpec::mounts` bind-mounts host directories into a container. `melt deploy` uses them for a service's volumes (read-write) and its secrets (read-only). A mount is a source directory on the host and an absolute target in the container. The launcher checks both before it clones anything: the source is an absolute path to a real directory (a symbolic link as the last part is refused), the target has no `.`, `..`, or empty part, it is not under `/proc`, `/sys`, or `/dev`, no two mounts share a target, and a container takes at most 16 (`MAX_MOUNTS`).

The child clones each source with `open_tree(OPEN_TREE_CLONE)` while the host's paths are still reachable. After `pivot_root` it makes the target's directories inside the new root, moves the cloned mount onto the target with `move_mount`, and remounts it `nosuid`, `nodev`, and read-only when asked. The target is resolved after the pivot, so a link in the image can only lead somewhere inside the container. It can never send a mount to the host's file system. Both calls are the new mount API from Linux 5.2. The mounts are made before the root file system is remounted read-only, so the image does not need to hold the target directory.

The state file records each mount's source and target and its read-only flag. It never records what the files hold, so a restart mounts the same directories again and a secret never reaches the state file.

## Tests

The rootless tests live in `crates/melt-runtime/tests/rootless.rs` and run as an ordinary user: a service runs as the mapped root on the host network and stops cleanly, drops to a subordinate user (the root-to-`postgres` drop in small), refuses a private network, writes and reads a file as a container user, and `gc` removes layers owned by subordinate ids. `testpg.rs` runs rootless the same way. As root they only check which mode the process gets. The tests that need root live in `crates/melt-runtime/tests/launcher.rs`. Each builds a tiny image in the test from a static binary, `tests/fixtures/hello_service.rs`, computes its digest, imports it, and launches it:

- the container's PID, mount, UTS, IPC, network, and cgroup namespaces differ from the host's, and the service sees itself as PID 1 with its own hostname;
- the cgroup has the requested `memory.max`, `pids.max`, and `cpu.max`, and the service's PID is in it;
- a write to `/` fails with `EROFS`, and a write to `/tmp` works;
- the health probe reads the service's HTTP endpoint; deploying a second digest replaces the first, a rollback returns to the first, and the previous image survives `gc`;
- an unhealthy new digest leaves the old one running;
- `stop` ends the service with a clean exit after `SIGTERM`, and removes its cgroup;
- a tampered layer blob in the store is refused at launch;
- the service runs in seccomp filter mode with two filters, `get_mempolicy` (which the kernel allows anyone) fails with `EPERM`, and a thread still starts;
- `/dev/ptmx` opens and its peer appears as `/dev/pts/0` in the container's own devpts instance;
- a named user takes its uid, gid, supplementary groups, and home from the image's files, `name:group` picks the group, and an undefined user, or one whose passwd file a higher layer whites out, is refused at "resolve the image user";
- a volume takes a write that the host sees, a read-only mount refuses one with `EROFS` (including under `/run`, which is a tmpfs the launcher mounts), a restart mounts them again from the state file, which holds paths and no contents, and a bad mount (relative, `..`, a system directory, a file, a symbolic link, a missing source, a duplicate target, more than 16) is refused before a container starts;
- a link in the image that points at an absolute host path cannot send a mount there.

The restart tests live in `crates/melt-runtime/tests/restart.rs`. A separate runtime process, the same test binary run again as `helper_runtime_process`, deploys and is killed with `SIGKILL`, so it never stops its containers. A runtime in the test process then:

- adopts the running container with the health and the digests from before the restart, rolls back to the `previous` recorded before the restart (which replaces the adopted container), deploys forward, and stops;
- stops an adopted container (`Exit::Unobserved`, its cgroup removed) and restarts it from the persisted spec;
- reports a container killed while no runtime ran as stopped, with the note, removes its cgroup, and restarts it;
- refuses a record whose start time no longer matches (a reused PID) and one that names a live process outside the container (a foreign PID), leaves both processes untouched, and sweeps the leftover container on restart;
- refuses a state file others can write and one with an unknown field, and refuses a second runtime on the same root.

The tests that need no root live in `crates/melt-runtime/tests/image.rs`: reference parsing, a tag-only reference refused, layout import, a tampered layout blob refused, and a pull from an in-test registry, with a tampered blob and a token challenge, and over TLS with a test authority made by `openssl`.

The unprivileged tier's tests live in `crates/melt-runtime/tests/unprivileged.rs` and `crates/melt-cli/tests/deploy_unprivileged.rs`. They run as an ordinary user, which is how CI runs them, and as root with `MELT_RUNTIME_TIER=unprivileged` on a host that opts into root. Each test in `unprivileged.rs` runs in its own child test process (`melt_runtime::testchild`), which gets the tier cap and its own `XDG_CACHE_HOME` through `Command::env`, so no test changes the process environment:

- a service writes a rootfs file, creates one, and overwrites another, and each is refused with `EACCES` while the cache layer (a hard link of the same inode) is byte-for-byte and mtime unchanged;
- the data directory and a read-write mount take writes, a read-only mount and the rest of the host refuse them, and the layer cache is unreadable;
- a bind or connect to an undeclared TCP port, and a bind to port 0 when it is not declared, are refused, and declared ports work;
- no_new_privs, two seccomp filters, the cgroup limits, and the shared namespaces are as described, the cgroup is removed on stop, and a later runtime adopts a running service;
- a dynamic binary maps its libc from the image's tree, not the host's;
- the tier probe order, the cap, the Landlock policy, the refusals, and the layer merge are unit tests in `unpriv.rs`;
- `melt deploy` prints the warning, runs, and records the tier.

## Provider contract

Designed 25 October 2026 by feature `fastenv-general-runtime-design`. The interface (`fastenv::backend::Backend`) and `LocalProvider` are implemented by feature `fastenv-backend-trait`. The optional Docker backend is implemented in fastenv (`fastenv::docker`, off by default). The scheduler controller and its `NativeLauncher` are implemented ([scheduler.md](scheduler.md)), advisory against a test double. Under the owner decision of 1 November 2026 (`docs/decisions.md`, 2026-11-01) the legacy launcher stays the default and the native provider stays opt-in and experimental. The Melt-side native deployment client and its opt-in `melt deploy` fields are implemented by `melt-runtime-fastenv-provider` against a test double only (`docs/design/deploy.md`, "Native deployment client, as implemented"). The worker half of the scheduler (registration, activity reports, the drain gate) is built and is specified in [scheduler.md](scheduler.md). The service identities, operation states, profile schema and owner decision state are in "Runtime contract, version 1" in `crates/fastenv/docs/service-seam.md`. This section states only what `melt-runtime` owns and how it calls the provider.

`melt-runtime` calls one provider through a versioned backend interface, `fastenv::Backend` in the library and `Provider` in Melt. The `Native` backend is a client of the fastenv service socket. The optional `Docker` backend lives in the fastenv library, off by default, outside the service. During migration `LocalProvider` (`melt-runtime/src/provider.rs`) wraps today's launcher without changing how a consumer uses `Runtime`. It reports no tier and no profile of the contract, because the launcher's root tier is not a contract tier. It implements `stop`, `snapshot` and a log tail. It refuses `create` and `replace` by name. It keeps no generations, events or durable operation journal, and says so in its capabilities. Its incarnation ID is a UUID derived from the launcher's container name. `melt-runtime/tests/provider_conformance.rs` runs it through the shared adapter vectors. It is removed only after every consumer has a supported replacement.

| Melt owns                                          | Melt does not own                                             |
| -------------------------------------------------- | ------------------------------------------------------------- |
| Deployment intent and desired generations          | Observed container state, which fastenv owns                  |
| Health policy, rollout and rollback                | Process containment, image admission and resource reservation |
| Worker scheduling, drain and controller epochs     | Credential authorization, which CCSD owns                     |
| Credential orchestration (prepare, bind, activate) | Tenant and product policy, which Platform owns                |

- A call carries a session ID, a request ID, a scope and the expected generation. The result is `pending`, `succeeded`, `failed` or `unknown`. An `unknown` result is never retried automatically.
- A release record fixes the provider, tier, profile, backend version, generation and capability set. Restart and rollback use the same provider. Changing provider is a new deployment with a migration plan. Losing a capability stops dependent work with a degraded state. It never selects a weaker provider.
- Melt composes a start as admit, reserve, prepare credentials, prepare process, bind, activate, check readiness and record. Each step has a compensation rule. The composition cannot make independent stores atomic, so recovery reconciles desired state with the provider snapshot.
- The native core has no root tier and no root fallback. The root tier above is not moved into fastenv core as an active mode.
- Feature `fastenv-launcher-from-melt` moved the launcher pieces that apply to a rootless native core into `crates/fastenv/src/launcher/`: the seccomp allow list, the Landlock policy builder, the health contract and the cgroup sampler, with their tests. This launcher calls them there and behaves as before. The root tier, the rootless tier's `newuidmap` mapping, the bridge network, the unprivileged tier, the image store and cgroup creation stay here as the legacy path, unreachable from native core. The same feature added the native image-to-host mapping and the prepare barrier. "Launcher moved from Melt, as implemented" in `crates/fastenv/docs/service-seam.md` is the record. A host without the fastenv host grant gets a named refusal. The Docker provider is an explicit choice and never a fallback.
- `credentials.mode: ccsd-proxy` is refused until a real process host serves the activation wire and a real session authority exists. The orchestration below is implemented against fixtures. CCSD's wire client in `melt-cred` still implements `Ping`, `KeyCreate`, `KeyInspect` and `KeySign` only.
- Native recursive containment is confirmed (`docs/decisions.md` 2026-10-23; `crates/fastenv/docs/prd.md`); sibling services are explicitly distinct and do not count as native nesting acceptance.

## Credential orchestration, as implemented

Feature `melt-runtime-credential-orchestration`. Code: `melt/crates/melt-runtime/src/credential_orchestration.rs` (the orchestrator, the journal and the two seams) and the step list `credential_start::steps_for`, which `StartRecipe::describe` also uses. Tests: `melt/crates/melt-runtime/tests/credential_orchestration.rs`. The chapter that defines the protocol is `docs/technical/runtime-architecture/07-credentials-ccsd.md`.

What exists. `Orchestrator::start` runs the steps for one explicit mode (`none`, `file`, `ccsd-proxy`; `CredentialMode::parse` has no default and no alias). For `ccsd-proxy` the order is preflight, reserve, prepare session, bind resources, prepare process (held at the barrier), observe the exact incarnation prepared and fresh, bind session, consume the activation receipt, release the barrier, await readiness, record. `none` and `file` skip the session and activation steps. Intent is journaled (`<dir>/<operation>.json`, temp file, fsync, rename) before each step. A failure runs a bounded compensation: deny the session (three attempts), stop the exact incarnation and poll for its exit (three attempts, five polls), then release the reservation only when both are clean. An unclean result keeps the reservation and the record `Unclean`. `recover` compensates every open record after a caller restart and leaves `Running` records to the provider snapshot reconcile. `renew` extends a session only on a fresh (5 s) observation of the same running incarnation, at most 60 s ahead, never past a caller-supplied job deadline, every 20 s. A missing or stale observation extends nothing. An exit or a CCSD refusal denies and tears down. `replace` starts the new incarnation with its own session, and retires the old one only after the new one is ready. A failed replacement leaves the old one running.

| Request                                                          | Outcome                                                                                                                              | Evidence                                                                       |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------ |
| `none` with a slot, file or secret variable                      | Refused (`Refused`), nothing changed                                                                                                  | `p10_mode_rejects_every_raw_secret_path_and_file_mode_cannot_serve_it`          |
| `file` without an exposure record, or with a P10 or agent profile | Refused. A file start records `copied_file`, provider expiry and revocation, and says it makes no CCSD or P10 claim                   | same test, `file_mode_records_the_copied_file_exposure_and_makes_no_ccsd_claim` |
| `ccsd-proxy` with a raw secret file or variable                  | Refused. There is no fallback to a copied credential                                                                                 | same                                                                            |
| `ccsd-proxy`, host does not report `ccsd_proxy_activation`       | `Unsupported`, nothing changed, no file mounted. fastenv's version 1 server is recorded as reporting none (`HostCapabilities::fastenv_v1_recorded`) | `a_capability_not_observed_is_unsupported_and_changes_nothing`                  |
| Caller dies at any step, before or after its effect              | The session ends at its own expiry with no recovery. `recover` leaves no live incarnation, active session or reservation              | `a_caller_that_dies_at_every_partial_step_leaves_expiry_and_a_recoverable_record` |
| Unknown outcome at activation                                    | Not retried, no second session, no second process. The exact incarnation is stopped and the session denied                           | `an_unknown_activation_outcome_is_torn_down_not_retried_or_reissued`            |
| Stop                                                             | The session is denied first. Local denial is recorded apart from provider revocation (`Confirmed`, `Pending`, `Unsupported`, `Failed`) | `proxy_stop_records_local_denial_apart_from_provider_revocation`                |
| Audit                                                            | Deployment, service, generation, kind, mode, incarnation, session, step and outcome. No field holds secret bytes or the receipt       | `journal_and_audit_never_hold_secret_bytes_or_the_receipt`                      |
| Defeat run                                                       | Proxy replaced by a file mount, and renewal on a timer with no liveness, each fail the acceptance checks written for them              | the two `defeat_run_` tests                                                     |

Recorded limits. All evidence is advisory: the authority and the process host are in-memory doubles. The real wire does not exist. fastenv's version 1 server now serves `attest` and carries the receipt as `ccsd-protocol` message type 66 (decided from canon, 6 November 2026, `crates/fastenv/docs/service-seam.md` "attest and the receipt frame, as implemented"), and this module does not call them yet. The activation evidence encoding in fastenv is copied by hand with a fixture signer. `melt-cred` has no session client, so `melt deploy` does not call this module and `credentials: { mode: ccsd-proxy }` stays refused there (`docs/design/deploy.md`). Image tree and volume data are fenced but not mounted into the job, so no real workload has run under it. The module does not wire the legacy launcher: the legacy launcher stays the default and nothing selects this path implicitly. File mode has no native host support (the native server refuses it), so a `file` start works only against a host that reports `file_delivery`. A copied file cannot be recalled by unmounting, and provider revocation is whatever the provider offers. Graceful drain that needs credential use is not built: stop denies before shutdown, so a profile that needs a narrow drain authorization is unsupported.

Decisions taken here under the most conservative reading, open for the owner to change. (1) An unknown outcome at any step is torn down, never re-queried and continued, because continuing could activate speculatively. Chapter 7 asks recovery to query the operation and the exact incarnation: the seams expose `lookup` for that, and recovery uses it to find the session and the incarnation of an operation, then compensates rather than adopts. Adopting a half-started operation is not built. (2) A session id seen in any journal record is never accepted again. (3) The renewal budget is not capped by count, per CCSD decision (30), and is bounded by liveness, the 60 s window and the job deadline only. (4) A host that lies about what it mounted is outside this module: the secrecy check is an acceptance test of the host, as the defeat run shows.

