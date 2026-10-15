# CI docker API proxy: docker-gated tests inside the sandboxed job

Status: design accepted by the coordinator on 2026-10-15 with binding terms
("Binding terms" below). Bind handling is not settled. No code exists yet. Line
references are to this tree at `1897aa8`. Read with
`ci-sandbox-backends.md` (the unprivileged, read-only-root docker job this
proxy serves), `daemon.md` §6 (the run-step sequence it hooks into) and
`universal-isolation.md`.

## Why this exists

ctl's own CI still runs as root with `nested_containers`, because 65 test
sites in 16 files gate on `docker_available()` and need a docker daemon
(`ci-sandbox-backends.md`, "What removing `nested_containers` costs").
The user's rules forbid that shape:

- Every CI job runs inside docker or fastenv.
- No job runs as root.
- No test is weakened to make it fit.
- Membership of the `docker` group is root-equivalent. So is any socket that
  speaks the full docker API.

The design: flowd runs a docker API proxy, as the flowd user, for each CI
run that is granted it. Only the proxy's own unix socket enters the job. The
real `docker.sock` never does. The proxy refuses everything not on an
allowlist, refuses every privileged shape on create, stamps every object it
creates with the run, shows the job only that run's objects, and removes
them all when the run ends.

## Threat model

### Assets

1. **The host.** The docker daemon runs as root. Any API call that yields a
   privileged container, a host namespace, a device or a host bind is root
   on the host.
2. **Other runs and other projects.** Their containers, volumes, networks,
   logs and environment (which can hold granted secrets, `daemon.md` §6
   step 4).
3. **flowd's own containers.** Step containers labelled `flowd.run=<id>`,
   the egress proxy and its network. A job that stops them breaks other
   runs. A job that reads them reads other runs' output.
4. **The host filesystem.** Everything outside the run's own workspace,
   including the git object store (mounted read-only into the job), the
   cache root and `run_root` secrets.
5. **The image store.** A job that can pull, build, tag or commit can plant
   an image another run later trusts by name.
6. **The CI verdict.** A job that can tamper with the proxy or teardown can
   leave state that changes a later run's result.

### Attacker

The attacker is the job's own code: any test, build script, proc macro or
dependency of the commit under test. It runs as the workspace owner uid
inside the job container, with every capability dropped,
`no-new-privileges`, a read-only root and `--network=none`
(`ci-sandbox-backends.md`, "The docker backend's exact argv"). It can send
any bytes to the proxy socket. It knows this document.

Not attackers here: the operator who writes flowd's node config, the admin
who installed docker, and flowd itself. The committed `.forgectl.yaml` is
written by the same party as the job's code, so nothing it declares is
trusted to widen the proxy beyond what the node grants.

### Trust boundaries

```
 job container (uid U, no caps)  --unix socket-->  proxy (flowd uid)  --docker.sock-->  dockerd (root)
        untrusted                                   policy point                         trusted, all-powerful
```

- **Job to proxy.** The only boundary the attacker can touch. Every request
  is parsed, checked and rewritten here.
- **Proxy to dockerd.** The proxy holds full docker access. It never
  forwards bytes it did not parse and re-serialize, except the bodies of
  hijacked streams (attach) and log streams, which are payload, not API.
- **Children to host.** Containers the job creates are as confined as the
  create checks make them. They are a second set of untrusted processes.

### What each refusal prevents

| Refusal | Prevents |
|---|---|
| Unlisted endpoint (exec, build, pull, commit, cp/archive, events, plugins, swarm, system prune, image delete, ...) | Code execution in containers the run did not create, image-store poisoning, host file copy, observing other runs |
| `Privileged` | Every device, every capability, no seccomp or AppArmor: root on the host |
| `CapAdd` | `SYS_ADMIN`, `NET_ADMIN`, `SYS_PTRACE`, `DAC_READ_SEARCH` and similar escapes |
| `Devices`, `DeviceRequests`, `DeviceCgroupRules` | Raw disk or GPU access |
| `NetworkMode` host or `container:<foreign>` | Host network stack: host-local services, the flowd TCP surface, sniffing |
| `PidMode`, `IpcMode`, `UTSMode`, `UsernsMode`, `CgroupnsMode` host or foreign | Seeing and signalling host or other-run processes, shared memory, hostname spoofing, leaving userns remapping |
| `SecurityOpt` `seccomp=unconfined`, `apparmor=unconfined`, `label=disable`, `no-new-privileges=false`, `systempaths=unconfined`; any `MaskedPaths`/`ReadonlyPaths` override | Removing the kernel filters that block the known container escapes |
| Bind or mount source outside the run workspace; `docker.sock` anywhere | Host filesystem read and write; handing a child the real API |
| Volume with driver options, or a non-`local` driver | The `local` driver's `type=none,o=bind,device=/` trick, which is a host bind by another name |
| `User` 0, `root`, a non-numeric name, or unset | A root process in the child. Root plus any kernel bug is far worse than an unprivileged uid plus the same bug |
| Image not on the allowlist, or not pinned by digest | Running attacker-chosen image content, and a tag that moves between runs |
| Object without this run's label | Seeing, stopping or deleting another run's or another project's objects |
| `forge.*` label supplied by the job | Forging another run's stamp so teardown or filtering misjudges it |

### Out of scope

- The protected-install tests. They need real root to create system users
  (`crates/flowd/tests/protected_install_container.rs:1-10`). They stay out
  of CI and are reported as moved by name ("Tests retired or moved").
