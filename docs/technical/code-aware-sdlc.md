# Code-aware, resource-minimal development and runtime

Status: a synthesis, 2 November 2026. This document makes no new decision. It gathers requirements that earlier owner decisions, product documents and code already set, and it names the source of each one. Where a source and this page differ, the source wins, and this page is the error. The [engineering strategy](../engineering-strategy.md) points here from "Lead with code-aware branching" in section 4. Work to close the gaps is filed in the forgectl plan. This page names candidate features. It creates none.

## 1. The premise, as already recorded

> Agents make software cheap to write. They also change when software runs. … Superfield and Melt rely on that compute starting fast and stopping cleanly.
> — [runtime architecture, chapter 1](runtime-architecture/01-premise-and-requirements.md), from `melt/docs/plan.md`

The same chapter sets three rules: a worker scaled to zero holds no worker process, a cold start is cheap enough to pay often, and images and workspaces share their layers on disk. [`docs/technical-requirements.md`](../technical-requirements.md) sets the development side. Isolated forks of live state must be cheap enough to create per proposal. Fresh environments must take under a second, because "if each validation attempt costs minutes, agents iterate at human speed and the cost-per-app never collapses."

Those sources, read together, make one claim. Superfield's development loop and its production runtime are resource-minimal by construction. Other agent development stacks and runtimes are not.

## 2. Code-aware branching of development, CI and merge

### Where the loop stands

The [workctl dogfood postmortem](../postmortems/2026-10-30-workctl-dogfood.md) records the failure. In six and a half hours the loop merged four features, with the host at about 5% CPU. The agent step re-ran the test suite that CI then ran again. A hard-coded review gate and parking for an operator added steps that changed neither code nor evidence. [Chapter 1 of the agentic development proposal](agentic-development/01-proposal.md) measured the same pattern earlier: 134 CI runs for 45 features in one day, with 50 green runs repeated after a trunk catch-up, for 17.8 lane hours.

### Requirements and their sources

| ID   | Requirement                                                                                                                                                                                                       | Source                                                                                                                                                                                                                                                            |
| ---- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| CA-1 | A job's scope is the code it touches: paths, then packages, then symbols. When the graph cannot place a change, the job falls back explicitly and records why.                                                    | Owner, 24 October 2026, "Package-scoped merge runs" in strategy section 4: "First by files and directories changed. Better by dependency changes. Best by the AST or symbol graph, as Sharp does it."                                                             |
| CA-2 | A branch is a changeset on a shared base, built in a cheap isolated fork. It is not a full private checkout.                                                                                                      | `docs/technical-requirements.md` (isolated forks per proposal; sub-second fresh environments). fastenv overlay forks (`crates/fastenv/docs/prd.md`, `fork`/`discard`).                                                                                            |
| CA-3 | A check runs once per distinct input. Its result is keyed by a fingerprint of its dependency closure, the files it reads and its toolchain. A trunk move or a retry reruns only checks whose fingerprint changed. | "Per-check evidence carry-forward" in strategy section 4. [Proposal chapter 7](agentic-development/07-ast-and-ci-selection.md), "Carry evidence forward when trunk advances".                                                                                     |
| CA-4 | Tests are chosen by the symbol graph. Every unknown falls back to the package selection.                                                                                                                          | "Symbol-level merge runs" in strategy section 4 (`ci-merge-runs-select-by-symbol-graph`). Level three is Sharp's by owner decision.                                                                                                                               |
| CA-5 | Merges are symbol-aware. Changes with disjoint footprints commute, and a conflict is named by symbol. Unrelated lanes keep merging.                                                                               | [Sharp whitepaper](../../crates/sharp/docs/whitepaper.md): "two changes commute exactly when the Bernstein conditions hold". [Proposal chapter 6](agentic-development/06-integration-and-admission.md): dynamic lanes, batches, compose independent lane results. |
| CA-6 | No loop step exists without an effect on code or on merge evidence.                                                                                                                                               | Review retired, owner, 30 October 2026 (strategy section 3). Postmortem resume conditions 3 and 4: a login failure never parks features, and a coded feature with no passing CI goes through CI without an agent round.                                           |
| CA-7 | The driver is thin: forgectl plans and merges, and a dispatcher runs jobs. workctl stays paused until the postmortem's resume conditions hold.                                                                    | "Planner only, decided 30 October 2026" in strategy section 4. Postmortem "Conditions to resume".                                                                                                                                                                 |
| CA-8 | Every narrowing is recorded with its reason, and a miss disables reuse for its input class.                                                                                                                       | Strategy section 4, package selection record, symbol shadow report, evidence-reuse misses.                                                                                                                                                                        |

