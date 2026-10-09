# Runtime: the OCI launcher

Status: design, first slice built (`melt-oci-launcher`). Pattern source: fastenv (`crates/fastenv`, read, not linked). Crate: `melt-runtime`.

This document is the product of plan M1. One agent should be able to rewrite `melt-runtime`'s launcher from it in one day.

## Rule

`melt-runtime` starts an OCI image as a service on a Linux host. It uses Linux namespaces, cgroups v2, and an overlay root filesystem, and nothing else. There is no daemon, no Docker, and no crun. Melt keeps two protocols: the OCI image spec (layout, manifest, index, config, layers) and the OCI distribution spec (pull by digest). The OCI runtime spec is the model for what a container gets, but melt writes no `config.json`, because nothing else reads it.

An image is named by its digest. A tag alone is refused everywhere, so what runs is always what was verified.

## What a launch does

The host process that links `melt-runtime` runs as root. One call, `Runtime::deploy`, does all of this:

1. Resolve the digest in the local image store. An image index is narrowed to the `linux` manifest for the host architecture. Every manifest and config blob is hashed again when it is read.
2. Unpack each layer once, into `layers/<hex>/`, hashing the compressed bytes while reading them. A digest mismatch stops the launch before any file lands.
3. Make a cgroup `<cgroup_root>/<container id>` and write `memory.max`, `pids.max`, and `cpu.max`.
4. `clone(2)` a child with new mount, PID, UTS, IPC, and (unless the service asks for the host network) network namespaces. The parent writes the child into the cgroup, then releases it through a pipe.
5. The child, now PID 1 of its namespace, does the following and then `execve`s the image's entrypoint:
   - enters a new cgroup namespace, so its own cgroup is its root;
   - sets the hostname to the service name;
   - makes every mount private;
   - mounts overlayfs at `containers/<id>/rootfs`, with the layer directories as `lowerdir` (top layer first) and a fresh `upper` and `work`;
   - mounts `/proc`, a small `/dev` tmpfs with `null`, `zero`, `full`, `random`, `urandom`, and `tty`, a read-only `/sys`, a read-only cgroup2 at `/sys/fs/cgroup`, and tmpfs at `/tmp`, `/run`, and `/dev/shm`;
   - `pivot_root`s into the overlay, detaches the old root, and remounts `/` read-only;
   - brings up `lo` in a private network namespace;
   - sends stdout and stderr to `containers/<id>/log`, and stdin to `/dev/null`;
   - sets `no_new_privs`, drops every capability outside the default set from the bounding set, switches to the image's numeric `User`, and for a root user lowers the effective, permitted, and inheritable sets to the default set.
6. Wait for the health probe. A healthy new container replaces the old one. An unhealthy one is stopped, and the old one keeps running.

The child does no heap allocation between `clone` and `execve`. The test harness and the host process are multi-threaded, and a raw `clone` skips glibc's fork handlers, so an allocation there could deadlock on a lock another thread held. Every path, argument, and environment string is prepared before `clone`. For the same reason the child switches user with the raw `setgroups`, `setresgid`, and `setresuid` system calls. glibc's wrappers signal every thread they believe exists, and after a raw `clone` they still believe the parent's threads exist, so they wait forever. The first privileged test run hung exactly there. The child reports a failure as a fixed eight-byte record (step, errno) on a close-on-exec pipe. End of file on that pipe means `execve` succeeded.

The default capability set is Docker's default set, kept so that ordinary images run: `CHOWN`, `DAC_OVERRIDE`, `FSETID`, `FOWNER`, `MKNOD`, `NET_RAW`, `SETGID`, `SETUID`, `SETFCAP`, `SETPCAP`, `NET_BIND_SERVICE`, `SYS_CHROOT`, `KILL`, `AUDIT_WRITE`.

## Images

### The store

The store is itself an OCI image layout: `blobs/sha256/<hex>` under the runtime root. A blob enters the store only through one function. It streams the bytes to a temporary file in the same file system, checks the length against the descriptor, checks the SHA-256 against the digest, and only then renames the file into place. A blob that fails either check never appears under `blobs/`.

Two sources fill the store:

- `ImageStore::import_layout(dir, reference)` copies one image out of an OCI image layout directory, such as the output of `docker save`, `skopeo copy oci:`, `buildah push oci:`, or `umoci`. It starts from the digest in the reference, not from `index.json`, so a tag in `index.json` cannot pick the image.
- `ImageStore::pull(registry, reference)` fetches the manifest and every blob from an OCI distribution registry with `GET /v2/<repository>/manifests/<digest>` and `GET /v2/<repository>/blobs/<digest>`, through `ureq`. The anonymous bearer-token challenge that public registries send is answered. Every response body goes through the same verifying writer.

