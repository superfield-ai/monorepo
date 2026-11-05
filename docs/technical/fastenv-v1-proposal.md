# fastenv v1 proposal

Status: draft proposal, 5 November 2026. Section 1 states what Superfield
needs from a container runtime. Section 2 proposes the v1 design, scores it
against section 1, lists the owner decisions it needs, and gives the proof
plan. Nothing here is decided. Owner decisions stay
where they are recorded today: `crates/fastenv/docs/prd.md` section 0,
`melt/docs/decisions.md`, and `docs/technical/runtime-architecture/`.

Sources for section 1, in order of authority:

- `docs/technical/runtime-architecture/01-premise-and-requirements.md`
  (the owner's twenty requirements, 23 October 2026, and the efficiency
  targets)
- `crates/fastenv/docs/prd.md` section 0 (owner decisions of 14, 19, 23, 25
  and 29 October 2026, the rootless claims RL-1 to RL-10, the negative
  invariants N-1 to N-9, and the non-goals in section 6)
- `docs/engineering-strategy.md` ("No Superfield tooling needs root", owner
  rule of 13 October 2026)
- `docs/technical/runtime-architecture/06-scheduler.md` (scale-to-zero
  semantics)
- Owner constraints stated on 5 November 2026 while this proposal was
  scoped (section 1.3)

## 1. What Superfield needs from a container runtime

### 1.1 The premise

Agents make software cheap to write, so software runs differently. Cloud
software becomes pervasive background compute: agentic systems that start,
stop and loop on their own, all day. Superfield and Melt depend on that
compute starting fast and stopping cleanly, and on spending as little
hardware, energy and storage as possible while doing it.

Three rules follow (01-premise, "Premise"):

1. A worker scaled to zero holds no worker process. Shared runtime, API,
   database and monitoring costs are accounted for separately.
2. A cold start is cheap enough to pay often.
3. Images and workspaces share their layers on disk.

### 1.2 The owner's requirements, 23 October 2026

Grouped from the twenty numbered requirements in 01-premise. The number in
parentheses is the original requirement number.

**Scope and ownership**

- fastenv is a general container runtime, for any case where one would use a
  container, not only AI agents (1).
- fastenv is the one container launcher. `melt-runtime` stops launching
  containers itself (2).
- `melt-runtime` calls a provider of container services. fastenv is the
  default provider (3). Docker and Compose are a second provider a user may
  choose (4).

**Docker's role**

- Docker exists for testing and debugging (5).
- Docker is an on-ramp and an off-ramp, so users never feel locked into
  Superfield or Melt (6).
- Production runs on the in-house runtime, because it fuses telemetry,
  credentials and other infrastructure into the container itself (7).

**Isolation layout**

- A Firecracker VM gives org-level isolation. No contamination from other
  tenants (8).
- The VM is an optional tier, keyed per org (9).
- A melt container can run inside the VM. That container may run
  `melt-runtime` (10).
- `melt-runtime` can rapidly start sub-containers, with hooks (11).
- Sub-containers start through fastenv. Native nesting requires recursive
  containment and parent-owned lifetime, with independent non-escalation
  enforcement: a child never gains authority its parent lacks (12).

**Features**

- `melt-runtime` has the favorite and most useful features of Docker and
  Kubernetes (13). The chosen list is in 01-premise: image by digest, start,
  stop and restart with backoff, health probe and rollout with rollback,
  resource limits per container, brokered credentials (section 1.3, C-8),
  logs and exec, scale from zero on demand, one layer store per trust domain,
  network policy per container. Left out on purpose: a cluster control plane, a new manifest
  language, service meshes and operators.
- `melt-runtime` has a scheduler that listens to an application scheduler,
  such as a websocket to the app's database or a task scheduler (14). It
  starts specialized containers on demand, on a schedule or on an event (15).
- A background job does not need to stay alive forever. Once started, the
  container and program may stay running and answer later tasks instantly,
  because they are hot (16).
- The first request pays a start penalty. fastenv's fast container start and
  Rust's fast program start keep it small (17).
- The scheduler lives in `melt-runtime` (18).

**Premise restated as requirements**

- Superfield and Melt are tools for pervasive background compute run by
  agentic systems. They must rely on those systems to start, stop and loop
  when needed (19).
