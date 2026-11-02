# Code-aware, resource-minimal development and runtime

Status: owner direction, 2 November 2026. This is the specification. It leads every other development-loop design. Where [the agentic development proposal](agentic-development/README.md), the workctl flow, or a ctl design disagrees with it, this document wins. The [engineering strategy](../engineering-strategy.md) records the decision ("Lead with code-aware branching, decided 2 November 2026" in section 4). Work to build it is filed in the forgectl plan. This document names proposed features. It creates none.

## 1. The claim

Agent development stacks fail on cost before they fail on quality. Each agent gets a full checkout, its own build directory, its own container images and volumes, and a CI run that rebuilds and retests everything. A second attempt repeats all of it. On this host, left alone, Claude, Docker and Rust used about 1.4 TB for one project (section 5).

Superfield wins where they fail. Its development loop and its production runtime are resource-minimal by construction:

1. **Code-aware jobs.** Development, CI and merge jobs are scoped by the code a change touches, down to the symbol. Work that the code graph proves unaffected is not done again.
2. **One copy of everything.** File trees, build outputs, container images and volumes are shared copy-on-write, in the fastenv model. Nothing is duplicated per worktree, per job or per attempt.
3. **Instant-on, instant-off production.** Production nodes run small services as containers that start on demand and stop when idle.

The rest of this document turns these three claims into requirements that a test can check.

## 2. Code-aware branching of development, CI and merge

### What is wrong today

The paused workctl loop shows the failure mode (`docs/postmortems/2026-10-30-workctl-dogfood.md`). In six and a half hours it merged four features. The host sat at about 5% CPU. The agent step re-ran the test suite that CI then ran again. A hard-coded review gate, re-runs after trunk moved, and parking for an operator added steps that changed neither code nor evidence. That is process, not progress.

### Requirements

- **CA-1. A job's scope is the code it touches.** Every development, CI and merge job starts from the change's place in the code graph. That graph covers paths, then packages, then symbols. Sharp owns the symbol graph (owner decision, 24 October 2026). A job never takes "the whole repository" as its scope unless the graph cannot place the change. Then it falls back explicitly, and the record says why.
- **CA-2. A branch is a changeset on a shared base.** A development job does not get a full checkout. It gets the base tree, shared copy-on-write, plus the files it changes. Two jobs on the same base share every unchanged file and every unchanged build output (section 3).
- **CA-3. A check runs once per distinct input.** A check's result is keyed by the fingerprint of its inputs: its dependency closure, the files it reads, its toolchain and its image. A second request for the same fingerprint returns the recorded result. Trunk moving, a rebase, a retry, or a second agent attempt reruns only the checks whose fingerprint changed. The mechanism is the evidence carry-forward of "Per-check evidence carry-forward" in strategy section 4, run in enforce mode.
- **CA-4. Tests are chosen by the symbol graph.** A CI job runs the tests that reach a changed symbol. Symbol-level selection (`ci-merge-runs-select-by-symbol-graph`) moves from shadow mode to gating. Every fallback stays fail-closed: when the graph cannot place a change, the package selection runs.
- **CA-5. Merges are symbol-aware.** Two changes that touch disjoint symbols merge without re-running the checks neither reaches. The checks are the union of each side's selection, verified on the composed tree. Sharp's semantic merge reports a conflict per symbol, not per file. A conflict blocks only the changes that share that symbol. Unrelated lanes keep merging, as chapter 6 of the agentic development proposal describes.
- **CA-6. No step without an effect.** A loop step must change code, or produce evidence a merge reads. The following are removed from the loop:
  - an agent re-running tests that CI will run;
  - a review step separate from acceptance criteria (already retired on 30 October 2026);
  - a full CI rerun after a trunk move that the fingerprints show is irrelevant;
  - parking that waits for a person when the failure is an expired credential or a known infrastructure class.
