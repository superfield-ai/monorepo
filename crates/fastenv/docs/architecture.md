# Architecture

> **Owner decisions, 14 October 2026.** [prd.md](prd.md) section 0 overrides
> this document. fastenv is ALWAYS rootless: it runs as the invoking user, with
> no capability, and no host-namespace mount. Its one admin dependency is the
> fastenv host grant, given once per host (OD-5, section 10). The testable
> claims RL-1 to RL-10 and the negative invariants N-1 to N-9 are stated once,
> in prd.md section 0.1. fastenv is redesigned, not patched, in the plan group
> `fastenv-design`. Sections 1 to 9 describe the pre-redesign architecture.
> Every privileged mechanism in them (Firecracker and KVM, `crun`, host
> overlayfs, eBPF, hard quota, and the CI manifest executor built on them) is
> redesign-pending (prd.md section 0.2), and core never requires it. Section
> 12 states the CI backend rule. Section 10 records the isolation decision
> (OD-5, option (c), the fastenv host grant), and
> [redesign-architecture.md](redesign-architecture.md) holds the redesign.
> Section 13 names the cargo feature `redesign-pending` that keeps the
> command-line-only modules out of the default build.

## 1. Overview

fastenv is a host/control-plane plus project-VM system. The host runs the
scheduler, Firecracker supervisor, secret broker, artifact validator, and
policy monitors. Each project gets one Firecracker microVM as the durable
security boundary. Inside that VM, agent work runs in `crun` containers.

The architecture is intentionally layered:

```text
Physical host
  - scheduler
  - Firecracker supervisor
  - image/cache service
  - artifact collector
  - host eBPF monitor
  - host cgroups / jailer / seccomp

Project microVM
  - one repo / tenant / project security domain
  - guest kernel
  - project filesystem
  - project-local package caches
  - project-local network policy
  - optional guest eBPF monitor

Agent container inside VM
  - crun
  - overlayfs CoW workspace
  - private mount and PID namespaces
  - restricted capabilities
  - per-agent workspace and temp/build dirs
```

The host does not execute project code directly.

The current codebase mirrors that split through an explicit boundary module:

- `HostControlPlane` names the host-side orchestration surface.
- `GuestRuntime` names the workspace-engine primitive surface that the host
  can delegate to while the project-VM split is still being carved out.
- The current CLI routes through `LocalHostControlPlane` and
  `LocalGuestRuntime` so the seam stays visible in code and tests instead of
  remaining implicit inside the command handlers.

---

## 2. Trust Boundaries

### Host boundary

Goal: a compromised project must not compromise the host or other projects.

Host responsibilities:

- schedule projects and agent runs
- start and stop Firecracker VMs
- broker secrets
- collect artifacts and patches
- enforce host-side policy and network attachment
- observe host-level behavior through eBPF

Host eBPF programs run in the host kernel. They watch the Firecracker/jailer
boundary, host files, host devices, and host network paths associated with the
project VM.

### Project boundary

Goal: one project VM contains one trust domain, such as a repo, tenant, or
other explicitly chosen grouping.

Project VM responsibilities:

- hold the guest kernel boundary
- maintain project-local caches
- apply project-level network policy
- optionally run guest eBPF for audit and policy

Guest eBPF programs run in the guest kernel. They observe and constrain
activity inside the project VM, including agent containers, without replacing
the VM boundary itself.

### Agent boundary

Goal: one agent should not corrupt another agent's workspace or runtime state.

Agent container responsibilities:

- isolate filesystem writes with overlayfs
- isolate the process tree
- apply per-agent resource controls
- keep temp and build directories separate

---

## 3. Filesystem Layout

The host should see only VM-level state, not live project workspaces.

Host-side layout:

```text
/var/lib/fastenv/vms/<project-id>/
  firecracker.sock
  kernel
  rootfs.img
  workspace.img
  logs/
  artifacts/
  state.json
```

Guest-side layout:

```text
/project/
  repo.git
  worktrees/
    <agent-id>/
  containers/
    <agent-id>/
      upper/
      work/
      merged/
  cache/
  artifacts/
```

The guest owns internal worktree, cache, and container layout. The host only
deals with the VM image, exported artifacts, and policy data.

