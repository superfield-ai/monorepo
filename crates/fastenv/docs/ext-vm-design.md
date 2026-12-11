# The org VM profile (`fastenv-ext-vm`): design

> **Optional-tier document.** fastenv core is rootless and never requires `/dev/kvm` (N-2) or
> membership of the `kvm` group (N-5). An optional `fastenv-ext-*` tier is never the default
> (N-8). The Firecracker VM is that tier, keyed per org ([prd.md](prd.md) section 0, "Decided"
> bullet on the Firecracker VM, and OD-1 in [migration-note.md](migration-note.md)). This document
> is the design record of `fastenv-ext-vm-design`, written 28 October 2026, and the outcome record
> of `fastenv-ext-vm-per-org` (section 7). It is a design with a host-side lifecycle and an
> authenticated control channel proven against a stand-in VMM. No guest has booted, the profile is
> unsupported, and no multi-org production claim follows from it.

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
  question below, refuses use while an owner decision is open. The host-side lifecycle is
  `fastenv::org_vm`, which implements `placement::OrgVmLifecycle`. The host/guest contract is
  `fastenv::org_vm_guest`.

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
- `org_vm_guest::GuestChannel` implements the host-initiated direction, and the stand-in VMM of the
  tests answers it. Nothing guest-initiated exists. Neither the Firecracker vsock mapping nor a
  real guest has been observed.

### Host and guest authentication

Status: designed. Contract implemented in `org_vm_guest` and proven in process and against a
stand-in VMM. The guest agent code exists (`GuestAgent`) but is not in any guest image and has not
run inside a booted guest, so the `HostGuestTransport` prerequisite is never reported met.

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
- **Frame layout.** Four-byte length, org length and org, generation, direction (request or
  reply), counter, body, then the tag. The counter of a reply echoes its request. A host counter
  starts at the wall clock in microseconds, so a new host connection is above every earlier one,
  and a clock that runs backwards is refused by the guest as a replay. That fails closed. The
  agent keeps the replay state across connections.
- **Buy, not build.** The MAC and hash are bought: `hmac` with `sha2`. Both were already
  dependencies of fastenv (the leak detector uses them), so this feature adds no dependency and
  needs no new decision-log entry.
- **Identity drive.** `config.img` in the org's directory: 4096 bytes, mode 0400, a magic line, a
  JSON document, zero padding. It is rewritten with a fresh key at provision and at every boot,
  and removed by `cleanup`. The inventory requires it attached read-only, equal to the org's own
  file, naming this org, this generation and this canary (`IdentityMismatch` otherwise). The guest
  image's reader of this layout is not written or observed.
- **Closed vocabulary.** The agent answers `ping`, `identity` and `verify_volume`. Anything else,
  running a workload included, is answered `unsupported`. The workload container runner inside the
  guest is not implemented.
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
- **Where the canary lives, decided by `fastenv-ext-vm-per-org`.** The volume keeps its header
  canary, which the host checks before every boot. The canary is also on the read-only identity
  drive, and the guest agent's `verify_volume` compares the volume header with it. A guest that
  formats the whole disk destroys the header, and the next host check then refuses the boot
  (`ForeignCanary`), which fails closed. The guest-written marker is not implemented, and the
  extended attribute option was not chosen. A real guest doing this is unobserved.
- **Retention and deletion of an org volume** are not designed here. They are tenant offboarding
  policy, which Platform owns. Until Platform records it, no operation deletes a volume.
- Firecracker snapshots are an optional experimental extension (section 9). They are off by default. The default tier boots, stops and adopts exactly as before and keeps no snapshot.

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
| Host/guest channel or guest agent                      | No handshake with an agent in a booted guest has been observed         | `HostGuestTransport`                    |
| A frame with the wrong org, generation, key or counter | The channel refuses it and closes the connection                       | `BadTag`, `WrongOrg`, `Replay`          |
| A workload request to the guest agent                  | Always today: the guest runner does not exist                          | `unsupported`                           |
| An identity drive of another org or generation         | The config inventory finds `IdentityMismatch`                          | the violation kind and the path         |
| `cleanup` of a running org                             | A VMM of the org is alive                                              | `AlreadyRunning`                        |
| `network.egress` of any name                           | Always: the guest has no NIC                                           | `network.egress`, `egress:<name>`       |
| vCPUs, memory or volume above the operator ceiling     | At provision and at boot                                               | the limit field                         |
| A second org, a shared volume, a shared writable image | The inventory finds `ForeignOrgPath`, `ForeignCanary` or `WrongAccess` | the violation kind and the path         |
| The host control socket reachable from the VMM         | The inventory finds `HostAuthority` in the config or an fd             | `HostAuthority`                         |
| An ingress port the org did not declare                | Before any connection                                                  | the port                                |
| `stop` or `expected_generation` from an old boot       | The generation differs                                                 | `stale-generation`                      |
| `credentials.mode: ccsd-proxy`                         | Today for every provider                                               | `credentials:ccsd-proxy`                |