- fastenv. The proxy is a docker-backend feature. A fastenv backend gets its
  own design when the fastenv host service exists.
- Rootless docker or podman as the backing daemon. The proxy is written
  against the Engine API, so it would work, but nothing here depends on it.
- Confidentiality of the daemon's host facts that `info` and `version`
  reveal (driver, cgroup version, root dir). The proxy redacts nothing that
  the tests read. See residual risks.

### Residual risks, stated plainly

- **Kernel attack surface.** Every child container shares the host kernel.
  A kernel bug reachable by an unprivileged uid with no capabilities and
  docker's default seccomp profile still escapes. This is the same exposure
  the job container itself has. The proxy does not add a new class. It does
  multiply the number of such processes per run.
- **Resource exhaustion.** A job can create many containers, fill disk with
  writable layers or volumes, or burn CPU in children. Mitigated by per-run
  quotas and forced limits (below). Not eliminated: a quota is a ceiling,
  not a guarantee another run gets its share.
- **Image content.** An allowlisted image is pinned, so it cannot change
  under a run. It can still contain anything its publisher put in it. The
  allowlist is a statement of trust in those images.
- **API parsing bugs.** The proxy parses JSON the attacker wrote, then
  dockerd parses what the proxy wrote. A field the proxy does not know about
  is refused (strict deserialization, below). A dockerd bug in a field the
  proxy allows is still reachable.
- **Egress from children.** Children on a run-owned non-internal network
  reach the internet. The job itself does not. A test that needs egress
  (`network_egress_self_provisioning.rs`, the capability tests in
  `exec_tests.rs`) gets it through a child. The proxy grants this only when
  the run already holds the `network` capability grant.
- **Name existence.** Container, volume and network names are global in the
  daemon. A create that collides with another run's name fails, which tells
  the job that the name exists. It reveals nothing else.
- **Daemon facts.** `GET /info` is answered from a stub with the version,
  OS and architecture only. `flowd::profile_limits` then sees no driver or
  cgroup facts and reports "none", which its tests must accept inside the
  job.

## Design

### Who runs it, and when

- The proxy is a module of flowd, running in flowd's process as flowd's
  uid. It is not a separate binary and not a container.
- It exists only for a CI run whose step is granted the new capability
  `docker_api` (a `ContainerCapability`, like `network`). The grant is a
  node-side `capability_grants` entry in the flowd config, exactly as
  `network` is granted today (`daemon.md` §6 step 2). A committed
  `ci.capabilities: [docker_api]` asks. Only the node grants.
- The job itself runs on a per-run internal network, not `none` (below).
- The proxy starts in step 3 of `daemon.md` §6 (build the `SandboxConfig`)
  and stops after step 8 (measure and remove), before step 9.

### Socket placement and how the run is bound to it

- One listener per run, never shared. Path:
  `<run_root>/<run-id>/docker-api/docker-api.sock`, where `<run_root>` is
  under the `RuntimeDirectory` tmpfs already used for secrets (`daemon.md`
  §6 step 4). The socket's directory is reachable only by the job uid and
  flowd: when they are the same uid it is `0700`; otherwise it is `0750`
  with a group holding only those two. The socket is `0600` or `0660` to
  match. A test proves another local uid cannot connect. `SO_PEERCRED` is
  still checked on every connection.
- The socket is bind-mounted alone, read-only, into the job at
  `/forge/docker-api.sock`. The filename never contains `docker.sock`, so
  `check_unprivileged_argv` and `ci_backend.rs` keep refusing any
  `docker.sock` mount without an exception.
- The run is identified by which listener accepted the connection. There is
  no token to steal or replay. A connection is also checked with
  `SO_PEERCRED`: a peer uid other than the job uid is refused and logged.
  (A child container the job starts never gets the socket, because the
  socket path is outside the workspace and so cannot be bound.)
- The job finds it through one environment variable added to its argv:
  `-e DOCKER_HOST=unix:///forge/docker-api.sock`. The docker CLI in the CI
  image and every `Command::new("docker")` in ctl read `DOCKER_HOST`. No
  test code changes to find it.

### Request filtering

Order, stopping at the first refusal:

1. **HTTP shape.** HTTP/1.1 only. Header block at most 16 KiB. Body at most
   1 MiB on any non-stream endpoint. `Transfer-Encoding: chunked` is
   accepted and de-chunked before parsing. Anything else malformed is
   refused.
2. **Version prefix.** The path may start with `/v<major>.<minor>/`. The
   version must be within `[MIN_API, daemon's ApiVersion]`, with
   `MIN_API = 1.41`. The prefix is stripped for matching and the request is
   forwarded at the daemon's own version. An unprefixed path is matched as
   is.
3. **Path normalization.** The path is percent-decoded once. A path holding
   `..`, `//`, a NUL, a `%2f` after decoding, or a query key not on that
   endpoint's list is refused.
4. **Endpoint match.** Method plus path pattern against the table below. No
   match: refused by name (`docker proxy refuses POST /containers/{id}/exec:
   not on the CI allowlist`).
5. **Object ownership** for any `{id}` or `{name}` segment (below).
6. **Body checks and rewrites** for create endpoints (below).
7. **Forward.** The proxy writes a fresh request to dockerd from the parsed
   form. It never forwards the job's raw bytes for a non-stream request.

Body parsing is strict: create bodies deserialize into a struct that lists
every field the proxy accepts, with unknown fields refused. A new Engine API
field is therefore refused until someone adds it to the struct and reviews
what it does. That is the allowlist applied to fields, not only to paths.

### Create checks

`POST /containers/create`:

- `Config.Image`: must resolve through the image allowlist to a digest. The
  proxy rewrites it to `name@sha256:<digest>`.
- `Config.User`: unset or empty is rewritten to the job uid and gid. Only
  a numeric uid other than 0 is accepted, with an optional numeric gid
  other than 0. Every user or group NAME is refused, `app` included,
  because an image's `/etc/passwd` can map any name to uid 0.
- `Config.Labels`: any key starting `forge.` is refused. The proxy adds
  `forge.owned=1`, `forge.ci.run=<run-id>` and `forge.ci.project=<project>`.
  Other labels, `flowd.run` and `workctl.owner_pid` included, pass. Those
  are what the code under test filters on.
- `Config.Volumes` (anonymous volumes): allowed. They get the run label
  through the container, and `rm -v` disposes of them.
- `HostConfig.Privileged`: must be absent or false.
- `HostConfig.CapAdd`: must be absent or empty. `CapDrop` passes.
- `HostConfig.Devices`, `DeviceRequests`, `DeviceCgroupRules`: absent or
  empty.
- `HostConfig.NetworkMode`: absent, `none`, `default`, `bridge`, or the name
  or id of a network this run owns. `host` and `container:<id>` are refused,
  except `container:<id>` naming a container this run owns.
- `HostConfig.PidMode`, `IpcMode`, `UTSMode`, `UsernsMode`, `CgroupnsMode`:
  absent, `private`, or `container:<owned id>`. `host` is refused.
- `HostConfig.SecurityOpt`: each entry must be `no-new-privileges` or
  `no-new-privileges:true`. Everything else is refused. The proxy appends
  `no-new-privileges` when absent.
- `HostConfig.MaskedPaths`, `ReadonlyPaths`, `Runtime`, `CgroupParent`,
  `Sysctls`, `VolumeDriver`, `VolumesFrom`, `Links`, `PortBindings`,
  `PublishAllPorts`, `OomKillDisable`, `Isolation`, `LogConfig`: absent or
  empty.
- `HostConfig.Binds` and `HostConfig.Mounts` of type `bind`: NOT SETTLED.
  A path check is not enough, because the job writes its own workspace and
  can plant a symlink to `/etc` or `$HOME` that dockerd follows on the
  host. The preferred answer is to refuse every bind and use run-owned
  volumes. The fallback is to allow only directories flowd itself created,
  opened by flowd with `openat2(RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH)`,
  with flowd holding the fd and passing a `/proc/.../fd/<n>` source so
  nothing can swap the path after the check. See "Tests that bind" for
  every bind the tests make today. `docker.sock` is refused in every case.
- `HostConfig.Mounts` of type `volume`: the volume must be owned by this run,
  or absent (then created by docker as anonymous) with no `DriverConfig`.
  Type `tmpfs` passes. Type `npipe` and `cluster` are refused.
- `HostConfig.Tmpfs`, `ReadonlyRootfs`, `ShmSize`, `Init`, `ExtraHosts`,
  `Dns*`, `AutoRemove`, `RestartPolicy` `no`: pass.
- Resource limits: a child never exceeds the job. `Memory`, `MemorySwap`,
  `NanoCpus`, `CpuQuota` and `PidsLimit` are forced to fit inside the
  job's own share when absent. A value over the cap is refused, not
  lowered, so a test that asks for more learns it by name.
- Explicitly refused, each with its own refusal test, in addition to the
  unknown-field refusal: `VolumesFrom` and `NetworkMode container:<id>`
  unless the named container is run-owned; `Mounts` of type `volume`
  naming a volume the run does not own; `host` for `UsernsMode`,
  `CgroupnsMode`, `PidMode`, `IpcMode` and `UTSMode`; `Devices` and
  `DeviceRequests`; `CgroupParent`; `Sysctls`; `Runtime`;
  `OomKillDisable`; a `PidsLimit` over the cap; `Links`.
- Per-run quotas are enforced from day one: 32 live containers, 16
  volumes, 8 networks. The measured peak of each goes into the run record,
  so the numbers can be tuned from evidence.

`POST /volumes/create`: `Driver` absent or `local`. `DriverOpts` absent or
empty. Labels as for containers. At most 16 live volumes.

`POST /networks/create`: `Driver` absent or `bridge`. `Options`, `IPAM`
custom config, `ConfigFrom`, `ConfigOnly`, `Ingress`, `Scope` other than
`local`, and `Attachable` are refused. `Internal` is forced to true unless
the run holds the `network` grant. Labels as for containers. At most 8 live
networks.

`POST /networks/{id}/connect` and `/disconnect`: both the network and the
container must be owned by the run. Not used by the tests today. It is not
on the allowlist until a test needs it.

### Label stamping and ownership

- Stamp: `forge.owned=1`, `forge.ci.run=<run-id>`,
  `forge.ci.project=<project-id>`. The run label is the ownership fact. The
  project label is for operators and for teardown queries.
