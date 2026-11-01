# Migration Note: Project VM Cutover (pre-redesign record)

> **Owner decisions, 14 October 2026.** fastenv is ALWAYS rootless, and it is
> redesigned in the plan group `fastenv-design` ([prd.md](prd.md) section 0).
> This note records the shipped pre-redesign state. The Firecracker, `crun`,
> overlayfs, and eBPF mechanisms it describes are redesign-pending (prd.md
> section 0.2).
>
> **The approved VM model is the org VM.** The Firecracker VM is an optional
> `fastenv-ext-vm` tier keyed per organization, one VM per org
> ([ext-vm-design.md](ext-vm-design.md); `docs/engineering-strategy.md`, 23
> October 2026). Where this note says "project VM" it names the pre-redesign
> per-project design and the shipped smoke path (`host_control_plane.rs`,
> `guest_harness.rs`), not the target. The org VM tier is unsupported, and
> Platform refuses multi-org hosting by name until `platform-org-vm-acceptance`
> observes real org VMs (`platform/docs/architecture.md`, "Org VM acceptance").

## Summary

This note documents the cutover from the legacy host-side execution model to
the project VM architecture described in `docs/architecture.md`. The Rust
implementation is now the canonical code path. The Go prototype is deprecated
and no longer part of the supported product surface.

## What Changed

### Architecture

The product now runs on a two-layer host/guest split:

- **Host control plane** — schedules projects, manages Firecracker microVMs,
  brokers secrets, collects artifacts, and enforces host-side eBPF policy.
- **Guest runtime** — runs `crun` containers inside each project VM, manages
  per-agent overlayfs workspaces, and applies guest-kernel eBPF policy.

In that design the host no longer executed project code directly, and every
agent run went through a project VM boundary. The approved model replaces the
project VM with the optional org VM tier.

### Boundary surface

All CLI commands now route through the explicit host/guest boundary introduced
in `src/boundary.rs`:

- `HostControlPlane` — host-side orchestration (VM lifecycle, secrets,
  artifacts, network policy, host eBPF).
- `GuestRuntime` — workspace-engine operations (build-base, fork, exec, diff,
  du, export-patch, gc, bench).

Code that called workspace modules directly should be updated to go through
`LocalHostControlPlane::new().guest()` or the `GuestRuntime` trait.

### Supported command set after cutover

The following commands were supported through the pre-redesign project VM design:

| Command        | Boundary     | Notes                                                    |
| -------------- | ------------ | -------------------------------------------------------- |
| `build-base`   | GuestRuntime | Creates a read-only base snapshot inside the project VM  |
| `fork`         | GuestRuntime | Creates a writable CoW workspace layer for an agent      |
| `discard`      | GuestRuntime | Releases a fork's snapshot resources and registry entry  |
| `exec`         | GuestRuntime | Launches a crun container with network mode and limits   |
| `diff`         | GuestRuntime | Shows changes in a fork's upper overlayfs layer          |
| `du`           | GuestRuntime | Reports disk usage of a fork's upper layer               |
| `export-patch` | GuestRuntime | Exports fork changes as a tar archive                    |
| `gc`           | GuestRuntime | Collects stale forks and snapshots within the project VM |
| `bench`        | GuestRuntime | Measures Firecracker boot and container startup latency  |

### Deprecated commands

The following commands are deprecated and retained only for migration
compatibility. They emit a warning log when used and will be removed in a
future release:

| Command      | Reason for deprecation                                         |
| ------------ | -------------------------------------------------------------- |
| `mount-path` | Exposes host-side mount paths directly; use the guest boundary |
| `unmount`    | Direct unmount entrypoint; use the guest boundary instead      |

## What Was Removed

### Go prototype

The Go prototype (`cmd/` and `internal/`) has been deprecated. The supported
product behaviors are now covered by the Rust implementation through the
explicit host/guest boundary. Operators and contributors should use the Rust
binary (`fastenv`) instead.

### Legacy host-side paths

The following legacy paths no longer form part of the product contract:

- Containerd client, snapshotter, shim, and gRPC assumptions.
- Host-mounted writable workspace exposure for untrusted projects.
- CLI flags that encoded the old host snapshotter model
  (`--containerdSocket`, `--containerdNamespace`, `--snapshotter`).
- Host-side exec flows that assumed the host kernel directly ran project
  commands.
- Any code path that treated the host overlayfs mount as the durable project
  boundary.

## Parity Verification

The `src/parity_check.rs` module provides the normative parity table and tests
that must pass before any future cutover or removal step:

- `parity_table_covers_all_cli_subcommands` — confirms the table matches the CLI exactly.
- `supported_commands_route_through_guest_runtime_boundary` — confirms every
  supported command goes through the boundary trait.
- `guest_runtime_surface_covers_supported_command_set` — exercises all methods
  through the boundary so a missing impl is caught at compile time.
- `host_control_plane_covers_project_vm_lifecycle` — confirms the host
  supervisor can provision, transition, and query a project VM.
- `no_parity_gaps_in_table` — confirms every table entry has a migration note.
- `supported_command_count_matches_phase1_set` — confirms the supported set
  matches the Phase 1 spec from `docs/implementation-plan.md`.

All six tests must pass (`cargo test parity`) before removing any legacy path
or treating the guest runtime as the canonical production surface.

## For Operators

If you are running the legacy Go-based fastenv:

1. Stop the Go binary.
2. Install the Rust binary (`cargo build --release`).
3. Replace `fastenv` invocations in your scripts. The subcommand names are
   identical for the supported set (build-base, fork, exec, diff, du,
   export-patch, gc, bench).
4. Replace any use of `mount-path` or `unmount` with the appropriate guest
   boundary call. These commands still work but emit deprecation warnings.
5. Remove any CLI flags that referenced containerd or the old snapshotter
   model — they are no longer accepted.

## For Contributors

- The canonical implementation is Rust. New features go into `src/`.
- The host/guest boundary is the primary seam. Keep host and guest operations
  on their respective sides.
- The parity table in `src/parity_check.rs` must be updated whenever a CLI
  subcommand is added or removed.
- See `docs/architecture.md` for the full trust model and invariants.
- See `docs/implementation-plan.md` Phase 6 for the remaining cutover checklist.

## Recorded Decisions

These decisions close the open decisions in `architecture.md` section 10.

### OD-1 - Boundary key

**Choice:** One Platform project is one repository inside one tenant. The key is
the pair (tenant, repository). It is never wider than a tenant. An operator may
choose a narrower key. A project VM or sandbox holds exactly one key.

Settled on 20 October 2026. The owner authorised settling this decision from canon.

The optional `fastenv-ext-vm` tier is keyed per org (the tenant), the widest key this choice
allows. Its design, with two open owner decisions, is [ext-vm-design.md](ext-vm-design.md). The
per-project Firecracker smoke path described in this note is unchanged by that design. `fastenv-ext-vm-per-org` added the org lifecycle and the guest control channel in `org_vm.rs` and `org_vm_guest.rs`, proven only against a stand-in VMM; `host_control_plane.rs` and `guest_harness.rs` are still unchanged (ext-vm-design.md, section 7). `platform-org-vm-acceptance` ran the two-org drill on 1 November 2026 at the fixture tier against that stand-in, and recorded the gate closed: no real VM per org was observed, and no provider lists the profile (`platform/docs/architecture.md`, "Org VM acceptance").

**Rests on:**

- `prd.md` section 1: "Project VM contains one repo, tenant, or other security domain."
- `prd.md` section 4.1: the project boundary is chosen at the "smallest trust domain".
- `prd.md` section 6 (non-goal): "One giant VM shared by all projects".
- `docs/engineering-strategy.md` Stage 4 exit: an isolated task "cannot reach another project".

### OD-2 - Workspace transfer

**Choice:** Copy-in and copy-out, or a project-local disk image, is the default.
A shared filesystem is allowed only for a domain the operator marks explicitly
trusted.

Settled on 20 October 2026. The owner authorised settling this decision from canon.

**Rests on:**

- `architecture.md` section 10 OD-2: "The safe default is copy-in/copy-out or a project-local disk image, with shared filesystem only for explicitly trusted domains."
- `prd.md` section 3: "Writable sharing across tenants is prohibited."

### OD-3 - VM reuse

**Choice:** A warm environment is reused only for work under the same boundary
key. It is never reused across keys.

Settled on 20 October 2026. The owner authorised settling this decision from canon.

**Rests on:**

- `architecture.md` section 10 OD-3: "the reuse policy must not blur trust domains."
- `prd.md` section 5: "prewarming or reuse within the same trust domain".

### OD-4 - Cache seeding

**Choice:** Only host-side, read-only inputs are seeded. Anything writable stays
project-local. No cache is shared writable across tenants.

Settled on 20 October 2026. The owner authorised settling this decision from canon.

**Rests on:**

- `architecture.md` section 10 OD-4: "seed only data that does not create writable cross-tenant sharing."
- `prd.md` section 6 (non-goal): "Shared writable caches across tenants".
