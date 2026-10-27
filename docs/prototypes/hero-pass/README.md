# Hero Pass synthesis candidate

This is a compile-only architecture proposal. It is not deployable, not tested and not a release candidate. No planner feature is delivered or closed by it. The [coverage map](coverage.md) lists all 67 open features (27 October 2026) with the seam and breadcrumbs of each. Every feature now has its own seam.

## Scope

- Branch `adhoc/20261027-024619-hero-pass-synthesis`, unmerged, with main `397fc726` merged in.
- No plan edit, claim, gate, GitHub issue or pull request was touched.
- The first pass (`e1f504fa`) restored seven clobbered crate roots and built the first scaffold. The second pass (`cdb9edce`) reconciled that scaffold with the Platform code main added since: billable admission, EULA training provenance, recovery-key provisioning and source snapshot pinning.
- The third pass gave the twelve features that lacked their own seam a record seam: acceptance and defeat-run contracts, a CI coverage requirement, two decision records, a launcher retirement inventory and a defeat-hook inventory. None records a pass, a decision or a removal.

## Shape

Phase 1 added inert, additive modules in each owning product. FastEnv: lifecycle, containment, watchdog, network, placement, reservations, log pipeline, sender binding, registry source, foundation, efficiency and `conformance::foundation`. CCSD: binding and log monitor. ctl: core evidence and batches; ci check evidence, flake audit and selection; sandbox native execution and protected runner. Melt: provider migration, credential start, scheduler, Compose plan and graph. Platform (library target only): customer work, dispatch, executors, rights, recovery, audit, engine evaluation, telemetry and catalog. Blueprint: `tooling/port.ts`.

Phase 2 refactors, driven by the scaffold and by main's new code:

- Platform proposals that main now implements were removed, not kept as duplicates: source pinning (`requests::pin_and_materialize_snapshot`), billable admission (`requests::submit_op`), request kinds (`requests::Kind`), effective rights (`eula.rs`) and recovery-key provision, rotation and revocation (`claims.rs`). `AdmittedRequestRef` and `RightsProvenanceRef` copy the columns main persists instead.
- `customer_work.rs` held every product seam. Dispatch and cancellation moved to `dispatch.rs`, executors to `executors.rs` (one intent per executor feature) and engine evaluation to `engine_evaluation.rs`.
- FastEnv seams now reuse existing types instead of copies: `ExecutionIdentity` holds `journal::ProcessIdentity`, sender binding compares `socket_grant::Peer` with `Enrollment`, the lifecycle server is the server side of `backend::{Envelope, Mutation, Backend}` (the duplicate `WorkloadIntent` was dropped) and the live registry source implements the existing `layer_cache::DescriptorSource`.
- `DeadlineIntent` moved from containment to its own `watchdog.rs`.
- The first pass gave Platform a dev-dependency on FastEnv for the example. `scripts/product-deps.toml` allows Platform only Melt and Wham, so that dependency was removed. The FastEnv-level checks moved to `melt_runtime::runtime_review`, and the example reaches them through Melt.
- Features named only in a shared breadcrumb got their own seam or a recorded reason (coverage map).

Third-pass seams:

- Acceptance and defeat runs. `fastenv::conformance::acceptance` holds `AcceptanceContract`, `RecordedRun` and `AcceptanceRefusal`. It reuses the conformance `Subject`, `EvidenceTier`, `CaseResult` and `Outcome`. It defines `I5_DEFEAT_RUN` (fastenv-defeat-run-i5) and `NATIVE_CONTAINMENT_PROTOTYPE` (fastenv-native-containment-prototype). Melt reuses it for `scheduler::RECOVERY_ACCEPTANCE` (melt-scheduler-recovery-acceptance). Platform may not link FastEnv, so `superfield_platform::acceptance` is a smaller copy with the four product contracts: hosting UI, org VM, runtime vision, and tasks and CI. Every contract is version 0, and a version 0 contract always refuses. A run claiming a tier above its provider's ceiling is refused as relabelled. Skips, missing cases, missing real processes, advisory evidence and substitutes are refused too.
- CI coverage. `forge_ci::selection::FASTENV_COVERAGE` reads the existing `PackageSelection` record (fastenv-ci-regression-coverage). It counts no `all` run, because fastenv is in no CI lane today. CI selection is unchanged.
- Decisions. `placement::OrgVmDesignQuestion` (fastenv-ext-vm-design) and `placement::SiblingPlacementDecision` (runtime-sibling-placement-decision) have one state, `Unrecorded`, and refuse use. `native_nesting_standing` restates the confirmed PRD rule: a sibling is never native nesting. No canonical document was edited.
- Inventories. `melt_runtime::launcher_retirement` (melt-runtime-delete-launcher) lists launcher modules and always reports a removal blocker. `superfield_platform::defeat_hooks` (platform-defeat-hooks-test-only) lists the ten `x-defeat-*` hooks. Nine are located, and all are live and ungated in the shipped binary today. The tenth, the `x-defeat-run` prefix, was not found. Comments mark every header read in `requests.rs`, `projects.rs` and `eula.rs`. No read was changed.
- `cases.rs`: breadcrumbs at the two gap rows whose owners are no longer open say the reassignment belongs to fastenv-native-foundation-conformance. The owner strings are unchanged.

