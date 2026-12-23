# CI isolation backends: docker vs fastenv (scout)

Status: survey only (`ci-fastenv-backend-scout`). No adapter exists and none
is proposed by this note. Line references are to the trees as read on
2026-10-13: fastenv at `1febada` (`../fastenv`), forgectl at the branch
point of this feature.

## Question

forgectl confines CI commands and agent sandboxes only through docker. Could
fastenv (overlayfs copy-on-write forks run with crun) take either role, what
would it save per run, and what does it lack?

## How forgectl uses docker today

- One spawn point. `forge_sandbox::docker_argv_with_lifecycle_in`
  (`crates/sandbox/src/lib.rs:497`) builds the whole `docker run` argv: `-v`
  per volume (`:520`), `-w` (`:523`), network policy, then the run label last
  (`:696-698`) so an operator label cannot hide it. Egress allow-lists add
  `forge.egress-allow` as a label (`:1145`).
- Cleanup is by label. Flowd reconcile removes containers carrying
  `flowd.run` AND this daemon's `flowd.instance`
  (`crates/flowd/src/reconcile.rs:3-12`), with `docker rm -f -v`
  (`reconcile.rs:586`, `:674`, `:796`). Cost accounting uses
  `forgectl.cost.run` (`crates/sandbox/src/lib.rs:1489`, test).
- Caches are host bind mounts. `prepare_mounts` (`crates/core/src/cache.rs:594`)
  turns `ci.cache` into `-v host:container` flags and creates the host
  directories; module doc at `cache.rs:1-12`. Image `VOLUME` paths get
  ephemeral cover mounts (`cache.rs:41-61`, `ci-volumes-disposed-and-deduped`).
- The CI image comes from `ci.image` (`.forgectl.yaml:23`,
  `dockerfile:ci/Dockerfile:.`).

## What fastenv does (cited)

CLI (`../fastenv/src/main.rs`):

- Data root defaults to `/var/lib/fastenv` (`main.rs:23-25`).
- `build-base <dir> --name <n>` (`:34-40`), `fork --base --name [--quota]`
  (`:42-55`), `discard <fork>` (`:57-60`), `exec <fork> -- cmd`
  with `--crun-path` default `/usr/bin/crun`, `--cpu`, `--memory`, `--network`
  (`:62-80`), plus `diff`, `du`, `export-patch`, `gc`, `bench`
  (`:82-142`), and deprecated `mount-path`/`unmount` (`:114-123`).
- There is no list or prune command (an earlier draft of this note claimed
  both; `main.rs:32-143` has neither).

Mechanism:

- Copy-on-write is overlayfs only. `fork_base` mounts
  `lowerdir=<base lower>[:cache lowers],upperdir,workdir` onto `merged`
  (`src/fork.rs:108-131`). No reflink, no btrfs. It needs `CAP_SYS_ADMIN`
  (`fork.rs:69`).
- Quota is hard only on a prjquota filesystem, otherwise soft and warn-only
  (`fork.rs:66-67`, `:146-165`; `main.rs:49-52`).
- Discard does `umount2(MNT_DETACH)` then deletes `upper/` and `work/`
  (`src/discard.rs:10-11`, `:47-90`). Base layers are untouched
  (`discard.rs` test at `:253`).
- Exec writes an OCI `config.json` rooted at the fork's `merged` directory
  and spawns `crun` as a direct child, propagating its exit code
  (`src/exec.rs:14-16`, `:233`, `:403`). Its only mounts are `/proc`, `/dev`
  (tmpfs) and `/sys` read-only (`exec.rs:530-558`). `ExecOptions` has no
  field for host bind mounts (`exec.rs:42-49`, `main.rs:180-186`).