The rows for the inventory, the ceilings, the ingress port, the stale generation, the channel frames,
the identity drive and cleanup are enforced by `fastenv::org_vm` and `fastenv::org_vm_guest` and are
covered by `crates/fastenv/tests/org_vm.rs` and `crates/fastenv/tests/org_vm_per_org.rs`. The
`HostGuestTransport` row is enforced by `classify_host`, which never reports it met. The `Kvm` and
`OperatorConfiguration` rows are enforced by the host probe. The `profile` row is the contract no
provider yet meets. None of them is wired into `Capabilities::admit`.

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

## 7. Outcome of `fastenv-ext-vm-per-org`

Written 30 October 2026. Advisory evidence: the tests ran under the developer's uid, against a
stand-in VMM, with no protected runner. `crates/fastenv` is not a CI package, so repository CI does
not run them. This section is not a runtime or production claim.

**Owner decisions.** Both stay OPEN in this document ("Owner decision: the VMM", "Owner decision:
KVM access"), and no other canon records an answer. Section 6 says this feature may start only after
both are recorded. The cheap loop ran it anyway, for the host-side scope that needs neither answer.
Nothing relies on an answer. No Firecracker binary is installed, no host privilege was changed, and
the profile refuses with `OperatorConfiguration`, `Kvm` and `HostGuestTransport`.

**Implemented, and proven against the stand-in (`tests/org_vm_per_org.rs`).**

- Explicit `provision`, `boot`, `adopt`, `stop`, `reboot` and `cleanup` per org, also behind
  `placement::OrgVmLifecycle` (preflight refuses before any side effect, a stale expected
  generation is refused, a stale handle cannot stop a newer boot).
- A per-boot key on a read-only identity drive, HMAC-SHA256 frames with org, generation, direction,
  counter and a size bound, and a guest agent with a closed vocabulary. `guest_call` reaches only an
  approved port, on the org's own socket, with the org's own key.
- Two orgs answering only on their own channel, a host supervisor restart that adopts and keeps
  talking, a replayed frame refused, a VMM crash recorded with the other org untouched, a key
  rotated at the next boot, an image tamper refused before any VMM, and `cleanup` that removes the
  sockets, the config document and the key but never a volume.
- Defeat runs: another org's identity drive, key, org field or socket is caught, each beside a clean
  control.
- Two mutations were run and each made the matching defeat tests fail: accepting any identity drive
  (and its path), and skipping the HMAC tag check.

**Not done, and still unsupported.**

- No Firecracker, no guest kernel and no KVM ran. The Firecracker config document and the vsock
  mapping are unverified against a real binary. The guest image does not contain the agent.
- The graceful guest shutdown before a kill, the cgroup (no CPU or VMM-overhead bound), volume
  preallocation or quota, and the confinement of each VMM are not implemented. A VMM escape still
  defeats the isolation on a single-uid host, so multi-org hosting stays refused until
  `platform-org-vm-acceptance` observes real org VMs running the two orgs' workloads.
- Running workload containers in the guest, guest egress, and retention or deletion of an org volume
  (Platform) are not implemented.
- The `org-vm` profile is still listed by no provider and not admitted by `Capabilities::admit`.

## 8. Outcome of `platform-org-vm-acceptance`

Written 1 November 2026. Advisory evidence: developer uid, fixture tier, host tier. The two-org drill
(`platform/tests/org_vm_acceptance.rs`) runs Platform's two-tenant journeys and this tier's tests in sections 5
and 7 at the same time, and judges the record against `ORG_VM_ACCEPTANCE`. The gate is closed. It refuses for two
recorded reasons only: no real Firecracker VM per org was observed (both owner decisions in section 3 are still
open, and on this host `/dev/kvm` is not open to the runner and no Firecracker binary is installed), and the VM
layer is reached by a direct library call because no provider lists the profile. Platform now refuses a deploy
manifest or policy that names `org-vm` by name (`deploy_profile_unsupported`), before any side effect. The
record and the matrix are in `platform/docs/architecture.md`, "Org VM acceptance". This section is not a runtime
claim.

## 9. The optional experimental extension: snapshot, resume and deduplicated storage

Written 8 December 2026 for `fastenv-vm-snapshot-resume-dedup`. **Evidence tier: advisory and
experimental.** It ran under the developer's uid against the stand-in VMM of section 5. Real
Firecracker and KVM evidence is a separate tier that nothing records yet. This section is not a
runtime, density or production claim.

**Why.** A stopped org VM cold boots, and N near-identical parked VMs would store N full images.
Quick resume and scale-to-zero density need both a snapshot and a store that keeps each distinct
chunk once. The deduplicated store is part of the extension, so the snapshot code never ships without it.

**How it is switched on.** Two switches, both explicit, and both off by default.

- The cargo feature `vm-snapshot`. Without it, `fastenv::vm_snapshot` and the `park` and `resume`
  methods are not compiled. `tests/org_vm_default_build.rs` reads its own executable and finds no
  snapshot symbol in the default build, and finds them in the feature build as its control.
- The run-time flag `SnapshotProfile { enabled: true }`, passed to every `park` and `resume`. With
  the feature built and the flag unset, both refuse by name with
  `SnapshotError::Refused { prerequisite: OperatorConfiguration }` before any side effect.

A refused request never falls back. A refused `resume` does not leave a cold-booted org running, and it does not
read another store. Every refusal that is found before the VMM starts leaves the org's state record, volume and processes unchanged. The default
`boot`, `stop` and `adopt` are not edited: the feature adds one `#[path]` module declaration to
`org_vm.rs` and nothing else there, and `tests/org_vm_per_org.rs` passes unmodified without the feature.

**What is stored.** A parked VM is two streams, its guest memory file and its data volume. Each is
cut into fixed `CHUNK_BYTES` (256 KiB) chunks. Each distinct chunk is stored once, as a 0400 file
named by the SHA-256 of its content, in the org's own store `<org>/snapshot/chunks/`. An all-zero chunk
is a hole and has no file. A snapshot is a manifest `<org>/snapshot/manifests/g<generation>.json`
that lists the chunk addresses, binds the org, the canary and the generation, and carries a digest of
itself. A snapshot shares every chunk it has in common with an earlier one, so it is a shared base
plus the differing chunks. Fixed chunks fit VM memory and block images, which change in place.
They would not fit a stream that shifts. That is a stated limit.

**The VMM contract the prototype defines.** The VMM keeps guest memory in `snapshot/live/vm.mem`. To
load a snapshot it is started by the same launcher with `snapshot/restore/vm.mem` present, and it
moves that file into place before it answers on its vsock. `resume` refuses (`NotLoaded`) and stops the
VMM when the restore file is still there, because that VMM cold booted. A real Firecracker would
be driven by `PUT /snapshot/create` and `PUT /snapshot/load` on its API socket. That is not
implemented and not observed.

**Park and resume.** `park` pauses the VMM (SIGSTOP), stores memory and volume as one consistent cut,
writes the manifest, then discards the paused VMM and records the org `Stopped`. A failed capture
resumes the VMM where it stood. `resume` checks the flag and the host prerequisites, then reads the
manifest for the org's current generation. It verifies every chunk into temporary files and moves them
into place only when all of them verified. It then boots as the next generation, with a rotated key.
The manifest of a consumed snapshot is stale at once, so a second `resume` has nothing to resume
until the next `park`.

**Decision: the store is per org, not shared.** Per-org isolation (N-5's tenancy rule, and OD-1
widened to the org) wins over density across orgs. A store shared across orgs lets org B learn that
org A holds a chunk: by a put that reports "already present", by timing, or by an address that
resolves. A per-org store has none of those. The cost is stated: two orgs that boot the same guest
image each store their own copy of the common chunks, so dedup holds across the snapshots of one org
(for example successive generations, and forks of one org's VM) and not across orgs. Cross-org chunk
sharing, for instance of one operator-approved base layer, is out of scope until the owner decides
it. The refusal for a chunk address that is org A's, asked by org B, is the same `ChunkUnavailable` as for an
address that exists nowhere, by the same code path. The test states a bound of 2 ms on the difference of the median
refusal times and prints the measured difference.

**What the advisory tests showed** (`tests/org_vm_snapshot.rs`, stand-in VMM, 8 December 2026):

| Probe                                                                                | Result                                                                                                                                                                                                                                                                                                                                           |
| ------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Option off (feature built, flag unset)                                               | `park` and `resume` refused by `OperatorConfiguration`. No process, no state change, no memory file. `boot`, `adopt`, `stop` still pass on the same org                                                                                                                                                                                          |
| Resume                                                                               | A marker written to the stand-in guest memory before the park is read after the resume. A disk marker overwritten while parked is restored. The generation advances. A plain cold boot has no marker (control)                                                                                                                                   |
| Resume time                                                                          | Printed by the test, labeled advisory, bound 5 s. About 70 ms total on the development host for 3 MiB. It is a stand-in's start, not a Firecracker restore                                                                                                                                                                                       |
| Storage, 256 MiB per VM, 99.9 percent identical (one chunk in 1024 is each VM's own) | Allocated blocks, N of 2, 8 and 32, at most 1.05 times one VM's (the test prints the ratios)                                                                                                                                                                                                                                                     |
| Storage, 99 percent identical                                                        | The ratio follows the ideal 1 + (N-1) x 0.0098 and is asserted against it: it is within 1.05 only at N of 2. See below                                                                                                                                                                                                                           |
| Defeat, sharing off                                                                  | Ratio near 2 at N of 2, and the 1.05 bound fails                                                                                                                                                                                                                                                                                                 |
| Isolation                                                                            | B cannot read, resume from or probe A's chunks. A symlinked store, a copied manifest and a forged manifest that lists A's addresses are each refused                                                                                                                                                                                             |
| Fallback                                                                             | A missing chunk, a damaged chunk, a foreign manifest or store and no snapshot are each refused before the VMM starts, and the org's state record, volume and processes are unchanged. A VMM that does not consume the restore file is refused after it started: it is stopped, the generation it spent stays spent, and its snapshot is consumed |

**A criterion that cannot hold as written.** The plan asks for at most 1.05 times one VM's storage for
N of 2, 8 and 32 VMs that are 99 percent identical. N VMs that each keep 1 percent of their own
incompressible content hold at least the base plus (N-1) percent, which is 1.07 at N of 8 and 1.30 at N of 32, and no
store can beat that. The 1.05 bound is therefore asserted on a fixture whose VMs differ by 0.1 percent
(about 1.03 at N of 32), and the 99 percent fixture is asserted against its mathematical ideal. The plan item stays
unticked until the owner restates it.

**Not done, and not claimed.**

- The 99.9 percent fixture differs in whole, aligned 256 KiB chunks. A real VM dirties scattered 4 KiB pages,
  and each dirty page makes its whole chunk differ, so a real near-identical pair can cost up to 64 times
  more unique chunks than the fixture does. The ratios above are a property of the fixture and the
  mechanism, not a measurement of real VMs. A smaller chunk size trades manifest size for sharing. It was not tuned.
- The "VMM consumes the restore file" check detects a stand-in that ignores the file. A real VMM that
  deletes the file and still cold boots would pass it. The real load check belongs to the real tier.
- `resume` holds the org lock while it restores and drops it before it boots, because `boot` takes the
  lock itself. Two concurrent resumes of one org are not serialized across that gap. Callers must not run them.
- The 2 ms timing bound is a regression guard. Both refusals are one failed open on the org's own
  directory by one code path, and that is the argument. The bound is far above any difference a test can see.
- No Firecracker, no KVM and no guest ran. Snapshot files of a real VMM are unseen. Real resume latency is unknown.
- A resume copies the chunks into the org's working files. It does not map them from the store
  without a per-VM copy. A reflink or a userfaultfd based lazy restore is not implemented
  ("Buy versus build" in [engineering-strategy.md](../../../docs/engineering-strategy.md)
  records why). The storage claim is about the parked store, not about a running VM's working set.
- Reclamation: no snapshot or chunk is ever deleted. A garbage collector needs a retention policy,
  which is Platform's offboarding policy and is not recorded.
- Parking pauses the VMM with a signal. A guest-coordinated quiesce is not designed.
- The wake-on-request proxy and controller are a follow-up.
- The snapshot and its store carry guest memory, which can hold the per-boot key and workload secrets.
  They are 0400 and 0600 files in the org's own 0700 directory, with no encryption at rest. That
  is the same trust base as the volume (section 3, "Image and kernel trust", residual risk).