- They are designed to be efficient on hardware, energy and storage (20).

### 1.3 Constraints added 5 November 2026

The owner added these while scoping this proposal. They are requirements on
the design, not yet recorded in the PRD.

- **C-1 Minimal host.** fastenv must run on a bare minimum Linux box. It must
  not depend on a full distribution such as Ubuntu, or even Debian. In
  practice: no AppArmor profile, no systemd unit, no distro package, no
  cgroup delegation performed by an init system. Kernel features and
  binaries fastenv ships itself are the only dependencies.
- **C-2 Redistributable dependencies.** fastenv may ship the binaries it
  needs. A shipped binary runs with the invoking user's rights. It is never
  setuid and never carries file capabilities (N-1).
- **C-3 Dormant services.** Background services are dormant until a scheduler
  event, then a container spins up to serve it, like a function-as-a-service
  cloud. While dormant a service holds no process (rule 1 of 1.1). On wake
  it should answer with warm state when it can (requirement 16).
- **C-4 No duplication.** Identical containers share their data and files.
  Only a container's own changes add to disk use. The same holds across
  tenants for the read-only parts of images.
- **C-5 Isolation.** Agents are isolated from the host and from each other.
  Tenants are isolated from each other, including from a noisy neighbor's
  CPU, memory, disk and IO use.
- **C-6 Minimalist.** fastenv is very minimalist. The design names the
  smallest set of mechanisms that meets the requirements and drops every
  optional subsystem. Removing code is preferred over adding a tier.
- **C-7 One design for single tenant and multi tenant.** Both deployments are
  required. Single tenant is the multi-tenant design with one org, not a
  separate or weaker mode (N-6).
- **C-8 Secrets are brokered, not files.** A workload never receives a real
  key in a file, an environment variable, argv or a transcript. It receives
  an opaque session handle and a scoped proxy endpoint, and CCSD performs the
  operation on its behalf. This is chapter 7's `ccsd-proxy` mode: a session
  is prepared inactive, bound to the exact container incarnation after
  fastenv attests it, activated by a single-use receipt, reauthorized on
  liveness at least every 5 seconds, and denied on stop. The runtime hosts
  the proxy endpoint and the attestation interface. It is never a credential
  issuer. The `file` mode exists only as today's explicit, recorded fallback
  for applications that select it by name, and it makes no secrecy claim.

### 1.4 Rootless invariants in force

`crates/fastenv/docs/prd.md` section 0.1 holds the testable claims. They
bind every proposal until the owner amends them. In short:

| ID | Claim |
| --- | --- |
| RL-1 | Every fastenv process runs with a non-zero effective uid. |
| RL-2 | Every fastenv process has empty capability sets and `NoNewPrivs`. The one exception is `fastenv-ns` during setup, inside its own user namespace only (OD-5). |
| RL-3 | fastenv never calls `mount`, `umount`, `unshare`, `setns` or `pivot_root` against a host namespace. |
| RL-4 | fastenv changes no host network configuration: no `ip`, `tc`, TAP, bridge, route or firewall rule. |
| RL-5 | fastenv controls resources only inside a cgroup v2 subtree already delegated to the invoking user. |
| RL-6 | No setuid helper, no `/etc/subuid` range, no `docker` group. User namespaces only through the host grant. |
| RL-7 | One admin step per host, the fastenv host grant, and nothing else. |
| RL-8 | Config, state, cache and sockets live only under the user's XDG directories. |
| RL-9 | Each privileged feature is replaced by a rootless mechanism or moves to an optional `fastenv-ext-*` crate. |
| RL-10 | Every run record names the isolation tier and the CI backend used. |
| N-1 | Never runs `sudo`, never installs a setuid binary, never calls `setcap`. |
| N-2 | Never requires `/dev/kvm` or `/dev/fuse`. |
| N-3 | Never mounts a filesystem in the host mount namespace. |
| N-4 | Never loads a BPF program. |
| N-5 | Never requires membership of the `docker` or `kvm` group. |
| N-6 | Never weakens isolation. There is no weaker tier. A host without the grant gets a refusal by name. |
| N-7 | Never claims a security boundary that a test has not shown. |
| N-8 | An optional `fastenv-ext-*` tier is never the default. |
| N-9 | Never writes under `/etc`, `/var`, `/run` or `/tmp`. |