- **CA-7. The driver is thin.** forgectl stays the plan and the merge authority. A job dispatcher reads `forgectl next`, starts a development job in a fastenv fork, runs the selected checks, and merges on green. It holds no flow language and no review queue. workctl stays paused until it meets these requirements or is replaced by this dispatcher.
- **CA-8. Every narrowing is recorded.** Each job records what it selected and what it skipped, with a reason for each. It also records each fingerprint hit and miss. A miss found later disables reuse for that input class until the owner clears it. This is the existing rule, kept.

### What exists

| Requirement             | Built                                                            | Missing                                                                           |
| ----------------------- | ---------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| CA-1 paths and packages | Package-scoped merge runs, live since 24 October 2026            | —                                                                                 |
| CA-4 symbols            | `sharp symbol-selection`, shadow mode since 27 October 2026      | Activation to gating; TypeScript selection (falls back today)                     |
| CA-3                    | Per-check fingerprints, shadow mode since 28 October 2026        | Enforce mode; a cross-job result cache keyed by fingerprint, not only per feature |
| CA-5                    | Sharp Tier-1 merge; composed-tree verification in the proposal   | Symbol-level conflict scoping in the merge queue                                  |
| CA-2                    | fastenv overlay fork, rebuilt rootless (`fastenv-rootless-fork`) | Grant-host proof; dev jobs started in a fork instead of a git worktree            |
| CA-6, CA-7              | Review retired; planner-only loop                                | The thin dispatcher                                                               |

## 3. One copy of everything

### Requirements

- **RM-1. One file tree per base.** Every worktree, development job and CI job is a copy-on-write layer over one immutable base tree. The base comes from the git object store. A job's disk cost is its changed files, not a checkout. No job copies the repository.
- **RM-2. One build cache.** Every job shares one content-addressed compiler cache (`ci.rustc_cache`, on since 19 October 2026) for every build of a given input. No worktree or CI user keeps its own `target/` directory of full outputs. A job's build directory is a copy-on-write layer over cache outputs. It holds only what that job's change made new.
- **RM-3. One image store.** Container images live once, as content-addressed layers in one store: the fastenv registry cache. A build never tags a fresh copy per run. Two images that share layers share their bytes on disk.
- **RM-4. Copy-on-write volumes.** A test database, a service's data volume or a fixture is a copy-on-write snapshot of a seeded base. A test run never re-seeds a database from scratch when an identical seeded base exists.
- **RM-5. Cleanup by reference, not by sweep.** A layer, cache entry or image is freed when nothing references it. The loop never runs "remove everything older than X" sweeps. Those sweeps have killed live runs (`ci-sweep-reaps-live-runs-containers`, `ctl-sandbox-build-prunes-live-run-tags`).
- **RM-6. A disk budget is measured and enforced.** Each job reports bytes written, bytes shared, and peak disk. The host reports total use by class: trees, build outputs, images, volumes and agent session data. A job that exceeds its budget fails with that reason. The budget numbers are an owner decision. The measurement comes first.
- **RM-7. Agent session data is bounded.** Agent transcripts and tool caches (Claude, Codex) keep a retention limit. They never hold copies of repository content.

### What exists

| Requirement | Built                                                                                             | Missing                                                                                                       |
| ----------- | ------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| RM-1        | fastenv overlay fork                                                                              | Development worktrees still made with `git worktree add`, one full tree each                                  |
| RM-2        | Shared `rustc-store` for CI                                                                       | Developer and agent builds outside CI; per-worktree and per-CI-user `target/` folders still hold full outputs |
| RM-3        | flowd OCI registry with pinned images; fastenv authorized registry cache (designed)               | One shared layer store for every job; no per-run tags                                                         |
| RM-4        | melt `testpg` with a pinned image                                                                 | Copy-on-write snapshots of a seeded base                                                                      |
| RM-5        | Reference-counted cleanup is not built; automatic sweeping is disarmed (`build-cleanup-disarmed`) | The reference count                                                                                           |
| RM-6, RM-7  | Nothing                                                                                           | Measurement, budgets, retention                                                                               |

## 4. Instant-on, instant-off production