---

## 4. Execution Model

### Project VM lifecycle

The project VM is long-lived relative to individual agent runs. It may be
warm-started or kept alive to amortize Firecracker boot cost within a trust
domain.

### Agent run lifecycle

An agent run starts by creating a `crun` container inside the VM, attaching an
overlayfs workspace, and applying resource limits. When the run ends, the
container is destroyed, but the project VM remains available for the next
agent.

### Output flow

Agent outputs should leave the VM through a controlled channel:

- patches
- logs
- test reports
- build artifacts

The host should validate or at least gate those outputs before merging or
publishing them.

---

## 5. Policy Model

### Network

Network policy is hierarchical:

- host decides whether a VM has network access at all
- project VM decides project-level access
- agent container may further restrict access for a run

Useful modes include:

- none
- package-mirror-only
- allowlist
- full-egress-audited

### Secrets

Secrets must be short-lived and scoped to the minimum necessary trust domain.
They should be injected on demand and never baked into base images or mounted
from host home directories.

### eBPF

Redesign-pending (prd.md section 0.2). Core fastenv loads no BPF program. If
eBPF is kept, it is an optional `fastenv-ext-*` tier that a project turns on
by name.

The optional extension is **unsupported, not approved**. Its incremental value,
toolchain cost, and host-authority prerequisites are recorded in the
[eBPF extension disposition](scout/ebpf-extension-disposition.md). Any
implementation requires an owning approved extension spec; core admission and
CI remain independent of BPF availability.

eBPF is a monitoring and policy layer, not the sandbox itself.

- host eBPF watches the Firecracker/jailer boundary and host resources
- guest eBPF watches agent behavior inside the VM

The two layers are intentionally separate:

- host eBPF is loaded by the host kernel and only sees host-side state
- guest eBPF is loaded by the guest kernel and only sees guest-side state

### Seccomp

Seccomp is a syscall-surface filter applied at **both** boundary layers as
defense-in-depth. It narrows the reachable kernel surface; it does not replace
the boundary it wraps (see §7).

- **VMM layer (host side).** Firecracker installs a built-in seccomp-bpf
  allowlist on the VMM process so that a guest-to-VMM escape (a device-emulation
  or vmexit bug) is contained before it reaches the host. This wraps the
  _hardware_ boundary, not the guest.
- **Agent layer (guest side).** Each `crun` container should carry a seccomp
  profile in its OCI `config.json` (`linux.seccomp`) to drop the exotic-syscall
  tail (`ptrace`, `bpf`, `keyctl`, `io_uring` setup, raw/packet sockets, etc.)
  that namespaces alone leave reachable inside the guest kernel.

Seccomp policy is hierarchical, mirroring the network model — each layer may
only **tighten** the layer above it, never loosen it:

- host baseline: a default profile applied to every guest VM and every agent
  container
- project VM: a project-level profile that may narrow the host baseline
- agent container: a per-run profile that may narrow further

**Current state.** The VMM-layer filter is live — Firecracker is spawned without
`--no-seccomp`, so its default VMM allowlist applies whenever a real VM boots
(`src/host_control_plane.rs`). The **agent-layer profile is not yet wired**:
`build_oci_config` in `src/exec.rs` emits `linux.{namespaces, resources}` only,
with no `linux.seccomp` field, and raw `crun` applies no default profile when
the field is absent — so agent containers currently run with their syscalls
**unconfined** by seccomp. Closing this is the target; the hierarchical resolver
above describes the intended end state, not the present one.

---

## 6. Cache Strategy

Caching should stay within the right trust domain:

- host global cache: templates, kernels, read-only mirror data
- project VM cache: project-local package caches and Git objects
- agent container cache: per-run temp and build outputs

Writable caches must not be shared across tenants. Shared read-only seeds are
acceptable when they do not weaken the trust boundary.

---

## 7. Security and Isolation Invariants

The architecture depends on these invariants:

- fastenv is ALWAYS rootless. The claims RL-1 to RL-10 and N-1 to N-9 in
  prd.md section 0.1 hold over every invariant below. The bullets that name
  Firecracker, `crun`, or eBPF are pre-redesign.
