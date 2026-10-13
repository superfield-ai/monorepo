# CI isolation backends: docker vs fastenv (scout)

## Summary
Evaluate whether fastenv can replace or augment docker for `forgectl` CI and agent sandboxes. This is a scout (not an implementation). 

## Current state
- CI: runs in docker via flowd + `forge_sandbox` (crates/sandbox). Cache partitions bind-mounted from host (`.forgectl.yaml` cache entries). 
- Sandbox spawn: `forge_sandbox::docker_argv_with_lifecycle_in` constructs docker run with labels `flowd.run`, `flowd.instance`, `forgectl.cost.run`. 
- Reconcile: flowd finds/collects containers by those labels (see reconcile logic in flowd).
- CI volumes: anonymous volumes previously leaked; `ci-volumes-disposed-and-deduped` addresses that.

## fastenv capability survey (from ../fastenv)
From `../fastenv/src/main.rs`, `boundary.rs`, `fork.rs`, `discard.rs`, `exec.rs`, `docs/implementation-plan.md`:

- Build a base image from a directory: `fastenv build-base <dir> <name>` 
- Fork a fresh runtime from a base (copy-on-write overlayfs): `fastenv fork --quota <base> <fork-id>` 
  - Uses overlayfs only: `base/lower`, `fork/upper`, `fork/work`, `fork/merged` (no reflink/btrfs). 
- Discard a fork: `fastenv discard <fork-id>` (unmounts with MNT_DETACH, deletes upper/work). 
- Execute a command in a fork: `fastenv exec <fork-id> -- <cmd>...` with flags `--cpu`, `--memory`, `--network` (namespaces/limits), `--crun-path`, etc.
- Utilities: `diff`, `du`, `export-patch`, `gc`, `list`, `prune`.

Constraints noted:
- Overlayfs-only COW; no reflink/btrfs. 
- Network isolation configurable via `--network`; needs crun and appropriate permissions. 
- Root/data dir configurable (default `/var/lib/fastenv`).

## Fit vs docker
| Concern | docker | fastenv | Notes |
|---|---|---|---|
| Cache bind mounts | native (-v host:container) | need to expose host paths into merged root or use volumes; overlayfs is per-fork | for `.forgectl.yaml` cache dirs (cargo registry/git, rustc store) bind mounts are straightforward with docker; fastenv forks are isolated roots |
| CI command execution | full container image | runs inside fork of a base image | base built from filesystem (build-base). Can replicate CI image contents. |
| Labeling/observability | labels on containers; reconcile by labels | no container labels; need different discovery/cleanup strategy | flowd reconcile searches docker containers by labels `flowd.run/instance/forgectl.cost.run`. Moving to fastenv requires tracking forks (by id, pid, run metadata) elsewhere. |
| Lifecycle | start/stop/rm with lifecycle | fork → exec → discard; no long-lived container daemon object in same way | lifecycle hooks map cleanly (discard on exit). |
| Disk | layers + volumes; anonymous volumes leak fixed by ci-volumes-disposed-and-deduped | overlayfs upper/work per fork; discard cleans up | likely less overhead if many short runs; measurement needed. |
| Security/isolation | namespaces+cgroups+seccomp; VM boundary not default | namespaces+cgroups; docs mention Firecracker in design context but CLI uses overlayfs+crun paths; no VM by default | treat as process/container-level isolation similar to crun; not a VM boundary unless explicitly configured. |
| Permissions | docker daemon access | needs CAP_SYS_ADMIN for mount/overlayfs, crun, access to data dir | may require root or specific caps; check node constraints. |

## Recommendation
**Hold** for now. fastenv is plausible for CI/sandbox isolation but not a drop-in replacement:
1. `forge_sandbox` and flowd's reconcile/labeling model assume docker containers. Adapting requires new backend abstraction (not just CLI swap).
2. Cache mount strategy differs: docker bind mounts work across runs; fastenv's merged root is per-fork. Need to preserve host cache dirs.
3. Discovery: no label-based container listing. Need to track run→fork mapping (e.g. in plan/state or a fastenv metadata index).
4. Node constraints: overlayfs + CAP_SYS_ADMIN + crun required; may not be available everywhere.
5. The docker anonymous-volume leak is fixed; measure disk/time after that baseline.

## Open questions
- Can fastenv exec bind-mount host cache dirs into the fork's merged view? 
- How to track lifecycle/cost attribution (replacement for docker labels + container IDs)?
- What is actual disk/time win per CI run vs docker on this node? Measure with same CI command.
- Does fastenv satisfy the "universal isolation" contract in docs/technical/universal-isolation.md?
- Migration path: introduce backend enum in forge_sandbox + config (`ci.backend`, `sandbox.backend`) and keep docker default.

