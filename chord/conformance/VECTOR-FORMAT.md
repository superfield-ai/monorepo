# Chord Conformance Vector Format & Runner

**Status:** Normative. This document is the LINCHPIN that keeps the three
independent implementations — `chord-server-rs` and
`chord-client-js`, plus the TypeScript server core `server/` — in agreement. It specifies (1) the on-disk shape of a
*golden conformance vector*, (2) the four assertion classes a vector may pin,
(3) the runner contract that drives any server and any client, (4) a worked
end-to-end example, and (5) how a Rust engine conforms at the verdict level.

**Governing principle — conformance is defined at the VERDICT / SEMANTIC
level, never at DOM literals or pixels.** A vector records *what a conformant
implementation must observably decide and emit*, expressed as verdicts,
diagnostic-kind sets, accessibility-tree facts, capability tokens, and
cross-actor state changes. Any implementation that reproduces those semantic
observations conforms, **regardless of its internal design, framework, or
language**. The reference validator/runtime/harness under `vamp/` and
`fabric/` is *one implementation of the observation projection*, not the
contract. The contract is this document plus the committed `.expected.json`
halves.

Canonical cross-references (reference implementation, non-normative except
where quoted): `docs/protocol.md` §10 / §10.1 (conformance & the frozen field
skeleton), §5 (diagnostic-kind vocabulary), §6 (observation channel), §8.1
(transport frames); `vamp/grading.ts` (the shared grader), `vamp/observation.ts`
(the reference projection), `vamp/conformance-runner.ts` (the runner),
`vamp/journeys.ts` (the executed cross-actor journeys).

---

## 0. Vocabulary & invariants

| Term | Meaning |
|------|---------|
| **spec half** | The input: a domain spec (`<name>.json`) validated against `chord/schema.json`. These already exist as the `examples/*/tests/fixtures/*.json` seed fixtures. |
| **expected-observation half** | The output this format pins: `<name>.expected.json`, recording — in *semantic* form — what a conformant implementation must observably produce for that spec. |
| **golden vector** | The pair `(spec half, expected-observation half)` sharing a basename. |
| **observation** | A `SemanticObservation` object (§2) an implementation produces for one spec, re-derived from its own upstream outputs — **never scraped from markup**. |
| **assertion class** | One of the five frozen fields `(a)`–`(e)` (§2) a vector may assert. |
| **grader** | The pure function `gradeObservation(observed, expected)` (§2.6) that decides pass/fail per class. It is order-insensitive exactly where the protocol treats a field as a set. |
| **never-literal rule** | No field of either half may carry a DOM markup string, `outerHTML`/`innerHTML`, a CSS/attribute selector, a custom-element tag (`sf-*`), or a screenshot/pixel buffer. Binds **both** halves as a producer obligation; the runner enforces it at runtime via the shared structural guard `findDomLiteral` (defined in `vamp/observation.ts`, §2.7) on the freshly derived observation only. |

**Four load-bearing invariants (every producer and consumer of this format
must uphold them):**

1. **Semantic, never literal.** Because clients own presentation, a vector
   MUST NOT constrain DOM literals or pixels. Exact-DOM / pixel-diff recordings
   are *reference-client regression artifacts*, explicitly **not** conformance
   artifacts.
2. **Re-derivation, not scraping.** The expected half is compared against an
   observation *re-derived from an implementation's upstream report* by a pure,
   deterministic projection. Two conformant clients with different DOM derive
   the **same** observation for the same spec.
3. **Loud-fail, never silent green.** A missing/empty vector directory, an
   implementation that reports nothing, a `null` observation, or any graded
   class failure ALL produce a non-zero exit and a named report entry. There is
   no code path that reports "pass" without an executed, graded observation.
4. **Set semantics where declared.** `diagnosticKinds` is a set; `capabilityIntents`
   is an order-insensitive multiset; `accessibility`/`propagation` are
   structural and key-order-insensitive. Ordering never changes a verdict.

---

## 1. The golden-vector record shape (on disk)

A golden vector is two sibling files in one directory, sharing a basename `<name>`:

```
<dir>/<name>.json            # spec half   (input)
<dir>/<name>.expected.json   # expected-observation half (output this format pins)
```

**Discovery & pairing rules (normative; reference impl `loadVectors`):**

- The runner scans `<dir>` for every file ending in `.expected.json`. The
  basename (suffix stripped) is the **vector name**. Names are processed in
  sorted order for stable reports.
- Each `<name>.expected.json` MUST have a sibling `<name>.json` spec half. An
  expected half with no spec half is a **hard error** (not a silent skip).
- A `<name>.json` with **no** `<name>.expected.json` is **not a vector** and is
  ignored (e.g. a bare `seed.json` fixture). This is how spec fixtures and
  conformance vectors coexist in one directory.