- Firecracker is the project boundary.
- `crun` is the agent boundary.
- eBPF observes and constrains, but does not replace the VM boundary.
- host and guest eBPF remain distinct kernel-local policy planes.
- seccomp narrows the syscall surface at both the VMM and agent layers, but
  wraps each boundary as defense-in-depth — it never replaces it. Per-layer
  seccomp policy may only tighten, never loosen, the layer above.
- The host never mounts a writable project workspace directly for untrusted
  code.
- Outputs leave the VM only through controlled export paths.
- Cross-tenant writable caches are disallowed.

---

## 8. Container Lifecycle

Decisions OD-1 to OD-4 are decided. Each is recorded in `migration-note.md`
under "Recorded Decisions": OD-1 boundary key, OD-2 workspace transfer, OD-3 VM
reuse, OD-4 cache seeding. Section 10 lists them.

### ContainerRuntime trait

The `ContainerRuntime` trait (defined in `src/container_runtime.rs`) is the
sole lifecycle boundary for OCI containers in fastenv. All callers go through
this trait — no direct subprocess or library calls exist outside the backend
implementations. This boundary enables:

1. Swapping backends for benchmarking without touching callers.
2. Mock implementations for unit tests.
3. Identical tracing spans regardless of backend.

```rust
pub trait ContainerRuntime: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn create(&self, fork_id: &str, bundle_dir: &Path) -> Result<()>;
    fn start(&self, fork_id: &str, bundle_dir: &Path) -> Result<i32>;
    fn delete(&self, fork_id: &str) -> Result<()>;
}
```

All implementations emit identical tracing span names and field keys:

| Span name          | Fields                                           |
| ------------------ | ------------------------------------------------ |
| `container.create` | `fork_id`, `backend`, `duration_ms`              |
| `container.start`  | `fork_id`, `backend`, `duration_ms`, `exit_code` |
| `container.delete` | `fork_id`, `backend`, `duration_ms`              |

### CrunBackend

`CrunBackend` (always available, no feature flag required) invokes the `crun`
OCI runtime as a subprocess. It is the pre-redesign default. It needs root-only
namespaces, so it is redesign-pending (prd.md section 0.2,
`fastenv-rootless-exec`).

- `create()`: validates that `config.json` is present in the bundle directory.
- `start()`: spawns `crun run --bundle <bundle_dir> <fork_id>` and returns the
  exit code.
- `delete()`: no-op — `crun run` handles its own cleanup. Emits the expected
  tracing span for parity.

### YoukiBackend

`YoukiBackend` (enabled by `--features youki`) calls the `libcontainer` Rust
crate in-process. `libcontainer` is the library that powers the `youki` binary.
No `youki` binary is required in PATH.

- `create()`: calls `libcontainer::container::builder::ContainerBuilder::new()`
  to create the container state on disk under `root_path/<fork_id>/`.
- `start()`: loads container state with `Container::load()` and calls
  `Container::start()` in-process.
- `delete()`: loads container state and calls `Container::delete()` in-process.
  Best-effort: logs a warning on failure.

### Benchmark design rationale

The purpose of the two-backend design is a valid crun-vs-youki latency
comparison. The comparison is only meaningful if subprocess overhead is isolated
to `CrunBackend` only. `CrunBackend` spawns a subprocess for every `start()`
call; `YoukiBackend` does not. By compiling `libcontainer` as an optional
dependency (`youki = ["dep:libcontainer"]` in `Cargo.toml`), the youki
execution path eliminates subprocess spawn cost and exec overhead. The measured
latency difference reflects pure OCI runtime overhead, not process spawn cost.

The benchmark suite in `benches/container_runtime.rs` and
`benches/e2e_runtime.rs` measures per-operation latency and full E2E path.
Results are written to `docs/benchmarks/container-runtime-comparison.json`.

---

## 9. Doctor

`doctor` is not in the shipped binary yet: it is behind the `redesign-pending`
feature (section 13). On a shipped binary, check the grant with
`fastenv probe` (exit 0 = the grant is in place).