Two tensions exist between these invariants and section 1.3. They are
recorded here and resolved in later sections, not in this one.

- RL-7 and the host grant (OD-5) assume an AppArmor profile, which is an
  Ubuntu mechanism. C-1 forbids depending on it.
- Requirement 8 names a Firecracker VM as the org boundary, and C-5 asks for
  noisy-neighbor caps on a host with no cgroup delegation (C-1). Both point
  at a VM. N-2 and N-5 forbid core from requiring `/dev/kvm`.

### 1.5 Efficiency targets

Proposed measurement targets from 01-premise, not results. Cached-image
launch means clone-to-entrypoint-exec only.

| Measure | Target |
| --- | --- |
| Cold start of a cached Rust image, p50 | under 300 ms |
| Same, p99 | under 1 s |
| Worker processes after scale-to-zero cleanup | zero |
| Copies of one layer in one trust domain | one |
| Telemetry cost per running container | measured: sampler, exporter, relay and monitor overhead |

The scheduler's proposed budgets (06-scheduler): `launch_budget` 500 ms,
`ready_budget` 2 s, `queue_to_work_budget` 3 s, `idle_after` 120 s,
`drain_grace` 30 s. All are SLOs to validate.

### 1.6 Non-goals and the acceptance boundary

From `crates/fastenv/docs/prd.md` section 6, fastenv never does these:

- Run project code directly on the host.
- Treat host containers as the security boundary for untrusted projects.
- Share writable caches across tenants.
- Mount host credentials or `~/.ssh` into agent environments.
- Use eBPF as the primary isolation boundary.
- Collapse host and guest eBPF into a single policy layer.
- Run one giant VM shared by all projects.

From 01-premise, "Acceptance boundary": one organization per host remains the
boundary until the VM lifecycle is proven. Efficiency counts only inside the
admitted security profile. A faster number under a weaker profile proves
nothing. Energy savings stay a hypothesis until a power measurement supports
them.

### 1.7 The goals, as one testable list

Later sections score every candidate against this list. Each goal names its
source.

| ID | Goal | Source |
| --- | --- | --- |
| G-1 | Runs on a bare minimum Linux kernel with shipped binaries only. No distro policy, no init-system delegation. | C-1, C-2 |
| G-2 | No fastenv process holds root or host capabilities at runtime. | RL-1, RL-2, strategy rule of 13 October 2026 |
| G-3 | Host prerequisites are named, minimal and checked by `fastenv doctor`. A missing one is a refusal by name, never a weaker run. | RL-7, N-6 |
| G-4 | A tenant (org) cannot read, write or exhaust another tenant's CPU, memory, disk or IO. | Requirement 8, C-5 |
| G-5 | An agent cannot reach the host or a sibling agent except through declared mounts and the bounded relay. | PRD non-goals, C-5 |
| G-6 | A child container never gains authority its parent lacks. | Requirement 12 |
| G-7 | A dormant service holds zero processes. Wake to first useful work fits the scheduler budgets. Warm state survives dormancy where the design allows. | C-3, requirement 16, 1.5 |
| G-8 | One copy of each read-only layer per host. A container's disk use is its own diff only. | C-4, rule 3 of 1.1 |
| G-9 | Cold start of a cached Rust image under 300 ms p50, under 1 s p99. | 1.5 |
| G-10 | The scheduler in `melt-runtime` starts, drains and stops containers through fastenv on events, schedules and demand. | Requirements 14, 15, 18 |
| G-11 | `melt-runtime` inside a tenant can start sub-containers through fastenv. | Requirements 10, 11, 12 |
| G-12 | Telemetry, logs and exec are part of the runtime, not add-ons. | Requirement 7, feature list |
| G-17 | Credentials are brokered through CCSD. The runtime attests a prepared incarnation, hosts a scoped proxy endpoint per credential slot, and holds the workload behind a barrier until activation. No real key is ever visible to the workload. | C-8, chapter 7 |
| G-13 | Docker remains a selectable provider for testing, debugging and migration, never a fallback for isolation. | Requirements 4, 5, 6, N-6 |
| G-14 | Single tenant and multi tenant share one code path. Single tenant is one org. | C-7 |
| G-15 | The mechanism set is the smallest that meets G-1 to G-14, G-16 and G-17. Every component earns its place by a goal in this table. | C-6 |
| G-16 | Every isolation claim is backed by a test that ran. | N-7 |

