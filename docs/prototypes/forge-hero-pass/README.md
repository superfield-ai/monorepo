# Forge Hero Pass synthesis candidate

This is a compile-only architecture proposal for [the forge prototype plan](../forge-prototype-plan.md). It is not tested. It is not deployable. It is not a release candidate. It delivers and closes no feature. The [coverage map](coverage.md) gives each of the plan's 37 features a file, a symbol and a standing.

## Scope

- Branch `adhoc/20261222-150401-hosted-platform`. The first pass is commit `756f6ef73`. The second pass sits on top of it.
- The second pass takes its scope from section 6 of the plan. Each breadcrumb names one of those features, with the section in parentheses.
- Those feature ids exist in the plan document only. None is filed in the plan store, except `flowd-protected-install-on-hosted-platform`.
- The live plan was only read. The pass edited no canonical document. Built after it, the edits of the plan's section 7 were made.
- **Built further on 22 December 2026.** Platform, ctl and FastEnv with Melt were each finished on a branch of their own, then merged here and joined. [The build checklist](../forge-build-checklist.md) says what is ticked and what is left. The sections on the three phases below describe the pass as it was.
- **Joined again the same day.** A flowd with no second user id and a set of loose ends were merged. Platform's receipt check, ctl's admission and CI memory were then connected to them. Each part is off until an operator configures it.
- The Platform executable declared none of this in the pass. Built after it: `platform/src/forge_routes.rs` and `platform/src/forge_worker.rs` serve the library's forge when `PLATFORM_FORGE_CONFIG` is set. The variable is unset by default. No table was added. Built later still: the existing `pre-receive` hook asks the trunk rule for a repository the configuration names, workflows are registered through ctl, and a landing waits on a verified receipt. Last, three joins no single product could make, each off until it is configured: `forgectl-hosted-plan --remote` reads pushed branches and publishes candidates, `runs_queue` composes and tests the head of a line (`platform/src/forge_queue.rs`), and `build_store.jobs` builds each trunk commit in a FastEnv job (`platform/src/forge/trunk_build.rs`).

## Shape

| Product  | File                                          | Holds                                                                                                                                                               |
| -------- | --------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Sharp    | `crates/sharp/src/forge.rs`                   | Write sets, a text preview of a candidate, equality by meaning, changed sources. Refusals for the merge verbs                                                       |
| FastEnv  | `crates/fastenv/src/forge_ci.rs`              | CI parity, build cache mounts, reflink, step reads                                                                                                                  |
| Melt     | `melt/crates/melt-runtime/src/forge_jobs.rs`  | Forge jobs in Melt's words, so Platform names no FastEnv type                                                                                                       |
| Melt     | `melt/crates/melt-flow/src/run_port.rs`       | A run port for command steps. `melt/crates/melt-flow-jobs` supplies forge jobs to it. No host installs it                                                           |
| Melt     | `melt/crates/melt-ui/src/read_only_page.rs`   | The read-only page model, its Chord spec and its text form                                                                                                          |
| ctl      | `ctl/crates/core/src/hosted_plan.rs`          | The hosted plan contract, its checks and its reads                                                                                                                  |
| ctl      | `ctl/crates/ci/src/hosted_plan_adapter.rs`    | The HTTP answer and the loopback listener. The program is `forgectl-hosted-plan` (`ctl/crates/hosted-plan`)                                                         |
| ctl      | `ctl/crates/flowd-protocol/src/forge_host.rs` | Workflow registration and the reuse receipt                                                                                                                         |
| ctl      | `ctl/crates/rustc-cache/src/live_refs.rs`     | Entries sorted by reference, and who may write the store                                                                                                            |
| Platform | `platform/src/forge/`                         | `code`, `workflows`, `ci`, `members`, `tickets`, `plan_client`, `queue`, `ci_memory`, `build_cache`, `build_store`, `trunk_build`, `config`, `pages`, `api`, `flow` |

Comment-only breadcrumbs sit in `ctl/crates/core/src/lanes.rs`, `ctl/crates/sandbox/src/backend.rs` and `ctl/crates/sandbox/src/protected_runner.rs`.

Pre-existing code changed in three small ways. Ten library roots gained `pub mod` lines and comments. `Repo::with_objects_in_memory` was added to `crates/sharp/src/gitlib.rs`. Platform gained a dependency on `sharp` with default features (owner decision 8).

## What each phase changed in the second pass

### Phase 1: scaffold