`fastenv doctor` checks whether the host satisfies every prerequisite before
any `run`, `start`, or `build` command is attempted. It is designed to be the
first command a new operator runs. The user needs no admin step, but the host
needs one: the fastenv host grant (OD-5, prd.md section 0.1, RL-7). `doctor` runs the
same grant probe as `fastenv probe` and reports it; on a host without the
grant `doctor` prints the missing-grant refusal
([redesign-architecture.md](redesign-architecture.md) section 3). No required
check needs a user privilege or a device (prd.md N-2).

### Purpose

A missing kernel module, inaccessible device node, or absent binary causes
opaque runtime failures deep inside the VM lifecycle. `doctor` surfaces those
gaps early, in one place, with a clear pass / warn / fail verdict per check and
a non-zero exit code when any required check fails.

### Checks performed

Required checks, the rootless core:

| Key              | Required / Advisory | What is verified                                                                                                                                                            |
| ---------------- | ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `kernel_version` | Required            | Kernel version ≥ 5.10                                                                                                                                                       |
| `host_grant`     | Required            | The fastenv host grant is present: `fastenv-ns` runs the grant probe (userns, `uid_map`, mount, Landlock, seccomp). A missing grant fails with the section 3 refusal (OD-5) |
| `free_memory`    | Advisory            | Available memory ≥ configurable floor (default 512 MiB); emits `warn` not `fail`                                                                                            |

Classification. Each check is classified from prd.md section 0.2 and
[redesign-architecture.md](redesign-architecture.md): required by the rootless
core, required by a named optional tier, or not used by the current design.
A check for an optional tier is advisory: it reports `warn`, never `fail`, so
it cannot block a working host. No check describes a mechanism the design has
dropped, so none is removed. The `overlayfs` check is advisory: the fork
mounts overlayfs inside `fastenv-ns` when the kernel offers it (G-3), and
otherwise pays a full copy (H-9), so its absence slows a fork and blocks
nothing.

| Key                      | Classification                         | Status   | What is verified                                                                                                                                              |
| ------------------------ | -------------------------------------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `overlayfs`              | rootless core, performance only        | Advisory | `overlay` listed in `/proc/filesystems`                                                                                                                       |
| `kvm_device`             | tier fastenv-ext-vm only               | Advisory | `/dev/kvm` exists                                                                                                                                             |
| `cpu_virt_flag`          | tier fastenv-ext-vm only               | Advisory | `/proc/cpuinfo` contains `vmx` (Intel VT-x) or `svm` (AMD-V)                                                                                                  |
| `cpu_unrestricted_guest` | tier fastenv-ext-vm only               | Advisory | `unrestricted_guest` CPU flag present when `vmx` detected                                                                                                     |
| `cpu_ept`                | tier fastenv-ext-vm only               | Advisory | `ept` flag present when `vmx` detected                                                                                                                        |
| `cpu_vpid`               | tier fastenv-ext-vm only               | Advisory | `vpid` flag present when `vmx` detected                                                                                                                       |
| `firecracker_binary`     | tier fastenv-ext-vm only               | Advisory | Firecracker binary exists at the configured path and is executable                                                                                            |
| `dev_net_tun`            | tier fastenv-ext-vm only               | Advisory | `/dev/net/tun` exists                                                                                                                                         |
| `crun_binary`            | not used by the rootless core (`exec`) | Advisory | `crun` binary exists at the configured path and is executable. Kept advisory because the `exec` mechanism is still redesign-pending (`fastenv-rootless-exec`) |

The org VM profile needs no `/dev/net/tun`: its guest has no network interface
([ext-vm-design.md](ext-vm-design.md), "Host and guest transport"). Its `kvm_device` and
`firecracker_binary` checks classify the host, and two owner decisions in that design say who may
provision them. Nothing here grants either.

Warnings do not affect the exit code. The `kernel_version` floor of 5.10 is
unchanged. Overlayfs in a user namespace needs 5.11 (G-3), so the floor may
need to rise. That is left advisory in the handoff, not decided here.

### Output modes

Human-readable output (default) prints one line per check:

```
✓ [overlayfs] overlayfs support found in /proc/filesystems
⚠ [firecracker_binary] firecracker binary not found at /usr/local/bin/firecracker (optional: only the fastenv-ext VM tier needs it)
⚠ [free_memory] 256 MiB free memory available — below recommended 512 MiB floor
```

