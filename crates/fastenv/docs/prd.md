# fastenv Product Requirements

## 0. Owner Decisions, 14 October 2026

These decisions override every later section of this document, of
[architecture.md](architecture.md), and of
[implementation-plan.md](implementation-plan.md). The strategy records them in
`docs/engineering-strategy.md`, Stage 4, item 2.

1. **fastenv is always rootless.** It runs as the invoking user on a stock
   Linux host. The user needs no admin setup. The host needs one operator
   step, the fastenv host grant (OD-5, below). Section 0.1 states the
   testable claims (RL) and the negative invariants (N).
2. **Docker and fastenv are mutually exclusive CI isolation backends.** A
   project selects exactly one of them. Selecting both is a configuration
   error. It fails loudly, with a message that names both backends and the
   setting that selects them. The run record names the one backend used.
3. **Docker is the CI focus now.** The monorepo's CI runs on the docker
   backend through forgectl's Docker API proxy. fastenv is not on the CI path
   until its redesign lands.
4. **fastenv is redesigned, not patched.** The design phase, the plan group
   `fastenv-design`, comes before any implementation. Sections 1 to 7 below
   describe the pre-redesign product. Every privileged mechanism in them is
   redesign-pending (section 0.2).

**Decided: isolation strength (OD-5), 19 October 2026.** Recorded by the
coordinator from the owner's answers, through the feature
`fastenv-redesign-architecture`. The options were:

- (a) a confinement tier: Landlock, seccomp, and a delegated cgroup, with no
  namespaces;
- (b) a namespace tier where the host allows unprivileged user namespaces,
  plus a named degraded mode where it does not;
- (c) an admin grant, given once by an operator.

The owner chose option (c): "an admin grant given once by an operator per
host". The owner rejected option (a) as not enough. Option (b) is not
chosen, so there is no degraded mode.

- The one-time operator step is the **fastenv host grant**. The operator
  installs the launcher `fastenv-ns` at the root-owned path
  `/usr/local/libexec/fastenv/fastenv-ns`, not setuid, and an AppArmor
  profile for that path that allows `userns`.
- It grants that one binary the right to create a user namespace and hold
  capabilities inside it only. It grants no host capability, no setuid
  helper, no subordinate id range, no group, and no daemon.
- On a host without the grant, fastenv refuses by name before it creates
  anything. It never runs a weaker mode and never falls back to docker or to
  the host.

[redesign-architecture.md](redesign-architecture.md) section 3 holds the
detail, the refusal text, and what isolation is claimed. The decision amends
RL-6, RL-7, and N-6 below.

**The setns joiner route and OD-5, 29 October 2026.** Found 29 October 2026 by
`fastenv-grant-host-tests-fail-on-trunk` and re-tested by this feature
(`fastenv-setns-joiner-recheck`). Evidence:
[redesign-architecture.md](redesign-architecture.md) H-2a, H-3a, section 7
item 11, and `crates/fastenv/tests/setns_joiner.rs`.

The finding. [redesign-architecture.md](redesign-architecture.md) H-2 and H-3
were verified only for the process that CREATES a user namespace in one step
(`unshare -U -r`). They do not hold for a JOINER. On the unconfined host
(`apparmor_restrict_unprivileged_unconfined` 0), an ordinary user can create a
bare user namespace in one process, write its single-line `uid_map`/`gid_map`
from the unconfined parent (no capability needed), `setns` into it from a
single-threaded child, hold a full capability set there (CapEff includes
CAP_SYS_ADMIN), and `mount`. The AppArmor restriction (H-1) mediates userns
creation, not a joiner. So the premise "an ordinary user cannot hold
capabilities in a user namespace here" is **refuted**, and the
[redesign-architecture.md](redesign-architecture.md) section 2 "Consequence"
and H-2/H-3/H-10 are narrowed there.