- **Real reads and computations.** The parts that need no authority now do their work: branch and commit lists, write sets, a candidate preview, equality by meaning, workflow digests, template checks, live commits, store sorting and page text. Each is untested, and no product path reaches it.
- **The hosted plan has two sides.** ctl owns the contract and the adapter's routing, modelled on `ctl/crates/ci/src/platform_executor.rs`. Platform owns an HTTP client with its own copy of the wire names. It links no ctl crate. `forgectl-hosted-plan` listens (`ctl-hosted-plan-adapter`, built after the pass). The client speaks every call of the contract, and the field names on the two sides were compared by reading. Platform builds one client for each project its forge configuration names. An operator starts the program.
- **The reuse receipt belongs to flowd.** Its payload names the new request, the run it reuses and the matched fingerprint. Signing refuses.
- **The queue has an actor.** `system:forge-queue` files, the entering agent is on the usage row, and the tenant pays. Built after the pass: `forge_queue.rs` files the run, and the audit row commits with it.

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

Each record of a walk is one of four things: work a seam did, a named refusal, an assumed value, or a step that was not reached. An assumed value gets its own record beside the refusal it stands in for. Work on an assumed value is marked. The pages receive seam answers only, never an assumed value or a forecast. No assumption can stand in for a green, so landing is never reached. The walk asks ctl's queue for the candidate first, and Platform's own engine when that queue refuses. ctl's admission also asks flowd for itself.

The walk reaches FastEnv through Melt. It does not reach ctl in code, or `melt_flow::run_port`, because Platform links neither. The example prints both gaps.

## Unsupported paths

These cannot be had today, so what needs them does not run:

- `ci::ProtectedGreen`. `MergeEngine::land`, `MergeQueue::admit` and `RefMover::QueueLanding` need it. Only `ProtectedGreen::prove` makes one, from a protected flowd's receipt, and no host has a protected flowd.
- `ci_memory::ProtectedReuse`. Only `ProtectedReuse::prove` makes one, from a reuse receipt. flowd signs none without the owner's approval, and none exists.

These refuse on every call:

- **Sharp:** `require_load_test`.
- **FastEnv:** `require_ci_parity`, `step_reads`, and three of the ten gaps with Docker CI. `require_reflink` refuses every probe answer but yes.
- **Melt:** `forge_jobs::plan`, `forge_jobs::complete_step_reads`, and `ForgeJobs::plan` for a job that must count as Docker CI.
- **ctl:** `QueuePolicy::Batched`. flowd's `RequestReuse` refuses until a `check_reuse` entry holds the owner's approval.
- **Platform:** every `Unbuilt` method, `job_mounts`, `pages::generated`, `tickets.apply_template`, `require_queue_run_billing` for an entry that names no agent, `require_storage_price` with no price loaded, and `require_project_reader` for a browser with no grant.

Known limits of the code that does work:

- `equal_by_meaning` does not detect every way a comment can matter. Its comment lists them: a macro that reads its caller's position, an attribute macro that reads spacing, and another file that embeds this one. It must not let a check skip.
- `preview_candidate` merges by text. It compiles nothing, and Sharp may settle a conflict it reports.
- Every `Unbuilt` refusal and every type here can be used by any caller. They are descriptions, not capability tokens, except the types with no value.

## Findings

**The land-gate fix is in the code.** The first pass and the strategy call `sharp-land-gate-policy-from-trunk-and-no-build-scripts` a blocker. It merged on 14 November 2026. `crates/sharp/src/land.rs:203` (`load_trunk_policy`) reads the policy from trunk's tree. The gate runs through the sandbox at `land.rs:303`, and the hooks come from trunk at `land.rs:323`. Build scripts are off in `crates/sharp/src/rust_analyzer_client.rs:153`. This was found by reading, not by running. The feature flag was the last block. `sharp-forge-verbs-for-library-consumers` deleted it after the pass, so nothing hides a verb. Platform links the verbs, and ctl runs `sharp compose-candidate`.

`crates/sharp/README.md` and the orphan code table of `docs/engineering-strategy.md` say so too.

**A manifest digest is resolved per commit.** The pass found no call for it. ctl added `resolve-workflow`, and `platform/src/requests.rs` uses it.

**The first push creates trunk.** The pass left this open. `trunk_rule` now lets a push create a trunk that does not exist yet and nothing more. `platform/docs/architecture.md` ("Protected refs", rule 1) already lands such a push.