Pass `--json` for machine-readable output (a `checks` array with `key`,
`status`, and `message` fields). Exit code is 0 when all required checks pass;
1 when one or more required checks fail, except a missing host grant, which
exits 3 to match `fastenv probe` ([redesign-architecture.md](redesign-architecture.md) section 3).

### Implementation

`crates/fastenv/src/doctor.rs` — `DoctorEnv` holds all injectable filesystem
and binary paths so the full check suite runs under unit tests without root, KVM
hardware, or real binaries. `build_report()` assembles the `DoctorReport`;
`run()` and `run_json()` print it and return the exit code.

---

## 10. Open Decisions

### OD-1 - Boundary key

**Status: decided** on 20 October 2026. See `migration-note.md`, section "OD-1".

Should the project VM be keyed by repo, tenant, organization, user, or some
explicit combination? The answer depends on the operator's trust model, and
the platform should allow the boundary to be chosen deliberately.

### OD-2 - Workspace transfer

**Status: decided** on 20 October 2026. See `migration-note.md`, section "OD-2".

Should a project use copy-in/copy-out by default, or a shared filesystem when
the project is trusted? The safe default is copy-in/copy-out or a project-local
disk image, with shared filesystem only for explicitly trusted domains.

### OD-3 - VM reuse

**Status: decided** on 20 October 2026. See `migration-note.md`, section "OD-3".

How aggressively should the scheduler reuse warm project VMs? Reuse improves
latency, but the reuse policy must not blur trust domains.

### OD-4 - Cache seeding

**Status: decided** on 20 October 2026. See `migration-note.md`, section "OD-4".

Which caches can be seeded host-side as read-only inputs, and which must remain
project-local? The rule should be conservative: seed only data that does not
create writable cross-tenant sharing.

### OD-5 - Isolation strength

Decided 19 October 2026, option (c): an admin grant given once by an operator
per host. Recorded by the coordinator from the owner's answers, in prd.md
section 0. The owner rejected option (a), a confinement tier of Landlock,
seccomp, and a delegated cgroup alone, as not enough. Option (b), a namespace
tier with a named degraded mode, is not chosen.

- The operator step is the fastenv host grant: a root-owned, non-setuid
  launcher `fastenv-ns` at `/usr/local/libexec/fastenv/fastenv-ns`, plus an
  AppArmor profile for that path that allows `userns`.
- It lets that binary alone create a user namespace and hold capabilities
  inside it. With that, fastenv builds mount, PID, network, IPC, and UTS
  namespaces for each job.
- On a host without the grant, fastenv refuses by name. There is no weaker
  mode.

[redesign-architecture.md](redesign-architecture.md) holds the design that
follows from this decision.

## 11. Deployment Tier (issue #662)

