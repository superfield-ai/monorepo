# chord-server-rs

An independent Rust implementation of the frozen `chord/` contract
(`chord/schema.json` + `chord/capabilities.json` + `chord/frames.md`). It
shares **zero code** and **zero import surface** with the JS/TS tree
(`fabric/`, `testkit/`, `chord-server-ts/`) — enforced by
`tests/no_shared_code.rs`.

Two cross-language proofs live here:

- **Verdict-level (D2, issue #71).** `tests/conformance_verdict.rs` grades
  the four frozen golden vectors under `chord/conformance/vectors/verdict/`
  and asserts this crate's accept/reject verdict + diagnostic-kind SET
  matches each vector's recorded `.expected.json` half exactly. See
  `chord/conformance/VECTOR-FORMAT.md` §5 for the normative contract this
  crate reproduces, including the version-skew carve-out.
- **Over the wire (issue #72).** An axum + tokio-tungstenite `/ws` server
  (`src/server.rs`, `src/session.rs`) implements chord/frames.md's
  normative framework core (`join`/`doc-op`/`spec-op`/`nav` in;
  `state`/`denied`/`error` out) — per-session authoritative state, the
  frozen-baseline authority gate (C6), full-state broadcast, presence
  ordering, byte-exact reason strings, and both path-containment escape
  defenses (`src/path_contain.rs`). `tests/ws_conformance.rs` drives it over
  a REAL `/ws` connection. `test/chord-server-rs-conformance.test.ts` (repo
  root) boots the compiled binary and grades it against
  `chord/conformance/vectors/verdict/` through the Vamp runner's
  `--endpoint` seam (`vamp/clients/ws-endpoint-client.ts`) — the headline
  cross-language milestone (chord/REFACTOR-PLAN.md Phase 5).

A third check pins the contract itself.
`src/pin.rs` holds `verify_contract_pin`.
It checks `chord/` against `chord/runtime-v1.pin.json` by SHA-256 digest.
`tests/contract_pin.rs` runs it on the checkout and on drifted copies in a temp directory.
It also checks that `chord-runtime-js` embeds the pinned `schema.json` and `capabilities.json`.
`tests/conformance_verdict.rs` checks the pin before it grades.
It also requires exactly the four frozen vectors.
The `chord-server` binary refuses to boot when the pin check fails.
`scripts/ci-gates.sh ci` at the monorepo root runs every test in this crate.

Out of scope for this crate (see `chord/REFACTOR-PLAN.md` Phase 5):
anything below verdict + diagnostic-kind granularity for the a11y/
capability-intent/propagation classes (c/d/e), and the studio/tooling
frames (frames.md §12).

## Running the tests

```bash
cargo test -p chord-server-rs --test conformance_verdict
cargo test -p chord-server-rs --test contract_pin
cargo test -p chord-server-rs --test ws_conformance
cargo test -p chord-server-rs
```

## Running the server

```bash
cargo run -p chord-server-rs --bin chord-server
# PORT=0 SF_HOST=127.0.0.1 SF_PROJECT=examples/markdown-editor cargo run -p chord-server-rs --bin chord-server
```

Prints one JSON boot line (`{"url":...,"port":...}`) to stdout, then serves
`/healthz`, `/ws`, and the frozen `chord/*` artifacts (plus the additive
`POST /chord/validate` verdict endpoint — see `src/server.rs`) forever.

## Public API

- `Verdict`, `DiagnosticKind` — the frozen observation vocabulary.
- `Observation` — `{ verdict, diagnostic_kinds }`, what a conformant
  implementation emits for one spec.
- `component_registry(&Value) -> BTreeSet<String>` /
  `capability_registry(&Value) -> BTreeSet<String>` — extract the known
  component names / capability tokens from a parsed `chord/schema.json` /
  `chord/capabilities.json`.
- `validate_spec(&Value, &BTreeSet<String>, &BTreeSet<String>) -> Observation`
  — the validator entrypoint.
- `pin::verify_contract_pin(&Path) -> Result<ContractPin, PinError>` — the
  check that `chord/` is exactly the pinned `runtimeVersion` 1.
- `session::{Hub, Session, Authority, is_allowed, op_capability}` — the
  authoritative in-session state and authority gate (frames.md §4/§6/§10).
- `server::{build_app, serve, BuildOpts}` — the axum HTTP + `/ws` boot.
- `path_contain::contained_path` — the shared containment guard (frames.md
  §10.5).