- **IO-1. Services start on demand.** A Melt app's services are containers that fastenv starts when a request or a queue message arrives. They stop when idle. An idle app costs its stored data and its image layers, not running processes. The Melt scheduler already starts worker containers on demand from an app's task queue (strategy section 3, "one container runtime"). This extends that to request-serving services.
- **IO-2. Cold start is measured and bounded.** A cold start's time from request to first byte is measured on the native provider (`runtime-efficiency-bench`) and reported per service. The first acceptance target is an owner decision. A service that misses it falls back to a warm pool. The fallback is explicit and recorded.
- **IO-3. A microservice is small.** A service image shares its base layers with every other service on the node (RM-3). Its writable state is a copy-on-write volume (RM-4). Its telemetry and credentials come from Melt, not from code in the service.
- **IO-4. The same runtime serves development and production.** CI jobs, agent sandboxes and production services all run on fastenv. The code paths are the same. Only the grant differs. That is what makes the development-time savings evidence for the production claim.

## 5. Baseline, 2 November 2026

Measured on the owner's host with `du` and `docker system df`. The total is about 1.4 TB.

| Class                                                                                 | Size        |
| ------------------------------------------------------------------------------------- | ----------- |
| `~/tmp`, all scratch and worktrees                                                    | 1.2 TB      |
| Git worktrees under `~/tmp/superfield-worktrees` (about 20 trees across repositories) | 111 GB      |
| The CI user's build directory (`~/tmp/monorepo-ci-user`)                              | 60 GB       |
| The main checkout's `target/`                                                         | 32 GB       |
| Docker images, volumes and build cache                                                | about 29 GB |
| Agent session data (`~/.claude-*`, `~/.codex`)                                        | about 8 GB  |

The first measurement feature breaks the remaining `~/tmp` total down by class. That breakdown is what RM-6 reports from then on.

## 6. Proposed features, in order

These are proposals. Each needs criteria, a test plan with a defeat run and a handoff when it is filed.

1. **`sdlc-disk-ledger`** (RM-6). Measure disk by class on the host and per job. It runs first because every later step needs it as proof.
2. **`ci-evidence-reuse-enforce`** (CA-3). Turn on enforce mode. Add a result cache keyed by fingerprint across features and attempts. The two-week shadow bar in strategy section 4 is an owner decision. This document asks the owner to decide on it now (section 7).
3. **`ci-symbol-selection-gating`** (CA-4). Gate on the symbol selection, with the shadow report kept as the miss detector.
4. **`dev-jobs-in-fastenv-forks`** (CA-2, RM-1, RM-2). Start every development and CI job in a fastenv overlay fork of the base tree, with build outputs as a copy-on-write layer over the shared cache. Retire `git worktree add` for agent jobs.
5. **`shared-layer-store`** (RM-3, RM-5). One content-addressed image and layer store with reference-counted release, replacing per-run tags and sweeps.
6. **`cow-test-volumes`** (RM-4). Copy-on-write seeded database snapshots for `testpg`.
7. **`thin-dispatcher`** (CA-6, CA-7). The job dispatcher of CA-7, on fastenv, replacing `workctl run` as the driver.
8. **`merge-symbol-conflict-lanes`** (CA-5). Symbol-scoped conflicts and per-lane merges.
9. **`melt-services-scale-to-zero`** (IO-1, IO-2). On-demand request-serving services with measured cold start.

`ctl-ci-fastenv-backend`, `ctl-agent-sandbox-on-fastenv` and `runtime-efficiency-bench` already exist in the plan or the runtime roadmap. They are steps of features 4, 7 and 9.

## 7. Decisions for the owner

1. **The bar for activating reuse and symbol selection.** The current rule asks for two weeks of shadow samples with zero misses. Leading with code-aware jobs means choosing either a shorter bar or a per-package activation.
2. **Disk and cold-start targets** for RM-6 and IO-2, after the first measurement.
3. **The fate of workctl.** Rebuild it to meet CA-6 and CA-7, or replace it with the thin dispatcher.