## 2. Proposal: fastenv v1

### 2.1 The shape

One microVM per org is the isolation boundary. fastenv runs twice: once on
the host as an unprivileged supervisor, and once inside each VM as PID 1.
The guest copy is root in its own kernel, so containers, overlayfs, cgroups
and nesting cost nothing in host privilege. A dormant org is a snapshot on
disk with no process. The host copy needs one device permission, read and
write on `/dev/kvm`, and nothing else from the host.

This is the two-layer split that `crates/fastenv/docs/alternative-isolation-for-agents.md`
argued for, with the VM moved from an optional tier to the core and the
in-guest runtime being fastenv itself. It resolves both tensions in section
1.4 the same way: the host grant goes, and the VM comes in.

### 2.2 The five parts

Every part below earns its place by a goal in section 1.7. Nothing else is
in v1.

**1. One VMM, Firecracker, static, pinned.** One binary, one release, one
sha256, run as the invoking user with its built-in seccomp filter and no
jailer. One config document per org, as `crates/fastenv/docs/ext-vm-design.md`
already specifies: boot source, drives, machine size, vsock path. No API
calls after boot except pause, snapshot and resume. No hotplug, no balloon.
Resizing an org means stop and boot. (G-1, G-4, G-15)

**2. One guest image: a pinned kernel and fastenv as PID 1.** The kernel is
built from a minimal moduleless config: virtio block, vsock, overlayfs,
cgroup v2, seccomp, nothing else. The guest userland is the fastenv binary
alone. As PID 1 it mounts `proc`, `sys` and `cgroup2`, reaps children,
serves the channel, and runs containers with its own clone-based launcher
under guest cgroups. No initrd scripts, no udev, no shell. Both files are
content-addressed under `<root>/images/<sha256>` and pinned by operator
configuration. (G-1, G-5, G-6, G-11)

**3. One channel, the existing HMAC vsock frames.** The per-boot key on the
read-only identity drive, the org, generation, direction and counter in
every frame, and the closed vocabulary stay as designed. The vocabulary
grows from `ping`, `identity`, `verify_volume` to the chapter 4 lifecycle
subset plus streams:

| Verb | Purpose |
| --- | --- |
| `create`, `prepare`, `activate`, `stop`, `remove` | Container lifecycle inside the org, same contract as chapter 4 |
| `status`, `operation` | Snapshot and request identity queries |
| `exec` | Streamed stdio, addressed by incarnation |
| `logs` | Redacted stream by incarnation, segment and offset |
| `oom` | Event from the guest cgroup, so OOM is recorded as the cause and never invented as an exit code |
| `attest` | Prepared-incarnation evidence for CCSD, read-only |
| `restore_hygiene` | After a snapshot resume: reseed the guest RNG and set the clock |

Anything else is refused by name. The closed vocabulary is the policy.
There is no policy engine. (G-10, G-11, G-12, G-15, G-17)

**4. Two drives.** The layer store is one read-only block image per host,
attached to every org VM. Inside the guest it is the overlay lower. One
writable data drive per org holds overlay uppers, volumes and the
journal. Its size is that org's hard disk quota, enforced by the block
device, not by polling. A fork is an overlay mount in the guest. A diff is
the upper directory, as `crates/fastenv/src/diff.rs` reads it today. No
virtiofsd, no 9p, no host daemon. (G-4, G-8)

The layer store image is rebuilt by the host supervisor when an image is
admitted. Rebuild is atomic: write a new image, verify its digest, swap
the path, and attach the new image to orgs at their next boot or resume.
A running org keeps the image it booted with. Page cache sharing across
orgs follows from one file backing every attachment.

**5. Dormancy by snapshot.** The scheduler's drain and stop path stays as
chapter 6 describes it. What changes is the last step for a service
marked `min: 0`: instead of stopping the container, the host pauses the
org VM, writes a snapshot, and exits the VMM. A dormant org is two files
and zero processes. On the next scheduler event the host restores the
snapshot, sends `restore_hygiene`, and delivers the wake. Firecracker maps
the memory file privately, so pages load on demand and clean pages stay
shared with the page cache. Diff snapshots after the first keep the write
small. (G-7, G-9)

