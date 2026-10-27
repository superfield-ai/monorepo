# Hero Pass synthesis candidate

This is a compile-only architecture proposal. It is not deployable, not tested and not a release candidate. No planner feature is delivered or closed by it. The [coverage map](coverage.md) lists all 66 open features (27 October 2026) with the seam and breadcrumbs of each, or the reason one has none.

## Scope

- Branch `adhoc/20261027-024619-hero-pass-synthesis`, unmerged, with main `397fc726` merged in.
- No plan edit, claim, gate, GitHub issue or pull request was touched.
- The first pass (`e1f504fa`) restored seven clobbered crate roots and built the first scaffold. This second pass reconciled that scaffold with the Platform code main added since: billable admission, EULA training provenance, recovery-key provisioning and source snapshot pinning.

## Shape

Phase 1 added inert, additive modules in each owning product. FastEnv: lifecycle, containment, watchdog, network, placement, reservations, log pipeline, sender binding, registry source, foundation, efficiency and `conformance::foundation`. CCSD: binding and log monitor. ctl: core evidence and batches; ci check evidence, flake audit and selection; sandbox native execution and protected runner. Melt: provider migration, credential start, scheduler, Compose plan and graph. Platform (library target only): customer work, dispatch, executors, rights, recovery, audit, engine evaluation, telemetry and catalog. Blueprint: `tooling/port.ts`.

Phase 2 refactors, driven by the scaffold and by main's new code:

- Platform proposals that main now implements were removed, not kept as duplicates: source pinning (`requests::pin_and_materialize_snapshot`), billable admission (`requests::submit_op`), request kinds (`requests::Kind`), effective rights (`eula.rs`) and recovery-key provision, rotation and revocation (`claims.rs`). `AdmittedRequestRef` and `RightsProvenanceRef` copy the columns main persists instead.
- `customer_work.rs` held every product seam. Dispatch and cancellation moved to `dispatch.rs`, executors to `executors.rs` (one intent per executor feature) and engine evaluation to `engine_evaluation.rs`.
- FastEnv seams now reuse existing types instead of copies: `ExecutionIdentity` holds `journal::ProcessIdentity`, sender binding compares `socket_grant::Peer` with `Enrollment`, the lifecycle server is the server side of `backend::{Envelope, Mutation, Backend}` (the duplicate `WorkloadIntent` was dropped) and the live registry source implements the existing `layer_cache::DescriptorSource`.
- `DeadlineIntent` moved from containment to its own `watchdog.rs`.
- The first pass gave Platform a dev-dependency on FastEnv for the example. `scripts/product-deps.toml` allows Platform only Melt and Wham, so that dependency was removed. The FastEnv-level checks moved to `melt_runtime::runtime_review`, and the example reaches them through Melt.
- Features named only in a shared breadcrumb got their own seam or a recorded reason (coverage map).

Phase 3 is `melt_runtime::runtime_review::review` feeding `platform/examples/customer_work_review.rs`. The runtime review compares the desired deployment, prepared identity, sender, streams, network, descendants, watchdog, scheduler and Compose proposals. The example adds the product, dispatch, executor, CCSD binding, rights, recovery, telemetry, catalog and engine checks, and lists disconnected owners. `Review::execute` always returns `Err(NotExecutable)` and `main` exits 2. It was compiled and never run. `forge_ci::selection::CiReviewPlan` does the same for CI proposals.

## Unsupported paths

- `fastenv::registry_source::LiveRegistrySource::describe` always refuses with `authority-unavailable`. Nothing constructs it.
- Every trait added here has no implementation. ctl's `backend_available(CiBackend::Fastenv)` still answers false.
- `blueprint/tooling/port.ts` exports `unported`, which throws.

## Retained versus throwaway

Retain as candidate foundations (each still needs ordinary feature work, tests and review): the per-feature intent types and traits, `ExecutionIdentity`, the two log cursor types, `CandidateBinding`, `conformance::foundation::FoundationContract`, `executors::ExecutorAdapter` and `dispatch::DurableDispatch`.

Throwaway: the example, `runtime_review`, `CiReviewPlan::mismatched_bindings`, `StartRecipe::describe`, `placement::lifecycle_obligations`, `ExecutorIntent` and `CustomerWorkIntent`. Public proposal types can be built by any caller. They are not capability tokens.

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

Compilation shows only that the checked targets type-check together. It does not show unchanged behavior, security or correctness.