- A missing or unreadable directory yields **zero** vectors, which is a
  loud-fail downstream (`reason: "zero-vectors"`), never an empty pass.

### 1.1 The spec half — `<name>.json`

An untrusted domain spec conforming to `chord/schema.json` (draft-2020-12):
top-level `required: [name, runtimeVersion, entities, surfaces]`. It is a
DOMAIN MODEL (entities / views / surfaces / actions / roles), never a UI tree,
and carries no control flow, expressions, or scripts. The runner feeds this
half to the implementation over the wire (§3); it is never mutated. Because it
is untrusted dynamic JSON, a vector may deliberately encode an **invalid** spec
(e.g. an unknown component) to pin the reject/degradation verdict.

### 1.2 The expected-observation half — `<name>.expected.json`

A JSON object with **one member per assertion class** (§2). Every member is
optional: a vector that omits a field does **not** assert that class, and the
grader treats an absent expected field as *"not asserted by this vector → pass"*
(§2.6). This is the mechanism by which a profile-limited implementation (e.g. a
headless verdict-only Rust engine, §5) is graded only on the classes it
actually pins, with no false green.

Formal shape (TypeScript, mirrors `ExpectedObservation` in `vamp/grading.ts`):

```ts
interface ExpectedObservation {
  verdict?:          "accept" | "reject";        // class (a)
  diagnosticKinds?:  string[];                    // class (b) — a SET of §5 kinds
  accessibility?:    Record<string, any>;         // class (c)
  capabilityIntents?: Array<Record<string, any>>; // class (d)
  propagation?:      Record<string, any>;         // class (e)
}
```

A `SemanticObservation` (what an implementation emits) has the identical shape;
`ExpectedObservation` and `SemanticObservation` are the same type — the format
is symmetric so the grader diffs like against like.

---

## 2. The assertion classes

There are **five frozen fields**, `id` `"a"`–`"e"`, grouped into the **four
assertion families** this format pins. The `id`s are the stable identifiers the
runner names when a class fails (`failedClasses: ["a", …]`). The registry is
frozen in `ASSERTION_CLASSES` (`vamp/grading.ts`) and MUST NOT drift:

| Family | id | Field | Semantic contents | NEVER contains |
|--------|----|-------|-------------------|----------------|
| **1. Validator verdict** | `a` | `verdict` | `"accept"` \| `"reject"`, identical to the schema/validator verdict. | — |
|  | `b` | `diagnosticKinds` | The **set** of `Diagnostic.kind` values surfaced. | messages, paths |
| **2. Accessibility & operability** | `c` | `accessibility` | ARIA roles / accessible names + keyboard operability of mounted primitives. | tag names, `outerHTML` |
| **3. Capability-intent emission** | `d` | `capabilityIntents` | The capability tokens a surface node invokes, with targets. | handler code, effects |
| **4. Cross-actor propagation** | `e` | `propagation` | The authoritative state change a second actor observes after the first actor's op. | DOM diffs, screenshots |

The prompt's "four assertion classes" are families 1–4; family 1 is graded as
**two** frozen fields (`a` verdict + `b` diagnosticKinds) because verdict and
diagnostic-kind set are pinned and graded independently.

### 2.1 Family 1 / class (a) — validator VERDICT

`verdict` is `"accept"` when the spec passes validation, `"reject"` otherwise.
Graded by **strict equality**. It is exactly the reference validator's
`validateSpec(spec).ok` mapped `true→"accept" / false→"reject"`, but any engine
that decides the same accept/reject conforms — the internal validator is not
constrained.

### 2.2 Family 1 / class (b) — diagnostic KINDS (set)

`diagnosticKinds` is the **deduplicated, order-insensitive set** of
`Diagnostic.kind` strings the implementation surfaces for the spec (static
validator diagnostics unioned with any runtime diagnostics). Graded by **set
equality**.

The kind vocabulary is EXACTLY the five §5 kinds — no others may appear:

```
"schema" | "unknown-component" | "unknown-capability" | "missing-binding" | "version-skew"
```

Frozen semantics:

- **Only `kind` membership is graded.** A `Diagnostic` may also carry `message`
  and `path`, but those are **deliberately excluded** from the conformance
  contract — they are implementation detail and vary by engine. A vector MUST
  NOT pin a diagnostic `message` or `path`. (This resolves any expectation that
  a `{kind, path}` pair is graded: only `kind` is.)
- A `reject` vector MUST record a **non-empty** `diagnosticKinds`.
- An `accept` vector records the kinds it still expects, **typically empty**
  (`[]` = "no diagnostics expected").