**ctl's trunk and the remote's trunk are two refs.** ctl composes and lands in its own checkout. A landing also needs the candidate on the Superfield remote. `forgectl-hosted-plan --remote` now fetches the pushed branches and pushes each candidate there, and it refuses to compose while the two trunks differ. A landing still moves two refs, one after the other. When the second move fails, trunk has moved in the plan only. The agent's repeated `queue.land` repairs that while the receipt is fresh. `queue.finish_landing`, added later the same day, repairs it at any time, and only for a landing Platform recorded and ctl confirms.

**One candidate may run twice.** ctl admits a candidate on a pass in flowd's v1 ledger. Platform lands it on a v2 receipt. Since then ctl can read that same v2 attempt from flowd and verify its receipt, so one run is enough. It is opt-in on both sides (`one_run` and `--landing-workflow`). ctl's gate policy for `merge-feature` still needs the v1 socket. ctl's session needs `attempt_readers` in flowd's policy, or the credential of the session that runs the attempts.

**A failed run is not run again on the same commit.** Platform's idempotency key for a queue run is the candidate and the workflow. An agent that leaves the line and enters again with the same commit, on the same trunk, gets the same candidate and the same failed request. A new commit, or a trunk that moved, makes a new candidate. ctl's refusal text says so.

**A reused result had to be kept from landing.** Platform's receipt check and ctl's admission would disagree about it: ctl wants a real attempt of the candidate, and a reuse has none. So `ProtectedGreen::prove` refuses a reuse by name, and the queue's own run never asks for one. This is deduced.

**The store recorded no commit and no ticket.** Fixed in part after the pass: `forge-rustc-cache` records which commits use an entry, and Platform keeps a record of each build it opens. No build carries a ticket yet, so `GET /v1/cache` answers `null` for the bytes of each ticket, with a named reason.

**A review of the joined code found eight faults, and each is fixed, compile only, untested.** FastEnv would have refused the name of every trunk build job. A build whose job never started counted as a build of its commit. Sharp would have refused every composition in ctl's checkout, because nothing had closed pushes to Sharp's own refs there. Any agent could close a ticket by pushing one of trunk's commits under its branch name. The storage meter held a table lock and a connection across a child program. One lock covered every tenant's store. The cache read showed an empty map for a figure nobody had. The Sharp design claimed a gate that is not there by default, and the plan with this file described a deleted flag.

**Sharp's merge equality drops trailing commas.** By reading, `(1,)` and `(1)` compare equal in `ast_equivalence::ast_equal`. The compile gate stands behind it there. The new call does not reuse it.

**An unshared plan could lose a queued ticket.** Two `forgectl queue-add` commands at once could both report success, and one ticket was gone, because `local.json` merged `merge_queue` as one whole value. Fixed after the pass in `ctl/crates/core/src/plan/sidecar.rs`: the queue is merged one ticket at a time. Compile only, untested.

**A split budget locks out an older `forgectl`.** `plan.yaml` moves to format version 9 when a project sets one. A `forgectl` that does not know it reads the plan and refuses to save it. The hosted call needs an explicit opt-in.

## Blockers, by owner

| Blocker                                                                                                                                                                                                                                                                  | Owner           |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------- |
| Nothing of the forge is tested, in any product                                                                                                                                                                                                                           | each            |
| No protected flowd is installed (`flowd-protected-install-on-hosted-platform`), so nothing lands. The closed-account profile needs no second user id. Whether it meets the owner's decision of 25 November 2026 is open. No host qualifies, and it covers no FastEnv job | ctl, owner      |
| A protected landing needs matching settings in three places: Platform's two key settings and `one_run`, ctl's landing flags, and flowd's `attempt_readers`. No runbook lists them                                                                                        | ctl, Platform   |
| The batched policy refuses. The enforced reuse of a check is written and off: it waits on two weeks of predictions, the owner's approval and a protected flowd                                                                                                           | ctl, owner      |
| No recorded run proves the CI profile, no reflink was observed inside a job, and no step read record of a real job can be complete                                                                                                                                       | FastEnv         |
| No Melt app that Platform hosts runs a flow with forge jobs. That such apps are melt-flow's consumers is deduced (`docs/engineering-strategy.md`, "Orphan code decisions")                                                                                               | Melt            |
| No price for stored bytes or for a build of trunk is loaded. Whether a store's bytes may be deleted when its tenant's balance runs out is open. Until then nothing is deleted for it, and the debt has no bound (`platform/docs/billing.md`)                             | owner           |
| Lifting the protection of a ref: the tenant's owner by proof of the recovery key. This is deduced and not confirmed, and nothing is built (`platform/docs/architecture.md`)                                                                                              | owner, Platform |