### What exists, and what is missing

| ID         | Built                                                          | Missing                                                                                                                                                            |
| ---------- | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| CA-1       | Package selection, live since 24 October 2026                  | —                                                                                                                                                                  |
| CA-4       | `sharp symbol-selection`, in shadow mode since 27 October 2026 | Activation. TypeScript selection, which falls back today.                                                                                                          |
| CA-3       | Per-check fingerprints, in shadow mode since 28 October 2026   | Enforce mode. The bar is already set: a same-candidate shadow sample of at least two weeks with zero misses, then an owner activation review (strategy section 4). |
| CA-5       | Sharp Tier-1 merge                                             | Symbol-scoped conflicts and lanes in the merge path (proposal chapter 6)                                                                                           |
| CA-2       | fastenv rootless overlay fork (`fastenv-rootless-fork`)        | Grant-host proof. Development jobs still use `git worktree add`.                                                                                                   |
| CA-6, CA-7 | Review retired. Planner-only loop.                             | A dispatcher that meets the resume conditions                                                                                                                      |

## 3. One copy of everything

| ID   | Requirement                                                                                                     | Source                                                                                                                                                                                                                                         |
| ---- | --------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| RM-1 | Every job's tree is a copy-on-write layer over one immutable base. Its disk cost is the files it changes.       | Runtime rule 3, "images and workspaces share their layers on disk" ([runtime chapter 1](runtime-architecture/01-premise-and-requirements.md)). fastenv copy-on-write fan-out (`docs/technical-requirements.md`).                               |
| RM-2 | Every build on the node compiles through one content-addressed store. No worktree keeps its own full `target/`. | [`ctl/docs/technical/rustc-cache.md`](../../ctl/docs/technical/rustc-cache.md) (`superfield-shared-compile-cache`): "one compile store for every host build", written for the measured 432 GB of per-worktree cargo output on 14 October 2026. |
| RM-3 | One copy of a layer per trust domain. No per-run image copies.                                                  | Runtime chapter 1, efficiency target "Copies of one layer in one trust domain: one". `fastenv-registry-authorized-cache` (runtime chapter 12).                                                                                                 |
| RM-4 | Test volumes and service data are copy-on-write snapshots of a seeded base.                                     | Runtime rule 3 applied to volumes. fastenv volume lifetime and fencing (`fastenv-runtime-admission-storage`, runtime chapter 12).                                                                                                              |
| RM-5 | Storage is freed when nothing references it, never by sweeping objects by age.                                  | The defects that sweeps caused: `ci-sweep-reaps-live-runs-containers`, `ctl-sandbox-build-prunes-live-run-tags`, `flowd-reconcile-owned-resources-only`. Automatic sweeping was disarmed (`build-cleanup-disarmed`).                           |
| RM-6 | Build size and disk use are measured, with budgets that tests guard.                                            | [`ctl/docs/technical/rust-footprint.md`](../../ctl/docs/technical/rust-footprint.md), "Budgets" (guarded fixtures). `rustc-cache.md`, "Budget and eviction" (default 32 GiB).                                                                  |

### What exists, and what is missing

| ID   | Built                                                                                           | Missing                                                                                                                                                                                                                                                                                                    |
| ---- | ----------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| RM-1 | fastenv overlay fork                                                                            | Development worktrees are full `git worktree add` checkouts                                                                                                                                                                                                                                                |
| RM-2 | `forge-rustc-cache` and `forgectl cache enable` for host builds. CI uses it (`ci.rustc_cache`). | **Not turned on for this repository's worktrees.** `~/tmp/superfield-worktrees/monorepo/.cargo/config.toml` does not exist, and the host store holds 1.3 MB. The CI user's build folder holds 60 GB of its own.                                                                                            |
| RM-3 | flowd OCI registry with pinned images                                                           | `fastenv-registry-authorized-cache`; one layer store for every job                                                                                                                                                                                                                                         |
| RM-4 | melt `testpg` with a pinned image                                                               | Copy-on-write seeded snapshots                                                                                                                                                                                                                                                                             |
| RM-5 | Sweeps disarmed. `forgectl build-output` registers owner records and releases by plan state.    | Hand runs register their dir themselves; layer store and images are not covered                                                                                                                                                                                                                            |
| RM-6 | Footprint and cache budgets in ctl                                                              | Built: `scripts/node-disk-ledger.sh` prints disk use by class (build, worktrees, images, volumes, agent) against `scripts/node-disk-budgets.conf`. Build totals reuse `scripts/inventory-rust-targets.sh`. Guarded by `scripts/check-node-disk-ledger.sh`. Budget values are proposed, the owner sets them |