Example (class a + b), from `invalid-nav.expected.json`:

```json
{ "verdict": "reject", "diagnosticKinds": ["schema", "unknown-component"] }
```

### 2.3 Family 2 / class (c) — accessibility & operability

`accessibility` records ARIA-tree facts about mounted primitives — **roles and
accessible names against the a11y tree, and whether interactive entries are
keyboard-operable** — never tag names or markup. Graded **structurally,
key-order-insensitive**.

Frozen shape (reference projection `deriveAccessibility`):

```jsonc
{
  "outline": {
    "present": true,           // was an `outline` primitive mounted?
    "role": "tree" | null,     // explicit ARIA role, or null if the element carries none
    "accessibleName": "Document outline" | null,  // aria-label / accessible name
    "entryCount": 4,           // number of operable entries
    "entryRole": "button" | null,  // the single most common ARIA role across entries
    "entriesOperable": true    // EVERY entry is keyboard-focusable (tabindex>=0 or button/a)
  },
  "fallback": {
    "present": false,          // did a self-heal fallback surface mount?
    "kind": "data-table" | "key-value" | "placeholder" | null
  }
}
```

Rules that bind every producer:

- **`role`/`entryRole` are null unless a real ARIA role token is present.** A
  primitive that carries no explicit `role` MUST record `null` — it MUST NOT
  leak its custom-element tag (`sf-outline`). Only tokens from the ARIA role set
  (`button, link, tree, treeitem, navigation, list, listitem, menu, menuitem,
  menuitemradio, option, listbox, combobox, table, row, cell, gridcell, grid, columnheader,
  rowheader, region, heading, group, tab, tablist, tabpanel, dialog, toolbar,
  checkbox, radio, switch, textbox, searchbox`) survive; anything else → `null`.
- **`entriesOperable`** is the operability assertion (§3.4 of the protocol): an
  `outline`'s entries must be focusable and keyboard-operable. It is `true` iff
  there is ≥1 entry and *every* entry is keyboard-focusable.
- When `outline.present` is `false`, the object is exactly `{ "present": false }`
  (no other keys).
- `accessibleName` is the accessible name string when non-empty, else `null`.

### 2.4 Family 3 / class (d) — capability-intent emission

`capabilityIntents` is the list of capability tokens that **surface nodes
actually invoke**, matched to the spec's declared actions. Graded as an
**order-insensitive multiset** (duplicates matter; order does not).

Frozen element shape:

```json
{ "token": "entity.save", "target": "Document" }
```

- `token` is the raw dotted capability token from the referenced action's
  `capability` (§ `chord/capabilities.json`: `entity.save`, `view.navigate`,
  `surface.promote`, `studio.steer`, `studio.publish`).
- `target` is the referenced action's `entity`, or `null` if the action
  declares none.
- **CRITICAL — intent emission is NEVER the effect.** The vector asserts that
  the *right token is emitted with the right target*; it MUST NOT assert that
  any effect was applied. Effects are the server's sole authority (a client
  emits an intent; the server decides). A conformant client that emits
  `entity.save` but is denied by the server still satisfies class (d).

Derivation (deterministic, spec-only — see `deriveCapabilityIntents`):

1. Build a map of declared actions: `name → {capability, entity}` from
   `spec.actions`.
2. Collect the action refs a **surface node** references: every `node.action`
   and every `node.props.rowAction` under `surfaces.desktop` and
   `surfaces.mobile` (recursing `children`).
3. For each ref: skip the reserved nav intent `"open"` (it resolves to **no**
   capability token). Drop refs that are undeclared or whose action has no
   string `capability`. Emit `{ token, target }`, deduplicating on
   `token::target`.
4. Sort by `(token, target)` for a stable diff.

Consequence to note: an action *declared* in `spec.actions` but never
*referenced* by a surface node emits **no** intent (e.g. `studio.steer` /
`studio.publish` declared in `baseline.json` but not wired to a surface action
node — see §4.1). Capability intents track what the surface *invokes*, not what
the spec *declares*.

### 2.5 Family 4 / class (e) — cross-actor state propagation

`propagation` is the **executed-assertion** evidence: which authoritative
session-state change a *second* actor observes after the *first* actor's op.
Graded **structurally, key-order-insensitive**. This is the "loaded ≠ complete"
guarantee — it is proven by real actions across two actors, never by "the spec
rendered".

Two shapes:

- **Single-actor vector** (accept/reject with no cross-actor journey):
  ```json
  { "crossActor": false }
  ```