A registry is reached over TLS with one trust authority given as PEM, following the melt rule for TLS. A registry on a trusted network may be reached over plain HTTP, but only by asking for it by name (`Trust::PlainHttp`). Plain HTTP cannot change what runs, because every byte is checked against its digest, but it shows image names and contents to the network.

### References

`ImageRef::parse` accepts `[registry/]repository[:tag]@sha256:<64 hex>` and a bare `sha256:<64 hex>`. A reference with no digest is `RefError::TagOnly`. A tag next to a digest is kept for display and never used to fetch. Only `sha256` is accepted, the algorithm every registry and builder uses.

### Layers

Layer media types accepted: the OCI `tar` and `tar+gzip` layer types, and the Docker `rootfs.diff.tar.gzip` type. A `zstd` layer is refused by name. OCI whiteouts become overlayfs whiteouts at unpack time: `.wh.<name>` becomes a 0:0 character device `<name>`, and `.wh..wh..opq` sets `trusted.overlay.opaque=y` on its directory. Owners, modes, and modification times are kept. Character devices, block devices, and FIFOs are made with `mknod`. Every path is checked against the layer directory after its parent is resolved, so a symlink in a layer cannot place a file outside it.

The runtime root must sit on a file system that overlayfs accepts as an upper directory, such as ext4, xfs, or tmpfs. `Runtime::open` refuses a root on overlayfs with a message that says so.

## Services

A `ServiceSpec` names the service, the image digest, optional arguments and environment, the limits, the network (`Private` or `Host`), the health check, the stop grace period, and whether the root is read-only (the default).

- `Runtime::deploy(spec)` starts the new digest beside the old container, waits for health, then stops the old one and records the new digest as `current` and the old one as `previous` in `services/<name>.json`.
- `Runtime::rollback(name)` deploys `previous`. Rolling back twice returns to where you started.
- `Runtime::stop(name)` sends `SIGTERM` to the container's PID 1, waits for the grace period, then writes `cgroup.kill` (and `SIGKILL` as a fallback). It reaps the child, removes the cgroup and the container directory, and reports whether the exit was clean.
- `Runtime::gc()` deletes blobs and unpacked layers that no service's `current` or `previous` image uses. The previous image always survives, so a rollback never needs the network.

A service on the host network starts its new container while the old one still holds the port, so its replacement fails the health check and the old one keeps serving. A private network has no such conflict. Port publishing and per-container network policy belong to `melt deploy`.

## Health

The contract is one probe per service:

- `Probe::Http { port, path }`: an HTTP/1.1 `GET` to `127.0.0.1:<port><path>` inside the container's network namespace. A 2xx status is healthy. Anything else, including a timeout, is not.
- `Probe::Tcp { port }`: a TCP connect to the same address.

The launcher runs the probe on a short-lived thread that `setns(2)`s into the container's network namespace, so a service needs no published port to be checked. `HealthCheck` holds the probe, the per-attempt timeout, the interval, and the start deadline. `Health` is `Healthy`, `Starting`, `Unhealthy`, or `Stopped`. A container whose PID 1 has exited is `Stopped`, whatever its probe says.

## Privileges

The launcher needs root with `CAP_SYS_ADMIN`, cgroup v2, and the `memory`, `pids`, and `cpu` controllers delegated to the cgroup root it is given. `Runtime::open` checks each and fails with a message that names the missing one. The tests that launch containers run as root in the privileged CI image, the way forgectl CI runs. Run as an ordinary user, they fail with a message that says how to run them. They never skip.

Rootless operation (a user namespace with an ID map) is not built. The open question "Does `melt-runtime` need rootless mode on day one?" in `docs/architecture.md` is still the owner's. A rootless mode adds a user namespace to the same launch, and changes nothing above it.

## What was reused from fastenv, what was written, and why

The owner decided on 9 October 2026 that melt may link Superfield libraries listed in `scripts/product-deps.toml` (`docs/decisions.md`). fastenv was read in full for this design. No library piece of it fits, so this feature adds no link.