Does it change OD-5? No. OD-5 is the owner's choice of option (c), the host
grant. Its evidence base is narrowed (the "ordinary users get no namespace
isolation here" motivation is refuted for the joiner path), but the decision
stands: the grant still buys fastenv a controlled, hardened, auditable launcher
(`fastenv-ns`, static, AppArmor-pinned, non-dumpable from before the `uid_map`
write, and unattachable by a job payload or by a process that is not an
ancestor, G-6 as narrowed by the 28 October 2026 grant-host run, and not a barrier against a same-uid host process that joins a job payload's user namespace, accepted 15 November 2026, see G-6) instead of
this ad-hoc route, and OD-5 was never recorded as resting on that premise
alone. N-6 (no weaker tier) and the 25 October 2026 trusted-tier rejection are
unaffected: the joiner route is a HOST property available to any same-uid
process, not a fastenv tier, so fastenv still refuses by name without the grant
and never offers it.

Does it change any RL claim? No. The RL invariants are about what a fastenv
PROCESS does, and the joiner is an arbitrary same-uid process, not fastenv.
RL-1 and RL-2 (fastenv processes run non-root with empty capability sets;
`fastenv-ns` the only exception, holding caps in its own userns until the job's
`execve`) are unchanged. RL-3 (fastenv never calls `mount`/`unshare`/`setns`/
`pivot_root` against a HOST namespace) is unchanged: the joiner acts against a
namespace it owns, and it is not a fastenv process. RL-4..RL-10 are untouched.

Does it change any N claim? No, and it reinforces N-7. N-7 ("never claim a
security boundary that a test has not shown") is exactly what caught the H-2/H-3
overclaim; the narrowing is N-7 working as intended. N-1..N-6, N-8, N-9 stand.

Does it breach a fastenv isolation (I) claim? Not for the job itself. I-5
seccomp denies the JOB `mount`, `unshare`, and `setns`, so a job payload cannot
run this route from inside; the finding is a separate same-uid host process.
Whether a RUNNING job's user namespace can be joined from outside by a same-uid
process was open here. It can: the invoking uid owns the job user namespace, so a
job is isolated from other jobs and from other host uids, and it is not isolated
from processes of the uid that started it. Owner decision, 2026-11-25, verbatim:
"I'm not going to set a uidmap", then "you need to refactor whatever is asking
for a second userid". No second user id is planned. The kernel rules and the
measurement are in [service-seam.md](service-seam.md), "The same-uid join of a
job user namespace, pinned". The pin is
`crates/fastenv/tests/grant_host.rs::grant_host_a_same_uid_process_joining_a_job_namespace`
([redesign-architecture.md](redesign-architecture.md) section 7 item 11a).

**Decided: no trusted local-only tier without the host grant, 25 October 2026.**
Owner decision of 25 October 2026, delegated to the coordinator, most
conservative option. Recorded through the feature
`fastenv-trusted-tier-decision`. The question was whether an explicit trusted
local-only confinement profile is permitted on a host without the fastenv host
grant. The answer is no. This is a rejection.

- Rejected path: a `trusted` profile that runs a workload on a host without the
  grant, with weaker local confinement, however it is labeled. It would be the
  weaker mode that OD-5 forbids. OD-5 stands unchanged.
- FastEnv keeps refusing by name, before it creates anything, on a host
  without the grant. It never runs a weaker mode (OD-5, N-6).
- Supported alternative: the docker backend, feature `fastenv-docker-backend`.
  A caller that wants a local, non-grant run selects it explicitly. It makes no
  native isolation claim and is never a fallback.
- Authority implications: no new authority exists. The trusted launcher setup
  authority does not widen. No capability, profile, or default is added. A
  request for the `grant` tier on a host without the grant is refused by name.
  No evidence from another tier or backend counts as grant-tier proof.
- Affected features: `fastenv-trusted-tier` is not to be implemented and must
  not be enabled. `fastenv-launcher-from-melt` and `fastenv-docker-backend`
  proceed without a `trusted` tier. The `local-app` row in
  `docs/technical/runtime-architecture/05-providers.md` lists docker only. This
  decision changes the plan status of no other feature.

**Decided: general container runtime, 23 October 2026.** Owner decision,
also recorded in `melt/docs/decisions.md`. It amends section 0 and every
later section.

- fastenv is a general container runtime. It serves any case where one would
  use a container: services, background workers, CI jobs, and agent tasks.
  Agent tasks are one use, not the scope.
- fastenv is the one container launcher in the monorepo. `melt-runtime`'s
  launcher moves into fastenv. `melt-runtime` links fastenv's library, which
  speaks the service seam. fastenv stays usable alone. Its Docker backend is
  an optional feature, off by default, for tests and for leaving or joining
  Melt.
- The seam starts any OCI image by digest, not only a supported agent CLI
  image. It supports long-lived services and nested containers started by a
  process inside a fastenv container.
- Native nesting must provide recursive containment and parent-owned
  lifetime, rather than only a sibling with a parent label (owner
  clarification, 23 October 2026; reconciled 27 October 2026). The
  non-escalation contract below governs that design. Current claim I-5 in
  [redesign-architecture.md](redesign-architecture.md) still forbids payload
  namespace creation; this decision does not claim nesting is implemented
  or authorize removing that protection. Sibling services (peer containers
  started beside the parent by the domain service) are explicitly distinct
  and never count as native nesting acceptance. Claims that the confirmed
  containment requirement awaits a new owner answer are retired; engineering
  mechanism feasibility is left to the bounded prototype without weakening
  RL-1 through RL-9 or payload I-5.
- The reconciled runtime contract (service identities, operation states,
  profile schema, responsibility boundaries and the owner decision state) is
  published in "Runtime contract, version 1" in
  [service-seam.md](service-seam.md). It is a design, not an implementation.
  Native core keeps RL-1 through RL-9 and has no root mode and no root
  fallback. Decided on 25 October 2026:
  collector egress is always explicitly granted, the grant form is the
  job-scoped signed token with per-request sender authentication (transferring
  connected descriptors does not confer authority; framing is bounded to
  `MAX_LINE_BYTES`), the `trusted` tier is rejected, and the ctl agent
  sandbox may migrate to fastenv only after CI parity, with Docker the default
  until then and an explicit operator switch required. Native recursive
  containment is confirmed (23 October 2026) and reconciled (27 October 2026):
  sibling services do not satisfy native nesting.
- Fast start is a requirement. `melt-runtime` starts worker containers on
  demand, so the cold start is what a user waits for.
- The Firecracker VM stays an optional `fastenv-ext-*` tier. When used, it
  is keyed per org (tenant), so no other tenant shares it. This widens OD-1's
  (tenant, repository) key to the tenant for that tier.

**Decided: native nesting cannot amplify authority, 23 October 2026.**
The owner requires nested FastEnv containers to have a subset of their
parent's capabilities, enforced with independent layers of protection.
Each descendant's effective authority must remain within its parent's
committed effective delegation and every ancestor's restrictions. Equality is
allowed; nesting must never widen access. This includes filesystem and
network access, identities, credentials, runtime operations, resource
ceilings and further delegation. Private child objects may be created only
within that authorized envelope; creation is not a grant of outside access.

The runtime must both authorize the effective child policy and enforce the
resulting boundary independently through kernel confinement and scoped
brokers for mediated operations. The launcher must constrain even an
incorrectly approved child request against independently established,
protected parent policy and resource grants. Namespace ancestry alone is insufficient.
Missing enforcement or an unrepresentable restriction is a named refusal,
not a weaker fallback. Trusted launcher setup authority must not become
payload authority, directly or through a broker. RL-1, RL-2 and the payload
namespace restrictions remain in force until an explicit design amendment.
Adversarial tests must exercise recursive escalation attempts and show
which independent protection remains effective when one safeguard is
deliberately disabled in a controlled test, including injection of
incorrectly approved requests.

Policy tightening is a versioned transaction: fence affected launches,
delegation and mediated operations; enforce the narrower boundary or
terminate affected descendants; verify completion; then commit the narrower
effective delegation. Requested restrictions remain visibly pending until
enforced. Failures and restarts preserve the fence, and cannot produce a
false success or leave children with rights outside the committed parent
boundary. Already disclosed data and completed external effects cannot be revoked.

The [nesting paper](../../../docs/technical/fastenv-nesting.md) develops the
enforcement and acceptance requirements. They are required future behavior,
not claims about the current implementation.

Implementation state of the tightening transaction (30 October 2026): the
transaction, its durable fence, in-place narrowing and the four mediated planes
are implemented and tested at fixture tier (advisory). See "Policy tightening,
as implemented" in [service-seam.md](service-seam.md) for what is claimed, what
is not, and what the one grant-tier run did and did not exercise.

**Decided: recursive containment confirmed and sibling branch retired, 27 October 2026.**
Reconciled per owner requirement (23 October 2026):

- The native nested profile requires hierarchical recursive containment,
  descendant PID namespace, aggregated cgroup v2 bounds, parent-owned
  lifetime, and independent non-escalation enforcement.
- Sibling services (peer containers started beside a parent in the domain) are
  explicitly distinct and never count as native nesting acceptance. Labeling a
  peer container with a parent name cannot satisfy native recursive-containment
  acceptance.
- Stale claims that the confirmed containment requirement awaits a new owner
  answer are removed. Engineering mechanism feasibility (Candidate A supervised
  launch broker inside enclosing scopes versus Candidate B domain launcher
  entering pinned parent contexts) is left to the bounded prototype without
  weakening RL-1 through RL-9 or payload I-5.
- Re-review of unmerged branch a9800557/d6c6910c: The unmerged branch asserted a
  self-described "conservative sibling approval" purporting to delegate an owner
  decision to the coordinator on 25 October 2026 to choose bounded siblings and
  reject nested namespaces. That branch directly contradicted confirmed trunk
  canon (the owner's 23 October 2026 native containment and non-escalation
  requirements), weakened isolation, and carried an old checklist with zero CI
  execution evidence (collected=0 executed=0). It cannot satisfy this revised
  specification and is rejected and retired.

**Recursive containment operation (`fastenv-recursive-containment`).**
`ns::nest::runtime::NestRuntime` is the host operation that launches a bounded
child scope inside a live parent. The caller names the parent by id only. The
runtime supplies the parent's committed policy, order channel and cgroup
aggregate from its own registry, so a request cannot substitute them. Layer 1
(`admit`), the parent's spawner (layer 2) and the kernel's ancestor cgroup
ceilings (layer 3) each stay independent. Bounds are explicit: `NestLimits`
caps depth (and is refused at open when it exceeds the kernel's 32 namespace
levels less the host process's own depth) and caps live scopes, the overhead
a scope costs while idle. With the kernel's cgroups a launch also reads the
child's processes from `/proc` and refuses unless they sit exactly one PID
namespace level below the parent's. Cancellation closes admission, ends the
subtree and reports `Closed` only when every cgroup directory below the scope
is observed empty. Anything unobserved stays pending or failed across a
restart. `NestRuntime::inventory` re-reads the kernel independently of the
observer and reports orphans, placement escapes and live scopes below a closed
parent. Evidence status: fixture-tier tests ran; the grant-tier tests in
`tests/recursive_containment.rs` are listed in `ci/not-run-in-ci.tsv` and are
recorded in the plan with the run that executed them. No host privilege or
rootless policy change is made. Sibling placement stays distinct.

**Image source.** fastenv pulls OCI images by digest from the node registry
that flowd optionally hosts, through its loopback host listener
(`127.0.0.1:5005` by default). The registry is pull-only and digest-only. It
is off unless flowd's node config has an `oci_registry:` section. When it is
off, fastenv uses a digest already in its local store and refuses any other
digest by name. It never pulls upstream and never resolves a tag
([redesign-architecture.md](redesign-architecture.md) section 5).

### 0.1 Rootless Invariant

fastenv is ALWAYS rootless. Each claim below is testable on a stock host as an
ordinary user.

- **RL-1** Every fastenv process runs with a non-zero effective uid.
- **RL-2** Every fastenv process has empty effective, permitted, and ambient
  capability sets, and `NoNewPrivs` is set. The one exception is `fastenv-ns`
  during setup: it holds capabilities inside its own user namespace only,
  until the job's `execve` (OD-5).
- **RL-3** fastenv never calls `mount`, `umount`, `unshare`, `setns`, or
  `pivot_root` against a host namespace.
- **RL-4** fastenv changes no network configuration: no `ip`, `tc`, TAP
  device, bridge, route, or firewall rule.
- **RL-5** fastenv controls resources only inside a cgroup v2 subtree already
  delegated to the invoking user. It writes no other cgroup.
- **RL-6** fastenv depends on no setuid helper (`newuidmap`, `newgidmap`), no
  `/etc/subuid` or `/etc/subgid` range, and no `docker` group membership. It
  depends on user namespaces only through the fastenv host grant (OD-5), which
  gives them to `fastenv-ns` alone.
- **RL-7** fastenv needs one admin step per host, the fastenv host grant
  (OD-5), and nothing else: no other `sudo` step, package, sysctl, kernel
  module, udev rule, or group change. The user installs and runs it with no
  admin step.
- **RL-8** fastenv keeps config, state, cache, and sockets only under the XDG
  directories of the invoking user (`$XDG_CONFIG_HOME`, `$XDG_STATE_HOME`,
  `$XDG_CACHE_HOME`, `$XDG_RUNTIME_DIR`, or their defaults under `$HOME`).
- **RL-9** Each privileged feature is replaced by a rootless mechanism, or it
  moves to an optional tier crate named `fastenv-ext-*`. Core never requires
  one (section 0.2).
- **RL-10** Every run record names the isolation tier that ran and the CI
  isolation backend used.

Negative invariants. fastenv core never does these:

- **N-1** It never runs `sudo`, never installs a setuid binary, and never
  calls `setcap`.
- **N-2** It never requires `/dev/kvm` or `/dev/fuse`.
- **N-3** It never mounts a filesystem in the host mount namespace.
- **N-4** It never loads a BPF program. eBPF lives only in an optional tier.
- **N-5** It never requires membership of the `docker` or `kvm` group.
- **N-6** It never weakens isolation. There is no weaker tier (OD-5). A host
  without the fastenv host grant gets a refusal by name.
- **N-7** It never claims a security boundary that a test has not shown.
- **N-8** An optional `fastenv-ext-*` tier is never the default. A project
  turns it on by name.
- **N-9** It never writes config, state, sockets, or scratch files under
  `/etc`, `/var`, `/run`, or `/tmp`.

### 0.2 Privileged Features, Redesign-Pending

Each feature below needs root, a capability, or a device today. Each is
redesign-pending under the `fastenv-design` group. The redesign replaces it
with a rootless mechanism, relabels it as an optional `fastenv-ext-*` tier, or
removes it. Core never requires it.

| Feature                              | Privilege it needs today                                                                        | Status                                                                                                           |
| ------------------------------------ | ----------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| Overlay fork (`fork`, `discard`)     | none on the host; the overlay mounts inside fastenv-ns under the grant (G-3)                    | rebuilt (`fastenv-rootless-fork`); grant-host proof outstanding                                                  |
| `crun` exec (`exec`)                 | root-only namespaces                                                                            | redesign-pending (`fastenv-rootless-exec`)                                                                       |
| eBPF, host and guest                 | `bpf(2)`, `CAP_BPF` or root                                                                     | redesign-pending; if kept, `fastenv-ext-ebpf`; [unsupported, not approved](scout/ebpf-extension-disposition.md)  |
| Hard disk quota                      | rootless tmpfs in user namespace (synchronous ENOSPC byte & inode bounds); static host prjquota | implemented (`fastenv-runtime-storage-quota`); dynamic quotactl in `fastenv-ext-quota`                           |
| Firecracker project VM               | `/dev/kvm`, `/dev/net/tun`, TAP setup                                                           | redesign-pending; if kept, `fastenv-ext-vm`, keyed per org: [design](ext-vm-design.md), two owner decisions open |
| CI manifest executor (`ci_executor`) | the overlay fork and `crun` exec above                                                          | redesign-pending, with fork and exec                                                                             |

### 0.3 Bounded Storage & Quota Architecture (`fastenv-runtime-storage-quota`)

Observed writable-layer polling cannot protect a shared disk against hostile
writers: an adversarial payload can overshoot its declared budget between check
intervals and exhaust host bytes or inodes, starving control-plane journal commits
and cleanup headroom. FastEnv therefore implements synchronous hard storage bounds
under rootless constraints (RL-1 through RL-9):

1. **Rootless Native Core (Zero runtime host privilege):**
   - **Ephemeral Scratch and Spools:** Mounted as a dedicated `tmpfs` inside the
     user namespace created by `fastenv-ns` under the one-time host grant, using
     `-o size=<bytes>,nr_inodes=<count>`. Synchronous kernel VFS enforcement fails
     excess writes immediately with `ENOSPC`.
   - **Memory Accounting (RL-5):** Because tmpfs is backed by page cache, the
     tmpfs byte limit is accounted against the workload's cgroup memory reservation
     under `memory.swap.max = 0`.
   - **Capture Spools:** Output capture spools and staging areas use bounded
     scratch paths to prevent uncontrolled spool growth.

2. **Durable Volumes & Host Filesystem Provisioning:**
   - **Static Project Quotas (`prjquota`):** Host filesystems formatted with
     ext4/xfs and mounted with `prjquota` support durable volumes. Assigning
     project IDs to empty directories via `FS_IOC_FSSETXATTR` is rootless and
     conforms to RL-1..RL-9.
   - **Optional Privileged Extension (`fastenv-ext-quota`):** Dynamic runtime
     quota reallocation via `quotactl(Q_SETPQUOTA)` requires `CAP_SYS_RESOURCE` on
     the host. Under RL-9, dynamic quota management is isolated exclusively in the
     optional tier crate `fastenv-ext-quota`. Native core never requires it.

3. **Rejected Storage Mechanisms:**
   - **Loopback Images:** Mounting block device images inside user namespaces
     requires root authority in standard Linux (not `FS_USERNS_MOUNT`). Rejected
     under RL-1, RL-2, RL-3.
   - **FUSE Daemons:** Requires `/dev/fuse` access and privileged host daemons.
     Rejected under N-2 ("fastenv never requires /dev/fuse").

4. **Three-Domain Storage Accounting:**
   Storage usage and quota checks account for:
   - Writable layers: the fork's upper overlay directory (`upper/`).
   - Persistent volumes: retained durable volume directories (`workspace/`).
   - Capture spools: ephemeral staging and log directories (`spool/`).
     `fastenv du` and service seam `Du` inspect all three domains, reporting byte and
     inode counts, limits, and overages.

5. **Admission Reporting & Hostile-Writer Profile Refusal:**
   - The default capability for unadorned directory trees is `StorageCapability::Observed`.
   - `StorageCapability::Hard` is advertised only when running under verified
     bounded storage (`RootlessTmpfs` or verified `ProjectQuota` partition).
   - Hosts without proven hard bounds strictly refuse hostile-writer profiles
     (`native-agent-proxy`, `ci-isolated`) with `AdmissionError::UnsupportedDiskGuarantee`
     naming missing capability `disk:hard`, rather than substituting soft polling.

6. **Operator Prerequisites:**
   - Rootless tmpfs: The one-time fastenv host grant (`fastenv-ns` at
     `/usr/local/libexec/fastenv/fastenv-ns` with AppArmor `userns` profile).
   - Static project quota: Host filesystem mounted with the `prjquota` mount option.
   - No host root, setuid helpers, or privileged daemons at runtime in native core.

## 1. Product Vision

> Pre-redesign. Section 0 overrides this section.

fastenv is a workspace platform for AI coding agents. Its primary job is to
give each project a durable Firecracker microVM boundary, while keeping the
agent/task boundary cheap by running `crun` containers inside that VM.

The intent is to separate trust domains cleanly:

- Host and control plane manage scheduling, secrets, policy, and artifact flow.
- Project VM contains one repo, tenant, or other security domain.
- Agent containers inside the VM isolate individual runs, branches, or tasks.

## 2. Problem Statement

AI agents need to run many commands in parallel:

- dependency installers
- build and test pipelines
- generated scripts
- shell commands from prompts

Those commands are often semi-untrusted from the host's point of view. A
plain container boundary is not strong enough when the goal is to protect the
host and neighboring projects from compromise. A VM boundary is stronger, but
VMs alone are too expensive for per-agent fan-out. fastenv combines both.

A second threat is orthogonal to boundary strength: an agent steered by
hostile content it ingests — a dependency's install script, a fetched web
page, a poisoned file in the repository — can wield its legitimate authority
against unintended targets without ever escaping its sandbox. Containment does
not address this; only limiting the authority an agent holds in the first place
does.

## 3. Product Principles

> Pre-redesign. The VM, container, and eBPF principles below are
> redesign-pending (section 0.2). The authority and secrets principles stand.

- The project boundary is the VM boundary.
- The agent boundary is the container boundary.
- eBPF is a dual-layer policy and audit plane: host eBPF protects the
  Firecracker boundary, and guest eBPF observes and constrains agents inside
  the VM.
- The host control plane never executes project code directly.
- Secrets must be short-lived, scoped, and brokered.
- Writable sharing across tenants is prohibited.
- Agents hold only the authority their task requires; the host is the sole
  source of that authority, and agents may narrow but never widen what they
  were granted.

## 4. Functional Requirements

Sections 4.1, 4.2, and 4.5 name privileged mechanisms (Firecracker, `crun`,
eBPF). They are redesign-pending (section 0.2), and core never requires them.
The rootless invariant (section 0.1) holds over every requirement here.

### 4.1 Project Isolation

Each project gets one Firecracker microVM as its durable isolation boundary.
The project boundary should be chosen at the smallest trust domain that the
operator is willing to let share a guest kernel and project-local caches.

### 4.2 Agent Isolation

Inside each project VM, fastenv must be able to launch multiple `crun`
containers. Each container represents an agent run, branch, test job, or
similar unit of work.

### 4.3 Workspace Isolation

Each agent container must have its own workspace, temp area, and process tree.
Writes from one agent must not corrupt another agent's workspace or runtime
state.

### 4.4 Controlled Output Flow

Project work must leave the VM only through validated outputs such as:

- patches
- logs
- test artifacts
- build artifacts

The host should not need live access to the guest's internal workspace layout.

### 4.5 Policy and Observability

Host eBPF must run in the host kernel and observe the Firecracker/jailer
boundary plus the VM's host-side resources. Guest eBPF may run in the guest
kernel and observe agent behavior inside the VM for auditing, debugging, and
local policy enforcement.

### 4.6 Network and Secrets

Network policy must be hierarchical:

- host decides whether a VM gets network access at all
- project VM decides project-level access policy
- agent container may further restrict access for a particular run

Secrets must not be ambient — they must not be baked into base images, mounted
from host directories, or delivered as environment variables readable by the
agent process. They must be brokered: scoped to the requesting agent, redeemed
at point of use, and expired after use.

### 4.7 Syscall Surface Policy

The operator must be able to define a baseline syscall-surface policy that
applies to every guest VM and every agent container, as a hardening layer that
narrows what semi-untrusted code can ask of the kernel. This policy must be
configurable at three levels, and each level may only further restrict the level
above it, never relax it:

- a host baseline applied to every guest VM and agent container
- a project-level policy that may tighten the baseline for one project
- a per-agent policy that may tighten it further for a single run

This surface-narrowing layer is defense-in-depth around the VM and container
boundaries; it is not itself the isolation boundary (see Non-Goals).

### 4.8 Authority Model

Agent containers must start with zero ambient authority: no ambient filesystem
reach beyond their assigned workspace, and no ability to open network
connections directly. All access to resources outside the workspace must be
granted explicitly by the host, scoped to the current task, and expressible as
a minimal set of permissions the agent may further narrow but never widen when
delegating to tools or subprocesses it spawns.

## 5. Performance Expectations

- Agent sandbox creation inside a live project VM should remain fast enough
  for interactive agent loops.
- Project VM provisioning may be slower than container startup and may be
  handled by prewarming or reuse within the same trust domain.
- The system should preserve cheap fan-out for multiple concurrent agents once
  the project VM exists.

## 6. Non-Goals

- Running project code directly on the host
- Treating host containers as the security boundary for untrusted projects
- Shared writable caches across tenants
- Mounting host credentials or `~/.ssh` into agent environments
- Using eBPF as the primary isolation boundary
- Collapsing host and guest eBPF into a single policy layer
- One giant VM shared by all projects

## 7. Success Criteria

- fastenv core runs on a stock Linux host as an ordinary user, with the
  fastenv host grant as the one operator step, and every claim in section 0.1
  holds there.
- A compromised project must not be able to compromise the host or another
  tenant through the supported execution path.
- Multiple agents can run concurrently inside the same project VM without
  stomping on each other's workspaces.
- The host can recover patches and artifacts without trusting live guest file
  system exposure.
- The architecture stays explicit about which layer owns each security
  boundary.
- Host and guest eBPF policy remain separate and kernel-local to their
  respective layers.
- An agent steered by hostile content to act against the host's interests can
  only affect resources it was explicitly granted for its task; ambient
  filesystem reach, direct network access, and secrets are not available for
  it to abuse.