- **Cross-actor vector** (executed journeys):
  ```jsonc
  {
    "crossActor": true,
    "stateChange": "nav.headingId",     // the authoritative field a 2nd actor must observe change
    "surfacePropagated": true,          // a surface A added via spec-op appears in B's state
    "operatedBySecondActor": true,      // B can operate that surface (emits an op)
    "roundTrip": true,                  // the resulting state change returns to A
    "observedValue": "h2",              // the concrete authoritative value B/A observe (e.g. heading id)
    "journey": {                        // NORMATIVE driving script — makes (e) reproducible from the format alone
      "targetEntryIndex": 1,            // 0-based index of the outline entry B operates
      "targetEntryText": "Overview",    // accessible name of that entry (the seed heading B selects)
      "expectedValue": "h2",            // authoritative value B's op must yield (MUST equal observedValue)
      "ops": [                          // the exact, ordered op sequence every runner drives
        "A:spec-op",                    //   A replaces the surface spec (adds the nav outline)
        "server:broadcast",             //   server broadcasts merged state → B's outline mounts
        "B:nav@targetEntryIndex",       //   B operates entry #targetEntryIndex → emits a nav op
        "server:broadcast",             //   server sets nav.headingId=expectedValue, re-broadcasts
        "A:observe"                     //   A observes nav.headingId === expectedValue
      ]
    }
  }
  ```

`observedValue` is a semantic identifier from the seed data (a heading `id`
such as `"h2"`), **never** a DOM node or pixel coordinate. `stateChange` names
the authoritative session-state path (`nav.headingId`) — the *field*, not its
markup.

`journey` is the **normative driving script** of a cross-actor vector, and is
what makes class (e) reproducible *from the format alone*. Without it, the entry
B operates (`targetEntryIndex` / `targetEntryText`), the value that entry's op
must yield (`expectedValue`), and the op order live only as prose (§4.3) and as
**hardcoded defaults** in the reference adapter (`vamp/journeys.ts`
`bOperates`/`propagatesBack`, whose `targetText`/`expectedHeadingId` parameters
default to `"Overview"`/`"h2"`). An independent Rust or second-TS
`ConformanceClient` could not otherwise know to operate the **2nd** heading
(`"Overview"`) to obtain `"h2"`. Therefore every `ConformanceClient` MUST drive
exactly `journey.ops`, operate `journey.targetEntryIndex`, and assert
`journey.expectedValue`; the reference adapter's parameter defaults are pinned
BY these vector fields, not the other way round. `targetEntryText` is the
human-readable accessible name of the same entry (redundant with the index),
and `expectedValue` MUST equal `observedValue`.

### 2.6 The grader — `gradeObservation(observed, expected)`

The single shared grading function (all implementations and the runner use it;
it is the reference of the contract, one implementation of the comparison):

```ts
gradeObservation(observed: SemanticObservation, expected: ExpectedObservation): {
  pass: boolean;                 // true iff EVERY asserted class passed
  implemented: true;
  classes: Array<{ id, field, pass: boolean, detail }>;
}
```

Per-class rule:

| id | Field | Comparison |
|----|-------|-----------|
| a | `verdict` | strict equality (`===`) |
| b | `diagnosticKinds` | **set** equality (order-insensitive, dedup) |
| c | `accessibility` | structural, object-key-order-insensitive (arrays stay ordered) |
| d | `capabilityIntents` | **multiset** equality (order-insensitive; duplicates count) |
| e | `propagation` | structural, object-key-order-insensitive |

- **Absent expected field → the class is not asserted → it passes** for that
  vector (other vectors still pin the class). This never yields a false green,
  because a `null`/empty observation graded against a *present* expected field
  **fails** every asserted class.
- Overall `pass` is the conjunction over all five classes.

### 2.7 The never-literal structural guard

Before/around grading, the runner scans the observation for any DOM-literal or
pixel artifact (`findDomLiteral`). Any hit **fails the vector** regardless of
field values. Offenders (case-insensitive):

- HTML markup / a tag: matches `/<[a-z!/]/`.
- `outerHTML` / `innerHTML` substrings.
- an attribute selector `[data-…]`.
- an inline image data URL `data:image/…`.
- `screenshot`, `pixelbuffer`, `png`, `jpg`/`jpeg` references.
- a bare custom-element tag `^sf-[a-z-]+$`.
- any **field literally named** `dom`, `outerHtml`, `innerHtml`, `screenshot`,
  `axTree`, `pixels`, or `html`.
- any binary/typed-array value (`Buffer`, `Uint8Array`, `ArrayBuffer`) — a
  screenshot/pixel payload by definition.

The runner's structural guard runs over the freshly derived **observation**
only — `findDomLiteral(observed)` (the guard function is defined in
`vamp/observation.ts` and imported and called by the runner
`vamp/conformance-runner.ts`); it does **not** re-scan `v.expected`. So no implementation under test can smuggle a
literal into what it emits. The recorded expected half is held to the same
never-literal rule as a **producer/authoring obligation** — enforced when the
vector is written and reviewed, because a committed `.expected.json` half is
part of the frozen contract (§0) — not by a runtime re-scan in the runner.

