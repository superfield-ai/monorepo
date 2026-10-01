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

The prose specification (`docs/protocol.md`) remains the human-readable normative
document; the artifacts here are its machine-checkable projections and MUST stay
reconciled with it.

## Who consumes it

Exactly one contract, consumed **identically** by three independent
implementations — none of which lives in this directory:

- **`chord-server-ts/`** — the reference TypeScript server.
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
- Consumed identically by `chord-server-ts`, `chord-server-rs`, and
  `chord-client-js`; the server is always the authority boundary.
- Conformance is provable from these artifacts alone — no reference-code import
  required.