- **By id or name** (`inspect`, `start`, `wait`, `logs`, `attach`, `kill`,
  `stop`, `delete`, network and volume `inspect` and `delete`): the proxy
  first resolves the reference with its own `GET .../json` call, reads the
  full id and labels, and refuses with docker's own 404 text (`No such
  container: <ref>`) when `forge.ci.run` is not this run. It then forwards
  using the full id, never the job's reference, so a name re-pointed between
  check and use cannot redirect the call. A foreign object and a missing one
  answer the same way.
- **Lists** (`GET /containers/json`, `/volumes`, `/networks`): the proxy parses the `filters` query (a JSON map
  of string to list, or the legacy map of string to map), refuses an
  unparseable one, appends `label=forge.ci.run=<run-id>` to the `label`
  list and re-encodes it. Docker ANDs label filters, so the result is the
  job's filter intersected with this run. As defence in depth, the proxy
  also drops any entry in the response that lacks the run label.
- The `id=` and `name=` filters the tests use pass through. They combine
  with the run label like any other filter.

### Teardown and crash recovery

- The proxy records every id it created in memory. The label is still the
  source of truth.
- **Normal end.** After the job container exits (`daemon.md` §6 step 8),
  flowd closes the listener, then removes, in order: containers with
  `label=forge.ci.run=<run-id>` (`DELETE ?force=1&v=1`), then networks, then
  volumes with that label. Each removal is retried once. A survivor is
  logged by id and recorded on the run as `docker_proxy_leaked: [...]`.
- **Job killed.** The same path runs. The trigger is the job container's
  exit, not the job's cooperation. The watchdog that already kills a job
  past its budget (`daemon.md` §4.2) leads to the same teardown.
- **flowd crash or restart.** Reconcile at startup (`crates/flowd/src/reconcile.rs`)
  gains one sweep: list every object with `label=forge.owned=1`, and remove
  those whose `forge.ci.run` is not a run this flowd is executing. A fresh
  flowd executes nothing, so it removes them all. A second flowd on the same
  daemon must not reap the first's runs. So the stamp also carries
  `forge.ci.flowd=<instance id>`, the identity reconcile already uses for
  `flowd.run` containers, and the sweep is scoped to its own instance.
- **Orphan sockets.** `<run_root>` is tmpfs and is removed with the run, so
  a stale socket cannot outlive a reboot. On restart, flowd unlinks any
  socket left under `<run_root>`.

### Image allowlist and digest pinning

- The allowlist is node config, beside the grants:
  ```yaml
  docker_api:
    images:
      alpine:3: alpine@sha256:<digest>
      busybox:1.36: busybox@sha256:<digest>
      curlimages/curl:latest: curlimages/curl@sha256:<digest>
  ```
  The key is the reference the tests write. The value is the pinned
  reference the proxy substitutes. A reference that is itself
  `name@sha256:<digest>` must match some value exactly.
- The committed `.forgectl.yaml` may name the images a project needs
  (`ci.docker_api.images: [...]`) so a missing entry is refused with a clear
  message. It cannot add an entry the node lacks.
- The job cannot pull. flowd pulls every allowlisted digest before the job
  starts, as it already resolves the CI image (`daemon.md` §6 step 5).
  `GET /images/{name}/json` is allowed only for allowlisted references, and
  answers as for the pinned digest. A `docker run` of a reference that is
  not present gets docker's own 404. The CLI then tries
  `POST /images/create`, which is refused by name.

### Logging refusals

- Every refusal is one line in flowd's log and one line in the run's own
  log: `docker proxy refused <METHOD> <path>: <reason> (run <run-id>)`.
  Bodies are never logged. They can hold secrets passed as `Env`.
- The job sees HTTP 403 with body `{"message": "forge docker proxy refuses
  <what>: <why> (docs/technical/ci-docker-proxy.md)"}`. The docker CLI
  prints the message verbatim, so a test failure names the rule.
- The run record gains `docker_proxy: {requests: N, refused: M}`, so a
  green run that hit refusals is visible in `show-feature`.

### Network reach of the job itself

Decided: a per-run internal network. Before this, the job ran with
`--network=none`. Some tests start a child and then talk
to it from the test process (the egress tests start a flowd under test,
whose relay a child must reach). A job on `none` cannot reach any child.
Proposal: for a `docker_api` run, flowd creates one internal per-run network
before the job starts, stamped like any other run object, and runs the job
on it instead of `none`. It has no egress. Children the job attaches to it
can reach the job and each other. The internal bridge must not become a
path to host services. A defeat test shows that, from the job and from a
child, the host's bridge IP and every flowd and proxy host port or socket
are unreachable.

### Temporary directories

Tests create scratch directories under `std::env::temp_dir()` and bind them
into children (`crates/flowd/src/spawn.rs:644`, `:736`, `:834`, and others).
In the job, `/tmp` is a tmpfs that only the job sees. The daemon cannot bind
it. So a `docker_api` run sets `TMPDIR=/workspace/.forge-tmp` and creates
that directory. Then every scratch bind is a workspace path, which the proxy
rewrites and accepts. The directory is removed with the worktree. No test
code changes.

## Endpoint allowlist

Derived from every `Command::new("docker")` reachable from a docker-gated
test, in test code and in the production code those tests drive
(`crates/flowd/src/{spawn,reconcile,watchdog,attempt_state,runtime_identity,profile_limits,context_executor}.rs`,
`crates/sandbox/src/{lib,volumes}.rs`, `crates/agent/src/lib.rs`,
`crates/flowd-watchdog/src/runtime.rs`).

"Owned" means the ownership check above. "Run label" means the filter
injection above.

| Method | Path | Docker CLI that sends it | Why the tests need it | Checks | Forced or rewritten |
|---|---|---|---|---|---|
| GET, HEAD | `/_ping` | every command | CLI version negotiation | none | none |
| GET | `/version` | `docker version`, `--version` probes | `docker_available()` and the probes in 9 test files | none | none |
| GET | `/info` | `docker info` | `profile_limits::probe_docker` | none | answered by the proxy from a stub holding the server version, OS and architecture only; dockerd is not asked |
| GET | `/images/{name}/json` | `docker image inspect`, `docker inspect` | image presence probes (`alpine:3`, `curlimages/curl:latest`), `declared_volumes` | name on the image allowlist | name rewritten to the pinned digest |
| POST | `/containers/create` | `docker run`, `docker create` | every sandbox and step spawn | all create checks | image, user, labels, `no-new-privileges`, limits, bind sources |
| POST | `/containers/{id}/start` | `docker run`, `docker start` | same | owned | none |
| POST | `/containers/{id}/attach` (hijacked) | `docker run` without `-d`, with `-i` | `forge_sandbox` runs steps attached with stdin | owned; query keys `stream,stdin,stdout,stderr,logs` | none |
| POST | `/containers/{id}/wait` | `docker run` without `-d`, `docker wait` | exit codes of every step | owned; `condition` in `not-running,next-exit,removed` | none |
| GET | `/containers/{id}/logs` | `docker logs`, `docker run` | step output | owned; `follow,stdout,stderr,since,until,timestamps,tail` | none |
| GET | `/containers/{id}/json` | `docker inspect`, `container inspect` | state, labels, env, mounts, `--size` | owned; `size` | none |
| POST | `/containers/{id}/kill` | `docker kill` | watchdog and reconcile tests | owned; `signal` | none |
| POST | `/containers/{id}/stop` | `docker stop -t` | watchdog | owned; `t`, `signal` | none |
| DELETE | `/containers/{id}` | `docker rm -f -v` | every cleanup, `container_rm_args` | owned; `force,v` (`link` refused) | none |
| GET | `/containers/json` | `docker ps -aq --filter` | reconcile, attempt_state, watchdog, workflow and egress tests | `all,filters,limit,size` | run label injected; response filtered |
| POST | `/containers/{id}/resize` | `docker run -t` | only if a test allocates a tty | owned | none (open question 5) |
| POST | `/volumes/create` | `docker volume create` | `forge_sandbox::volumes` owned volumes | driver `local`, no `DriverOpts` | labels |
| GET | `/volumes` | `docker volume ls --filter` | `owned_volume_ls_args` | `filters` | run label injected; response filtered |
| GET | `/volumes/{name}` | `docker volume inspect` | volume tests, mountpoint lookup | owned | none |
| DELETE | `/volumes/{name}` | `docker volume rm` | volume cleanup | owned; `force` | none |
| POST | `/networks/create` | `docker network create [--internal]` | `ensure_network`, egress self-provisioning, scratch proxy tests | driver `bridge`, no options or custom IPAM | labels; `Internal` forced true without the `network` grant |
| GET | `/networks/{id}` | `docker network inspect` | gateway, subnet, `.Internal` checks | owned, or the run's own job network | none |
| GET | `/networks` | `docker network ls`, CLI name lookup | name resolution before inspect | `filters` | run label injected; response filtered |
| DELETE | `/networks/{id}` | `docker network rm` | network cleanup | owned | none |

Everything else is refused by name. That includes, explicitly:
`/containers/{id}/exec` and `/exec/*`, `/build`, `/images/create` (pull),
`/images/{name}/push`, `/images/{name}/tag`, `DELETE /images/{name}`,
`/commit`, `/containers/{id}/archive` (cp), `/containers/{id}/export`,
`/containers/{id}/update`, `/containers/{id}/rename`, `/containers/{id}/changes`,
`/containers/prune`, `/containers/{id}/top`, `/containers/{id}/stats`, `/events`, `/system/df`,
`/*/prune` other than containers, `/networks/{id}/connect` and
`/disconnect`, `/plugins`, `/swarm`, `/services`, `/nodes`, `/secrets`,
`/configs`, `/session`, `/grpc`, `/distribution`, `/auth`.

### CLI to API map, as the tests use it

| CLI | API calls |
|---|---|
| `docker version`, `--version` | `/_ping`, `GET /version` (`--version` is client only) |
| `docker info` | `GET /info` |
| `docker run -d` | `POST /containers/create`, `POST .../start` |
| `docker run --rm -i` | create, `POST .../attach`, start, `POST .../wait`, and the daemon's own auto-remove |
| `docker create` | `POST /containers/create` |
| `docker inspect <x>` | `GET /containers/{x}/json`, falling back to images, networks, volumes |
| `docker container inspect`, `image inspect`, `network inspect`, `volume inspect` | the matching `GET .../json` |
| `docker ps -aq --filter` | `GET /containers/json?all=1&filters=...` |
| `docker kill`, `stop`, `rm -f -v` | `POST .../kill`, `POST .../stop`, `DELETE /containers/{id}?force=1&v=1` |
| `docker container prune --filter` | refused; its callers (`spawn.rs` test cleanup) are rewritten to `ps -aq --filter` then `rm -f -v` |
| `docker network create`, `rm`, `inspect` | `POST /networks/create`, `DELETE /networks/{id}`, `GET /networks/{id}` |
| `docker volume create`, `ls`, `inspect`, `rm` | `POST /volumes/create`, `GET /volumes`, `GET /volumes/{n}`, `DELETE /volumes/{n}` |
| `docker build` | `POST /build` (refused) |
| `docker pull` | `POST /images/create` (refused) |
| `docker rmi` | `DELETE /images/{name}` (refused) |

### Dangerous needs, and what to do with each

| Need | Where | Proposal |
|---|---|---|
| `docker build` and `docker rmi` of a scratch image with a `VOLUME` | `crates/sandbox/src/volumes.rs:388`, `:443` (`real_docker_rm_v_disposes_the_anonymous_volume`) | **Rewrite the test.** `docker create -v /data <allowlisted image> true` gives the same anonymous volume through `Config.Volumes`, with no build. The assertion (`rm -f -v` disposes it) is unchanged. |
| `docker pull` | `crates/flowd/tests/protected_install_support/mod.rs:193` | **Keep out of the job.** It belongs to the protected-install tests, which need root anyway. flowd pre-pulls allowlisted images for every other test. |
| Root in a child, `chown` to other uids | `tests/ci_restore_ownership.rs` (4 sites, `busybox:1.36` as root) | **Retire with the script.** These test `ci/restore-ownership.sh` and the root entrypoint, which exist only for the root-in-container CI this feature removes (`ci-sandbox-backends.md`). They go when the entrypoint goes. That removes a test of removed code, not a weakened test. |
| `--privileged` run under the `nested_containers` grant | `crates/ci/src/exec_tests.rs:1179` (`nested_containers_grant_lets_an_arbitrary_step_image_self_bootstrap_its_own_engine`) | **Rewrite as a refusal test**, as `ci-sandbox-backends.md` already plans. Under the proxy the create is also refused, so either layer proves it. |
| The 5 protected-install tests | `crates/flowd/tests/protected_install_container.rs` | **Keep out of the job.** They need real root to create system users. Report them as "needs the root opt-in profile, not run in CI" (criterion 6). |
| Children with an unset user | `crates/ci/src/workflow_tests.rs:486`, `network_egress_self_provisioning.rs:251`, `crates/flowd/src/server/scratch_proxy_tests.rs:38`, `workctl/src/tests/loop_and_sandbox.rs:1910` | **Allow, rewritten.** The proxy sets the job uid. These children sleep, wait for a signal or listen on port 8080, none of which needs root. |
| Images by tag | `alpine:3`, `busybox:1.36`, `curlimages/curl:latest`, the CI image | **Allow narrowly.** Through the node allowlist, rewritten to a digest. |
| Egress from a child | `exec_tests.rs` capability tests, `network_egress_self_provisioning.rs` | **Allow narrowly.** Only when the run holds the `network` grant, and only on a run-owned network. |
| `exec`, `commit`, `cp`, a `docker.sock` bind | none found in a docker-gated test | Refused. `secret_identity_wiring_tests.rs:47` names `docker.sock` only as config data it asserts is stripped. It is not docker-gated and sends nothing. |

## Defeat tests (phase 2)

Each refusal gets a test that sends the refused request to a real proxy and
asserts the 403 and the log line, then removes the check and shows the same
request reaching dockerd. One each for: privileged, cap-add, devices, each of
host network, pid, ipc, uts, userns and cgroupns, each unconfined security
option, a bind outside the workspace, a bind of `docker.sock`, a volume with
`DriverOpts`, user 0, user `root`, unset user (rewritten, not refused), an
unpinned image, an unlisted image, an unlisted endpoint (`exec`), a `forge.`
label from the job, and a malformed `filters` query.

Isolation: two proxies for two runs on one daemon, plus one container
created directly with another project's label. Each run's `ps`, `inspect`,
`kill`, `rm`, `volume ls`, `network ls` and `prune` sees and touches only its
own objects.

Teardown: a run whose job is killed with SIGKILL leaves no object labelled
with its run id. A flowd restart with live run objects removes them.

## Binding terms (coordinator, 2026-10-15)

1. An unset user is rewritten to the job's uid. Only a numeric uid other
   than 0 is accepted, with an optional numeric gid other than 0. Every name
   is refused. Defeat test: an image whose `/etc/passwd` maps a name to 0 is
   refused by name.
2. The image allowlist lives in node config.
3. `docker_api` runs put the job on a per-run internal network. Defeat
   test: the host bridge IP and the flowd and proxy host ports or sockets
   are unreachable from the job and from a child.
4. Quotas are enforced from day one. Measured peaks go into the run record.
5. `POST /containers/prune` is dropped. Its callers list, then remove.
6. `GET /info` is a stub: version, OS and architecture only.
7. Child CPU, memory and pids limits fit inside the job's own share.
8. The socket directory is reachable only by the job uid and flowd, tested
   against another local uid. `SO_PEERCRED` stays.
9. Bind sources are not settled (next section). No bind code is written
   until the coordinator rules on that list.

## Tests that bind

Every bind a docker-gated test makes today, directly or through the code it
drives. "Volume?" says whether a run-owned volume can replace the bind
without weakening the test. The job cannot read a volume's contents from
its own filesystem, so any test that writes inputs or reads results on the
host side of the bind cannot move to a volume.

| # | Source of the bind | Binds | Tests that reach it | Volume? |
|---|---|---|---|---|
| 1 | `crates/sandbox/src/lib.rs:793` (`stable_workdir`, `<workdir>:/workspace`), used by `crates/flowd/src/spawn.rs` and `crates/ci/src/exec.rs` | the step's worktree, read-write | nearly all 65 sites: `spawn.rs` (12), `ci/src/exec_tests.rs` (13), `flowd/src/server/tests.rs` (11), `ci/src/workflow_tests.rs` (6), `network_egress_self_provisioning.rs` (5), `ci/src/worker.rs` (3), `workflow/src/tests/sync.rs`, `egress_wiring_tests.rs`, `workctl/tests/flow_show_dry_run.rs` | No. The tests commit files into a scratch repo, run a step, then read files the step wrote and check host-side ownership. This is the bind under test. |
| 2 | `crates/sandbox/src/lib.rs:884-886` (`git_common_dir_mounts`), from `spawn.rs:120` and `exec.rs:750` | a linked worktree's common git dir and gitdir, read-only, at the same path | the worktree cases in `spawn.rs` (`git-in-step`, `spawn.rs:736`) and `exec_tests.rs` | No. The assertion is that the host object store stays unwritten and that git works on the host path. |
| 3 | `crates/ci/src/exec.rs:1308` (`apply_cache_mounts`) and `crates/flowd/src/execution.rs:1398` (`cache_mount_args`) | per-step cache dirs under the cache root, read-write | the cache tests in `exec_tests.rs` (from `:1550`) and `server/tests.rs` | Partly. A test that only checks the step still runs can use a volume. A test that checks the cache persisted between runs reads it from the host and cannot. |
| 4 | flowd run step, secrets dir (`daemon.md` §6 step 4, `--mount type=bind,src=<run_root>/<run-id>,dst=...,ro`) | granted secret files, read-only | the secret-delivery tests in `flowd/src/server/tests.rs` | No. The tests prove the file exists for one run only and is gone afterwards, on the host. |
| 5 | `crates/flowd/src/context_executor.rs:150` | an inputs dir at `/workspace`, read-only | `crates/flowd/tests/context_executor_confined.rs` (1) | No. The test proves the container cannot write the host directory. |
| 6 | `crates/sandbox/src/login_tests.rs:166` and `crates/sandbox/src/lib.rs:1128` | the worktree at its own path, and a credential file read-only | `a_confined_fake_cli_reads_only_its_credential_and_cannot_write_it` (`login_tests.rs:145`) | No. The test proves the host credential is unchanged after the container tried to write it. |
| 7 | `crates/agent/src/lib.rs:907` | a scratch dir at `/out` | `timed_out_docker_vendor_stops_its_container_before_returning` | Probably yes. The test asserts the container is stopped, and `/out` looks incidental. To confirm in code before relying on it. |
| 8 | `crates/workflow/src/tests/sync.rs:1066` | an extra host dir from `ci.docker_args` | `ci_docker_args_can_mount_an_extra_host_directory` | No. Mounting an operator's host dir is the feature under test. |
| 9 | `tests/ci_restore_ownership.rs:31`, `:76`, `:139-141` | the restore script and workspace dirs | the restore-ownership tests | Not needed. They are retired (below). |

Every source in rows 1 to 8 is a directory the test process creates under
its temp dir, which a `docker_api` run places under the flowd-created
scratch root `/workspace/.forge-tmp`. No test binds a path the job did not
create. So the volume route covers row 7 at best, and the fallback is the
real choice for rows 1 to 6 and 8:

- flowd creates the scratch root before the job starts and keeps an fd to
  it.
- For each bind, the proxy opens the requested path with
  `openat2(scratch_fd, rel, O_PATH | O_DIRECTORY, RESOLVE_NO_SYMLINKS |
  RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`. A symlink anywhere in the path
  fails the open, so a planted link to `/etc` or `$HOME` is refused.
- dockerd, not flowd, resolves the source, so `/proc/self/fd/<n>` would name
  dockerd's own fd table. The proxy passes `/proc/<flowd pid>/fd/<n>`
  instead and holds the fd until the create returns. Whether dockerd's
  mount code accepts a magic-link source, and resolves it to the opened
  directory rather than re-walking a path, must be shown by a test before
  this is relied on. If it does not, binds are refused and rows 1 to 6 and
  8 stay host-only.
- Symlinks inside a bound directory are harmless after the mount: the child
  resolves them in its own mount namespace.
- A single-file bind (row 6's credential) needs `O_PATH` without
  `O_DIRECTORY`. Same checks.

## Tests retired or moved

Each one is listed by name in the run summary and in the feature evidence,
with its reason. None silently disappears.

Retired, because the code they test is removed with root-in-container CI:

- `tests/ci_restore_ownership.rs`: `root_owned_files_under_the_named_paths_are_given_back_to_the_caller`,
  `the_entrypoint_passwd_file_names_root_and_the_caller`,
  `the_entrypoint_installs_the_rust_defaults_unless_off_or_a_config_exists`,
  and nothing else. The file has 4 `docker_available()` sites but only 3
  tests; the fourth site is the helper's own definition (`:10`). Reason: they test
  `ci/restore-ownership.sh` and the root entrypoint, which this feature
  deletes.

Moved out of CI, reported as "needs the root opt-in profile, not run in
CI": the 5 tests in `crates/flowd/tests/protected_install_container.rs`.
Reason: they create system users, which needs real root.

Moved out of CI, reported as "builds an image with `docker build`, which
the proxy refuses; open gap": `run_ci_builds_the_dockerfile_from_the_feature_worktree_not_the_caller_cwd`
(`crates/workflow/src/tests/sync.rs:429`). It drives
`forge_sandbox::resolve_image`, which runs `docker build`
(`crates/sandbox/src/lib.rs:400-425`). Recorded as an open gap, not solved.

Rewritten, not moved: `ci_docker_args_can_mount_an_extra_host_directory`
(`sync.rs:1066`, row 8) mounts a dir under the workspace instead of an
arbitrary host dir. The `dockerfile:` build in `exec_tests.rs:1261`
(`write_self_bootstrapping_dind_image`) goes with the nested test that
becomes a refusal test.

Decided: flowd sets `TMPDIR` for `docker_api` runs.

## Bind source experiments (phase 2a, 2026-10-15)

Tests: `crates/sandbox/tests/bind_source_experiment.rs`. They are
docker-gated. Scratch lives under `target/test-scratch`. Containers are
labelled `forge.test.bind-exp=<pid>` and removed by that label. Run with
`cargo test -p forge-sandbox --test bind_source_experiment -- --test-threads=1 --nocapture`.

Host: docker client and server 29.1.3, API 1.52 (minimum 1.44),
containerd 2.2.1, runc 1.3.4-0ubuntu1~24.04.1, docker-init 0.19.0,
kernel 6.8.0-146-generic.

### A. The magic-link bind does not work, and fails closed

flowd-side code opened `a/b` beneath a root fd with
`openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`.
It held the fd and passed `/proc/<pid>/fd/<n>` as the bind source.

| Case | Result |
|---|---|
| 0, no swap (`O_PATH` and `O_RDONLY`) | `create` accepts; `start` fails |
| 1, component swapped for a symlink before create | `create` accepts; `start` fails |
| 2, component swapped between create and start | `create` accepts; `start` fails |
| 3, leaf swapped for a symlink | `create` accepts; `start` fails |
| 4, opened dir renamed, old text path gone | `create` accepts; `start` fails |
| control: a plain text-path bind, swapped between create and start | the container reads the PLANTED marker |

Every failure is the same runc error: `error mounting "/proc/<pid>/fd/4" to
rootfs at "/m": mount src=/proc/<pid>/fd/4, ... flags=MS_BIND|MS_REC:
invalid argument`. The fd's mount belongs to the opening process's mount
namespace. runc's init cannot bind it into the container's namespace.

What this shows:

- dockerd does not `EvalSymlinks` or rewrite the source. The text
  `/proc/<pid>/fd/4` reaches runc unchanged. Nothing was redirected.
- The container never read the planted marker. It never read the opened
  one either. So A is safe but useless: it cannot carry a bind.
- The control shows the danger is real. A text-path bind is resolved at
  start, not at create. A swap between the proxy's check and the start
  redirects the bind.
- `openat2` itself refuses a symlinked component (`ELOOP`) and `..`.

Each A test asserts the observed failure. A container that read PLANTED
fails the test as a redirect. A container that read OPENED also fails it,
because a newer runc would then make the design usable and this section
must be revisited.

### B. A flowd-owned parent with only the leaf job-writable

Layout: `<run>/binds/0`. `<run>` and `binds` are owned by flowd's uid at
`0755`. The leaf is `0777`. The job is a container at uid 65534 with
`<run>` mounted.

- **B1.** The job cannot rename the leaf, plant a sibling symlink, rename
  `binds` or remove it. It can write in the leaf. Defeat run: with `<run>`
  and `binds` at `0777`, all four replacements succeed and the test fails.
  The ancestor walk finds no other-writable ancestor. It does find
  group-writable ancestors in this scratch tree, from `~/tmp` down to
  `target/test-scratch` (`0775`, the user's private group). The real
  `<run_root>` must be `0755` from the leaf's parent up.
- **B2.** A symlink `h -> /etc/hostname` planted in the leaf and bound into
  a child reads the child's hostname (`forge-bexp-<pid>`), not the host's.
  A symlink inside a bound directory is resolved in the child's mount
  namespace.

### B against rows 1 to 6

B protects only the path down to the leaf. dockerd and runc walk the whole
source path on the host at start. So B is safe only when the bind source IS
a leaf that flowd created. Any component below the leaf is job-writable.
The job can swap it for a symlink between the proxy's check and the start,
as the control above shows.

Pointing `TMPDIR` at a leaf therefore covers no row unchanged, because every
row binds a path below its temp dir:

| Row | Binds | B with `TMPDIR` at a leaf? |
|---|---|---|
| 1 | `<tmp>/<repo>` (worktree) | No. The repo dir is below the leaf. It works only if each test's worktree were its own flowd-made leaf. |
| 2 | `<tmp>/<repo>/.git` and its gitdir, read-only | No. Two paths below the leaf. |
| 3 | cache subdirs of a cache root under `<tmp>` | No. Below the leaf. |
| 4 | the secrets dir that the flowd under test makes under its run root in `<tmp>` | No. Below the leaf, and made by job code. |
| 5 | `inputs_dir` under `<tmp>` | No. Below the leaf. |
| 6 | the worktree and one credential FILE under `<tmp>` | No. Below the leaf, and a file bind needs a file leaf. |

Two ways B could cover them. Both need a ruling:

- **Leaf per bind.** On create, the proxy checks the requested subpath with
  `openat2(RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH)` beneath the job's leaf.
  It then `renameat`s that directory into a fresh flowd-owned `binds/<m>/`.
  It re-opens it there with the same flags and compares `st_dev`/`st_ino`
  with the checked fd. A mismatch is refused. The bind source becomes
  `binds/<m>/<name>`, whose parents the job cannot write. This moves the
  test's directory, so the job must still find it at its old path. That
  needs a symlink back, or `binds/` visible in the job, and it changes what
  tests see.
- **Copy-in, copy-out.** The proxy copies the requested tree into a
  flowd-owned leaf before start, and copies it back after the child exits.
  It needs no rename. It costs I/O, and it breaks tests that watch files
  change while the child runs.

## Open questions

1. Bind sources. A is unusable on this host, though it fails closed. B is
   safe only for an exact flowd-made leaf, so none of rows 1 to 6 can use
   it unchanged. The choices are leaf-per-bind with rename, copy-in and
   copy-out, or no binds with rows 1 to 6 moved out of the job.