> Status: **IMPLEMENTED.** The dev-scout no-op seam (#663) is now a real
> supervisor (#662) that starts, health-checks, supervises, and stops
> long-lived workloads from a `FastenvManifest` — with no `kubectl`, Docker
> daemon, k3d, kube-proxy, or CoreDNS. `NoopSupervisor` is retained only for
> dry-run/parity callers.

### Motivation

Sections 1–10 describe the **CI inner-loop / ephemeral-workspace** tier:
short-lived agent containers forked from base snapshots (`build-base`, `fork`,
`exec`, `discard`, …). There is a separate, additional tier: a **deployment
runtime** that runs **long-lived application + Postgres workloads** from a
manifest, so Superfield can dogfood fastenv as its own deployment container
engine with no `kubectl` and no Docker daemon (the dogfooding goal tracked by
issue #660 criterion 4).

### The runtime

1. **`fastenv up --manifest <path> [--health-gate] [--health-timeout-secs N]`** —
   the deployment-tier CLI entrypoint (`crates/fastenv/src/main.rs`,
   `Commands::Up`). It deserializes a `FastenvManifest` and drives
   `FastenvSupervisor`. With `--health-gate` it blocks until every workload
   reports `Healthy` (or times out) — the path the
   `init -> deploy-env -> health gate` flow drives on the fastenv backend.
   Routed through `CommandBoundary::DeploymentTier` in `src/parity_check.rs`
   (distinct from the `GuestRuntime` / `HostControlPlane` boundaries).

2. **`deployment::ManifestSupervisor`** (`crates/fastenv/src/deployment.rs`) — a
   trait with `apply` / `health` / `down`. The real impl is `FastenvSupervisor`;
   `NoopSupervisor` is retained for dry-run/parity callers.

3. **`deployment::WorkloadLauncher`** — the host-process backend behind the
   supervisor. It keeps `FastenvSupervisor` host-agnostic and unit-testable:
   `HostProcessLauncher` runs each workload as a host child process (default
   production backend); tests use a recording launcher. **Launchers MUST NOT
   shell out to kubectl/k3d/docker** — the deployment tier runs workloads on the
   fastenv backend directly. Richer launchers can back the same trait with the
   container runtime (§ Container Lifecycle) or the VM boundary.

`FastenvSupervisor` starts workloads in dependency order (stateful workloads —
Postgres — before stateless app workloads), reports per-workload `HealthStatus`
via each workload's `HealthProbe`, and on `down` stops in reverse order (app
before Postgres). `apply` is idempotent (already-running workloads are skipped)
and validates the manifest (non-empty name/image, no duplicate names) before
starting anything.

### FastenvManifest consumer contract

`deployment::FastenvManifest` (Rust) is the only definition of the
**engine-agnostic** wire shape. The TypeScript emitter that translated
Kubernetes manifests into this spec was deleted with the `packages/*` tree. The
`Workload` fields the supervisor reads: `name`, `image`, `command`, `env`,
`stateful`, and an optional `health` probe.

| Concept (k8s / compose)            | fastenv deployment-tier equivalent                               |
| ---------------------------------- | ---------------------------------------------------------------- |
| Deployment / Pod / compose service | `Workload` (long-lived process under the manifest supervisor)    |
| Service + cluster DNS (kube-proxy) | in-process service registry + host-local addressing (no CoreDNS) |
| readiness / liveness probe         | `HealthProbe` consumed by the `doctor` readiness surface         |
| StatefulSet (Postgres)             | `Workload` with `stateful: true` (start-before / stop-after app) |

### Deploy path

fastenv is the only deploy backend. There is no k3s backend. The TypeScript
selector that offered one was deleted with the `packages/*` tree. A deploy runs
`fastenv doctor` to provision. Then it runs `fastenv up --manifest …
--health-gate` to deploy and wait for readiness. It runs no kubectl, k3d, or
docker command (issue #660 criterion 4).

### Open questions / future work

- **Persistent volumes.** `HostProcessLauncher` runs the workload's `command`
  directly; durable Postgres data volumes and clean-shutdown durability across
  restarts are owned by a container-runtime-backed launcher (follow-up).
- **Service discovery.** Host-local addressing + an in-process registry replaces
  cluster DNS; workloads that hard-code `*.svc.cluster.local` names still need a
  resolution shim (follow-up).

See `crates/fastenv/src/deployment.rs` for the supervisor + launcher and
`docs/technical-requirements.md` for the broader deployment requirements.

## 12. CI Isolation Backend

Owner decision, 14 October 2026 (prd.md section 0). Docker and fastenv are
mutually exclusive CI isolation backends. A project selects exactly one of
them. Selecting both is a configuration error. It fails loudly, with a message
that names both backends and the setting that selects them. The run record
names the one backend used, and the isolation tier that ran (RL-10). Docker is
the CI focus now. The interface fastenv shares with the docker backend is
designed by `fastenv-redesign-architecture`.

**Images.** fastenv pulls OCI images by digest from the node registry that
flowd optionally hosts, through its loopback host listener (`127.0.0.1:5005` by
default). The version 1 server pulls from whatever loopback registry its operator
file names, including one a `layout` is pushed to
([service-seam.md](service-seam.md), "The node registry pull, as implemented"). The docker backend reaches the same store. The registry is pull-only
and digest-only, keeps upstream repository paths, and is off unless flowd's
node config has an `oci_registry:` section. The redesign says what fastenv does
when it is off.

## 13. The redesign-pending feature

Owner rule, 14 November 2026: exclude from default builds and tests, never delete code. The FLAG row for FastEnv in [docs/engineering-strategy.md](../../../docs/engineering-strategy.md) section 8, "Orphan code decisions", applies it here (`fastenv-cli-only-modules-behind-cargo-feature`).

**What the feature holds.** The cargo feature `redesign-pending` of `crates/fastenv` is off by default. It holds 27 of the 28 modules that only the `fastenv` command line or tests reach (review chapter 6, `docs/code-reviews/20261111-2007-fable/06-fastenv-ccsd.md:49`). They are `fork`, `exec`, `diff`, `du`, `discard`, `gc`, `boundary`, `bench`, `doctor`, `ci_executor`, `ci_import`, `ci_gate`, `deployment`, `container_runtime`, `host_control_plane`, `host_ebpf`, `guest_ebpf`, `guest_harness`, `registry`, `build_base`, `export_patch`, `mount_path`, `parity_check` (declared in `src/main.rs`), `e2e_smoke`, `privileged_harness`, `security_regression` and `efficiency`. It also holds the version 0 socket that serves fork, exec, diff and du (`src/service/v0.rs`), the exec span that wraps `exec` (`src/telemetry/exec_span.rs`), and every `fastenv` verb over these modules. Sections 1 to 9 and 11 above describe this code.

**Its consumer.** Stage 4 item 2 still names `fork`, `exec`, `diff` and `du` for a service seam Platform calls, milestone M6. The [PRD](prd.md) calls these mechanisms redesign-pending (section 0.2). That consumer turns the feature on. Until then no default build compiles them.

**clap, and the package of the programs** (`fastenv-cli-own-package-no-clap-in-library`). The library links no clap. clap is an optional dependency that this feature turns on. Cargo has no per-target dependencies, so the default `fastenv` program and `fastenv-throwaway` are a package of their own, `crates/fastenv-cli`, which builds the same `src/main.rs`. Build them with `cargo build -p fastenv-cli`. The `fastenv` bin of `crates/fastenv` is the full program and requires the feature. The tests that start the default program build it through `tests/support/fastenv_bin.rs`. `crates/fastenv-cli/tests/cli_surface.rs` holds its help and usage errors to the recorded bytes, and `tests/library_has_no_clap.rs` holds the library tree.

**What stays in the default build.** The live version 1 server, and every crate that links fastenv (`melt-runtime`, `melt-quic`, `melt-cli`, `ccsd-core`), build with default features only. `cargo tree -e features -i fastenv --workspace` shows no dependent that turns `redesign-pending` on. The default `fastenv` binary keeps `serve`, `watchdog`, `issue-watcher-token`, `probe` and `lint-manifest`. Its `serve` has no version 0 socket, so it needs `--wire-socket` and `--wire-config`. The items the default build borrowed from gated modules moved into default modules, and the gated modules re-export them:

| Item                                                                                                     | Was in                                | Now in                                               |
| -------------------------------------------------------------------------------------------------------- | ------------------------------------- | ---------------------------------------------------- |
| `QuotaMode`                                                                                              | `registry`                            | `quota`                                              |
| `walk_upper_bytes`, `walk_upper_stats`                                                                   | `du`                                  | `quota`                                              |
| The static manifest gate (`run_lint`, `StaticManifestGate`, `GateRule`, `GateViolation`, `ManifestGate`) | `ci_gate`                             | `manifest_lint`                                      |
| The exec span record (`record_exec`)                                                                     | `telemetry`, typed on `exec::Outcome` | `telemetry`, typed on its exit code, error and usage |

`manifest` and `manifest_lint` stay in the default build, because the fast gate runs `fastenv lint-manifest` ("fastenv manifest gate" in `scripts/ci-gates.sh`). `launcher::health` defines its own probe kinds and states and imports nothing from `deployment`. No default-build file imports a gated module.

**Where it is built and tested.** The `fast` clippy and the `ci` package run use default features, so they leave the feature out. The step "fastenv redesign-pending feature" of `scripts/ci-gates.sh full` lints and tests fastenv with the feature on. Tests that need it say so: `tests/gha_adapter.rs`, `tests/service_seam.rs` and the benches `container_runtime` and `fork_latency` declare `required-features`. Mixed test files mark the tests that need it with `#[cfg(feature = "redesign-pending")]`.
