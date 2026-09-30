# Chord / Vamp Refactor — Conformance-First Roadmap

The authoritative plan for the whole refactor. Every subsequent phase follows this
document. The refactor renames the protocol to **Chord** and the agent
UI-testing harness to **Vamp**, extracts the contract into `chord/`, and replaces
the retired Lit `fabric/` client with an Alpine.js + HTML-templates client
(`chord-client-js`). The company is **Superfield**.

The governing principle: **the contract and its conformance suite come first;
implementations are graded against them.** No implementation is trusted until it
passes the suite. This is why the suite is built before either server.

## Target monorepo layout

| Directory | Role | State |
|-----------|------|-------|
| `chord/` | The protocol contract (schema, capabilities, frames, conformance vector format). **No implementation code.** | contract |
| `chord-server-ts/` | Reference TypeScript server (clean refactor of today's `server/`). | server |
| `chord-server-rs/` | Independent Rust server + validator, passing the SAME suite. | server |
| `chord-client-js/` | Alpine.js + HTML-templates client. **Replaces the retired Lit `fabric/`.** | client |
| `chord-runtime-js/` | Framework-neutral shared home for `store.js`/`validator.js`/`registry.js`/`compat.js` (+ `schema.json`/`capabilities.json`), relocated from `fabric/` by #74. | runtime |
| `vamp/` | The agent UI-testing harness + conformance runner (renamed from `testkit/`). | tooling |
| `examples/` | Products built on the protocol; each carries its fixtures, prompt, scenario. | unchanged |
| `fabric/` | The retired Lit reference client. **RETIRED** (issue #74, phase 4 exit). | retired |

## Resolved decisions

- **D1 — `capabilities.json` is promoted to normative.** The capability registry
  moves into `chord/capabilities.json` as a normative artifact (was a "declared
  future normative addition"). `docs/protocol.md` §7 and §11 must be reconciled:
  §7's "the registry is not yet part of this core" language and §11's bullet
  excluding the registry from the normative core are updated to state the registry
  is normative.
- **D2 — Conformance is verdict-level, not implementation-level.** Vectors grade
  observable verdicts and semantic observations (accept/reject, diagnostic kinds,
  accessibility facts, capability intents, cross-actor propagation) — never DOM
  literals or pixels. Rust is free to implement however it likes; it must only
  pass the vectors.
- **D3 — `chord-server-rs` stack = axum + tokio-tungstenite.** Chosen as the
  default Rust HTTP + WebSocket stack. Revisitable, but the default unless a
  concrete blocker appears.
- **D4 — Build the conformance suite BEFORE either server.** The suite is the
  gate every implementation clears, so it is authored and its expected-observation
  vector halves recorded against today's `fabric/` + `server/` first, while a
  known-good reference exists to record from.
- **D5 — Doc reconciliation + renames are in scope.** `testkit/` → `vamp/`, retire
  `fabric/`, and the naming cleanup (protocol → Chord, harness → Vamp) across
  whitepaper / README / prd / protocol are part of this effort, not a follow-up.
- **D6 — `chord-server-ts` is built additively; `server/` retirement is deferred.**
  Phase 3 adds `chord-server-ts/` as a standalone package reusing the pure core,
  and leaves `server/` untouched (it is still consumed by `testkit/` and `studio/`).
  The `server/` retirement/rename lands in the final cleanup phase, not phase 3.
  Conformance is proven by `chord-server-ts/tests/conformance.test.ts` booting the
  new package through the flagship vectors.

## Phase 5 dev-scout resolutions (#70)

The Phase-5 dev-scout (issue #70) cut the seams the phase's five downstream issues
(#71-#75) needed to proceed in parallel without conflicting. Three resolutions:

- **D7 — shared-module home (relocation complete, #74).** The four
  framework-neutral modules (`store.js`, `validator.js`, `registry.js`,
  `compat.js`, plus their data deps `schema.json`/`capabilities.json`) now live at
  their fabric-independent stable home, `chord-runtime-js/`. `chord-client-js/
  runtime.js` and `agent/consumer.ts` import from `chord-runtime-js/`; every OTHER
  importer (`studio/*`, `testkit/gates.ts`, the store/validator/consumer-seam/
  capability-registry tests) was repointed there too. `server/index.ts`
  `STATIC_ROOTS` serves it (and no longer serves `fabric`) so the browser-side
  relative import resolves, and the served-client redirect + `testkit/harness.ts`
  default `clientPath` now point at `/chord-client-js/index.html`. Issue #74
  ("retire fabric/") performed this relocation and then deleted the Lit-only files
  (`runtime.js`, `index.html`, `primitives/`, all formerly under `fabric/`) and
  their Lit-only tests — `fabric/` no longer exists in the tree.
- **D8 — Vamp runner `--endpoint`/`--vectors` contract.** `testkit/
  conformance-runner.ts` gains a `--endpoint <ws-url>` CLI flag alongside the
  existing `--vectors <dir>` flag — the external-endpoint seam #72 (grading
  `chord-server-rs` over the wire) needs to point the runner at a booted server's
  `/ws` directly, with no `--client` module. This scout only parses `--endpoint`
  and loud-fails (`reason: 'client-error'`, never a silent pass) when it is
  supplied without `--client`: the built-in verdict-level WS client `--endpoint`
  will dispatch to is a follow-up implementation task #72 depends on, not built by
  this scout.
- **D9 — `testkit/` → `vamp/` rename strategy + #62 sequencing.** Issue #73 (the
  bulk directory rename + ~17-importer repoint) must land strictly AFTER #62
  ("make testkit/ example-agnostic") merges — both touch `testkit/heuristics.ts`
  and `testkit/journeys.ts` (#62 edits their content; #73 does a `git mv` of the
  whole directory plus the importer repoint), so landing #73 first would force #62
  to rebase a parameterization diff through a directory rename. **Resolved: #62
  merged** (PR #68, `4c3a8fe`) before this scout closed, so the collision this
  sequencing rule exists to avoid is moot — #73 is unblocked and may start
  immediately; its rename picks up #62's already-parameterized `testkit/
  heuristics.ts`/`testkit/journeys.ts` as a clean, content-free `git mv`.

## Phase sequence

Each phase's **exit gate is: passes the conformance suite** (from phase 2 onward).

### Phase 1 — Freeze the contract *(THIS PHASE)*
Extract and freeze `chord/`: `schema.json`, the now-normative `capabilities.json`,
`frames.md` (transport frames, from protocol.md §8), and
`conformance/VECTOR-FORMAT.md` (the frozen golden-vector field skeleton, from
protocol.md §10.1). Reconcile `docs/protocol.md` §7 and §11 for D1. Author the two
orientation docs (`chord/README.md`, this file). **Exit:** `chord/` is a complete,
self-contained, self-consistent contract that an independent implementer could work
from with no reference-code access; protocol.md no longer contradicts D1.

### Phase 2 — Build Vamp + record the vectors
Build the **Vamp conformance runner** (renamed from `testkit/conformance-runner.ts`)
and **record the expected-observation vector halves** against today's `fabric/` +
`server/`, while a known-good reference exists. The seed spec halves are the
`examples/*/tests/fixtures/` specs; each gets its `<name>.expected.json`. **Exit:**
the runner grades the reference client green through the wire and exits non-zero on
any vector failure or zero vectors executed.

### Phase 3 — `chord-server-ts` clean refactor
Build `chord-server-ts/` **additively**: a standalone package that reuses the pure
core, consuming `chord/` artifacts. **Decision (D6): `server/` is left untouched** —
it is still used by `testkit/` and `studio/`, so its retirement/rename is **deferred
to the final cleanup phase** rather than done here. `chord-server-ts` is proven
conformant by `chord-server-ts/tests/conformance.test.ts`, which boots it through the
flagship vectors. **Exit:** passes the full conformance suite.

### Phase 4 — `chord-client-js` on Alpine, retire `fabric/` *(done, #74)*
Build `chord-client-js` on Alpine.js + HTML templates, **preserving all
framework-neutral logic** (store, validator, registry semantics) **and the `__SF_*`
globals** the harness depends on. Once it reaches parity, **RETIRE `fabric/`**.
**Exit:** `chord-client-js` passes the same conformance suite the reference client
passed; `fabric/` removed (#74 relocated its four framework-neutral modules to
`chord-runtime-js/` and deleted the Lit-only rendering code).

### Phase 5 — `chord-server-rs` + rename/cleanup
Build `chord-server-rs` as an independent Rust validator + server (axum +
tokio-tungstenite, D3) passing the **SAME** suite — the first cross-language proof
that two implementations sharing no code satisfy one contract. Then complete the
`testkit/` → `vamp/` rename and the whitepaper / README / prd naming cleanup
(protocol → Chord, harness → Vamp). **Exit:** two independent servers pass the same
suite; all naming is consistent.

## The critical parity gates

The refactor is de-risked by making one thing falsifiable at every step: **does it
pass the conformance suite?**

- Phase 2 establishes the suite as the objective bar.
- Phase 3 (`chord-server-ts`) and Phase 4 (`chord-client-js`) each re-prove parity
  against it after a rewrite — a regression fails as a vector diff, not a vibe.
- Phase 5 is the headline milestone: an independent-language implementation
  (`chord-server-rs`) passing the identical suite, verdict-level (D2), is the proof
  that Chord is a real contract and not a single codebase.

No phase advances on "it renders" or "it compiles." It advances on executed
cross-actor assertions returning `{ pass, evidence }` against the frozen vectors.

## Summary

- Renames protocol → Chord, harness → Vamp; extracts the contract into `chord/`;
  replaces retired Lit `fabric/` with Alpine `chord-client-js` (done, #74).
- Target layout: `chord/` (contract, no code), `chord-server-ts/`,
  `chord-server-rs/`, `chord-client-js/`, `chord-runtime-js/` (the framework-neutral
  shared modules relocated from `fabric/`), `vamp/` (was `testkit/`), `examples/`
  (unchanged), `fabric/` (retired at phase 4, #74).
- Decisions: D1 capabilities normative (+ reconcile protocol.md §7/§11); D2
  verdict-level conformance; D3 Rust = axum + tokio-tungstenite; D4 build the suite
  before either server; D5 renames + doc reconciliation in scope (fabric/ retirement
  done, #74); D6 `chord-server-ts` built additively (reuses the pure core, `server/`
  left untouched for testkit/studio, its retirement deferred to final cleanup;
  conformance proven by `chord-server-ts/tests/conformance.test.ts` booting the
  flagship vectors); D7-D9 (dev-scout #70) shared-module home `chord-runtime-js/`
  (relocation completed by #74), the Vamp runner `--endpoint`/`--vectors` contract
  (stubbed), and the `testkit/`→`vamp/` rename sequenced strictly after #62.
- Phases: (1) freeze `chord/` *(this phase)*; (2) Vamp runner + record vectors; (3)
  `chord-server-ts`; (4) `chord-client-js` + retire `fabric/` *(done, #74)*; (5)
  `chord-server-rs` + rename/cleanup. Every phase exits by passing the conformance
  suite.