## Retained versus throwaway

Candidates to keep, each through a normal feature with tests and review:

- The traits Platform owns, `GitCodeReader`, `SharpEngine`, `Command`, `ForgeError` and the types with no value.
- The hosted plan contract, on both sides, with a test that holds the two copies equal.
- The read functions of `sharp::forge`, the page model, and the reuse receipt payload.

Throwaway:

- `flow::walk`, its records and the example.
- The paths in `api::OPERATIONS`. Each is a guess, and the routes and the catalog rows are made from the table.
- The volume names in `build_cache::cache_volumes`. `JobCache` starts advisory jobs only, and the build of trunk is its one caller.
- Each `require_*` function, once the thing it refuses exists.

## Validation

The pass itself was compile only, with `CARGO_INCREMENTAL=0` and `CARGO_TARGET_DIR=$HOME/tmp/monorepo-ci-user/adhoc-20261222-150401-hosted-platform`. These two ran last, on the final code:

```sh
cargo check --offline -p fastenv -p flowd-authority -p forge-agent -p forge-ci -p forge-core -p forge-flowd \
  -p forge-flowd-client -p forge-flowd-proto-grpc -p forge-flowd-protocol -p forge-rustc-cache -p forge-sandbox \
  -p forge-workflow -p forgectl -p melt-cli -p melt-example-wham-demo -p melt-flow -p melt-runtime -p melt-test \
  -p melt-ui -p nexum -p sharp -p superfield-platform -p workctl
cargo check --offline -p superfield-platform --example forge_flow_review
```

Both finished with exit code 0 and no warning. The first is every changed package and every workspace package that depends on one through a normal or build dependency.

Not done: tests, fixtures, runtime probes, benchmarks, deployments, lint, format, `scripts/ci-gates.sh` and `scripts/check-product-deps.py`. Sharp was not checked with `non-selection-verbs` in this pass. Platform's defeat build was not checked.

After the products were merged and joined, these ran on the final code:

```sh
cargo check --offline -p superfield-platform -p forgectl -p forge-hosted-plan -p forge-flowd -p workctl -p sharp \
  -p fastenv -p melt-runtime -p melt-flow -p melt-flow-jobs -p melt-ui -p forge-rustc-cache -p melt-cli --all-targets
cargo check --offline -p superfield-platform --features defeat-hooks --bins
python3 scripts/check-product-deps.py
```

Both compiles finished with exit code 0 and no warning. The boundary reader exits 1 with one line: `ctl/crates/hosted-plan` links `forgectl`, which it takes for product `core`. By reading, the link stays inside ctl. `product_of` names a product's own root directory `core`, because its path has one part. The script was left as it is then. It is fixed since: a package at the root of a product's folder belongs to that product, the repository root stays `core`, and the reader exits 0.

After the review of the joined code was acted on, these ran on the final code:

```sh
cargo check --offline -j 5 -p sharp -p forge-workflow -p forge-hosted-plan -p forgectl -p workctl -p superfield-platform --all-targets
cargo check --offline -j 5 -p superfield-platform --features defeat-hooks --bins
```

Both finished with exit code 0 and no warning. No test ran, so nothing shows that the tests of these packages still pass.

After flowd's closed-account profile and the loose ends were merged and joined, these ran on the final code:

```sh
cargo check --offline -j 5 --all-targets -p superfield-platform -p forgectl -p forge-hosted-plan -p forge-flowd -p workctl \
  -p sharp -p fastenv -p melt-runtime -p melt-flow -p melt-flow-jobs -p melt-ui
cargo check --offline -j 5 -p superfield-platform --features defeat-hooks --bins
python3 scripts/check-product-deps.py
```

All three finished with exit code 0, and the compiles gave no warning. The new database statements of schema version 38 never ran against a database.

After a review of that code, its eight findings were answered, and this ran on the result:

```sh
cargo check --offline -j 5 --all-targets -p forge-core -p forge-flowd-protocol -p forge-flowd-proto-grpc -p forge-flowd \
  -p forge-workflow -p forge-hosted-plan -p forge-ci -p forgectl -p workctl -p superfield-platform
```

It finished with exit code 0 and no warning. `ctl/scripts/install-flowd.sh` changed too, and nothing parsed or ran it.

Compilation shows only that the checked targets type-check together. It does not show correct behavior, security or unchanged behavior.