---

## 3. The runner contract

The runner is a language-neutral orchestrator. It grades **any** implementation
purely through the wire and through this format, **introducing no vocabulary of
its own** — it imports nothing from `fabric/` and nothing from the
implementation under test. It speaks to an implementation only through the
client port below and grades only through the shared `gradeObservation`. (A
dependency-boundary test statically walks the runner's imports and fails on any
`fabric/` or client-internal specifier.)

### 3.1 The client port

```ts
/** One golden vector loaded from disk. */
interface Vector {
  name: string;                    // basename, from <name>.expected.json
  spec: Record<string, any>;       // the spec half (<name>.json)
  expected: ExpectedObservation;   // the expected-observation half
}

/** An implementation under test, driven ONLY through the wire. */
interface ConformanceClient {
  // Feed vector.spec to the implementation over the transport, then return the
  // implementation's own upstream semantic observation (§2 shape). MUST NOT be
  // scraped from DOM — it is re-derived from the implementation's upstream report.
  observe(vector: Vector): Promise<SemanticObservation> | SemanticObservation;
  close?(): Promise<void> | void;
}

/** Opens a wire connection and yields a driven session. */
interface ConformanceClientFactory {
  open(opts: { serverUrl?: string }): Promise<ConformanceClient> | ConformanceClient;
}
```

The runner **never constructs** a client — it is handed a factory (the CLI
`--client <module>` dynamic-imports one; a test injects one directly). This
keeps the runner free of any implementation-specific import.

### 3.2 How the runner drives ANY server (the transport)

The transport is the protocol's own wire (§8.1): JSON text frames over a
WebSocket at path `/ws`. A `ConformanceClient` that targets a live server MUST
drive it exactly as a real participant would — the runner adds no side channel:

1. **Connect two actors** A and B to `serverUrl` over `/ws`.
2. Each sends a `join` frame: `{ t:"join", session, actor, role, seed?, token? }`.
   Role is asserted only here. A deterministic `seed` name pins the
   version-of-record fixture (the first joiner pins it).
3. Drive the scenario with the framework ops, all carrying `session`:
   - `{ t:"spec-op", session, spec }` — replace the active surface spec (A adds
     a navigation surface).
   - `{ t:"doc-op", session, docId, patch }` — edit `title`/`body` (string-or-null,
     last-writer-wins).
   - `{ t:"nav", session, docId, headingId }` — move the shared cursor
     (needs `view.navigate`, so a role without it is denied).
