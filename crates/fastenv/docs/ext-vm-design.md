# The org VM profile (`fastenv-ext-vm`): design

> **Optional-tier document.** fastenv core is rootless and never requires `/dev/kvm` (N-2) or
> membership of the `kvm` group (N-5). An optional `fastenv-ext-*` tier is never the default
> (N-8). The Firecracker VM is that tier, keyed per org ([prd.md](prd.md) section 0, "Decided"
> bullet on the Firecracker VM, and OD-1 in [migration-note.md](migration-note.md)). This document
> is the design record of `fastenv-ext-vm-design`, written 28 October 2026. It is a design with a
> bounded host-side prototype. It is not an implementation, and no multi-org production claim
> follows from it.

## 1. Standing

- **What it is.** One Firecracker microVM per org (tenant). No other org shares it, its volume, its
  sockets or its images' writable state. It widens OD-1's (tenant, repository) key to the tenant for
  this tier only.
- **What it is not.** It is not the per-project VM of the pre-redesign smoke path
  (`host_control_plane.rs`, `guest_harness.rs`). That path is unchanged and stays what it was: a
  per-project boot smoke. This tier replaces its key, its lifecycle and its host/guest contract
  when `fastenv-ext-vm-per-org` implements the design.
- **What the provider reports.** Nothing. No provider lists the profile `org-vm`, so a request for
  it is refused by name today ("Capability and refusal matrix" in [service-seam.md](service-seam.md),
  and section 4 below). A design, a stub or a stand-in process is not implementation evidence
  ([engineering-strategy.md](../../../docs/engineering-strategy.md) section 4, "Rules that keep the
  loop honest").
- **Where the record lives in code.** `fastenv::placement::OrgVmDesignQuestion`, one record per
  question below, refuses use while an owner decision is open. The prototype is `fastenv::org_vm`.
  The lifecycle trait is `placement::OrgVmLifecycle`, which nothing implements.

## 2. Architecture

```text
Host (one invoking uid, no root)                      Org VM (one per org, Firecracker)
+------------------------------------------+          +-------------------------------+
| org VM supervisor                        |          | guest kernel (pinned)         |
|  - provision / boot / stop / adopt       |          | guest fastenv service         |
|  - isolation inventory (config + fds)    |  vsock   |  - authenticates every frame  |
|  - ingress broker, one port allowlist    | <------> |  - runs workload containers   |
|  per org: <root>/orgs/<org>/             |  (unix   | drives: rootfs (ro, shared),  |
|    state.json  lifecycle.lock            |  socket) |   data (rw, this org only),   |
|    vm-config.json  api.sock  v.sock      |          |   config (ro, per boot)       |
|    volume/data.img  logs/                |          | no NIC, no host mount         |
|  shared, read-only: <root>/images/<sha>  |          +-------------------------------+
|  host control socket: <root>/host-control.sock (never given to any VMM)
+------------------------------------------+
```

- **The boundary key is the org.** The supervisor derives every path from a validated org slug
  (`a-z`, `0-9`, `-`, at most 24 characters). The VMM `--id` is `fastenv-<tier tag>-<org>-g<generation>`.
  The tier tag is eight hex characters of the tier root's hash, so two tiers on one uid never
  share a token.
- **The VMM is configured by one document.** `--config-file` carries the boot source, the drives,
  the machine config and the vsock path. There is no REST boot sequence, so the document the
  supervisor inspects is the document the VMM reads. The prototype's document follows Firecracker's
  documented schema and has not been run against a real Firecracker (section 5).
- **Core stays separate.** Nothing in core imports `org_vm`. The profile appears only as
  `PlacementIntent::OrgVm`, which a caller names. A host without the prerequisites in "Owner decision: KVM access"
  refuses by name and never falls back to another placement.

## 3. Design answers

### Image and kernel trust

Status: designed. Prototype: images, pins and drive access are checked; the guest is not booted.

- Kernel and root filesystem are content-addressed files in `<root>/images/<sha256>`, mode 0400.
  The operator pins the two digests in operator configuration (`OperatorConfiguration`). A missing
  pin refuses the boot (`ApprovedKernel`, `ApprovedGuestImage`).
- The check runs at every boot, on the exact config document, before the VMM spawns. A path outside
  the image store, a file whose name or content hash is not the pin, a symlink out of the store, or
  a rootfs attached writable is a violation.
- The root filesystem is shared and attached read-only. All writable state is on the org's volume,
  so sharing it across orgs carries no writable channel (OD-4).
- Images enter the store only through admission. Admission is not designed here. It is the existing
  `fastenv-registry-authorized-cache` work. The profile does not pull an image itself.
- Residual risk. The file is checked before the VMM opens it, so a process of the same uid that
  rewrites the file in between is not stopped. Every process of the invoking uid is inside the
  trusted base of the rootless model. This is recorded, not hidden.

### Boot, stop and adopt

Status: designed. Prototype: proven against a stand-in VMM with real processes.

- **State machine.** `Provisioned`, `Booting`, `Running`, `Stopped`, `Crashed`, in a 0600
  `state.json` that is replaced atomically. Every operation holds a per-org file lock.
- **Generation fencing.** `boot` bumps the generation and persists it before any process exists.
  `stop` takes the generation the caller holds and refuses a stale one, so a handle from an
  earlier boot cannot stop the VMM a later boot started.
- **Process identity.** A VMM is the recorded VMM only if pid, process start time (from
  `/proc/<pid>/stat`) and the `--id` token in its argv all match. A recycled pid fails the check
  and is never signalled.
- **Adopt.** `adopt` re-attaches to a live VMM and signals nothing. A recorded VMM that is gone is
  recorded as `Crashed`, and its sockets are removed. Adopt never restarts: the orchestrator
  decides to `reboot`, which stops anything recorded and boots the next generation. A crash in the
  window between persisting `Booting` and persisting the identity is resolved by finding the
  token in the argv of a live process of this uid.
- **Stop.** The prototype sends SIGTERM, then SIGKILL after a timeout, and removes the sockets. The
  real stop must first ask the guest to shut down (Firecracker `SendCtrlAltDel`), because a kill
  gives the guest no chance to flush. That ordering is design only.
- **Refusal order.** Prerequisites are checked before any file is created or any generation is
  spent. The config inventory runs before the spawn. The process inventory runs right after, and a
  VMM that fails it is killed and the boot is refused.

### Resource limits

Status: designed. Prototype: ceilings only.

- Per org: vCPUs, guest memory, volume size, and the list of ingress ports. The operator sets a
  ceiling for each. A request above a ceiling is refused at provision and again at boot, and the
  config document is checked against the ceilings too.
- Guest memory and volume size are fixed when the VM is created. Disk and network rate limiters
  are Firecracker drive options and are set from the same record.
- Hard CPU and process bounds on the VMM itself need a delegated cgroup v2 subtree (`cpu`,
  `memory`, `io`, `pids`). The approved protected grant runner provisioning already lists that
  delegation. The prototype does not set a cgroup, so it enforces no CPU or VMM-overhead bound.
- The prototype makes the volume a sparse file. A sparse file lets the host run out of space under
  a guest write. The real profile must preallocate the volume or charge it to a host quota
  (`fastenv-ext-quota`), or a full host disk becomes a guest I/O error.

### Host and guest transport

Status: designed. It depends on "Owner decision: the VMM".

- The channel is Firecracker's vsock over a unix socket in the org's own directory. Firecracker
  serves vsock in user space, so no `/dev/vhost-vsock` is needed.
- The guest has no network interface. No TAP device, no `/dev/net/tun`, no `CAP_NET_ADMIN`, no
  bridge and no host route exist for the profile. The old Firecracker prerequisites for
  `/dev/net/tun` and TAP setup (prd.md section 0.2) are therefore not needed here.
- Host to guest: the host connects to `v.sock` and sends `CONNECT <port>`. The guest answers
  `OK <port>`. Guest to host: Firecracker maps a guest connection to a socket named
  `v.sock_<port>` beside `v.sock`. The org directory is the only place either side can name.
- The prototype implements the host-initiated direction against a stand-in. Nothing guest-initiated
  exists.

### Host and guest authentication

Status: designed. Prototype: none. A guest agent does not exist yet.

- **The socket path is not authentication.** The supervisor and every VMM run as one uid, so file
  permissions separate no org from another on the host. Path scoping stops a mistake. It does not
  stop a compromised VMM process.
- **Per-boot key.** The supervisor draws a 32-byte key from the kernel for each boot. It reaches the
  guest on a read-only `config` drive, never in the kernel command line, the VMM argv or the
  environment. The drive also carries the org, the generation and the volume canary.
- **Frames.** Every request and reply carries the org, the generation, a counter and an HMAC-SHA256
  over those and the body. The receiver checks the org and generation against its own, the counter
  against the last accepted one, and the tag in constant time. A frame has a size bound and a
  deadline. A wrong org, an old generation, a replayed counter or a bad tag closes the connection.
- **Buy, not build.** The MAC and hash are bought: `hmac` with `sha2`. Both are stable, public-spec
  primitives, and the procedure in "Buy versus build" step 4 imports them. `sha2` is already a
  fastenv dependency, and `hmac` is already in `Cargo.lock`. Adding `hmac` to fastenv is a
  dependency change that `fastenv-ext-vm-per-org` makes, with its decision-log entry. This feature
  adds no dependency.
- **Credentials.** The channel carries control frames. It never carries a workload credential.
  CCSD stays the credential authority.

### Ingress

Status: designed. Prototype: the broker probe and the port allowlist, against a stand-in.

- The only way in is the supervisor's broker, over the org's own vsock path, to a port in the org's
  declared list (`approved_endpoint_names` of the placement map to those ports). An undeclared port
  is refused before any connection.
- Public listeners, TLS and request authentication belong to the edge (Melt and Platform), not to
  fastenv. fastenv exposes one unix socket per org and nothing on the network.
- With no guest NIC there is no guest egress. A workload that needs egress is refused until a
  granted-egress design exists (`fastenv-network-protocol-compat`). The profile adds no implicit
  grant, and the collector is never added.

### Durable data and recovery

Status: designed. Prototype: persistence across crash and reboot is proven on a stand-in.

- Each org has one data volume, a raw file in its own directory. It survives stop, crash and
  reboot. Only one VMM of one generation may hold it, by the lifecycle lock, the generation fence
  and the process identity. The host never mounts it (N-3).
- A VMM crash, a supervisor restart and a host reboot leave the volume and the state record. Adopt
  records the crash. The next explicit boot is the next generation on the same volume. The guest
  must use a journalled filesystem, because a crash gives it no flush.
- **Where the canary lives is open for the per-org feature.** The prototype writes the canary into
  the first 4096 bytes of the volume and checks it before every boot. A guest that formats the
  whole disk would overwrite it. The per-org feature must choose one of: a separate read-only
  identity drive plus a marker the guest writes and checks, or a host extended attribute on the
  volume file. This is an engineering choice with no owner decision in it, and the prototype
  proves only that the check catches a copy.
- **Retention and deletion of an org volume** are not designed here. They are tenant offboarding
  policy, which Platform owns. Until Platform records it, no operation deletes a volume.
- Firecracker snapshots are out of scope.

### Owner decision: the VMM

Status: OPEN owner decision. Nothing relies on an answer.

[engineering-strategy.md](../../../docs/engineering-strategy.md) lists Firecracker under "Not yet
settled": external systems the brain uses that are not on the substrate list. The owner has not
ruled. Applying "Buy versus build" to a hypervisor:

- Step 1 and step 3 say state, a trust model and isolation are built in-house. A hypervisor cannot
  be, so the answer is the one the substrate rule gives the Linux kernel: buy the VMM, build the
  isolation, lifecycle, inventory and authentication around it.
- Firecracker holds no Superfield state. Everything durable is a file this profile owns.
- It changes on its own release schedule, so it must be pinned by version and sha256.

The question for the owner: may the optional org VM tier use Firecracker, pinned to one release
and one sha256 in operator configuration, run directly as the invoking user with its built-in
seccomp filter and without the jailer? The jailer needs root to create its chroot and device nodes,
which no canon authorizes. Recommendation: yes, pinned (the scout recorded v1.15.1), with no jailer.
The cost of that answer is stated in section 5: a VMM escape lands in the invoking uid.

Until the owner answers: no Firecracker binary is installed, the `firecracker_binary` host check
stays missing, and the profile refuses with `OperatorConfiguration`.

### Owner decision: KVM access

Status: OPEN owner decision. This feature changed no host privilege.

On the development host, `/dev/kvm` is `crw-rw---- root:kvm`, the runner is not in `kvm`, and an
open fails with `EACCES`. The same was true when the scout of May 2026 ran. Options:

1. **Add the invoking uid to the `kvm` group.** One root action per host. It is group membership
   that N-5 forbids core to require, so only the optional tier may depend on it.
2. **A per-uid device grant** (a udev rule or an ACL on `/dev/kvm` for that uid). One root action
   per host. It is narrower than a group, and it is the same shape as the once-per-host fastenv
   host grant (OD-5).
3. **Provision nothing.** The profile refuses on that host with `Kvm`. Nested KVM is also absent
   on many cloud hosts ([cloud-kvm-nesting.md](cloud-kvm-nesting.md)), so refusal is the normal
   result there.

The question for the owner: which option, and on which hosts (protected grant runners only, or
any operator host)? Recommendation: option 2, on protected grant runners only, recorded by the
operator once per host. Option 3 is today's state and needs no decision.

## 4. Capability and refusal matrix

The profile reports no capability today, so every row is a refusal. A refusal names the field and
the missing capability, and it comes before any side effect.

| Request                                                | Refused when                                                           | Names                                   |
| ------------------------------------------------------ | ---------------------------------------------------------------------- | --------------------------------------- |
| `profile: org-vm`, or `PlacementIntent::OrgVm`         | No provider lists it (every provider today)                            | `profile`, `profile:org-vm`             |
| `tier: trusted`                                        | Always                                                                 | `tier`, `tier:trusted`                  |
| Host has no read-write `/dev/kvm`                      | The open fails                                                         | `Kvm` (`KvmHostProvisioning`)           |
| No pinned Firecracker binary                           | The path or the pin is unset or not executable                         | `OperatorConfiguration` (`VmmAdoption`) |
| Kernel or rootfs not pinned, or digest differs         | The config inventory finds `ImageNotApproved`                          | `ApprovedKernel`, `ApprovedGuestImage`  |
| Host/guest channel or guest agent                      | Always today: no guest agent exists                                    | `HostGuestTransport`                    |
| `network.egress` of any name                           | Always: the guest has no NIC                                           | `network.egress`, `egress:<name>`       |
| vCPUs, memory or volume above the operator ceiling     | At provision and at boot                                               | the limit field                         |
| A second org, a shared volume, a shared writable image | The inventory finds `ForeignOrgPath`, `ForeignCanary` or `WrongAccess` | the violation kind and the path         |
| The host control socket reachable from the VMM         | The inventory finds `HostAuthority` in the config or an fd             | `HostAuthority`                         |
| An ingress port the org did not declare                | Before any connection                                                  | the port                                |
| `stop` or `expected_generation` from an old boot       | The generation differs                                                 | `stale-generation`                      |
| `credentials.mode: ccsd-proxy`                         | Today for every provider                                               | `credentials:ccsd-proxy`                |

The rows for the inventory, the ceilings, the ingress port and the stale generation are enforced by
`fastenv::org_vm` in the prototype and are covered by `crates/fastenv/tests/org_vm.rs`. The other
rows are the contract the per-org feature must enforce. None of them is wired into
`Capabilities::admit`.

## 5. Evidence and its limits

Run on 28 October 2026 on the development host (Linux 6.8.0-146, uid 1003, not in `kvm`), at the
commit that carries this document. The evidence is advisory: it ran under the developer's uid with
no protected runner, and `crates/fastenv` is not a CI package, so repository CI does not run
these tests. The `fast` gate type-checks and lints them.

**Host classification, as the test printed it.**

| Check                 | Result on this host                                                      |
| --------------------- | ------------------------------------------------------------------------ |
| `/dev/kvm` read-write | Missing: `Permission denied (os error 13)`                               |
| Firecracker binary    | Missing: not installed (`which firecracker` finds nothing)               |
| `/dev/net/tun`        | Not required: no guest NIC                                               |
| `/dev/vhost-vsock`    | Not required: Firecracker serves vsock in user space                     |
| jailer and root       | Not required by the prototype. Whether to require it is the VMM decision |

So no real boot ran, and none was attempted. No host prerequisite was added.

**What ran: 16 integration tests and 4 unit tests, against a stand-in VMM.** The stand-in is the
test binary started again. It reads the real config document, bumps a boot counter inside the data
drive, binds the vsock path and answers Firecracker's host-initiated handshake. Everything around
it is real: processes, process identity, signals, unix sockets, file locks, `/proc` descriptor
inventories and files.

| Probe         | What it showed                                                                                                                          |
| ------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| Two orgs boot | Distinct VMMs, distinct volumes (device and inode), distinct canaries, and no shared socket or volume path in either inventory          |
| Ingress       | Each org's broker reaches only its own stand-in. An undeclared port is refused                                                          |
| Volume        | A reboot of org A persists A's data. Org B's volume bytes do not change                                                                 |
| Crash         | `kill -9` of A: a restarted supervisor sees A dead and B alive, records the crash, and the next boot is generation 2 on the same volume |
| Adoption      | A new supervisor adopts a live VMM without signalling it. A second boot is refused. A stale generation cannot stop it                   |
| Crash window  | A record left in `Booting` with no identity is resolved by the argv token                                                               |
| Recycled pid  | A mismatched start time is not adopted, and `stop` does not signal the process                                                          |
| Prerequisite  | Missing `Kvm` and `OperatorConfiguration` refuse before a file, a generation or a process exists                                        |

**Defeat runs.** Each is paired with a clean control that the same check passes.

| Violation handed to the guest                                                                                           | Caught by                            | Result                                                   |
| ----------------------------------------------------------------------------------------------------------------------- | ------------------------------------ | -------------------------------------------------------- |
| Host control socket as the vsock path, or as a drive                                                                    | Config inventory                     | `HostAuthority`                                          |
| Another org's volume as the data drive, or a symlink to it                                                              | Config inventory                     | `ForeignOrgPath`                                         |
| A copy of another org's volume at this org's own path                                                                   | The canary                           | `ForeignCanary`, the only violation                      |
| A NIC, an extra drive, an unlisted section, a writable shared image, an unpinned or tampered image, an oversize machine | Config inventory                     | one named violation each                                 |
| The host control listener inherited by the running VMM                                                                  | Process inventory (`/proc/net/unix`) | `HostAuthority`; the VMM is killed and the boot refused  |
| Another org's volume file inherited by the running VMM                                                                  | Process inventory (`/proc/<pid>/fd`) | `ForeignOrgPath`; the VMM is killed; B's bytes unchanged |

Three mutations of `org_vm.rs` were run and each made the matching defeat tests fail: silencing the
process inventory, accepting any volume header, and skipping the path containment check.

**Not shown, and not claimed.**

- A guest kernel never booted. No Firecracker ran. The config document is modelled on the documented
  schema and is unverified against a real binary. KVM boot, guest shutdown, and the real vsock
  protocol, including `v.sock_<port>`, are unproven.
- The host/guest handshake, the guest agent, the config drive and the per-boot key do not exist.
- No cgroup is set, so CPU and VMM-overhead limits are not enforced, and the volume is sparse.
- **A VMM escape defeats the isolation on a single-uid host.** All VMMs run as one uid. A
  compromised VMM can open another org's files. The process inventory reads descriptors after the
  boot, so it detects a leak at the boot and does not confine the process afterwards. This is why no
  multi-org production claim follows. Before one can, the per-org feature must confine each VMM.
  The candidate that needs no new privilege is to start the VMM inside the existing `fastenv-ns`
  user and mount namespace, with only the org's directory and the device nodes it needs mounted.
  That is a design proposal. This feature did not run it. Other candidates (one uid per org, the
  jailer) need root and need an owner decision.
- The process inventory polices paths under the tier root only. It makes no claim about the VMM's
  other host access.

## 6. Decisions and what comes next

| Item                                                         | Owner                             | State                                                                                     |
| ------------------------------------------------------------ | --------------------------------- | ----------------------------------------------------------------------------------------- |
| Firecracker as a pinned external system, no jailer           | Owner                             | Open ("Owner decision: the VMM"). Recommendation: yes                                     |
| How the invoking uid is given `/dev/kvm`, and on which hosts | Owner                             | Open ("Owner decision: KVM access"). Recommendation: a per-uid grant on protected runners |
| Confinement of each VMM before any multi-org claim           | `fastenv-ext-vm-per-org`          | Engineering. Escalates to the owner only if it needs root                                 |
| Where the canary lives on a guest-owned disk                 | `fastenv-ext-vm-per-org`          | Engineering                                                                               |
| Volume preallocation or quota                                | `fastenv-ext-vm-per-org`          | Engineering                                                                               |
| Retention and deletion of an org volume                      | Platform                          | Not designed                                                                              |
| Guest egress                                                 | `fastenv-network-protocol-compat` | Refused until designed                                                                    |

`fastenv-ext-vm-per-org` may start only after both owner decisions are recorded in canon. It owns
the guest agent, the config drive and the handshake, the real lifecycle behind
`placement::OrgVmLifecycle`, the shutdown order, the cgroup, the real KVM boot on a host that has
granted `/dev/kvm`, and the refusal rows in section 4. `platform-org-vm-acceptance` owns the
two-org acceptance drill. This document does not satisfy either.