A dormant org is a whole org, not one service. If any service in the org
must stay hot, the org stays resident and that service's container simply
keeps running. The scheduler already distinguishes `min: 0` from `min: 1`.

### 2.3 Tenancy: one design, one knob

Single tenant is the multi-tenant design with one org entry. There is no
mode switch in the lifecycle, the channel or the guest.

| Dimension | Single tenant | Multi tenant |
| --- | --- | --- |
| VMs | One. The org is the host user. | One per org. |
| Layer store | One image. | The same image, attached read-only to every VM. |
| Data drive | One. | One per org. Its size is the org's quota. |
| Channel and ingress | One vsock path and broker. | One per org under `<root>/orgs/<org>/`, with its own port allowlist. |
| Snapshots | One. | One per org. Idle orgs hold no process. |
| Memory and vCPUs | The host budget minus a reserve. | Per-org ceilings from the admission ledger. |
| IO | Not needed. | Firecracker rate limiters on each org's data drive and vsock. |
| Cross-org refusals | Unused. | `ForeignOrgPath`, `IdentityMismatch`, stale generation, as designed. |
| Debug console | Opt-in flag. | Never. |
| Host without KVM | Docker provider, by the existing decision. | Out of scope. |

The one real difference is CPU fairness. Without host cgroups the only
lever is vCPU count. For multi tenant the supervisor keeps total vCPUs at
or below host cores minus the reserve. Single tenant may oversubscribe.
(G-4, G-14)

### 2.4 Credentials across the VM boundary

Chapter 7's `ccsd-proxy` mode is unchanged in shape. Three things move.

- **Attestation.** CCSD's lifecycle watcher reads prepared-incarnation
  evidence from the host supervisor, which obtains it from the guest over
  the `attest` verb. The HMAC channel is the "separately specified
  authenticated transport" chapter 7 asks for before this profile crosses a
  VM boundary. The evidence names org, generation, incarnation, boot ID,
  digest, nonce and expiry, exactly as the journal records it.
- **The proxy endpoint.** CCSD's scoped Unix proxy endpoint is on the host.
  Inside the guest it is reached through the bounded relay, as one declared
  endpoint per credential slot. The relay is the setup-time socketpair
  design that exists today, carried over vsock. No key material crosses the
  channel. Only proxy requests and replies do.
- **Barrier and receipt.** The entry barrier runs inside the guest. The
  single-use activation receipt is delivered through `activate`. The guest
  verifies issuer, audience, incarnation, nonce, policy epoch and expiry
  before releasing the barrier, as chapter 7 specifies.

Snapshot restore and credentials: a session bound to an incarnation does
not survive dormancy. Pausing an org denies its sessions, by the same rule
as stop. Wake prepares a new incarnation for any service that needs a
credential. `credentials.mode: none` services resume as they were. This is
a stated cost of dormancy, and it is the conservative reading of chapter 7.
(G-17)

### 2.5 Networking

The guest has loopback and vsock. No NIC, no TAP, no bridge, no route on
the host. Egress is the bounded relay, one declared endpoint per slot,
authorized at prepare and carried over vsock. Ingress is the per-org
broker on the host with its port allowlist. RL-4 holds unchanged. (G-5)

### 2.6 Nesting and non-escalation

`melt-runtime` inside an org asks the guest fastenv to start a
sub-container through the same vocabulary over a guest-local Unix socket.
The guest fastenv enforces that a child's mounts, limits, endpoints and
credential slots are a subset of the parent's, refuses anything wider by
name, and ties the child's lifetime to the parent's cgroup. Nothing a
guest can do changes host authority: the host supervisor sees one org and
one channel. Requirement 12 holds by construction. (G-6, G-11)

### 2.7 Host prerequisites and doctor

`fastenv doctor` checks and names each one. A missing item is a refusal.

1. Linux with KVM enabled, and `/dev/kvm` readable and writable by the
   invoking user. This is the one admin step per host: a udev rule or an
   ACL for one uid, the same shape as the former host grant.
2. The pinned Firecracker, kernel and guest image present under
   `<root>/images/` with matching digests.