4. **Read the server's authority-authoritative replies:** `{ t:"state", … }`
   full-state broadcasts (this is how A's op appears for B), and
   `{ t:"denied", reason }` / `{ t:"error", reason }`. A conformant server is
   the sole authority: a client emits intents; the server re-broadcasts merged
   state. The runner reads *state frames*, never the DOM.

The runner itself performs **no** transport — the client owns the wire. This is
what lets the *same* runner grade a browser client, a headless consumer, or a
non-JS implementation.

### 3.3 How the runner reads ANY client (the observation)

An implementation reports its observation through whatever upstream channel it
has; the client adapter projects that to the §2 `SemanticObservation` shape:

- **Web client:** read the observability globals rather than the DOM —
  `window.__SF_DIAGNOSTICS__` (diagnostics + captured console errors),
  `window.__SF_STATE__` (spec / documents / nav / presence snapshot),
  `window.__SF_RUNTIME__` (`{ renderCount, healMode, ok, … }`),
  `window.__SF_RENDER_EPOCH__` (bump on every clean re-mount — await it after a
  spec-op). These `window.__SF_*` names are **client-published observability
  globals**: the web client itself publishes them (e.g. `chord-client-js/runtime.js`
  publishes `window.__SF_RUNTIME__` and honours `window.__SF_NO_AUTOBOOT__`) —
  nothing under `vamp/` defines or reads them. They are **harness-optional**:
  a conformant web client SHOULD expose them so a web `ConformanceClient` adapter
  can project an observation without touching the DOM, but the runner and grader
  impose no such requirement on a non-web implementation. The reference adapter
  derives class (c) from an in-page a11y probe that pierces open shadow roots and
  reads roles/labels/focusability (never tag names), and class (e) from executed
  cross-actor journeys. Set `window.__SF_NO_AUTOBOOT__` to drive boot
  deterministically.
- **Headless / non-rendering consumer:** an implementation with no a11y surface
  reports `verdict` and `diagnosticKinds` from its validator, and reads
  `state`/`denied` frames off the wire for `propagation`. It simply omits the
  classes it cannot produce; it is then graded only against vectors whose
  expected halves assert those classes (§5).

**No vocabulary of its own:** the runner never invents a field, a diagnostic
kind, a role token, or a capability token. Everything it compares comes from
`chord/schema.json`, `chord/capabilities.json`, the §5 kind list, and the ARIA
role set — the shared contract.

### 3.4 Reproducibility rule — deterministic seed only, no network during observation

- **Deterministic seed only.** The only data an implementation may observe is
  the committed seed fixture pinned at join (`seed.json` / `baseline.json`).
  Vectors are reproducible because both actors read the same frozen seed.
- **No network fetches during observation.** While an observation is being
  produced, the implementation MUST NOT fetch from the live network. All inputs
  are the seed and the wire frames the runner drives. (Static asset loads at
  boot are not part of the observation window.) This makes a vector's grade a
  pure function of `(spec half, seed)`.
- **Determinism.** The projection from upstream outputs to a
  `SemanticObservation` is pure: identical `(spec, seed, driven ops)` always
  yield an identical observation, so a grade never flakes.

### 3.5 Run algorithm & report

```
runConformance({ vectorDir, client }):
  vectors = loadVectors(vectorDir)            # sorted; [] if dir missing/empty
  for v in vectors:
    try:
      observed = client.observe(v)
      domLiteral = findDomLiteral(observed)   # §2.7
      grade = gradeObservation(observed, v.expected)
      failedClasses = [c.id for c in grade.classes if c.pass != true]
      pass = grade.pass and not domLiteral
    except err:
      record { pass:false, error: err.message }   # a thrown client is a vector failure
  vectorsExecuted = len(reports)
  ok = vectorsExecuted > 0 and every report.pass
  reason = "zero-vectors"   if vectorsExecuted == 0
         | "client-error"   if any report.error
         | "graded-failure" if not ok
  return { ok, vectorsExecuted, vectors: reports, reason, vectorDir }
```

CLI:

```
bun vamp/conformance-runner.ts --vectors <dir> --client <module> [--server <url>]
```

Exit `0` iff `ok`; exit `1` on any failure OR zero vectors. The machine-readable
JSON report goes to **stdout**; a human summary (naming each failed §10 class
per vector, e.g. `✗ invalid-nav — §10(b) …`) goes to **stderr**.

---

## 4. Worked end-to-end example — "add a document navigation interface"

The flagship scenario: actor **A** adds a document-navigation (outline) surface
via `spec-op`; it must (a) validate, (c) present a focusable, keyboard-operable
outline, (d) emit the right capability intents, and (e) propagate to actor **B**
who operates it, with the change returning to A. This is the `nav-surface`
vector.

### 4.1 Spec half — `nav-surface.json` (abridged)

An `accept` spec whose desktop surface is a row `stack` containing a `list`
(bound `session.documents`, `rowAction: "open"`), an **`outline`** (bound
`Document.headings`, `props.rowAction: "navigate"`, `ariaLabel: "Document
outline"`), a `markdown-editor`, an `action` node (`action: "save"`), and a
`markdown-preview`. Declared actions:

```json
[ { "name": "save",     "capability": "entity.save",   "entity": "Document" },
  { "name": "navigate", "capability": "view.navigate", "entity": "Document" } ]
```

The seed (`seed.json`) pins document `d1` with headings
`[Project Charter (h1), Overview (h2), Goals (h3), Risks (h4)]`.

### 4.2 Expected-observation half — `nav-surface.expected.json`

```json
{
  "verdict": "accept",
  "diagnosticKinds": [],
  "accessibility": {
    "outline": {
      "present": true,
      "role": null,
      "accessibleName": null,
      "entryCount": 4,
      "entryRole": "button",
      "entriesOperable": true
    },
    "fallback": { "present": false, "kind": null }
  },
  "capabilityIntents": [
    { "token": "entity.save",   "target": "Document" },
    { "token": "view.navigate", "target": "Document" }
  ],
  "propagation": {
    "crossActor": true,
    "stateChange": "nav.headingId",
    "surfacePropagated": true,
    "operatedBySecondActor": true,
    "roundTrip": true,
    "observedValue": "h2",
    "journey": {
      "targetEntryIndex": 1,
      "targetEntryText": "Overview",
      "expectedValue": "h2",
      "ops": ["A:spec-op", "server:broadcast", "B:nav@targetEntryIndex", "server:broadcast", "A:observe"]
    }
  }
}
```

### 4.3 What each class pins, and how the runner proves it

- **(a) verdict `accept`** — the spec validates against `chord/schema.json` and
  the semantic pass (known components, capabilities, resolvable bind roots).
- **(b) `diagnosticKinds: []`** — no diagnostics of any of the five kinds.
- **(c) accessibility** — an `outline` mounted with **4 focusable entries**
  (the 4 seed headings), each an operable `button`, `entriesOperable: true`.
  `role`/`accessibleName` are `null` here because the reference primitive
  carries the ARIA facts on entries, not a container `role` token — recorded
  honestly as `null`, never as `sf-outline`.
- **(d) capabilityIntents** — the surface `action` node invokes `save`
  (`entity.save`/`Document`) and the outline's `rowAction: "navigate"` invokes
  `view.navigate`/`Document`. The `list`'s `rowAction: "open"` is the reserved
  nav intent → **no** token. Emitted as a sorted multiset. Note the intent is
  *emitted*; no save/nav effect is asserted to have been applied client-side.
- **(e) propagation** — the executed cross-actor journeys prove it, driven by
  the vector's normative `journey` (§2.5: `targetEntryIndex: 1`,
  `targetEntryText: "Overview"`, `expectedValue: "h2"`, and the ordered `ops`):
  1. A `spec-op`s the nav surface → A's outline mounts (`surfacePropagated` seed).
  2. The server broadcasts `state`; **B's** outline mounts from the broadcast
     alone — B never received the spec directly (`surfacePropagated: true`).
  3. B operates the outline: focuses/clicks entry #`journey.targetEntryIndex`
     (the **"Overview"** entry) → emits a `nav` op → server sets
     `nav.headingId = "h2"` and re-broadcasts (`operatedBySecondActor: true`,
     `observedValue: "h2"`). Because the entry and expected value are pinned in
     `journey`, a second implementation reproduces this step without reading the
     reference adapter.
  4. A observes `nav.headingId === "h2"` via the next `state` frame
     (`roundTrip: true`).

