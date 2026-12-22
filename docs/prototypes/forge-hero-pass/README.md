# Forge Hero Pass synthesis candidate

This is a compile-only architecture proposal for [the forge prototype plan](../forge-prototype-plan.md). It is not tested. It is not deployable. It is not a release candidate. It delivers and closes no feature. The [coverage map](coverage.md) gives each of the plan's 37 features a file, a symbol and a standing.

## Scope

- Branch `adhoc/20261222-150401-hosted-platform`. The first pass is commit `756f6ef73`. The second pass sits on top of it.
- The second pass takes its scope from section 6 of the plan. Each breadcrumb names one of those features, with the section in parentheses.
- Those feature ids exist in the plan document only. None is filed in the plan store, except `flowd-protected-install-on-hosted-platform`.
- The live plan was only read. No canonical document was edited.
- The Platform executable declared none of this in the pass. Built after it: `platform/src/forge_routes.rs` and `platform/src/forge_worker.rs` serve the library's forge when `PLATFORM_FORGE_CONFIG` is set. The variable is unset by default. No table was added. Built later still: the existing `pre-receive` hook asks the trunk rule for a repository the configuration names, workflows are registered through ctl, and a landing waits on a verified receipt.

## Shape

| Product  | File                                          | Holds                                                                                                                       |
| -------- | --------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| Sharp    | `crates/sharp/src/forge.rs`                   | Write sets, a text preview of a candidate, equality by meaning, changed sources. Refusals for the merge verbs               |
| FastEnv  | `crates/fastenv/src/forge_ci.rs`              | CI parity, build cache mounts, reflink, step reads                                                                          |
| Melt     | `melt/crates/melt-runtime/src/forge_jobs.rs`  | Forge jobs in Melt's words, so Platform names no FastEnv type                                                               |
| Melt     | `melt/crates/melt-flow/src/run_port.rs`       | A run port for command steps. No host installs it                                                                           |
| Melt     | `melt/crates/melt-ui/src/read_only_page.rs`   | The read-only page model, its Chord spec and its text form                                                                  |
| ctl      | `ctl/crates/core/src/hosted_plan.rs`          | The hosted plan contract, its checks and its reads                                                                          |
| ctl      | `ctl/crates/ci/src/hosted_plan_adapter.rs`    | The HTTP answer and the loopback listener. The program is `forgectl-hosted-plan` (`ctl/crates/hosted-plan`)                 |
| ctl      | `ctl/crates/flowd-protocol/src/forge_host.rs` | Workflow registration and the reuse receipt                                                                                 |
| ctl      | `ctl/crates/rustc-cache/src/live_refs.rs`     | Entries sorted by reference, and who may write the store                                                                    |
| Platform | `platform/src/forge/`                         | `code`, `workflows`, `ci`, `members`, `tickets`, `plan_client`, `queue`, `ci_memory`, `build_cache`, `pages`, `api`, `flow` |

Comment-only breadcrumbs sit in `ctl/crates/core/src/lanes.rs`, `ctl/crates/sandbox/src/backend.rs` and `ctl/crates/sandbox/src/protected_runner.rs`.

Pre-existing code changed in three small ways. Ten library roots gained `pub mod` lines and comments. `Repo::with_objects_in_memory` was added to `crates/sharp/src/gitlib.rs`. Platform gained a dependency on `sharp` with default features (owner decision 8).

## What each phase changed in the second pass

### Phase 1: scaffold

- **Real reads and computations.** The parts that need no authority now do their work: branch and commit lists, write sets, a candidate preview, equality by meaning, workflow digests, template checks, live commits, store sorting and page text. Each is untested, and no product path reaches it.
- **The hosted plan has two sides.** ctl owns the contract and the adapter's routing, modelled on `ctl/crates/ci/src/platform_executor.rs`. Platform owns an HTTP client with its own copy of the wire names. It links no ctl crate. `forgectl-hosted-plan` listens (`ctl-hosted-plan-adapter`, built after the pass). The client speaks every call of the contract. Platform builds one client for each project its forge configuration names. An operator starts the program.
- **The reuse receipt belongs to flowd.** Its payload names the new request, the run it reuses and the matched fingerprint. Signing refuses.
- **The queue has an actor.** `system:forge-queue` files, the entering agent is on the usage row, and the tenant pays. The billing call refuses.

### Phase 2: refactor

No pre-existing function was moved or rewritten. The changes are inside the first pass's own scaffold.