| fastenv piece | Fit | What melt did |
|---|---|---|
| `container_runtime::CrunBackend` (`crates/fastenv/src/container_runtime.rs`) | No. It runs the `crun` binary. Plan M1 says no crun. | Wrote the launch in `melt-runtime` on `libc`. |
| `container_runtime::YoukiBackend` (optional `libcontainer`) | No. It is a whole OCI runtime, with optional C `libseccomp` and systemd support by default. It fails plan rule 5, one agent rewriting the subsystem in one day. | Kept as the reference for the order of the child's setup steps. |
| `exec::build_oci_config` (private) | No. It writes a runtime-spec `config.json` for crun. Nothing in melt reads one. | Took its namespace set and mount list as the pattern. |
| `fork::fork_base` overlay mount (`crates/fastenv/src/fork.rs`) | No. It is bound to fastenv's fork registry and is not a library function. | Took the lower, upper, work, and merged arrangement. |
| `build_base` content store `content/blobs/sha256/<hex>` | No OCI manifests, indexes, configs, or registry code exist in fastenv. | Wrote an OCI image layout store and a distribution client. |
| `deployment::HealthProbe` and `HealthStatus` (`crates/fastenv/src/deployment.rs`) | The shape fits, but it is two small enums in a binary crate. Linking it pulls fastenv's whole tree (clap, chrono, serde_yaml, tracing-subscriber, and more) and would add `core` to melt's allow list, which opens every crate under `crates/`. | Mirrored the probe kinds (`Tcp`, `Http`) and the four health states, with the same names. `Exec` is not built yet. |

A shared OCI library that fastenv and melt-runtime both link would remove the duplication. That is a fastenv feature, filed in fastenv's plan group, not a melt workaround.

## Crates bought

Each has a line in `docs/deps.md`.

- `libc`: the system calls (`clone`, `mount`, `pivot_root`, `setns`, `unshare`, `prctl`, `capset`, `mknod`, `setxattr`). Already bought by `melt-cred` and `melt-worker`. Each call is wrapped once in `sys.rs`.
- `oci-spec` (image feature only): the OCI image manifest, index, configuration, and descriptor types.
- `tar` and `flate2`: reading layer archives.
- `sha2`: digests. A named exception.
- `ureq` with `rustls`: the registry client. `anomaly`, which melt already links, uses the same crate.
- `serde` and `serde_json`: the service state file and reading untyped manifests.

## What was dropped from the pattern source, and why

- Firecracker microVMs, the jailer, and eBPF monitoring: melt runs services on hosts it owns. Isolation is namespaces and cgroups.
- Per-fork copy-on-write workspaces and project quotas: a service's writable state is a mount, not a fork.
- Seccomp filters: not built in this slice. The default profile Docker ships is the model to follow.

## Not built in this slice

- Seccomp filters, AppArmor or SELinux labels, and `/dev/pts`.
- Named users in the image `User` field. Only numeric `uid[:gid]` is accepted, and a name is refused with a message.
- Exec probes.
- Adopting running containers after the host process restarts. The service state file keeps `current` and `previous`, but running containers are tracked only in memory.
- veth networking, port publishing, per-container network policy, and secret mounts. These are `melt deploy` (`melt-manifests-deploy`).
- Moving `testpg` and `testmail` off the docker CLI. They need published ports and a Postgres image's named user. Both wait on the networking above.
- An integration test of the TLS registry path. The plain HTTP path is tested against an in-test registry.
- Rootless mode.

## Tests

The tests that need root live in `crates/melt-runtime/tests/launcher.rs`. Each builds a tiny image in the test from a static binary, `tests/fixtures/hello_service.rs`, computes its digest, imports it, and launches it:

- the container's PID, mount, UTS, IPC, network, and cgroup namespaces differ from the host's, and the service sees itself as PID 1 with its own hostname;
- the cgroup has the requested `memory.max`, `pids.max`, and `cpu.max`, and the service's PID is in it;
- a write to `/` fails with `EROFS`, and a write to `/tmp` works;
- the health probe reads the service's HTTP endpoint; deploying a second digest replaces the first, a rollback returns to the first, and the previous image survives `gc`;
- an unhealthy new digest leaves the old one running;
- `stop` ends the service with a clean exit after `SIGTERM`, and removes its cgroup;
- a tampered layer blob in the store is refused at launch.

The tests that need no root live in `crates/melt-runtime/tests/image.rs`: reference parsing, a tag-only reference refused, layout import, a tampered layout blob refused, and a pull from an in-test registry, with a tampered blob and a token challenge.