3. Enough memory for the configured org ceilings plus the host reserve.
4. seccomp available for the VMM process.

Nothing else: no distro, no init system, no cgroup delegation, no user
namespaces, no AppArmor, no group membership, no `/dev/fuse`, no BPF. State
stays under the user's XDG directories. (G-1, G-2, G-3)

### 2.8 What this deletes

Compared with the current design and crate:

- The host grant, `fastenv-ns`, the AppArmor profile, and section 3 of
  `redesign-architecture.md` on launcher hardening.
- The host-side seccomp denylist and Landlock ruleset for jobs. They become
  guest-side hygiene if kept at all.
- The host cgroup delegation code and the `user@.service` dependency.
- The setns joiner defeat runs (H-2a, H-3a) and the open question of a
  same-uid process joining a live job.
- The tmpfs-based rootless disk quota. The data drive bounds disk instead.
- The host half of the TCP relay's namespace plumbing. The relay keeps its
  endpoint authorization and moves its transport to vsock.
- The `fastenv-ext-vm` tier label. The VM is core.

What stays untouched: the version 1 lifecycle protocol and its journal
(chapter 4), the admission ledger and controller leases (chapter 6), the
scheduler, the run record, the Docker provider, and the org VM supervisor's
inventory, identity drive and refusal matrix.

### 2.9 Scoring against section 1.7

| Goal | How v1 meets it | Evidence status |
| --- | --- | --- |
| G-1 minimal host | Kernel with KVM, shipped VMM and guest image, nothing from a distro | Design |
| G-2 no root at runtime | Supervisor and VMM run as the user with empty capabilities. Root exists only inside the guest kernel | Design |
| G-3 named prerequisites | Section 2.7, checked by `doctor`, refusal by name | Design, `doctor` exists |
| G-4 tenant isolation | Separate guest kernels, VM memory and vCPU ceilings, block device quota, IO rate limiters | Design. VMM escape lands in the invoking uid, stated in `ext-vm-design.md` section 5 |
| G-5 agent isolation | Guest namespaces and cgroups, loopback-only network, declared relay endpoints | Design |
| G-6 non-escalation | Guest fastenv enforces subset rules for children | Design |
| G-7 dormancy | Snapshot and restore, zero processes while dormant, warm memory on wake | Design. Restore latency unmeasured |
| G-8 one copy per layer | One layer store image per host, overlay uppers only per container | Design |
| G-9 300 ms cold start | Container start inside a resident guest is a clone and overlay mount. Org restore adds snapshot load | Unmeasured |
| G-10 scheduler drives it | Unchanged chapter 6 path, plus pause and restore at the `min: 0` edge | Design |
| G-11 in-org sub-containers | Guest-local socket, same vocabulary | Design |
| G-12 telemetry, logs, exec | `logs` and `exec` verbs, telemetry frames on the same channel | Design |
| G-13 Docker stays | Unchanged provider, never a fallback | Exists |
| G-14 one tenancy design | Section 2.3 | Design |
| G-15 minimal set | Five parts, each tied to a goal | This document |
| G-16 tested claims | Section 2.12 lists the defeat runs. Until they run, every row above is a design claim (N-7) | Outstanding |
| G-17 brokered credentials | Section 2.4 | Design |

### 2.10 Owner decisions required

Each is a yes or no. A no on the first keeps the current design.

1. **May core fastenv require read and write access to `/dev/kvm`?** A yes
   amends N-2 and N-5 to allow that one device permission, rewrites RL-7's
   admin step from the AppArmor grant to the KVM device grant, and changes
   requirement 9 from "optional tier" to "core". The open "KVM access"
   decision in `ext-vm-design.md` becomes option 2, a per-uid device grant,
   on every fastenv host.
2. **Firecracker as the one VMM, pinned, no jailer.** This is the open
   "the VMM" decision in `ext-vm-design.md`. Recommendation there is yes.
3. **Hosts without KVM.** Recommendation: refuse by name, and offer the
   Docker provider by the existing decision. No TCG or user-mode-Linux
   floor in v1. This excludes most cloud VMs without nested KVM
   (`crates/fastenv/docs/cloud-kvm-nesting.md`), so production targets are
   bare metal and the nested-capable families listed there.