- Every seam now fails with one type, `ForgeError`. It keeps "not built" apart from "this call failed".
- Commands take a `Command`, which only an agent can make. That replaced a check each seam had to remember.
- Platform's reuse decision is gone. Platform forecasts, and protected flowd decides.
- A workflow version and a run's manifest are two types. The first pass treated their digests as one. A run pins flowd's manifest digest (`platform/src/ci_runs.rs`), and a manifest holds its commit.
- `refs/heads/main` is no longer assumed. Trunk is read from the repository.

Removed from the first pass, because a settled choice or the code made it wrong:

- **Sharp:** `LAND_GATE_BLOCKER`, `require_comment_equivalence`, and three refusal variants.
- **ctl:** `hosted_plan::serve`, the overlaps call, `forge_host::ReusedCheckClaim`, `AcceptedReuse` and `verify_reuse`.
- **Melt:** the refusal `GeneratedSurfaceNotBuilt`.
- **Platform:** `ci_memory::decide`, `ReuseDecision`, `AcceptedReuse`, `ChangedFile` and `ALWAYS_RERUN`. `members::SystemActor` and `require_agent`. `queue::CandidateMember`. `flow::unbuilt`.

### Phase 3: the one flow

`platform::forge::flow::walk` asks the seams in the order of section 4.9. `platform/examples/forge_flow_review.rs` builds it with the two real readers, `GitCodeReader` and `SharpEngine`. Every other seam is `Unbuilt`. The example was compiled and never run. It always exits 2.

Each record of a walk is one of four things: work a seam did, a named refusal, an assumed value, or a step that was not reached. An assumed value gets its own record beside the refusal it stands in for. Work on an assumed value is marked. The pages receive seam answers only, never an assumed value or a forecast. No assumption can stand in for a green, so landing is never reached. The walk asks ctl's queue for the candidate first, and Platform's own engine when that queue refuses. ctl's admission also reads flowd's ledger for itself.

The walk reaches FastEnv through Melt. It does not reach ctl in code, or `melt_flow::run_port`, because Platform links neither. The example prints both gaps.

## Unsupported paths

These cannot be had today, so what needs them does not run:

- `ci::ProtectedGreen`. `MergeEngine::land`, `MergeQueue::admit` and `RefMover::QueueLanding` need it. Only `ProtectedGreen::prove` makes one, from a protected flowd's receipt, and no host has a protected flowd.
- `ci_memory::ProtectedReuse` in Platform. It has no value.

These refuse on every call:

- **Sharp:** `require_load_test`.
- **FastEnv:** `require_ci_parity`, `step_reads`. `require_reflink` refuses every probe answer but yes.
- **Melt:** `forge_jobs::plan`, `forge_jobs::complete_step_reads`, and `ForgeJobs::plan` for a job that must count as Docker CI.
- **ctl:** `QueuePolicy::Batched` and flowd's `RequestReuse`.
- **Platform:** every `Unbuilt` method, `job_mounts`, `require_queue_run_billing`, `require_storage_price`, `pages::generated`, and `require_project_reader` for a browser with no grant.

Known limits of the code that does work:

- `equal_by_meaning` does not detect every way a comment can matter. Its comment lists them: a macro that reads its caller's position, an attribute macro that reads spacing, and another file that embeds this one. It must not let a check skip.
- `preview_candidate` merges by text. It compiles nothing, and Sharp may settle a conflict it reports.
- Every `Unbuilt` refusal and every type here can be used by any caller. They are descriptions, not capability tokens, except the types with no value.

## Findings

**The land-gate fix is in the code.** The first pass and the strategy call `sharp-land-gate-policy-from-trunk-and-no-build-scripts` a blocker. It merged on 14 November 2026. `crates/sharp/src/land.rs:203` (`load_trunk_policy`) reads the policy from trunk's tree. The gate runs through the sandbox at `land.rs:303`, and the hooks come from trunk at `land.rs:323`. Build scripts are off in `crates/sharp/src/rust_analyzer_client.rs:153`. This was found by reading, not by running. What still blocks a consumer is the feature flag, which `sharp-forge-verbs-for-library-consumers` owns.

Text outside this pass is now stale on that point: `crates/sharp/README.md`, a comment in `crates/sharp/Cargo.toml`, and the orphan code table of `docs/engineering-strategy.md`.

**A manifest digest is resolved per commit.** The pass found no call for it. ctl added `resolve-workflow`, and `platform/src/requests.rs` uses it.

**The first push creates trunk.** The pass left this open. `trunk_rule` now lets a push create a trunk that does not exist yet and nothing more. `platform/docs/architecture.md` ("Protected refs", rule 1) already lands such a push.