Every `(e)` sub-fact is read from authoritative session state
(`nav.headingId`) via `state` frames — never from a DOM diff. The forced-failure
sibling `invalid-nav` (`component: "spaceship"`) instead pins `verdict: "reject"`,
`diagnosticKinds: ["schema", "unknown-component"]`, and
`fallback: { present: true, kind: "data-table" }` — proving graceful
degradation, never a blank box.

---

## 5. Verdict-level conformance for a non-JS engine (e.g. Rust)

A verdict-only engine (`chord-server-rs`, or any headless validator) conforms by
reproducing the **observed verdict** and the **observed diagnostic-kind set** —
classes (a) and (b) — for every spec. It is **free to implement validation
however it likes internally** (it need not be a hand-rolled JSON-Schema subset
engine); only the *observed* verdict and kind set are contracted.

### 5.1 What Rust must reproduce

For each spec half, the Rust engine emits a `SemanticObservation` carrying at
least:

```json
{ "verdict": "accept" | "reject", "diagnosticKinds": [ …subset of the 5 §5 kinds… ] }
```

matching what the reference validator would observe. Two reference behaviors are
load-bearing and MUST be reproduced verbatim at the observed level:

1. **The empty/missing-`runtimeVersion` carve-out.** Version-skew is decided
   BEFORE schema validation, with this exact carve-out:
   - If `runtimeVersion` is **absent, `null`, or the empty string `""`** → emit
     **NO** `version-skew` diagnostic. (Missing version is the schema's
     `required` concern; reporting skew too would double-report.) Such a spec is
     still `reject` because `runtimeVersion` is `required`, and its
     `diagnosticKinds` contains **`"schema"` but NOT `"version-skew"`**.
   - Else if `String(runtimeVersion) !== "1"` → emit `version-skew`. Because the
     schema also constrains `runtimeVersion` to `enum:["1"]`, such a spec's
     `diagnosticKinds` contains **both `"schema"` and `"version-skew"`**.
   - `runtimeVersion === "1"` → no version-skew.
2. **The semantic-pass accept/reject verdicts.** Beyond schema shape, reproduce
   the semantic checks that turn `accept` into `reject` and add kinds:
   - `unknown-component` — a surface `node.component` not in the 19-component
     registry.
   - `unknown-capability` — a declared action's `capability` not in the
     registry, or a `rowAction`/view-`rowAction` not in the valid action refs
     (declared action names plus the reserved `"open"`).
   - `missing-binding` — a `node.bind` whose root segment is not in
     `{ entity names… , "session" }` (static check).
   - The verdict is `accept` iff the total diagnostic count is zero.

The exact diagnostic **messages and paths are NOT part of the contract** (§2.2)
— Rust may phrase them however; only the *kind set* is graded.

### 5.2 How Rust is graded without producing a11y / propagation

