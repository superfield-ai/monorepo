# ctl decisions

Entries record a build that a library could have covered, and the step of "Buy versus build"
(`docs/engineering-strategy.md`, section 3) that decided it. Newest first.

## 12 November 2026: contextctl buys its line diff (`contextctl-knowledge-base-text-diff`)

- **Question.** An approver of a knowledge-base patch needs the text that will change, section by section.
  `template::diff_projections` and `template::diff_patch` render it. Build the line diff, or buy it?
- **Decision.** Buy `similar` (2.x, MIT OR Apache-2.0), with `default-features = false` and only its `text`
  feature, which pulls no dependency of its own. Step 5 of "Buy versus build" decided it: a line diff (Myers) is
  inert computation. It holds no state, schema, clock or identity (steps 1 and 2), it is not a hard part (step 3),
  and it changes only with the algorithm (step 4). `similar` is the mature, widely used Rust implementation.
  Correctness is the whole risk, so it is never hand-written. It is a plain function library, not a framework
  or a macro layer (step 6).
- **What stays ours.** The section walk, the fixed-section flag and the approver rendering are contextctl's,
  in `crates/contextctl/src/template.rs`. The diff runs over `str::lines`, so a last line with or without a
  newline is the same line, and a section whose bytes differ only there is still reported as replaced.
- **Boundary.** `crates/contextctl/tests/boundary.rs` adds `similar` to the direct allowlist. The
  `default-features = false` tree gains `similar` alone, which names no forbidden crate.

## 10 November 2026: `forge-flow-model` and `forge-flow` move to the shared `crates/` directory (`flow-crates-move-to-shared-crates`)

- **Question.** Design owner decision 1: may a product worker link the flow engine and the driver? Both crates lived in
  ctl, and ctl's rule 3 says the harness is not linked into products.
- **Decision.** Yes. The owner answered on 10 November 2026. `forge-flow-model` moved to `crates/flow-model` and
  `forge-flow` moved to `crates/flow`, beside `fastenv`, with `git mv`. Package names, versions and licenses are
  unchanged. Out of ctl they are libraries, not harness: `docs/engineering-strategy.md` lets Melt link listed
  Superfield libraries and bars only the harness binaries from products. `scripts/product-deps.toml` names them
  product `flow` and lets ctl and Melt link it. Platform and the rest still may not.
- **Neutral by test.** Neither crate depends on any ctl crate, on a crate that spawns a process or talks to a vendor,
  or on persistence. Each has `tests/boundary.rs`: a direct allowlist, a forbidden list over the whole tree, and a
  source scan (no `std::process` in `forge-flow`, no path into ctl in either). The checks are functions, and defeat
  tests feed them a bad input.
- **The last `forge-core` uses, cut without a behaviour change.** The capability name vocabulary
  (`capability_names`), `validate_mounts` (now `forge_flow_model::cache`) and `has_cycle_via` (now in
  `forge_flow_model::transitions`) are pure, so they moved into `forge-flow-model`. `forge-core` re-exports each, so
  every existing path still resolves. The condition evaluator and `CONDITION_TRUTH_TABLE` were already
  `forge-flow-model`'s. The one real `Database` user was `executor.rs` (`run_to_completion`, `StepRunner`,
  `StepContext`, `StepReply`, `FlowRunError`). No workctl command calls its loop, and workctl uses only
  `FlowRunError`. A loop over a whole `Database` belongs to the ledger, so the file moved to `forge-core` as
  `flow_run.rs`, unchanged apart from its imports. The driver is the engine. Deleting the dead loop is a separate
  feature, because this one changes no behaviour.
- **Tests that read ctl's own flows moved out.** `repository_flows_parse.rs` in ctl's tests holds the sweeps over
  ctl's `flows/` directory, with a guard that fails on zero files. The converter's own fixtures stay with the crate,
  so its sweep needs five files, not six.
- **Not claimed.** No Melt crate links the two crates yet. That is `melt-flow-product-worker-host`.

## 10 November 2026: workctl executions stay rows, and the driver is seeded from them (`workctl-loops-on-the-flow-driver`)

- **Question.** Design open question 2: does a `flow_executions` row in flight at the cut-over migrate to an event log,
  or finish on the old loop?
- **Decision.** Neither. The row stays the record. `RowLog`, a `LogStore` over the row, seeds the driver with
  `ExecState::adopt` when the log is empty, so an in-flight execution finishes on the new driver, once, from the step its
  row stands on. No library and no new format. The full reasons are in `technical/store-formats.md`, decision 6.
- **Hard rule met.** The execution is not stranded, because its current step is in flight. It is not advanced twice,
  because one loop advances it and one record holds the result. `one_driver` has the test, and
  `scripts/defeat-one-driver.sh` has the defeat run.
- **Not claimed.** The vendor CLI port and the run executor port do not honour the attempt key. A SIGKILL between the
  effect and the row save still reissues that one step, as step 7 states.

## 31 October 2026: the fastenv wire adapter speaks the frames and adds no library (`ctl-native-ci-wire-adapter`)

- **Question.** Should ctl link fastenv's client (`fastenv::backend::WireBackend`) or melt-runtime to reach the native
  server, or buy a client library?
- **Decision.** Neither. `crates/sandbox/src/native_wire.rs` writes the version 1 line protocol itself, over
  `std::os::unix::net::UnixStream`, with `serde_json` and `ring`, which the crate already depends on. No dependency
  was added.
- **Step 3 and rule 3.** The harness is not linked into products and products are not linked into the harness.
  `scripts/product-deps.toml` allows ctl neither link. ctl speaks the documented protocol, as `melt-flow` speaks
  flowd's.
- **Step 4.** The wire format is a public spec in `crates/fastenv/docs/service-seam.md`: one JSON line each way. A
  client for one JSON line needs no framework.
- **Step 5.** The inert pieces are bought. SHA-256 and ES256 verification come from `ring`. JSON comes from
  `serde_json`. The canonical-JSON body digest is about twenty lines, checked against a hand-computed vector.
- **Receipts.** Authenticating the provider is trust-model code (step 2), so ctl builds the check and imports only the
  signature primitive. The verifier key comes from operator enrollment in `NativeApproval`, never from the provider.
- **Guard.** `ctl_manifests_do_not_link_fastenv_or_melt` keeps the names out of every ctl manifest. The dependency
  lint (`scripts/check-product-deps.py`) needs no new allow row.
