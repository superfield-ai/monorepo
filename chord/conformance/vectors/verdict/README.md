# Verdict-level conformance vector profile

This directory is the **verdict-level vector profile** described in
[`chord/conformance/VECTOR-FORMAT.md`](../../VECTOR-FORMAT.md) §5. It is the
target a **headless / non-JS engine** — e.g. `chord-server-rs`, or any pure
validator with no accessibility, capability-intent, or cross-actor surface — is
run against to demonstrate conformance with the TS reference.

Every `<name>.expected.json` here pins **only** assertion classes **(a) `verdict`**
and **(b) `diagnosticKinds`** (VECTOR-FORMAT §2.1–§2.2). Classes (c) accessibility,
(d) capabilityIntents, and (e) propagation are deliberately **omitted**, so by the
grader's absent-field rule (§2.6) a verdict-only engine is graded on exactly the
two classes it can produce — with **no false green**: an engine that reports
nothing still fails (a)+(b).

This is a **separate** directory from the flagship fixtures under
`examples/markdown-editor/tests/fixtures/` (`baseline`, `nav-surface`,
`invalid-nav`), which all assert c/d/e and are therefore **not** a valid target
for a verdict-only engine (§5.2). Only the runner, the `ConformanceClient` port,
and `gradeObservation` are shared across the two paths; the vector set differs.

## The four vectors

<!-- SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) ADD: three reject vectors here, `script-key` (a surface node with a banned `script` key), `extra-property` (an undeclared property) and `bad-prop-type` (a nested object in `props`), each expecting `reject` with `["schema"]`; add their rows to the table below, their digests to runtime-v1.pin.json, and rename the heading. -->

| Vector | Spec defect | Expected `verdict` | Expected `diagnosticKinds` |
|--------|-------------|--------------------|----------------------------|
| `accept` | none — minimal valid spec (`runtimeVersion "1"`, one entity, `surfaces.desktop`) | `accept` | `[]` |
| `missing-version` | `runtimeVersion` omitted | `reject` | `["schema"]` |
| `wrong-version` | `runtimeVersion` set to `"2"` | `reject` | `["schema", "version-skew"]` |
| `unknown-component` | `surfaces.desktop` node `component: "spaceship"` | `reject` | `["schema", "unknown-component"]` |

`missing-version` is the **empty/missing-`runtimeVersion` carve-out** (§5.1(1)):
a missing version is the schema's `required` concern, so `version-skew` is **NOT**
emitted (that would double-report) — only `schema`. `wrong-version` (`"2"`) is not
in the schema enum `["1"]` **and** trips the compat check, so it carries **both**
`schema` and `version-skew`.

## Running

```
bun vamp/conformance-runner.ts \
  --vectors chord/conformance/vectors/verdict \
  --client  vamp/clients/verdict-client.ts
```

`vamp/clients/verdict-client.ts` is the reference **browser-free, server-free**
verdict-only `ConformanceClient`: it runs the reference validator
(`chord-runtime-js/validator.js`) on each spec and emits only `{ verdict, diagnosticKinds }`.
A conformant Rust engine substitutes its own `--client` module reproducing these
four observations. Exit `0` iff all four grade; a missing/empty directory or any
class failure exits `1` (loud-fail, never a silent green).
