# ctl decisions

Entries record a build that a library could have covered, and the step of "Buy versus build"
(`docs/engineering-strategy.md`, section 3) that decided it. Newest first.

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
