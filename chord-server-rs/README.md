# chord-server-rs

An independent Rust validator for the frozen `chord/` contract
(`chord/schema.json` + `chord/capabilities.json`). It shares **zero code**
and **zero import surface** with the JS/TS tree (`fabric/`, `testkit/`,
`chord-server-ts/`) — enforced by `tests/no_shared_code.rs`.

This is the first cross-language proof (D2, verdict-level) that Chord is a
real contract and not a single codebase: `tests/conformance_verdict.rs`
grades the four frozen golden vectors under
`chord/conformance/vectors/verdict/` and asserts this crate's
accept/reject verdict + diagnostic-kind SET matches each vector's recorded
`.expected.json` half exactly. See
`chord/conformance/VECTOR-FORMAT.md` §5 for the normative contract this
crate reproduces, including the version-skew carve-out.

Out of scope for this crate (see `chord/REFACTOR-PLAN.md` Phase 5): the full
`/ws` server (axum + tokio-tungstenite) and anything below verdict +
diagnostic-kind granularity (DOM/pixel/message-text-level conformance).

## Running the tests

```bash
cargo test -p chord-server-rs --test conformance_verdict
cargo test -p chord-server-rs
```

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
