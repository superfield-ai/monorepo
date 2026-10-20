# CI docker API proxy: docker-gated tests inside the sandboxed job

Status: design accepted by the coordinator on 2026-10-15 with binding terms
("Binding terms" below). Implemented by `ci-docker-test-lane` (merged
2026-10); later features extend it. Line references are to this tree at
`1897aa8`, before that code. Read with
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
- **Egress from children.** A child's networks are always internal and
  isolated, so it reaches no host port. A run that already holds the
  `network` capability grant gives its children egress through the run's
  relay to the job's own proxy, which enforces the grant's allow list
  ("Egress for a granted run's children"). A child of such a run can reach
  every host that list names, as the job can.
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
  §6 step 4). The socket's directory is `0700` and flowd's; the socket is
  `0600`. When flowd runs as root and the job as another uid (a separate-uid
  install, or ctl's own CI handing the job to the workspace owner), flowd
  gives the socket and the job's TMPDIR to the job uid before the job starts,
  or refuses the run by name (`ci-skipped-tests-run-in-ci`). A test proves
  another local uid cannot connect. `SO_PEERCRED` is still checked on every
  connection.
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
      curlimages/curl:8.17.0: curlimages/curl@sha256:<digest>
  ```
  The key is the reference the tests write. The value is the pinned
  reference the proxy substitutes. A reference that is itself
  `name@sha256:<digest>` must match some value exactly.
- The committed `.forgectl.yaml` may name the images a project needs
  (`ci.docker_api.images: [...]`) so a missing entry is refused with a clear
  message. It cannot add an entry the node lacks.
- The job cannot pull. Before the job starts, flowd makes every allowlisted
  digest present on the host. A digest the daemon already holds is used as
  it is. An absent one is pulled from the node registry's loopback listener
  (`oci_registry:`, `ci-node-oci-registry.md`) when the registry holds it in
  full, and the job's reference is rewritten to that pulled name. When
  neither source holds it, the run is refused by name. A `docker_api.images`
  value may name an `oci_registry.images` entry instead of repeating its
  digest (`docker-api-images-from-node-registry`, `docker_api/supply.rs`).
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

Measured on docker 29.1.3 (2026-10-15): `--internal` alone is not enough.
The bridge still gets a gateway address on the host, and a container on it
reached a test listener bound to `0.0.0.0` through that gateway. So every
internal network the proxy creates, the run network included, also sets
`com.docker.network.bridge.gateway_mode_ipv4=isolated`, which leaves the host
with no address on the bridge, and `EnableIPv6=false`. With both, the job
and a child reach neither the run gateway, nor the docker0 gateway, nor the
host's own address, and outside DNS fails
(`crates/flowd/src/docker_api/run_network_tests.rs`). flowd's and the
proxy's sockets are host paths that are never mounted, so no container sees
them.

Isolation is never assumed. ctl's first CI run of this series ran the
tests against the CI image's nested `docker.io` 26.1.5, which predates the
isolated gateway mode (docker 28) and silently ignored the option: the job
reached the run network's gateway (172.19.0.1). So after creating any
internal network, flowd inspects it (`run_network::verify_isolated`). It
must carry the isolated option and have no gateway address. Otherwise the
network is removed and the run refused by name, naming the daemon version.
The transport must call the same check after every internal network it
creates for a job. On a daemon that cannot isolate, the reachability test
verifies that refusal and says so on stderr. It never passes silently.

The proxy also refuses to start on a daemon older than docker 28
(`run_network::startup_check`), naming the daemon and API versions. That is
the early, readable refusal. `verify_isolated` stays after every internal
network create anyway: a version number is a claim the daemon makes, and
the inspect is the proof.

Until the proxy is ctl's CI default, the claim "the job and a child reach
nothing on the host" is proven only against the host daemon (docker 28 or
later, 29.1.3 here), by `the_job_and_a_child_reach_nothing_on_the_host` run on
the host. It is not proven in ctl's current CI, whose nested dockerd is
26.1.5. There the test proves only the refusal.

Since 2026-10-15 the CI image installs Docker's static 28.5.2, pinned by
sha256 in `ci/Dockerfile` and recorded in `docs/dependencies.md`, because
the proxy server's tests refuse to start on 26.1.5. The proxy's refusal of
any daemon before 28 is unchanged.

Closed for host ports: every network the docker API creates, granted or not,
is internal with the isolated gateway (`check_network_create`), and is
inspected after create (`verify_isolated`). A child on it reaches no host
port: not the gateway, not docker0, not the host address, not a listener on
`0.0.0.0`. `the_job_and_a_child_reach_nothing_on_the_host` proves this on
docker 29.1.3.

`docker_api.egress_projects` is retired: it still parses, so an existing
config loads, but it gates nothing.

#### Egress for a granted run's children

`docker-proxy-granted-egress-via-flowd-proxy`. An isolated network has no
host-side address, so flowd's `network_grants` proxy (which listens on the
egress network's gateway) cannot be reached from it directly. Three
mechanisms were weighed: a proxy container on both networks, a host-side
address on the internal network, or a non-internal network with DROP rules
for host addresses. The last two need `CAP_NET_ADMIN` for flowd's uid and
leave a host-side address on the children's network, so a missed rule is a
host port reached. The first needs no privilege and keeps every run network
isolated, so it was chosen (operator decision 2026-10-19: flowd owns CI
container configuration, including granted egress).

- A run that holds the `network` grant gets one relay container,
  `forge-egress-relay-<run-id>` (`docker_api::egress_relay`). It is created
  on the job's egress network, where the job's own proxy listens, then
  connected to the run network, alias `forge-egress-proxy`.
- Every network the job creates through the proxy is connected to it under
  the same alias, right after `verify_isolated` passes. A connect that fails
  removes the network and refuses the create by name (`egress-relay`).
  Before the job removes a network, the relay is disconnected from it, so
  the remove succeeds.
- The relay runs the static `forge-egress-relay` (`crates/oci/src/relay.rs`)
  mounted read-only into the job's image, as `65534:65534`, read-only, with
  every capability dropped. It sends every connection to one address: the
  job's own proxy (its `HTTPS_PROXY`). It reads nothing from a connection to
  choose where to go, so a child cannot use it to reach anything else.
- The proxy behind it is the same one the job uses: the `policy_proxy`
  listener of the grant's digest, the grant's own `proxy:`, or the shared
  self-provisioned proxy. It enforces the grant's `allow:` list and refuses
  private and host addresses unless `allow_private` names the host.
- The job gets `FORGE_EGRESS_PROXY=http://forge-egress-proxy:3128`. A child
  uses it by passing it as its own `HTTP_PROXY`/`HTTPS_PROXY`
  (`docker run -e HTTPS_PROXY=$FORGE_EGRESS_PROXY ...`). flowd does not
  inject it into children: a proxy variable would also catch a child's
  calls to its siblings.
- A child has no other route out. Its networks stay internal and isolated:
  no host-side gateway, so no host port, docker0 or host address answers,
  and the relay is the only other endpoint on them.
- Refused by name before any run object exists: a granted run with no
  egress proxy, a proxy that is not a plain `http://host:port`, or no static
  `forge-egress-relay` (node config `docker_api.egress_relay`, else the one
  installed next to flowd by `cargo release-rustc-cache` and
  `scripts/install-release.sh`). A granted run is never started with its
  children cut off.
- Test: `a_granted_child_reaches_an_allowed_endpoint_only_through_the_proxy_and_no_host_port`
  (`crates/flowd/src/docker_api/egress_relay_tests.rs`) drives a whole
  granted run on this host's docker 29.1.3. Children on a network the job
  created and on the run network fetch from an allowed endpoint through a
  real `PolicyProxy` on the docker0 gateway, are refused a host the allow
  list does not name, and reach no host port: not docker0, not the host
  address, not their network's gateway, though a listener waits on
  `0.0.0.0`. Defeats in `scripts/defeat-docker-api-network.sh`: the gateway
  not isolated (and not verified) fails it with the child reaching the
  host listener through its network's gateway; the relay not connected to
  the job's network fails it with no egress.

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
| GET | `/images/{name}/json` | `docker image inspect`, `docker inspect` | image presence probes (`alpine:3`, `curlimages/curl:8.17.0`), `declared_volumes` | name on the image allowlist | name rewritten to the pinned digest |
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
| Children with an unset user | `crates/ci/src/workflow_tests.rs:486`, `network_egress_self_provisioning.rs:251`, `crates/flowd/src/server/scratch_proxy_tests.rs:38`, `workctl/src/tests/agent_sandbox.rs:1460` | **Allow, rewritten.** The proxy sets the job uid. These children sleep, wait for a signal or listen on port 8080, none of which needs root. |
| Images by tag | `alpine:3`, `busybox:1.36`, `curlimages/curl:8.17.0`, the CI image | **Allow narrowly.** Through the node allowlist, rewritten to a digest. |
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

## Leaf per bind (chosen, 2026-10-15)

The coordinator chose leaf per bind, with two additions. The uid the proxy
forces on a child is an isolated uid, 65534, and never the host user's uid.
Every docker-gated test is audited for reads and writes of a bind source
while its child runs (below). All phase 2a tests stay as permanent guard
tests, the create-to-start swap control included.

### The sequence for one bind

1. **Startup check.** flowd refuses to serve `docker_api` runs unless every
   directory from `/` down to `<run_root>/<run-id>/binds/` has no group or
   other write bit (sticky `/tmp`-style dirs are refused too), and
   `<run_root>` and below are owned by flowd's uid. The refusal names the
   first bad directory and its mode:
   `docker proxy refuses to start: <dir> is mode <mode>, owned by <uid>; every directory above binds/ must be 0755 or stricter and owned by flowd or root`.
   This is why: in phase 2a every ancestor from `~/tmp` down was `0775`.
2. **Resolve.** The requested source must be under the job's `TMPDIR`
   (`/workspace/.forge-tmp`, translated to its host path). The proxy opens
   the `TMPDIR` root with `O_PATH | O_DIRECTORY`, then opens the requested
   path beneath it with `openat2(O_PATH, RESOLVE_BENEATH |
   RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`. It records `st_dev` and
   `st_ino`. It also opens the source's parent the same way and keeps that
   fd.
3. **Same filesystem.** If `<run_root>` and the source are on different
   filesystems (different `st_dev` on the parent and on `binds/`), refuse
   by name: `docker proxy refuses bind <path>: it is on a different filesystem from <run_root>; a bind is moved, never copied`.
   There is no copy fallback. `renameat2` returning `EXDEV` is refused the
   same way.
4. **Ledger.** Before the move, flowd appends one record to the run's bind
   ledger and `fsync`s the file and its directory (see "Bind ledger").
5. **Move in.** `renameat2(parent_fd, name, binds_fd, "<m>/<name>",
   RENAME_NOREPLACE)`, where `binds/<m>/` is a fresh directory flowd just
   made at `0755`. A failure other than `EXDEV` is refused by name and
   nothing moved.
6. **Verify.** Re-open `binds/<m>/<name>` with the same `openat2` flags and
   compare `st_dev` and `st_ino` with step 2. On a mismatch, the job swapped
   the name between the open and the rename. flowd moves whatever arrived
   back to the old path with `RENAME_NOREPLACE`, and refuses the create by
   name: `docker proxy refuses bind <path>: the directory changed between check and move`.
   If the move back is itself blocked, the object stays in `binds/` and
   the ledger says so.
7. **Grant the child.** flowd adds a named-user ACL for the child uid
   (65534), access and default, on the moved directory (see "Who owns
   what").
8. **Create.** The bind source in the create body is the host path
   `<run_root>/<run-id>/binds/<m>/<name>`. Every directory above it is
   flowd's and `0755`, so the job cannot redirect the walk dockerd and runc
   do at start.
9. **Move back.** When the last container using the bind is gone (removed,
   or reaped by teardown), flowd
   `renameat2(binds_fd, "<m>/<name>", parent_fd, name, RENAME_NOREPLACE)`.
   It uses the parent fd held since step 2, so a renamed or replaced
   parent path cannot redirect it. If the old name is occupied (the job
   planted something there), flowd leaves the directory in `binds/`,
   overwrites nothing, records it in the ledger, and fails the step by
   name: `docker proxy could not return <path>: something now occupies it; the directory is kept at <run_root>/<run-id>/binds/<m>/<name>`.

### Sharing and nesting

- **One source, two live children.** If a create names a source already
  moved for this run, the proxy finds it in the ledger by its original
  path. It does not look at the filesystem, where the path is now empty. It
  reuses `binds/<m>/<name>` and counts one more user. The move back waits
  for the last one. `ci_exec_command.rs:1053` needs this (below).
- **Nested sources.** A create whose sources nest (one is under another),
  or that names a path under a directory already moved, is refused by name.
  No test does this today.

### Who owns what (decision i)

The choice: **the job's workspace and `TMPDIR` are owned by the job uid,
which in the CI lane is also flowd's uid. flowd grants the child uid,
65534, access through a named-user POSIX ACL on each moved directory.**

- In the per-user daemon profile (`daemon.md` §9.2), which is how ctl runs
  its CI, flowd's uid and the job uid are the same. flowd therefore owns
  the parent of every source. It can rename out and back with no extra
  grant.
- Children run as 65534 and must write into the worktree, the caches and
  scratch dirs. flowd cannot `chown` to 65534 without root. A group would
  need a group holding both 65534 and the job uid, which needs root to
  create. A named-user ACL needs neither. The file owner can set it,
  through the `system.posix_acl_access` and `system.posix_acl_default`
  xattrs, with no `setfacl` binary. The default entries also grant the job
  uid `rwx`, so files a child creates stay readable and removable by the
  job after the move back.
- When flowd's uid is not the job uid (the protected profile), the job's
  `TMPDIR` gets one more named-user ACL entry, for flowd's uid, `rwx`, set
  when flowd makes it. That gives flowd rename rights in the parent without
  owning it.
- A filesystem without POSIX ACLs fails at the startup check, refused by
  name. Ext4 and tmpfs on this host's kernel support them.
- Rejected: making the job uid a dedicated uid with no subuid range. It
  still needs root to create the uid, and it does not answer how a 65534
  child writes the job's files.

Consequence for the tests: files a child writes are owned by 65534 on the
host. Tests that assert ownership by the caller's uid
(`a_flowd_run_reports_its_backend_and_uid`, `spawn.rs:829`;
`a_declared_docker_run_is_read_only_and_records_its_uid`,
`exec_tests.rs:655`) pass an explicit `--user` today. The proxy keeps an
explicit numeric uid that equals the job's own uid, because that grants
the child nothing the job lacks. It forces 65534 only when the user is
unset. That reading of "never the host user's uid" is open question 2.

### The child uid: the proxy rule is the boundary

Every child runs as `65534:65534`. The boundary is the proxy's create
check (`uid-other`, `uid-0`, `user-name` in
`crates/flowd/src/docker_api/create_policy.rs`), which refuses every other
uid, gid and name. flowd also sets `FORGE_DOCKER_API_CHILD=65534:65534` in
the job's environment. That variable is not a control. It only tells the
code under test which `--user` to ask for, and which uid its tests should
expect. A job that unsets or changes it gets its creates refused, and
gains nothing.

### Bind ledger

- One file per run: `<run_root>/<run-id>/binds.ledger`, flowd's uid, `0600`.
- One JSON line per event, appended, then `fsync` on the file and on its
  directory before the action it describes:
  `{"seq":N,"event":"move-in","m":M,"name":"...","from":"<host path>","parent_dev":D,"parent_ino":I,"dev":D,"ino":I,"at":T}`,
  then `moved-in`, then on return `move-back` and `returned`, or
  `return-blocked` with the reason.
- Reconcile, at flowd start and at run teardown, reads every ledger under
  `<run_root>`. For each `binds/<m>/<name>` still present, it moves the
  directory back to `from` with `RENAME_NOREPLACE`, after checking that
  `from`'s parent still has the ledgered `dev`/`ino`. If it cannot, it
  reports the directory by path and reason in flowd's log and in the run
  record, and leaves it in place. Reconcile never deletes anything under
  `binds/`.
- The run's `<run_root>/<run-id>` directory is removed only when its
  `binds/` is empty.

### As built (order (e), 2026-10-15)

`crates/flowd/src/docker_api/binds.rs`, tests in `binds_tests.rs`, defeats
in `scripts/defeat-docker-api-binds.sh`. Differences from the design above:

- **ACLs stay after the return.** Files a 65534 child wrote are owned by
  65534, and the job cannot change their ACLs, so removing entries could
  only ever be partial. The entries name 65534 and the job uid. 65534 owns
  nothing on the host, and only this run's children ever see this tree.
- **The ACL walk skips entries the job does not own** and every symlink. It
  opens each entry beneath its parent with `RESOLVE_NO_SYMLINKS`.
- **The ancestry check always walks to `/` in production.** `Binder::open`
  and `check_ancestry` take no stop directory. A stop exists only in
  `#[cfg(test)]` constructors (`open_until`, `check_ancestry_until`), because
  this host's scratch ancestors are `0775` (phase 2a, B1). There is no
  config key or environment variable for it.
  `the_release_path_always_checks_up_to_the_root` proves the release path
  refuses a `0775` directory above a clean base.
- **The held parent fd has its own defeat.** A `#[cfg(test)]` seam
  re-opens the parent by path after the check. With it, the
  parent-swap guard test fails: the move lands in the planted directory,
  and the dev/inode check then refuses the bind. The seam and the move hook
  are absent from production builds.
- **A blocked return is an error naming the kept leaf.** It does not fail
  a step by itself yet. The transport, which owns the step, turns it into
  the step failure.

The three signal rewrites, each with its defeat:

| Test | Now | Defeat |
|---|---|---|
| `a_second_workflow_is_refused_while_the_first_still_holds_the_slot_between_its_own_steps` (`crates/ci/src/workflow_tests.rs`) | step "second" parks on a token and exits on SIGUSR1; the test finds it with `docker ps`/`inspect` and signals it with `docker kill --signal USR1` | the slot dropped right after it is taken |
| `a_granted_secret_is_delivered_by_file_never_by_env_and_output_is_scrubbed` (`crates/flowd/src/server/tests.rs`) | the step prints `stat -c %a /run/secrets`, and the test requires `711` | the secrets dir left `0700` |
| `a_step_whose_client_died_keeps_its_slot_until_its_container_exits` (`tests/ci_exec_command.rs`) | started is a running container carrying a token; release is SIGUSR1 | slot acquire ignores orphan custody |

`the_signal_guard_writes_go_when_the_test_panics_before_signalling` became
`the_signal_guard_signals_when_the_test_panics_before_signalling`. It now
needs docker, because the guard now signals a container instead of writing
a file.

## Audit: bind sources touched while a child runs

Scope: every `#[test]` whose body gates on `docker_available()`,
`require_docker()`, `skip_without_docker()` or `have_image()`, found by a
scan of the tree at `62ae76a`: **112 tests**. The "65 sites" counted earlier
were raw `docker_available()` call sites. They undercounted the tests,
because helpers gate many tests each. Ten more tests gate on their own
probes (`flowd-watchdog/tests/socket_and_docker.rs`,
`flowd/src/runtime_identity_tests.rs`). Neither file binds anything.
`crates/agent/src/lib.rs` row 7 was checked by hand.

Each test whose body has concurrency (threads, `sleep`, `spawn`, polling or
kill), 22 of them, was read for a read or write of a bind source while a
child was live.

**3 tests touch a bind source while its child runs. 1 more shares one
source between two live children. 108 are fine as they are.**

| Test | file:line | What it touches, and when | Rewrite |
|---|---|---|---|
| `a_second_workflow_is_refused_while_the_first_still_holds_the_slot_between_its_own_steps` | `crates/ci/src/workflow_tests.rs:290` | Polls the `signal` cache dir, the host side of the child's `/signal` mount, and writes the release file into it, while step `second` waits in its container. | Release through a run-owned volume. The step mounts a named volume at `/signal`. The test releases it with a short helper container that touches the file in that volume. No bind is read while live. |
| `a_granted_secret_is_delivered_by_file_never_by_env_and_output_is_scrubbed` | `crates/flowd/src/server/tests.rs:1021` | A thread polls the mode of the secrets run dir (the `/run/secrets` bind source) and the container's env while the step runs. | Assert the mode inside the child: the step runs `stat -c %a /run/secrets`. A rename keeps the inode and its mode, so the fact checked is the same. The env check uses `inspect` and is unaffected. |
| `a_step_whose_client_died_keeps_its_slot_until_its_container_exits` | `tests/ci_exec_command.rs:1187` | Waits for `started` in the worktree, then writes `release` into the worktree, while the orphaned container loops. | `started` becomes a line on the container's log, read with `docker logs`. `release` goes through a run-owned volume, as in the first row. |
| `an_unkeyed_target_under_the_workdir_is_per_checkout_while_an_outside_cache_is_shared` | `tests/ci_exec_command.rs:1053` | Two concurrent children bind the same host `/cache` source, and each waits for the other's marker in it. No host-side read while live. | None. The shared-source rule above reuses one leaf for both and returns it after the second exits. |

Fine as they are, and why:

- Every other concurrent test touches only flowd's own state while a child
  runs: slot files (`ci_exec_command.rs:475`), the run ledger
  (`server/tests.rs:1703`, `:1788`, `:1866`), the log root
  (`sync.rs:1372`), the queue (`ci_worker_pull_loop.rs`), or docker objects
  (`reconcile.rs`, the egress tests). None of those are bind sources.
- `two_concurrent_runs_from_different_checkouts_keep_separate_partitions_and_verdicts`
  (`ci_exec_command.rs:974`) reads its markers after both runs return.
- `timed_out_docker_vendor_stops_its_container_before_returning`
  (`crates/agent/src/lib.rs:907`, row 7) reads `/out/marker` after the
  call returns, to prove the writer stopped. The container is removed by
  then, so the move back has happened. It stays valid only because the move
  back follows removal, which step 9 guarantees.
- The other 90 are synchronous. Each reads its bind sources after the run
  returns.

## The server and flowd's wiring, as built (2026-10-15)

Code: `crates/flowd/src/docker_api/{server,http,wiring}.rs`. Tests:
`server_tests.rs`, `wiring_tests.rs`, `crates/flowd/src/server/docker_api_tests.rs`,
`tests/ci_not_run_report.rs`. Defeats: `scripts/defeat-docker-api-server.sh`
and `scripts/defeat-docker-api-wiring.sh`.

### Node config

```yaml
docker_api:
  images:
    alpine:3: alpine@sha256:<64 hex>
  binds_root: /drive2/home/lucas/.forge-binds
  # egress_relay: <path to a static forge-egress-relay>  # default: next to flowd
capability_grants:
  - capability: docker_api
    step: ci
    project: ctl
```

- `project:` is required on a `docker_api` grant. Without one the config is
  refused at load, by name. Step ids repeat across projects (ctl's and
  monorepo's CI steps are both `ci`), so a grant naming only a step would
  reach every project's step of that name. A grant naming `ctl` refuses a
  monorepo run of step `ci` by name. Other capabilities may name a project
  too. Without one they keep their old meaning: every project.

- `images` values must be pinned by digest. A tag is refused at config load.
- `binds_root` is where bound directories move while a child uses them.
  Building the wiring showed it cannot be `<run_root>`. The run root is a
  tmpfs (`RuntimeDirectory`), and worktrees live on disk, so every move
  would be `EXDEV`, which is refused, never copied. So it is its own key.
  It must be on the worktrees' filesystem, with every ancestor `0755` or
  stricter and owned by flowd or root. On this host `~/tmp` and `~/.local`
  are `0775`, so `~/.forge-binds` (parent `~`, `0750`) is a valid choice.
  Unset: every bind is refused by name (`binds-unconfigured`).
- `egress_relay` is the static `forge-egress-relay` a granted run's relay
  container runs ("Egress for a granted run's children"). Unset: the one
  installed next to flowd.

### What a `docker_api` step gets

flowd starts these before the job container and removes them after it,
however it exits:

- The run network `forge-ci-<run-id>`: internal, isolated gateway, checked
  with `verify_isolated`.
- The proxy, whose socket is `<run_root>/<run-id>/docker-api/docker-api.sock`
  (directory `0700`, socket `0600`).
- `.forge-tmp` in the worktree, which is the job's `TMPDIR`.
- Job argv additions:
  - `-v <socket>:/forge/docker-api.sock:ro`
  - `-e DOCKER_HOST=unix:///forge/docker-api.sock`
  - `-e TMPDIR=/workspace/.forge-tmp`
  - `-e FORGE_DOCKER_API_CHILD=65534:65534`
  - `-e TRACEPARENT=<value>`, only when the run was given a valid W3C
    `traceparent` (`docker-api-job-carries-trace-context`,
    `trace-context.md`). No value and an unusable value both add nothing;
    an unusable one costs a warning, never the run.
  - its networks, below.
- The job's networks (`docker-api-job-keeps-granted-egress`,
  `wiring::attach_job_networks`, `spawn::run_step_commands_connected`):
  - Without a `network` grant the job runs on the run network only
    (`--network=forge-ci-<run-id>`). It has no egress: it reaches neither
    the egress proxy nor the outside. A `--network` of the job's own in
    `docker_args` is refused by name rather than allowed to replace it.
  - With a `network` grant the job is attached to two networks. It is
    created (`docker create`) on its egress network, the node's
    `egress_network` (`bridge` on this node), where `HTTP_PROXY` and
    `HTTPS_PROXY` point (the egress proxy on that network's gateway,
    `http://172.17.0.1:<port>` here). The run network is then joined with
    `docker network connect forge-ci-<run-id> <id>`. Only then is the job
    started (`docker start -a -i <id>`), so it starts with both interfaces
    and no window exists where it has one. A connect after create is the
    one mechanism that works from the default bridge: docker refuses
    `docker run --network bridge --network <user-defined>` ("conflicting
    options: cannot attach both user-defined and non-user-defined
    network-modes").
  - Before this, flowd pushed a second `--network <run-net>` into
    `docker_args`. `docker_argv` adds `--network=<egress>` only when
    `docker_args` names none, so the egress network was silently dropped
    and the job sat on the run network alone. Every fetch through the
    proxy then failed ("Failed to connect to static.crates.io:443 over
    proxy 172.17.0.1", monorepo run 20261019T011910Z-ci-local-oci-registry).
  - A pairing docker cannot make is refused by name before any run object
    exists (`forge_sandbox::check_connectable`): an egress network in
    `none`, `host` or `container:` mode, or a second network that is not
    user-defined. A connect that docker refuses at run time removes the
    created container, which never started, and fails the step naming
    the network. Neither network is ever dropped in favour of the other.
  - The proxy's host allowlist is the node's flowd config, not the
    project: the `network_grants` entry for the project's step in
    `~/.config/flowd/config.yaml` (the system config of `daemon.md` §9.0 on a protected
    install), its `allow:` list. For a job to fetch crates it must name
    `index.crates.io` and `static.crates.io`. This node grants both to
    `ci` for `monorepo` and for `ctl`.
  - Tests: `crates/flowd/src/docker_api/job_networks_tests.rs`. On this
    host's docker, a granted job on the default bridge prints two
    interfaces and fetches through a stand-in proxy on the docker0 gateway
    and from a peer on the run network. A job without the grant prints one
    interface and reaches neither the proxy nor the outside. A network that
    will not connect stops the job before it starts. The defeat (the
    second `--network` put back) is in `scripts/defeat-docker-api-wiring.sh`.
    In the docker_api lane these reach tests do not run, since the proxy
    serves no `network connect` (`ci/not-run-in-ci.tsv`).
  - With a `network` grant the run also gets its egress relay, and the job
    gets `-e FORGE_EGRESS_PROXY=http://forge-egress-proxy:3128` for its
    children ("Egress for a granted run's children").
- After the job: teardown (containers, networks, volumes by the run label),
  then the run network, then the binds directory once it is empty. Then
  run-summary lines go on stderr: requests, refusals, measured peaks, and
  anything leaked or kept.
- At flowd start: `reconcile_at_startup` sweeps this instance's objects
  (scoped by `forge.ci.flowd`) and returns or reports every ledgered bind
  under `binds_root`.

### Behaviour found while building

- **One request per connection.** Every response closes the connection,
  and the docker CLI reconnects.
- **Wait headers go out at once.** The docker CLI does not start a
  container until the headers of its `wait` arrive. So the proxy sends
  `200` headers immediately. It writes the body only after the container's
  binds have returned. A job therefore never reads a source still in a
  leaf.
- **When binds return.** A container's binds return when its `wait`
  answers (which `docker run`, even `-d`, issues), when it is removed, or
  at teardown. A container whose binds have returned is refused a second
  `start` (`restart-with-binds`).
- **A label collision, fixed.** The volume sweep that flowd's reconcile
  and every forgectl CI run do (`sweep_dangling_owned_volumes`) takes any
  dangling volume labelled `forge.owned`. A job's named volume is dangling
  between its creation and its first mount, so a concurrent run's sweep
  could delete it. The sweep now spares every volume carrying
  `forge.ci.run`, which the proxy's teardown and reconcile own.
- **Child caps are per child.** Each child is capped at the job's own
  share. Several children together can exceed it. That is a residual
  resource risk, bounded by the container quota.

### Tests that do not run in the lane

`ci/not-run-in-ci.tsv` names them, with reasons. `ci/not-run-in-ci.sh`
prints them to the run log, and `ci/write-test-report.sh` adds them to
`skipped` in the CI report. Both happen only when the job runs in the lane
(`FORGE_DOCKER_API_CHILD` set), because outside it those tests run.

| Tests | Count | Reason |
|---|---|---|
| restore-ownership tests | 3 | retired with root-in-container CI |
| protected-install tests | 4 | they need root: "needs the root opt-in profile, not run in CI" |
| the `docker build` test | 1 | `docker build` is refused; an open gap |
| the job-network reach tests | 4 | the proxy serves no `network connect`; an open gap |

### Tests that skip at run time

A test that returns early because a prerequisite is missing (`no docker on
this host`) calls `forge_test_skip::skipping!` (`crates/test-skip`,
`ci-report-counts-skips`). libtest discards a passing test's stderr, so a
print alone left no trace; the macro also appends `<test><TAB><reason>` to
the file `FORGE_TEST_SKIP_LOG` names, which `.forgectl.yaml` sets for every
CI command.

- `ci/skips.sh` prints each one to the run log as `skipped: <test>
  (<reason>)`. `ci/write-test-report.sh` adds each to `skipped` in the CI
  report and leaves it out of `executed`.
- A skip not declared by name, with a reason, in `ci/skips.tsv` fails the
  run, naming the test. A whole class of tests cannot stop running quietly.
- `show-feature` and `check-merge-ready` print the recorded `skipped` count.
- The name is `<crate>::<libtest test name>`, the crate as cargo names it
  (`forge_flowd`, or an integration test's file stem).

The fifth test in `protected_install_container.rs`,
`the_container_scenario_refuses_to_run_outside_a_container`, needs no root
and runs everywhere, so it is not listed. `tests/ci_not_run_report.rs`
checks that every listed test exists.

## Open questions

1. The 3 rewrites above change how a test signals its child, not what it
   asserts. Confirm that this counts as no weakening.
2. "The forced child uid is never the host user's uid." This design forces
   65534 only when the user is unset, and keeps an explicit numeric uid
   equal to the job's own. The alternative refuses or rewrites that too,
   which makes the two uid-recording tests above assert 65534.