- A pure verdict engine simply **omits** `accessibility`, `capabilityIntents`,
  and `propagation` from its observation. Per the grader's absent-field rule
  (§2.6), those classes are "not asserted" **for whatever vector's expected half
  also omits them** — but the committed flagship vectors DO assert them. So a
  verdict-only engine is graded against a **verdict-level vector profile**:
  vectors whose `.expected.json` halves contain only `verdict` and
  `diagnosticKinds`. Such a profile directory pins classes (a)+(b) exhaustively
  (accept, reject-on-unknown-component, the empty-`runtimeVersion` carve-out,
  the `runtimeVersion:"2"` skew+schema case) with no false green — an engine
  reporting nothing fails every asserted class.
- **Committed-vector inventory (as of this contract).** The only vectors
  committed under `examples/markdown-editor/tests/fixtures/` are `baseline`,
  `nav-surface`, and `invalid-nav` — and **all three assert classes (c), (d),
  and (e)**. A verdict-only engine pointed at that directory therefore
  (correctly, per §2.6's present-field rule) **FAILS c/d/e**; the flagship
  directory is *not* a valid target for a verdict-only engine. The verdict-level
  profile is a **separate** directory the integrator commits and points the
  runner at (`--vectors <verdict-profile-dir>`); the §5.3 halves below are its
  **required contents**, not files shipped alongside the flagship fixtures.
  Until such a directory is committed, the verdict-level path has **no vectors
  to run** and loud-fails with `reason: "zero-vectors"` (§3.5) — the correct
  honest signal, never a false green. Only the runner, the `ConformanceClient`
  port, and `gradeObservation` are shared across the two paths; the *vector set*
  differs.
- If the Rust engine also participates on the wire (reads `state`/`denied`
  frames), it MAY additionally pin class (e) `propagation` and be graded against
  the full flagship vectors for those classes too. `capabilityIntents` (d) is
  pure spec-derivation (§2.4) and can be produced by any engine that parses the
  spec, independent of rendering.
- Either way it is driven by the **same runner** through the **same
  `ConformanceClient` port** and graded by the **same `gradeObservation`** — the
  language boundary is invisible to the contract.

### 5.3 Verdict-level vector examples (Rust profile)

These four halves are the **required contents of a verdict-level profile
directory** (each paired with its `<name>.json` spec half). They are the
template an integrator commits into a dedicated vector directory — they are
**not** among the committed flagship fixtures (§5.2), which all assert
c/d/e. A verdict-only engine is run against *this* directory, not the flagship
one.

```jsonc
// accept.expected.json  (spec: a valid runtimeVersion "1" spec)
{ "verdict": "accept", "diagnosticKinds": [] }

// missing-version.expected.json  (spec: runtimeVersion omitted) — carve-out
{ "verdict": "reject", "diagnosticKinds": ["schema"] }          // NO version-skew

// wrong-version.expected.json  (spec: runtimeVersion "2")
{ "verdict": "reject", "diagnosticKinds": ["schema", "version-skew"] }

// unknown-component.expected.json  (spec: a surface node component "spaceship")
{ "verdict": "reject", "diagnosticKinds": ["schema", "unknown-component"] }
```

A Rust engine that reproduces these four observations has demonstrated
verdict-level conformance with the TS reference, the empty-`runtimeVersion`
carve-out included — with zero constraint on its internal design.

---

## 6. Conformance checklist (for an implementer of any language)

- [ ] Reads a spec half and produces a `SemanticObservation` (§2) re-derived
      from its own upstream outputs — never scraped from markup.
- [ ] `verdict` matches the reference accept/reject decision (a).
- [ ] `diagnosticKinds` is the correct SET drawn only from the five §5 kinds;
      no `message`/`path` leaks (b). Reproduces the empty-`runtimeVersion`
      carve-out.
- [ ] `accessibility` records ARIA roles/names + `entriesOperable`, with
      `role`/`entryRole` `null` when no real ARIA token exists (c).
- [ ] `capabilityIntents` lists surface-invoked tokens+targets, `"open"`
      excluded, effects never applied client-side (d).
- [ ] `propagation` reports the authoritative `nav.headingId` change across two
      actors from `state` frames — never a DOM diff (e); drives the vector's
      normative `journey` (target entry, expected value, op order) rather than
      relying on reference-adapter defaults.
- [ ] No field carries a DOM literal, tag, selector, or pixel/binary value
      (§2.7).
- [ ] Driven only over `/ws` with `join`/`spec-op`/`doc-op`/`nav`, reading
      `state`/`denied`/`error`; deterministic seed only; no network during
      observation (§3.2, §3.4).
- [ ] Graded by `gradeObservation`; loud-fails on zero vectors, a thrown client,
      or any class failure (§3.5).
