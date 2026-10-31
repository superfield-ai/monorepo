# ctl decisions

Entries record a build that a library could have covered, and the step of "Buy versus build"
(`docs/engineering-strategy.md`, section 3) that decided it. Newest first.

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