## 4. Instant-on, instant-off production

| ID   | Requirement                                                                                                          | Source                                                                                                                                                                                                                                                                                                                          |
| ---- | -------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| IO-1 | Workers scale to zero and start on demand from the queue. After scale-to-zero cleanup, zero worker processes remain. | Runtime rule 1 and its target. [Runtime chapter 6](runtime-architecture/06-scheduler.md) and [`melt/docs/design/scheduler.md`](../../melt/docs/design/scheduler.md) (`min: 0`, idle drain). Owner, 23 October 2026: fastenv is the one launcher, and Melt keeps a scheduler that starts workers on demand (strategy section 3). |
| IO-2 | Cold start of a cached Rust image on the `grant` tier is under 300 ms at p50 and under 1 s at p99.                   | Runtime chapter 1, "Efficiency targets" (proposed measurement targets). `runtime-efficiency-bench` (runtime chapter 12).                                                                                                                                                                                                        |
| IO-3 | A service is small. Its base layers are shared on the node, and Melt supplies its telemetry and credentials.         | Runtime rule 3. Melt's scope: telemetry (`melt-telemetry`, `anomaly`) and credentials (`melt-cred`) in `melt/docs/architecture.md`.                                                                                                                                                                                             |
| IO-4 | CI jobs, agent sandboxes and production services run on the same runtime.                                            | Owner, 23 October 2026: fastenv is a general container runtime and the one launcher (runtime chapter 1, "Scope and ownership"). `ctl-ci-fastenv-backend` and `ctl-agent-sandbox-on-fastenv` (runtime chapter 12).                                                                                                               |

## 5. Measured on this host, 2 November 2026

Measured with `du` and `docker system df`. These figures are new measurements, not new requirements. The total is about 1.4 TB.

| Class                                                                                | Size        |
| ------------------------------------------------------------------------------------ | ----------- |
| `~/tmp`, all scratch and worktrees                                                   | 1.2 TB      |
| Git worktrees under `~/tmp/superfield-worktrees`, about 20 trees across repositories | 111 GB      |
| The CI user's build folder, `~/tmp/monorepo-ci-user`                                 | 60 GB       |
| The main checkout's `target/`                                                        | 32 GB       |
| Docker images, volumes and build cache                                               | about 29 GB |
| Agent session data, `~/.claude-*` and `~/.codex`                                     | about 8 GB  |
| The shared host compile store, `~/.cache/forge-rustc-cache`                          | 1.3 MB      |

The 14 October measurement in `rustc-cache.md` found 432 GB of cargo output across 84 worktree target folders. The store built to fix it is idle here.

## 6. Candidate features

Each one closes a gap in sections 2 to 4. Each needs criteria, a test plan with a defeat run, and a handoff when it is filed.

1. **Turn on the shared compile store for this repository's worktrees and the CI user** (RM-2). It is already built: `forgectl cache enable`, with `--root` for the CI user's folder. It is the cheapest large saving.
2. **A per-node disk ledger by class** (RM-6).
3. **Activate evidence reuse and symbol selection** (CA-3, CA-4) once their recorded bar is met.
4. **Development and CI jobs in fastenv forks** (CA-2, RM-1), with `ctl-ci-fastenv-backend`.
5. **One layer store with reference-counted release** (RM-3, RM-5), with `fastenv-registry-authorized-cache`.
6. **Copy-on-write seeded test volumes** (RM-4).
7. **A dispatcher that meets the postmortem's resume conditions** (CA-6, CA-7), with `ctl-agent-sandbox-on-fastenv`.
8. **Symbol-scoped merge lanes** (CA-5).
9. **Request-serving services on scale-to-zero** (IO-1, IO-2), measured by `runtime-efficiency-bench`.