**ctl's trunk and the remote's trunk are two refs.** ctl composes and lands in its own checkout. A landing also needs the candidate on the Superfield remote, and nothing pushes it there.

**The store records no commit and no ticket.** `forge-rustc-cache` logs a crate name and a process id. Freeing by reference and bytes per ticket both need more.

**Sharp's merge equality drops trailing commas.** By reading, `(1,)` and `(1)` compare equal in `ast_equivalence::ast_equal`. The compile gate stands behind it there. The new call does not reuse it.

**An unshared plan can lose a queued ticket.** Two `forgectl queue-add` commands that run at once can both report success, and one ticket is gone. `local_rule` merges `merge_queue` as one whole value at `ctl/crates/core/src/plan/sidecar.rs:1005`, so the last writer wins. This was found by reading, not by running. A plan with shared records keeps one file per ticket and does not have this path. The fix is outside this pass.

**A split budget locks out an older `forgectl`.** `plan.yaml` moves to format version 9 when a project sets one. A `forgectl` that does not know it reads the plan and refuses to save it. The hosted call needs an explicit opt-in.

## Blockers, by owner

| Blocker                                                                                                                                                                                                                                                                                             | Owner        |
| --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------ |
| Nothing of the forge verbs is tested on their final code. An answer reaches Sharp only through `forgectl-hosted-plan --sharp`. `forgectl queue-split` still merges with plain Git. | Sharp        |
| Nothing of the hosted plan and its queue is tested. Shared records are opt-in. The batched policy refuses                                                                                                                                                                                           | ctl          |
| Two `queue-add` commands at once can lose a ticket on an unshared plan (`ctl/crates/core/src/plan/sidecar.rs:1005`)                                                                                                                                                                                 | ctl          |
| Registration and shadow reuse are untested. The ctl adapter exposes both over HTTP in its own branch                                                                                                                                                                                                               | ctl          |
| `flowd-protected-install-on-hosted-platform` waits on a dedicated CI host                                                                                                                                                                                                                           | ctl, owner   |
| No CI parity proof, no reflink observed inside a job, no complete step read record                                                                                                                                                                                                                  | FastEnv      |
| No caller supplies a job host to a Melt flow. No route serves the drawn page                                                                                                                                                                                                                        | Melt         |
| melt-flow has no named consumer (`melt/crates/melt-flow/Cargo.toml`)                                                                                                                                                                                                                                | owner        |
| The queue's billing and a storage price                                                                                                                                                                                                                                                   | Platform     |
| The canon edits of the plan's section 7                                                                                                                                                                                                                                                             | each feature |

## Retained versus throwaway

Candidates to keep, each through a normal feature with tests and review:

- The traits Platform owns, `GitCodeReader`, `SharpEngine`, `Command`, `ForgeError` and the types with no value.
- The hosted plan contract, on both sides, with a test that holds the two copies equal.
- The read functions of `sharp::forge`, the page model, and the reuse receipt payload.

Throwaway:

- `flow::walk`, its records and the example.
- `api::OPERATIONS`. Its rows move into `api_catalog.rs` with their routes. Every proposed path is a guess.
- The volume names in `build_cache::cache_volumes`. `JobCache` starts advisory jobs only, and nothing calls it.
- Each `require_*` function, once the thing it refuses exists.

## Validation

Compile only, with `CARGO_INCREMENTAL=0` and `CARGO_TARGET_DIR=$HOME/tmp/monorepo-ci-user/adhoc-20261222-150401-hosted-platform`. These two ran last, on the final code:

```sh
cargo check --offline -p fastenv -p flowd-authority -p forge-agent -p forge-ci -p forge-core -p forge-flowd \
  -p forge-flowd-client -p forge-flowd-proto-grpc -p forge-flowd-protocol -p forge-rustc-cache -p forge-sandbox \
  -p forge-workflow -p forgectl -p melt-cli -p melt-example-wham-demo -p melt-flow -p melt-runtime -p melt-test \
  -p melt-ui -p nexum -p sharp -p superfield-platform -p workctl
cargo check --offline -p superfield-platform --example forge_flow_review
```

Both finished with exit code 0 and no warning. The first is every changed package and every workspace package that depends on one through a normal or build dependency.

Not done: tests, fixtures, runtime probes, benchmarks, deployments, lint, format, `scripts/ci-gates.sh` and `scripts/check-product-deps.py`. Sharp was not checked with `non-selection-verbs` in this pass. Platform's defeat build was not checked.

Compilation shows only that the checked targets type-check together. It does not show correct behavior, security or unchanged behavior.
