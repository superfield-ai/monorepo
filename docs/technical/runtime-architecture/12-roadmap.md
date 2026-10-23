# 12. Roadmap

## Order of work, keeping every current test green

1. **`fastenv::Backend` trait in the fastenv library, and the melt link.** Add the trait, the `Docker` backend behind the `docker` feature, and the conformance suite. `scripts/product-deps.toml` gains melt to fastenv. `melt-runtime` links the library and wraps today's launcher as `LocalProvider`. No behavior change. `melt deploy` gains `runtime.provider`.
2. **fastenv grows the seam and the tiers.** Move `melt-runtime`'s launcher, image store, unpack, health probe, and cgroup sampler into `crates/fastenv`. Add the operations of chapter 4, the `trusted` tier, peer identity and grants, and the one-destination egress default. `scripts/product-deps.toml` is unchanged. The fastenv host service becomes real, so ctl's fastenv CI backend can answer.
3. **`fastenv::Native`.** Make it the default. `testpg` and `testmail` move onto it. Delete `LocalProvider` and the launcher code from melt in the same merge.
4. **The scheduler** of chapter 6, on `melt-queue`.
5. **Compose export and import.**
6. **CCSD leases and binding**, as CCSD's plan allows. Until then `melt-cred` writes the files.
7. **ctl's agent sandbox** onto the seam, after the owner confirms.
8. **The Firecracker tier**, `fastenv-ext-vm`, keyed per org. Out of order for now.

Steps 1 and 2 run in parallel. Step 3 waits on both. ctl's CI backend lands with step 2. Steps 4 and 5 wait on step 3.

## Features to file

Each gets criteria, a test plan with a defeat run, and a handoff that names files and lines, under "Handoffs" in `docs/engineering-strategy.md` section 7. Groups are the product that owns the code.

| Feature id                          | Group                     | Step | Blocks                                                                                                                      |
| ----------------------------------- | ------------------------- | ---- | --------------------------------------------------------------------------------------------------------------------------- |
| `fastenv-backend-trait`             | fastenv                   | 1    | `melt-runtime-fastenv-provider`                                                                                             |
| `fastenv-docker-backend`            | fastenv                   | 1    | `melt-deploy-compose-ramp`                                                                                                  |
| `fastenv-general-runtime-design`    | fastenv                   | 2    | every fastenv feature below. Rewrites `prd.md` sections 1 to 7, `redesign-architecture.md` section 6, and `service-seam.md` |
| `fastenv-seam-services`             | fastenv                   | 2    | `melt-runtime-fastenv-provider`, `ctl-ci-fastenv-backend`                                                                   |
| `fastenv-launcher-from-melt`        | fastenv                   | 2    | `fastenv-seam-services`                                                                                                     |
| `fastenv-trusted-tier`              | fastenv                   | 2    | CI on fastenv. Needs the owner's confirmation first                                                                         |
| `fastenv-socket-grant`              | fastenv                   | 2    | `ctl-nested-containers-via-fastenv`                                                                                         |
| `fastenv-defeat-run-i5`             | fastenv                   | 2    | the `grant` tier's isolation claim                                                                                          |
| `melt-runtime-fastenv-provider`     | melt                      | 3    | `melt-scheduler`                                                                                                            |
| `melt-runtime-delete-launcher`      | melt                      | 3    | none. Same merge as the one above                                                                                           |
| `melt-scheduler`                    | melt                      | 4    | none                                                                                                                        |
| `melt-deploy-compose-ramp`          | melt                      | 5    | none                                                                                                                        |
| `ccsd-lease-for-workload`           | ccsd                      | 6    | `ccsd-bind-session-to-container`                                                                                            |
| `ccsd-bind-session-to-container`    | ccsd                      | 6    | none                                                                                                                        |
| `ccsd-container-log-adapter`        | ccsd                      | 6    | none                                                                                                                        |
| `ctl-ci-fastenv-backend`            | ctl-import or ctl's group | 2    | none                                                                                                                        |
| `ctl-nested-containers-via-fastenv` | ctl                       | 2    | none                                                                                                                        |
| `ctl-agent-sandbox-on-fastenv`      | ctl                       | 7    | none. Needs the owner's confirmation first                                                                                  |
| `fastenv-ext-vm-per-org`            | fastenv                   | 8    | none                                                                                                                        |
| `runtime-efficiency-bench`          | fastenv                   | 2    | the numbers in chapter 1                                                                                                    |

## Documents each step rewrites

| Step | Documents                                                                                                                                                   |
| ---- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1    | `melt/docs/design/runtime.md` (provider section), `melt/docs/design/deploy.md`                                                                              |
| 2    | `crates/fastenv/docs/prd.md` sections 1 to 7, `redesign-architecture.md` sections 1 and 6, `service-seam.md`, `melt/docs/design/telemetry.md` "The runtime" |
| 3    | `melt/README.md`, `melt/docs/architecture.md`, `melt/docs/engineering-plan.md`, `melt/docs/design/runtime.md`, `runtime-unprivileged.md`                    |
| 4    | `melt/docs/design/scheduler.md` (new), `deploy.md`                                                                                                          |
| 6    | `ccsd/docs/architecture.md` section 4, `prd.md` section 6                                                                                                   |
| 7    | `ctl/docs/architecture.md` "Sandboxing", "Why Docker only", "Nested containers"                                                                             |
| 8    | `crates/fastenv/docs/migration-note.md` OD-1, `platform/docs/architecture.md` "project VM"                                                                  |

## Decisions the owner still holds

1. The `trusted` tier (chapter 3).
2. Sibling containers (chapter 3). Recorded as owner confirmation pending.
3. ctl's agent sandbox move (chapter 10).
4. The socket grant form (chapter 9).
5. The one-destination egress default (chapter 8).

Each is filed as a question on the feature it blocks. The loop parks that feature as needs-operator until the answer is written into the canonical document.