- Network modes: host (shares the caller's netns), none, package-mirror-only,
  allowlist, audited-egress (`exec.rs:65-82`). Non-host modes add a private
  netns and set annotations (`exec.rs:424-475`). The annotations are
  declarations; whether anything enforces allowlist or mirror modes was not
  verified here.
- The CLI path is the local guest runtime: `LocalGuestRuntime::run_exec`
  calls `exec::run_exec` directly (`src/boundary.rs:60-87`). No VM is
  started by `exec`.

## docs/migration-note.md overstates a VM path (verified)

`../fastenv/docs/migration-note.md:19-22` says "Every agent run goes through
a project VM boundary" and the table at `:39-51` describes `build-base` as
creating a snapshot "inside the project VM". The CLI does not do that:
`main.rs:157-158` builds `LocalHostControlPlane` and takes its guest, and
`boundary.rs:79-87` runs crun on the host. The implementation plan agrees:
the Firecracker supervisor, host eBPF loader and the cutover checklist are
all unchecked (`docs/implementation-plan.md:81`, `:88`, `:130-132`,
`:158-170`). The `--network` help text ("inside the VM", `main.rs:77`) has
the same problem. Treat fastenv today as a host-side crun container with an
overlayfs root, not a VM boundary.

## Measurement

Node: this node (uid 1003, no sudo used), kernel 6.8.0-146, `/dev/kvm`
present. Same trivial command (`/bin/true`).

Docker, CI image `ghcr.io/superfield-ai/ci-runner:latest` (2.12 GB image),
`docker run --rm <image> /bin/true`, three runs, after the volume-leak fix
landed (`c82ec95`):

| Run | Wall |
|---|---|
| 1 (cold-ish) | 0.93 s |
| 2 | 0.53 s |
| 3 | 0.49 s |

Per-run disk: the container list size in `docker system df` stayed at
2.56 MB across the runs (no measurable writable-layer or volume growth for
`/bin/true`). The 2.12 GB image is shared by every run.

fastenv, built from `../fastenv` with
`CARGO_TARGET_DIR=<scratch> cargo build --release --bin fastenv` (12 s, nothing
installed), data root in scratch. That command predates the split of the programs: `build-base` and `fork` are `redesign-pending` verbs, so today it is `cargo build --release -p fastenv --features redesign-pending --bin fastenv`:

- `fastenv --root <scratch> build-base <empty dir> --name b1`: succeeded
  (`elapsed_ms` 0, registry written, 64 KiB root).
- `fastenv --root <scratch> fork --base b1 --name f1`: refused, exact text:
  `Error: overlayfs mount failed for fork 'f1': Operation not permitted (os error 1) (errno 1)`
  (process capabilities `CapEff: 0000000000000000`; `unshare -m` also fails
  with `Operation not permitted`).
- `fastenv exec f1 -- /bin/true`: `Error: exec: fork not found: f1`
  (consequence of the refused fork). `/usr/bin/crun` is also absent on this
  node.

Result: fastenv cannot run the command here as an unprivileged user. No
time or disk number exists for the fastenv side. The docker side is only a
`/bin/true` floor, so a real compile-sized comparison is still open (see
candidate features).

## Fit

| Concern | docker today | fastenv today |
|---|---|---|
| Spawn | one argv builder (`sandbox/src/lib.rs:497`) | CLI or crate, needs root-ish caps and crun |
| Host cache bind mounts | `-v` (`cache.rs:594`) | none; only proc/dev/sys (`exec.rs:530-558`). Read-only cache lowers exist at fork time (`fork.rs:110-114`) but are not a writable shared cache |
| Cleanup and attribution | labels plus `docker rm -f -v` | none; registry holds forks, no run id, instance or cost field known to flowd |
| Image | Dockerfile or registry image | a directory tree packaged by `build-base`; no OCI image pull or Dockerfile build path found in `main.rs` |
| Disk per run | image shared, writable layer plus volumes (leak fixed) | upper dir only, deleted on discard (`discard.rs:78-89`) |
| Isolation | namespaces, cgroups, seccomp, network policy | crun namespaces; VM boundary designed, not wired |
| Privilege | docker group | `CAP_SYS_ADMIN` and crun |

## Recommendation

Hold. Do not add a fastenv backend now. Reasons, in order of weight:

1. It cannot run unprivileged here, so the promised disk and time win is
   unmeasured.
2. It cannot bind host cache directories, and forgectl's CI cost control
   (partitioned caches, content-addressed rustc cache) rests on them.
3. flowd has no handle to find or reap a fork after a crash.
4. Its VM story is unbuilt, so it adds no isolation over docker today.

Revisit when a privileged measurement shows a win and fastenv grows a bind
mount option. The cheap next step is the measurement, not code.

## What fastenv still lacks for this role

- Host bind mounts into the container (cache partitions, workspace).
- Run labels or metadata for reconcile and cost attribution.
- Unprivileged operation (rootless overlayfs or a helper).
- Image ingestion from the CI image (`dockerfile:` or registry).
- A list command for forks (registry exists, no CLI).
- Verified enforcement of non-host network modes.
- The Firecracker boundary its own docs describe.

## Open questions

- What is the real per-run disk and wall-time difference for a cold and warm
  `cargo test` run on a privileged host?
- Can the CI image be exported to a directory (`docker export`) and used as
  a base without losing needed behaviour (users, VOLUME paths, env)?
- Is a root helper acceptable on a node whose flowd already runs unprivileged
  (`ctl-flowd-legacy-uid-no-push` shows credential splitting matters)?
- Where would run-to-fork mapping live so reconcile survives a flowd crash?
- Does fastenv count as satisfying the confinement contract in
  `universal-isolation.md` when its network modes are annotations only?

## Candidate features

- `ci-fastenv-privileged-measurement`: run the same `cargo test` slice via
  docker and fastenv on a node with crun and `CAP_SYS_ADMIN`, record disk and
  wall time.
- `sandbox-backend-seam`: put docker behind a backend trait in
  `forge_sandbox` so a second backend is a type, not a fork of the argv
  builder.
- `sandbox-backend-run-registry`: a backend-neutral record of live runs
  (run id, instance, cost label) that reconcile reads instead of docker labels.
- `fastenv-host-bind-mounts`: upstream request, a bind mount option on
  `fastenv exec` for cache partitions.
- `fastenv-ci-image-base`: export the CI image into a fastenv base and prove
  parity with the docker run.
- `fastenv-migration-note-correction`: upstream fix of the VM overstatement
  in `docs/migration-note.md` and the `--network` help text.