4. **Dormancy denies credential sessions.** Recommendation: yes, as the
   conservative reading of chapter 7. A later decision may allow
   `credentials.mode: none` services to keep running state across a
   snapshot, which this design already permits.

### 2.11 Risks and unknowns

- **Nested KVM in clouds.** Hetzner Cloud, Linode, AWS Graviton and older
  Nitro families expose no `/dev/kvm`. v1 refuses there. This is the
  largest deployment constraint in the proposal.
- **VMM escape.** A Firecracker escape lands in the invoking uid, with
  access to every org's files under `<root>`. The jailer would narrow that
  and needs root, which no canon allows. The mitigation is the VMM's
  seccomp filter and the pinned release. This is stated, not solved.
- **Restore latency and memory.** The sources quote tens of milliseconds
  for a restore. None of those numbers were produced here. The memory floor
  per resident org is also unmeasured.
- **Shared page cache across restored orgs.** Expected from the private
  mapping, not documented by Firecracker. Verify with PSS in
  `/proc/<pid>/smaps` across two restored orgs.
- **Layer store rebuild.** A new image per admitted layer is simple and
  atomic. Its cost grows with store size. If that becomes a problem, the
  store splits into a stable base image and a small delta image, still two
  read-only drives.
- **Guest kernel supply chain.** fastenv now pins and patches a kernel. The
  config is small, which limits the surface, and the pin is checked on
  every boot.
- **CPU fairness without host cgroups.** vCPU count is the only lever.
  Oversubscription in multi tenant is refused by admission.

### 2.12 Proof plan

In order. Each step produces a number or a defeat run, and none is a claim
until it ran (N-7).

1. **Boot.** On a host with a `/dev/kvm` ACL for the runner uid, boot the
   pinned kernel with fastenv as PID 1 from the org config document.
   Observe the handshake over the HMAC channel. This closes the
   `HostGuestTransport` refusal in `ext-vm-design.md`.
2. **Container inside.** `create`, `prepare`, `activate` one cached Rust
   image inside the guest. Measure clone-to-entrypoint-exec. Target under
   300 ms p50.
3. **Dormancy.** Pause, snapshot, exit, restore, `restore_hygiene`, deliver
   a queue wake. Measure enqueue-to-first-task against the `min: 1` warm
   baseline and the current cold-start path. Record snapshot size and
   restore time at p50 and p99.
4. **Isolation defeat runs.** From inside a container: read a host path,
   connect to `127.0.0.1:5005`, create a user namespace, exceed memory,
   fill the data drive, fork past `pids.max`. From a second org: open the
   first org's vsock path, data drive and snapshot files. Each must fail
   with the named refusal or kernel error.
5. **Sharing.** Attach one layer store image to two orgs, measure PSS of
   the two VMM processes, confirm the image's pages are counted once.
6. **Credentials.** Run chapter 7's prepare, bind, activate and deny
   sequence with the `attest` verb across the channel, with a stand-in
   CCSD. Confirm a workload with a denied session cannot complete a proxy
   request.

### 2.13 Alternatives considered

Each fails at least one goal. Details are in the session that produced
this document and in `alternative-isolation-for-agents.md`.

| Alternative | Fails |
| --- | --- |
| Host user namespaces with the AppArmor grant (current design) | G-1: Ubuntu-specific grant. G-4: no caps without cgroup delegation. H-2a joiner hole open. |
| Host user namespaces where the kernel allows them, refuse elsewhere | G-4 on hosts without delegation. No dormancy with warm state. |
| Landlock, seccomp and a delegated cgroup alone | Rejected by the owner (OD-5). G-4, G-5. |
| gVisor | Syscall tax on builds. Still userns on the host for rootless mode. No tenant caps without cgroups. |
| Kata Containers | Root shim on the host, containerd dependency, VM per pod, no in-guest spawning, no snapshots. G-1, G-2, G-11, G-7. |
| QEMU TCG or User-Mode Linux as the universal floor | Roughly 12x slower. Kept out of v1 by G-15. Candidate for a later tier if a host without KVM must run native fastenv. |
| Unikernels or WebAssembly for services | Cannot host agents. Possible later home for pure Rust services, outside v1. |
| composefs over the layer store | Independent upgrade for cross-image file dedup. Needs an erofs mount, which is trivial in the guest. Not in v1 by G-15. |
