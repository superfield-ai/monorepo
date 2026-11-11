# Chord — the protocol contract

`chord/` is the **single normative source of truth** for the Chord protocol: the
language-neutral wire contract for Superfield's generative / server-driven UI. It
defines what every conformant implementation must agree on and **nothing about how
any of them are built**.

**This directory holds NO implementation code.** No runtime, no server, no client,
no test harness. Only the frozen contract and the artifacts that make it
machine-checkable. Implementation lives elsewhere (see below).

## What lives here (all normative)

| Artifact | Role |
|----------|------|
| `schema.json` | Strict JSON Schema for the domain spec — the **down** wire format (entities, views, surfaces, actions, roles). A spec is a domain model, never a UI tree. |
| `capabilities.json` | The **normative** capability registry: every capability token mapped to its `effect`, `requiredAuthority`, and `privileged` flag, versioned by `registryVersion`. Promoted to normative in this refactor (decision D1). |
| `frames.md` | The transport / frame protocol: JSON text frames over WebSocket — framework frames (authoritative session core) and studio frames (additive tooling extension), plus server-stamped identity and token gating. |
| `conformance/VECTOR-FORMAT.md` | The frozen `(spec → expected-observation)` golden-vector format: the semantic field skeleton every vector uses, the never-literal rule (no DOM/pixels), and the accept/reject + diagnostic-kind + accessibility + capability-intent + propagation assertion classes. |
| `conformance/vectors/verdict/` | The four frozen verdict vectors: `accept`, `missing-version`, `wrong-version`, and `unknown-component`. |
| `runtime-v1.pin.json` | The pin for `runtimeVersion` 1. It names every normative file here with its SHA-256 digest. It also records `runtimeVersion` and `registryVersion`. |

<!-- SCOUT(web-reference-server-bound-chord-role) DOC: frames.md is pinned, so no marker sits in it; its §2 role bullet ("an opaque string supplied by the client at join") and §4.1 join must state that the role comes from an app-signed join ticket the server verifies, and that a join with no valid ticket is refused or bound to `watch`; update the frames.md digest in runtime-v1.pin.json in the same commit. -->

<!-- SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) DOC: frames.md (pinned) lines 1-19 must name chord-server-rs as the reference server, the one CI runs, and either make the byte-compatibility claim true with shared frame vectors or remove it (SUITE-12); §6.4, the §4.4 bullet, §13 MUST item 6 ("nav is NOT authority-gated") and the Summary must say `nav` needs `view.navigate`, as must conformance/VECTOR-FORMAT.md ("the one op not authority-gated"; pinned, so no marker sits in it) and the `view.navigate` requiredAuthority text in capabilities.json ("never token-gated"; JSON, so no marker), each digest re-pinned; §1 must state the inbound frame size cap and the bounded outbound queue; each of the 15 MUST items in §13 gets a pinned vector or is marked not normative; re-pin its digest. -->

<!-- SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: capabilities.json (JSON, pinned) must drop `surface.promote` or gain a wire operation for it (SUITE-13); decision pending: if it is dropped, conformance/VECTOR-FORMAT.md (pinned, so no marker sits in it) must drop `surface.promote` from its capability token list in the `capabilityIntents` section, and both digests are re-pinned; keep one copy of schema.json and capabilities.json and make studio/chord-runtime-js/ and melt/crates/melt-ui/contract/ generated or linked from this directory. -->

<!-- SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) ADD: new verdict vectors conformance/vectors/verdict/script-key, extra-property and bad-prop-type (each expecting reject with kind `schema`), an oversize-frame vector, and their digests in runtime-v1.pin.json; update the "four frozen verdict vectors" row above. -->

<!-- SCOUT(docs-reconcile-canonical-documents-with-code) DOC: frames.md:69 (pinned) says `watch` is observe-only while §6.4 lets any joined actor send `nav`; reconcile the two sentences (the nav gate in chord-rs-schema-gate-frame-limits-and-one-contract settles it) and add the one-membership-per-connection rule pinned by vectors/membership to §4.1; re-pin its digest. -->

The prose specification (`docs/protocol.md`) remains the human-readable normative
document; the artifacts here are its machine-checkable projections and MUST stay
reconciled with it.

## The pin

`runtime-v1.pin.json` freezes `runtimeVersion` 1 inside the monorepo.
Every file in this directory is normative except the two `README.md` files and `REFACTOR-PLAN.md`.
The pin must name each normative file.
A change to a pinned file is a contract change.
Make it on purpose, and update the digest in the same commit.

`chord-server-rs` checks the pin in CI with `tests/contract_pin.rs`.
That check fails on an edited file, a missing file, or a file the pin does not name.
It also fails when `schema.json` allows any `runtimeVersion` other than `"1"`.
It also fails when `capabilities.json` declares a different `registryVersion`.
The server refuses to boot on a contract that does not match the pin.

## Who consumes it

Exactly one contract, consumed **identically** by three independent
implementations — none of which lives in this directory:

- **`chord-server-rs/`** — the independent Rust server + validator.
- **`chord-client-js/`** — the Alpine.js + HTML-templates client (replaces the
  retired Lit `fabric/`).

Each fetches or embeds these artifacts, parses them with a plain JSON / Markdown
reader, and agrees on capability semantics, spec legality, frame shapes, and
conformance verdicts. `entity.save` means the same effect everywhere; the server
is always the sole authority boundary.

## The rule

An independent implementation in any language must be able to reach conformance by
reading **only** what is in `chord/` — never by importing a reference codebase.
The proof is the conformance suite: two implementations that share no code pass the
same golden vectors. If a fact is needed to interoperate, it belongs here; if it is
a build choice, it does not.

## Summary

- `chord/` is the one normative source of truth for the Chord protocol; it holds
  no implementation code.
- Contents: `schema.json` (spec wire format), `capabilities.json` (now-normative
  capability registry), `frames.md` (transport frames), and
  `conformance/VECTOR-FORMAT.md` (golden-vector format).
- Consumed identically by `chord-server-rs` and
  `chord-client-js`; the server is always the authority boundary.
- Conformance is provable from these artifacts alone — no reference-code import
  required.