Phase 3 is `melt_runtime::runtime_review::review` feeding `platform/examples/customer_work_review.rs`. The runtime review compares the desired deployment, prepared identity, sender, streams, network, descendants, watchdog, scheduler and Compose proposals. It also reports the runtime acceptance refusals, nesting standing, the unrecorded sibling decision, open org VM design questions and launcher removal blockers. The example adds the product, dispatch, executor, CCSD binding, rights, recovery, telemetry, catalog and engine checks, the product acceptance refusals and the live defeat hooks, and lists disconnected owners. `Review::execute` always returns `Err(NotExecutable)` and `main` exits 2. It was compiled and never run. `forge_ci::selection::CiReviewPlan` does the same for CI proposals.

## Unsupported paths

- `fastenv::registry_source::LiveRegistrySource::describe` always refuses with `authority-unavailable`. Nothing constructs it.
- Every trait added here has no implementation. ctl's `backend_available(CiBackend::Fastenv)` still answers false.
- `blueprint/tooling/port.ts` exports `unported`, which throws.
- Every `AcceptanceContract::refusals` and `review` returns at least `ContractIsProposal` while the version is 0. Neither type has an accepted state.
- `require_org_vm_design` and `SiblingPlacementDecision::require_recorded` always refuse, and `removal_blockers` always includes `NativeDefaultNotRecorded`.
- The ten `x-defeat-*` hooks remain live in the shipped Platform binary. That is a known security defect owned by platform-defeat-hooks-test-only, and this pass does not fix it.

## Retained versus throwaway

Retain as candidate foundations (each still needs ordinary feature work, tests and review): the per-feature intent types and traits, `ExecutionIdentity`, the two log cursor types, `CandidateBinding`, `conformance::foundation::FoundationContract`, `executors::ExecutorAdapter`, `dispatch::DurableDispatch`, the acceptance contract shapes, `PackageCoverageRequirement` and the two inventories.

Throwaway: the example, `runtime_review`, `CiReviewPlan::mismatched_bindings`, `CiReviewPlan::fastenv_coverage_shortfalls`, `PRODUCT_ACCEPTANCE`, `StartRecipe::describe`, `placement::lifecycle_obligations`, `ExecutorIntent` and `CustomerWorkIntent`. Public proposal types can be built by any caller. They are not capability tokens.

## Validation

Compile only, with a private target directory. No tests, fixtures, runtime probes or benchmarks were created or run. Lint and format were not run. Blueprint was bundled with `bun build`, not type-checked.

```sh
export CARGO_TARGET_DIR=~/tmp/hero-target
cargo check --offline -p fastenv -p forge-core -p forge-sandbox -p forge-ci -p ccsd-protocol \
  -p melt-cred -p melt-flow -p melt-runtime -p superfield-platform <every workspace dependent> --lib --bins
cargo check --offline -p fastenv --features docker --lib --bins
cargo check --offline -p superfield-platform --example customer_work_review
bun build blueprint/tooling/port.ts --outfile <scratch>/port.js
```

The third pass changed fastenv, forge-ci, melt-runtime and superfield-platform. It checked them with every workspace package that depends on them through normal or build dependencies. Blueprint was not touched.

```sh
export CARGO_TARGET_DIR=~/tmp/hero-target
cargo check --offline -p fastenv -p forge-ci -p forge-workflow -p forgectl -p melt-cli -p melt-runtime -p nexum \
  -p sf-auth -p sf-cli -p sf-db -p sf-eval -p sf-loop -p sf-serve -p superfield -p superfield-platform -p workctl --lib --bins
cargo check --offline -p fastenv --features docker --lib --bins
cargo check --offline -p superfield-platform --example customer_work_review
```

Compilation shows only that the checked targets type-check together. It does not show unchanged behavior, security or correctness.
