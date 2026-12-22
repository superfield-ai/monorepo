# Forge Hero Pass synthesis candidate

This is a compile-only architecture proposal for [the forge prototype plan](../forge-prototype-plan.md). It is not tested. It is not deployable. It is not a release candidate. No plan feature is delivered or closed by it. The [coverage map](coverage.md) maps every row of the plan's sections 4 and 5 to a seam, and lists all 34 open plan features.

## Scope

- Branch `adhoc/20261222-150401-hosted-platform`, on top of `2d450c53a`. Everything is uncommitted.
- The owner scoped the pass to the forge plan. Its features are not filed yet (steps 2 to 4 of the plan's section 10 are not done). So each breadcrumb names a section of the plan, not a feature id.
- The live plan was only read. No claim, edit, gate, merge or issue was touched.
- No canonical document was edited. Section 6 of the plan still lists the edits canon needs first.

## Shape

### Phase 1: additive scaffold

One new module per owning product. Each holds plain types, a trait or a call, and a named refusal.

| Product  | File                                          | Holds                                                                                                                                                           |
| -------- | --------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Sharp    | `crates/sharp/src/forge.rs`                   | The eight Sharp rows: verb availability, candidate compose, plain-push merge, server resolutions, equivalence, selection from a commit, compile gate, load test |
| FastEnv  | `crates/fastenv/src/forge_ci.rs`              | CI parity, build cache mounts, reflink, step read sets, one organization per host                                                                               |
| Melt     | `melt/crates/melt-runtime/src/forge_jobs.rs`  | Forge jobs in Melt's words, so Platform names no fastenv type                                                                                                   |
| Melt     | `melt/crates/melt-flow/src/run_port.rs`       | A run port for command steps, which declines                                                                                                                    |
| Melt     | `melt/crates/melt-ui/src/read_only_page.rs`   | A read-only page model, and the refused step to a Chord spec                                                                                                    |
| ctl      | `ctl/crates/core/src/hosted_plan.rs`          | The hosted plan call contract, shared records, queue policy, the split                                                                                          |
| ctl      | `ctl/crates/flowd-protocol/src/forge_host.rs` | Workflow registration, and the reuse proof                                                                                                                      |
| ctl      | `ctl/crates/rustc-cache/src/live_refs.rs`     | Freeing by reference, and who may write the store                                                                                                               |
| Platform | `platform/src/forge/`                         | Eleven modules: `code`, `workflows`, `ci`, `tickets`, `members`, `queue`, `ci_memory`, `build_cache`, `pages`, `api`, `flow`                                    |

Platform's modules live in the isolated library target, as the earlier Hero Pass did. The Platform executable (`main.rs`) declares none of them. No route, worker operation, table, hook or catalog row was added.

Comment-only breadcrumbs sit at five existing seams: `platform/src/refs.rs`, `platform/src/api_catalog.rs`, `ctl/crates/core/src/lanes.rs`, `ctl/crates/sandbox/src/backend.rs` and `ctl/crates/sandbox/src/protected_runner.rs`. Those files differ from the base by comments only.

Two manifest edits: `platform/Cargo.toml` gained `sharp` with default features, and `scripts/product-deps.toml` gained `sharp` in Platform's row with a dated comment (owner decision 8). `Cargo.lock` gained one line for that link.

### Phase 2: what the scaffold taught

No existing function was moved or rewritten. Every refactor is inside the scaffold.

- **The page model moved to Melt.** It began as a Platform type. Melt must accept it to draw a generated surface, and Melt cannot link Platform. So `melt_ui::read_only_page::ReadOnlyPageModel` is the type, and Platform holds four values of it.
- **Job planning moved behind Melt.** Platform may not link FastEnv. `melt_runtime::forge_jobs` asks FastEnv and answers in Melt's own types, as `native_job::JobHost` does for tasks.
- **The merge engine became a trait Platform owns.** Sharp's verbs sit behind a feature this pass must not enable. `queue::MergeEngine` keeps the forge independent of which verbs are in a build. `SharpEngine` reaches only `sharp::forge`, which is in the default build.
- **One unsupported implementation, not ten.** Each module began with its own refusing type. `flow::Unbuilt` now implements every trait, so a feature replaces one trait at a time.
- **Green became a type with no value.** A boolean or a status enum could be built by any caller. `ci::ProtectedGreen` cannot be built at all, so landing and the queue's move of trunk are unreachable until the executable's receipt verifier is the producer. `ci_memory::AcceptedReuse` and flowd's `forge_host::AcceptedReuse` follow the same rule.
- **Catalog rows stayed out of the catalog.** The plan says each forge read joins `api_catalog.rs`. A row there would advertise a route that does not exist, and the catalog test compares rows with routes. So the rows are a separate table, `forge::api::OPERATIONS`.

Refactors deferred, because they would change behavior or a shared contract:

- `refs.rs` asking `forge::code::trunk_rule`. It would refuse a push that lands today.
- A second pair of mounts on `melt_runtime::native_job::JobSpec`.
- Reading Sharp's resolution memo through `sharp::forge::ResolutionStore`. The ladder is behind the feature.

### Phase 3: the one flow

`platform::forge::flow::walk` calls the seams in the order of the plan's section 4.9: push, ticket, write set and overlaps, agent run, queue entry, candidate with CI memory and job mounts, questions, landing, pages. `platform/examples/forge_flow_review.rs` builds the only seams that exist (`Unbuilt` and `SharpEngine`), walks, prints each refusal with its owning component, and exits 2. It was compiled and never run.

A refusal does not end the walk. The reviewer supplies `Assumptions` (a head, a trunk, a ticket id, a candidate id), and the walk goes on so that every seam is asked. Each later step is marked `on_assumption`. No assumption stands in for a green.

The walk reaches Sharp directly, and FastEnv through Melt. It does not reach ctl in code, because Platform links no ctl crate. The ctl seams are named in the refusals and by the pinned schema name `forgectl.hosted-plan.v0`. It does not reach `melt_flow::run_port`: Platform does not link melt-flow, and the owner has not named melt-flow's consumer.

## Unsupported paths

Every one of these refuses on every call, or cannot be built:

- **Sharp.** `compose_candidate`, `require_plain_push_merge`, `require_server_resolutions`, `equal_by_meaning`, `require_comment_equivalence`, `select_from_commit`, `require_load_test`, and `require_compile_gate` for TypeScript. `verb_in_this_build` refuses every verb but `symbol-selection` in the default build.
- **FastEnv.** `require_ci_parity`, `require_reflink`, `step_reads`, and `require_single_organization` for two or more.
- **Melt.** `forge_jobs::plan` (always holds `ci-parity-not-proven`), `forge_jobs::complete_step_reads`, `JobRunPort::run`, `ReadOnlyPageModel::to_domain_spec`.
- **ctl.** `hosted_plan::serve`, `require_shared_records`, `require_wired_split`, `next_candidate` for `Batched`, `forge_host::register_workflow`, `forge_host::verify_reuse`, `live_refs::free_by_reference`, and `may_write_store` for anything but a clean trunk warm build.
- **Platform.** Every method of `CodeReader`, `WorkflowRegistry`, `CiRuns`, `PlanStore`, `MergeQueue` and `BuildStore` (through `Unbuilt`). Every method of `SharpEngine`. `require_project_reader` for a browser. `require_agent` for a browser. `require_queue_run_billing`. `require_storage_price`. `queue::set_policy`. `pages::generated`. `ci_memory::decide` always answers `Rerun`.
- **No value exists** for `ci::ProtectedGreen`, `ci_memory::AcceptedReuse` and `forge_host::AcceptedReuse`. `MergeEngine::land` and `RefMover::QueueLanding` are therefore unreachable.

Some functions answer without refusing. Each is a plain computation on its own input, and none grants anything:

- `tickets::overlaps` (a set intersection), `CommitRow::of` (a short id and a first line) and `WorkflowDigest::parse` (a shape check).
- `fastenv::forge_ci::build_cache_mounts` (two mount shapes) and `hosted_plan::next_candidate` for `Serial` (the head of a list).
- `pages::model_errors`, which checks the page models against the operations table.
- The rules that restate what is true today: `require_agent` and `require_project_reader` for an agent, `sharp::forge::verb_in_this_build` for `symbol-selection`, `require_single_organization` for one organization, and `live_refs::may_write_store` for a clean trunk warm build.
- `code::trunk_rule` refuses a push. Its other arm cannot be reached.

## Blockers, by owner

| Blocker                                                                                                                                                       | Owner      |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------- |
| The land-gate fix `sharp-land-gate-policy-from-trunk-and-no-build-scripts` must land before a consumer turns Sharp's verbs on                                 | Sharp      |
| Sharp has no batch, no server-kept resolutions, no equivalence call, no selection from a bare repository                                                      | Sharp      |
| forgectl has no daemon and no API. Batch and queue records are node-local                                                                                     | ctl        |
| flowd pins workflows from an operator's file. No receipt form proves a reused check                                                                           | ctl        |
| No protected flowd install exists. `flowd-protected-install-on-hosted-platform` waits on a dedicated CI host                                                  | ctl, owner |
| CI on FastEnv has no parity proof. No reflink between two volumes is proven. No step read record exists                                                       | FastEnv    |
| A Melt flow has no run port. No generated surface draws a read-only page model                                                                                | Melt       |
| The trunk rule, the system actor and its billing rule, the browser's project reader role, the routes, the catalog rows, the page renderer and a storage price | Platform   |
| Twenty canon edits of the plan's section 6, before any feature is filed                                                                                       | owner      |

Two more things the scaffold found. Neither is in the plan's section 6:

- `melt/crates/melt-flow/Cargo.toml` records an open owner decision: no crate depends on melt-flow, and its consumer is not named. The plan's Melt row 1 assumes the forge consumes it.
- `crates/sharp/README.md` and `crates/sharp/src/lib.rs` say the default build holds only `symbol-selection` and what it reaches. `sharp::forge` is now in the default build too. The `lib.rs` comment was updated. The README was not.

## Retained versus throwaway

Candidate foundations, each still needing a normal feature with tests and review:

- The traits Platform owns: `CodeReader`, `WorkflowRegistry`, `CiRuns`, `PlanStore`, `MergeQueue`, `MergeEngine`, `BuildStore`.
- The value-less proof types: `ProtectedGreen`, `AcceptedReuse`.
- `CommitRow` (two fields by decision 7), `WorkflowDigest`, `TicketState`, `WriteSet`, `Question`, `Candidate`, `Member`, `SystemActor`.
- `forge::Unsupported` and `Component`, as the shape of a named refusal.
- `melt_ui::read_only_page` and the four page models.
- The Sharp request and reply shapes of `sharp::forge`.
- `forge_core::hosted_plan::HostedPlanCall` and `HostedPlanReply`, as a first draft of the contract.
- `fastenv::forge_ci::build_cache_mounts` and `StepReadSet`.

Throwaway:

- `flow::walk`, `Seams`, `Assumptions`, `FlowTrace` and the example.
- `forge::api::OPERATIONS` as a table. Its rows move into `api_catalog.rs` one by one with their routes. Every proposed path is a guess.
- The volume names in `build_cache::job_mounts`.
- `ci_memory::ALWAYS_RERUN`, which copies the strategy's list as strings.
- Every `require_*` function, once the thing it refuses exists.

Public proposal types can be built by any caller. They are descriptions. They are not capability tokens, except the three types that have no value.

## Validation

Compile only, with `CARGO_TARGET_DIR=$HOME/tmp/monorepo-ci-user/adhoc-20261222-150401-hosted-platform` and `CARGO_INCREMENTAL=0`. No test, fixture, runtime probe, benchmark or deployment was created or run. Lint and format were not run. `scripts/ci-gates.sh` and `scripts/check-product-deps.py` were not run.

```sh
cargo check --offline -p sharp -p forge-flowd-protocol -p forge-rustc-cache -p melt-ui
cargo check --offline -p fastenv -p flowd-authority -p forge-agent -p forge-ci -p forge-core -p forge-flowd \
  -p forge-flowd-client -p forge-flowd-proto-grpc -p forge-flowd-protocol -p forge-rustc-cache -p forge-sandbox \
  -p forge-workflow -p forgectl -p melt-cli -p melt-example-wham-demo -p melt-flow -p melt-runtime -p melt-test \
  -p melt-ui -p nexum -p sharp -p superfield-platform -p workctl
cargo check --offline -p superfield-platform --example forge_flow_review
cargo check --offline -p sharp --features non-selection-verbs
cargo check --offline -p fastenv --features docker
```

All five finished with exit code 0 and no warning. The second command is every changed package plus every workspace package that depends on one through a normal or build dependency. The fourth checks Sharp alone with its feature on, to show `sharp::forge` compiles in both builds. No consumer enables that feature.

Not checked: Platform's test-only defeat build (`superfield-platform-defeat-hooks`). It includes `refs.rs` and `api_catalog.rs`, which changed by comments only.

Compilation shows only that the checked targets type-check together. It does not show unchanged behavior, security or correctness. Existing behavior is preserved by construction (new files, `pub mod` lines, comments, one unused-by-the-executable dependency), and that is an unverified claim.
