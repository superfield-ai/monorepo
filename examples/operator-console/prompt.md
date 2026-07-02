# Task — Operator Console

Build the **Operator Console**: the surface an operator works in to run generation
experiments and decide which generated surfaces become standard. It is itself an
application delivered over the protocol, and it is held to the **same** standard as
every application it grades — on-design, accessible, and graded (PRD §2; constraint
C13, `docs/protocol.md` §209, `docs/architecture.md` §116).

## What the operator needs to do

- **Define and track tasks.** See the experiment tasks and their status
  (defined → running → graded → closed).
- **Watch variants side by side.** See every generated Variant of the current task
  in one place, with its **quality** and **completeness** scores and its lifecycle
  status (created → observed → graded → retained | dropped), and open one to inspect
  it.
- **Review grades with evidence.** See the per-axis Grades — quality and completeness
  scored **separately**, each backed by observable evidence.
- **Approve promotions.** Promote a variant's surface into the set of standard
  surfaces (operator-gated).

## Data it binds to (session state, bound by path — never inline)

- `session.summary` — the run summary (task/variant counts, the top variant).
- `session.variants` — the Variant rows (name, quality, completeness, status).
- `session.grades` — the Grade rows (variantId, axis, score, evidence).

## Constraints

- **On-design by construction.** Compose only whitelisted design-system primitives
  (`heading`, `key-value`, `data-table`, `list`, `stack`, …). Accessibility and
  design-conformance are guaranteed by the primitives; good composition is graded.
- **No bypass (C13).** The console uses the same fabric — the same vocabulary, design
  system, validator, and accessibility floor — as every generated application. It
  invents no new component, capability, or spec vocabulary.
- **No logic in the spec (C1/C2).** The spec is a domain model (entities / views /
  surfaces / actions / roles); behaviour lives only in named, server-owned
  capabilities (e.g. `surface.promote`).
- **One model, many surfaces (C12).** A separately-designed desktop and mobile
  surface over the same model.

The flagship scenario that boots, drives, and grades this console end to end lives in
`examples/operator-console/tests/` (`flagship.ts` + `flagship.test.ts`); the console
spec it drives is `tests/fixtures/console.json`, seeded from `tests/fixtures/seed.json`.
