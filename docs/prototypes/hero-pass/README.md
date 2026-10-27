# Hero Pass synthesis candidate

This is a compile-only architecture proposal. It is not deployable, not tested, and not a release candidate. No planner feature is delivered or closed by it. The [coverage map](coverage.md) lists all 67 open features (27 October 2026), the seam and breadcrumb for each, and the 12 with no code seam.

## Scope

- Branch `adhoc/20261027-024619-hero-pass-synthesis`, unmerged, based on main `61233b6b` (merged in).
- No plan edit, claim, gate, GitHub issue or pull request was touched.
- Earlier checkpoint commits on this branch overwrote the `lib.rs` of seven crates (fastenv, forge-ci, forge-core, forge-sandbox, melt-cred, melt-flow, melt-runtime) with placeholder text. That was found in the final review and restored byte for byte from main. Only additive `pub mod` and `pub use` lines were re-added. Those commits also referenced modules and types that did not exist, so earlier compile claims do not stand. Compile evidence below is from this pass.

## Shape

Phase 1 added inert, additive modules in each owning product: FastEnv lifecycle, containment, network, placement, reservations, log pipeline and sender binding; CCSD binding and log monitor; ctl core evidence and batches, ci check evidence, flake audit and selection, sandbox native execution and protected runner; Melt provider migration, credential start, scheduler, Compose plan and graph; Platform customer work, rights, recovery, audit and telemetry catalog; Blueprint's `tooling/port.ts`.

Phase 2 refactors, driven by the scaffold:

- `fastenv::lifecycle::ExecutionIdentity` replaces duplicated identity fields in prepare and sender observations.
- Log cursors now wrap the existing `backend::LogCursor` and `IncarnationId` instead of inventing string and byte forms. The CCSD monitor source uses the same segment and offset shape.
- Network, reservation and descendant intents now carry typed incarnation, scope and generation so one review can compare them.
- Melt's provider migration no longer re-exports FastEnv modules. Consumers import FastEnv directly.
- Breadcrumbs naming feature IDs that do not exist or are already done were replaced with live IDs.

Phase 3 is `platform/examples/customer_work_review.rs`. It takes typed proposal inputs and returns a `Review` of structural mismatches. `Review::execute` always returns `Err(NotExecutable)` and `main` exits 2. It was compiled and never run. Platform gained a library target (`platform/src/lib.rs`) for the proposal modules and two dev-dependencies (fastenv, melt-flow) used only by the example. `forge_ci::selection::CiReviewPlan` does the same for CI proposals.

## Retained versus throwaway

Retain as candidate foundations (each still needs ordinary feature work, tests and review): the typed intent shapes, `ExecutionIdentity`, the two log cursor types, the authority traits with associated verified types, `CandidateBinding`.

Throwaway: the example, `CiReviewPlan::mismatched_bindings`, `StartRecipe::describe`, obligation lists and `Review`. Public proposal types can be built by any caller. They are not capability tokens.

## Validation

Compile only, with a private target directory. No tests, fixtures, runtime probes or benchmarks were created or run. Lint and format were not run. Blueprint was bundled with `bun build`, not type-checked.

```sh
cargo check --offline -p fastenv -p forge-core -p forge-sandbox -p forge-ci -p ccsd-protocol \
  -p melt-cred -p melt-flow -p melt-runtime -p superfield-platform --lib --bins --example customer_work_review
cargo check --offline -p forgectl -p workctl -p forge-workflow -p forge-agent -p forge-flowd
bun build blueprint/tooling/port.ts --outfile <scratch>/port.js
```

Compilation shows only that the checked targets type-check together. It does not show unchanged behavior, security or correctness.
