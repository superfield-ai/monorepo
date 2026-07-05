# The Superfield UI Protocol — Why the Durable Asset Is a Protocol, Not a Framework

> **Status:** Draft v0.3 · Architecture whitepaper (the *argument*; the normative spec is [`docs/protocol.md`](./protocol.md))
> **Names:** The protocol is **Chord**; its reference conformance harness is **Vamp**
> (`vamp/`). ("The Superfield UI Protocol" remains the descriptive long-form title
> of this document.)
> **Audience:** Engineering, design-system, and AI-platform stakeholders
> **Thesis in one sentence:** Server-driven UI spent fifteen years defining how interfaces travel down the wire; nobody defined the wire back up — and for agents, the upstream channel is the whole game.

The rest of the claim fits in a paragraph. The durable asset for agent-produced business software is a bounded, bidirectional **wire contract** — a domain spec travels **downstream** to be rendered through a vetted design system, and structured **observations** travel **upstream** to be graded — plus a **conformance suite** any client in any language can be measured against. `chord-client-js/` (with `server/`) is the *reference implementation*, not the product; it supersedes the retired Lit client formerly at `fabric/` (#74).

This document makes the *why*. It defers to [`docs/protocol.md`](./protocol.md) for every normative detail — the wire format, the constraint checklist, the observation format, the transport frames, and the conformance model. Where this paper and the spec appear to disagree, the spec governs.

---

## 1. Executive summary

The **interaction grammar** of business software converges even as its surfaces diverge. Business applications share a small structural grammar — entities, lists, detail forms, actions, roles, workflows — and their quality comes overwhelmingly from the **design system**, not from bespoke coding. Cheap generation does not homogenize the surfaces; it multiplies them — every deployment can now afford purpose-built layouts per platform, per task, per user. That divergence is exactly why pinning the grammar matters: **the protocol pins the grammar and frees the surface.** Two forces make this urgent:

1. **The developer is now an agent.** Code is generated, not handwritten. Human-readability and developer ergonomics — the historical objections to "UI-as-data" and server-driven UI — lose most of their weight (§8.10).
2. **UI is becoming generative.** Increasingly, the interface that displays a piece of information is *decided at runtime* by a model, not pre-authored by a human.

The tempting answer is *a framework* — one more codebase to depend on. Our claim is narrower and, we think, more defensible: **when clients must exist in multiple languages *and* be independently implemented, a wire contract is the only promise that can be conformance-tested.** A framework's guarantees live in its implementation and stop at its language boundary; a protocol's guarantees are checked from outside. That benefit is contingent, and we own the contingency: it is real only when multiple implementations actually exist. Today there is one (§1.1); everything in this design is structured to make the second one cheap.

Superfield is a bet that the right substrate is a **bidirectional UI protocol** with two channels:

- A **downstream render channel** — a bounded **domain spec** (entities/views/forms/actions/roles) travels over the wire as *data*, and any conformant client renders it through a vetted design system. The vocabulary is small, the configuration carries no logic, and data is bound by path, never inlined. This is the server-driven-UI half.
- An **upstream observation channel** — the client reports back *what actually rendered*: DOM/layout shape, screenshot pixels, diagnostics, and the results of actions. This upstream half is what makes the protocol **agent-native**: a producer can close the loop between what it *intended* and what a human would actually *see*. It already exists de facto in the reference `vamp/capture.ts` (DOM/console/diagnostics) and `vamp/screencast.ts` (pixels); the protocol promotes it to a **normative wire format** (see [`protocol.md` §6](./protocol.md)).

What makes "any client, any language" real is not a shared codebase but a **conformance suite**: golden `(spec → expected observation)` vectors that grade a client's accept/reject verdicts and observable behavior (§6.5). The reference **harness**, **Vamp** (`vamp/`), is therefore recast as the **reference conformance tester**, and the harness, the developer shell, and an MCP surface are recast as **profiles** of the one protocol — runtime, test-time, dev-time packagings, not three peer systems.

One principle organizes the whole stack, and it deserves a name: **gate on completeness, rank on quality.** Deterministic conformance — schema validity, resolved bindings, executed cross-actor journeys — is a *gate*; design quality — "good", "on-design", "well-composed" — is a *ranking*, graded by an eval corpus and never frozen into the wire (§7.4; [`protocol.md` §11](./protocol.md)).

`chord-client-js/` (the browser runtime; registry, validator, and store live in
`chord-runtime-js/`) plus `server/` (the authoritative session hub) are the
**reference implementation** — normative only insofar as they realize the spec. The architecture is deliberately conservative where the industry has been burned (logic-in-config, runtime code execution, unbounded vocabularies) and aggressive where the economics have changed (agents as authors, generative runtime UI, machine-speed experimentation, and a *closed observation loop* the SDUI field has left undefined).

### 1.1 Where this stands today

An honest inventory before the vision.

**Runs today.** One reference client, in JavaScript (`chord-client-js/`, no-build, Alpine.js-based — supersedes the retired Lit client at `fabric/`, #74), plus the authoritative session server (`server/`). `npm run eval` runs the flagship two-agent scenario (§10.3) end to end — generate a surface, propagate it to a second actor, have that actor operate it, grade both axes — with executed assertions, not smoke checks. The studio shell runs live watch (screencast), operator↔agent chat, mid-flight steering, DOM-annotation change requests, and forking a checkpoint into a new editable live session.

**Specified but not built.** The machine-checkable capability registry ([`protocol.md` §7](./protocol.md) marks it experimental; today capability semantics are per-deployment convention — see §5.2). The expected-observation halves of the golden conformance vectors, and a runner an independent client can execute (the spec halves exist as fixtures; §6.5). Any second-language client.

**Out of scope.** Offline write/merge, pixel-bespoke interaction design, and authority changes through the interface (§3, §8).

---

## 2. Why now — the defensibility argument

### 2.1 The novel claim: the loop must close *upstream*

Every prior SDUI system defined only the **downstream** half — how to send UI down the wire. Almost none defined the **upstream** half: a normative way for the client to report *what actually rendered*. For a human author eyeballing a screen that omission was tolerable. For an **agent** it is fatal: an agent that cannot observe its own output cannot verify, cannot self-heal, and cannot be graded. Making the observation channel *part of the protocol* (§4, [`protocol.md` §6](./protocol.md)) is the move that turns server-driven UI into an **agent-native** protocol — and it is the half the SDUI field has left undefined.

The classic objections to UI-as-data were largely correct for a human-authored world; we take them up one by one in §8.10, where risk arguments belong. The rest of this section makes the positive case.

### 2.2 The premises that are genuinely new

- **Authoring cost is collapsing.** As generating a candidate application heads toward negligible marginal cost — cents and seconds is the target, not yet a measured constant — the asset worth owning is not the application, and not even the framework that renders it, but the *contract that reliably produces good ones and lets them be graded*: the wire format, the bounded vocabulary, the observation channel, and the eval loop.
- **Iteration speed is the bottleneck, not typing speed.** Agents can propose far more variants than any pipeline can build, deploy, and judge. The honest case for no-build is not raw compile speed — modern bundlers are fast. It is that a variant is *just a spec document*: it can be injected into a **live shared session** with no artifact pipeline at all — no bundle, no deploy, no file write — and appear for every actor in the session at once.
- **Generative UI is arriving regardless.** Models are already choosing and composing components at runtime (the `streamUI`/tool-call-to-component pattern is in production). The open question is not *whether* runtime-generated UI happens, but *whether it is bounded, safe, observable, and gradable*. A spec + observation + conformance stack is the controlled way to host it.

### 2.3 Why not just generate React?

The strongest 2026 competitor is not another SDUI system. It is an agent that writes a React app, drives it with Playwright, screenshots it, and self-repairs. Two concessions up front, because they are true:

- **The observation loop is not a new capability.** CDP and WebDriver-BiDi already give any codegen'd app DOM, console, and pixels. Superfield's observation channel is the *standardization of that practice into an interoperable wire format* — the same shape, from any conformant client, gradable by the same suite — not a power the React-generating agent lacks.
- **Build speed is not the argument either** (§2.2).

The differentiators that survive those concessions:

- **Eval and promotion economics.** A canonical spec is diffable, comparable, memoizable, and promotable in a way arbitrary code is not. Two variants of a spec differ in a few JSON nodes; two generated React apps differ everywhere. Golden vectors, memoization (C10), and the promotion pipeline (§6.4) all price out of reach the moment the artifact is a free-form program.
- **Verification cost.** Reviewing a bounded spec is O(schema); reviewing arbitrary generated code is O(program). A grading loop that must keep pace with generation needs the former.
- **One design system, not N.** Every generated codebase re-litigates accessibility, branding, and composition. A bounded vocabulary rendered through one vetted design system pays those costs once (C3, [`protocol.md` §3.4](./protocol.md)).
- **Security by construction, not by sandbox.** No `eval`, no raw HTML, no logic in the payload — the safety property is in the wire format itself (C1/C2/C5), not in a sandbox wrapped around whatever the model wrote.

The question isn't whether an agent can write React — it's whether you can afford to review, grade, and diff what it wrote at agent speed.

### 2.4 Where the compounding is designed to happen

The runtime is intentionally thin and replaceable, and the normative core — wire format, authority boundary, observation format, conformance requirements, versioning — is deliberately *open and copyable*, because a protocol only wins by being adoptable. Two distinct claims about the remaining layer, and they must not be blurred:

- **The representational claim (holds today).** The design-system rules — "good", "on-design", "accessible", "well-composed" (rung 2 of the context ladder, §4.6) — **cannot** be frozen into JSON Schema. They are graded, never gated: encoded in an eval corpus, versioned independently of the wire ([`protocol.md` §11](./protocol.md)).
- **The economic claim (a mechanism, not a possession).** The eval corpus is *designed to be* the compounding asset; today it is seed-stage. The scarce input that would make it compound is **operator accept/reject decisions and executed journey outcomes from real deployments, routed back into the corpus** — the promotion pipeline (§6.4) is the mechanism, deployments are the fuel. Without that feedback loop, an eval corpus is replicable by model-judge distillation, and no durable advantage accrues. We state this as a design goal with a named dependency, not as a moat already dug.

---

## 3. Domain and scope

**In scope.** Internal, authenticated business applications: CRUD over well-bounded entities; list/detail/form/action/role patterns; dashboards; queues; simple state-machine workflows; and **multi-actor collaboration on shared live state** (the baseline, §10.1). Apps where "an excellent design" means "the design system was excellent."

**Out of scope (for the core thesis).** Pixel-bespoke marketing sites, games, richly novel interaction design, and anything whose value is in *unique* UI behavior rather than reliable assembly of known patterns. These are the cases where a bounded-vocabulary protocol is a trap (§8), and we say so explicitly — with a measurable tripwire (§8.9).

**Unchanged by this architecture.** Authentication, authorization, and the set of APIs a user may call are **not** governed by the spec or by any generated UI. The spec arranges and binds; the **server is the sole authority boundary** (constraint C6; [`protocol.md` §7–§8](./protocol.md)). A template or a generated component can never widen what a user is permitted to do — at most it changes what the client *attempts*, and the server, enforcing roles frozen from the seeding baseline, remains the boundary.

---

## 4. Architecture — a bidirectional protocol with a reference implementation

The unit of value is a **protocol**, not a program. This section argues the shape; [`protocol.md`](./protocol.md) fixes it normatively.

### 4.1 Two channels, not one

The protocol is **bidirectional** ([`protocol.md` §2](./protocol.md)):

- **Downstream — the render channel.** A *domain spec* (JSON) travels the wire and a conformant client renders it. This is the server-driven-UI half.
- **Upstream — the observation channel.** The client reports back what it rendered — DOM/layout, screenshot pixels, diagnostics, action/capability results. This is the agent-native half (§2.1).

A producer sits at one end (an agent, or a human via the developer shell); a rendering client sits at the other; the **authoritative server** sits between them as the sole authority boundary. A conformant client MUST support the downstream channel; a client that participates in agent-facing or test-time workflows MUST additionally support the upstream channel. The exact frames and directionality are normative in [`protocol.md` §8](./protocol.md); this paper does not restate them.

### 4.2 The reference implementation caches two artifacts

The reference client caches exactly two things, with different lifecycles:

1. **The runtime** (`chord-client-js/` app shell, atop `chord-runtime-js/`'s component registry, binding engine, action dispatcher, and validator): changes rarely. **Cache-first, versioned by URL.**
2. **The spec** (a JSON document): the declarative description of an application or a component; changes often. **Stale-while-revalidate**, with offline fallback (read-only, C11).

A **compatibility manifest** (`runtimeVersion`, C7) pins which runtime versions a spec requires, so the two lifecycles cannot drift. This split is what makes a variant *free*: swapping a spec requires no bundler, no transpile, no disk write — render is the only cost. Note this is a property of *this* implementation, not of the protocol: another conformant client may cache differently. The protocol constrains the *wire*, not the client's internals.

### 4.3 The spec is a *domain model*, not a UI tree

The single most important wire decision: **a producer emits a domain spec, not a tree of `div`s.** A domain spec describes *nouns and intentions* — entities and their fields, views, forms, actions, role-based visibility. The client **compiles** it into UI through the design system. Compare:

```jsonc
// NOT this — a generic UI tree invites control-flow-in-config and the complexity clock
{ "type": "div", "children": [ { "type": "if", "cond": "...", "then": [...] } ] }

// THIS — a domain spec: bounded nouns, the client owns rendering
{
  "entity": "Contact",
  "fields": [
    { "name": "name", "type": "text", "required": true },
    { "name": "stage", "type": "enum", "options": ["lead","active","churned"] }
  ],
  "views": {
    "list": { "columns": ["name","stage"], "rowAction": "open" },
    "detail": { "form": "edit", "actions": ["save","archive"] }
  },
  "roles": { "viewer": ["list"], "editor": ["list","detail","save"] }
}
```

The real spec shape (`name`, `runtimeVersion`, `entities`, `surfaces`, and optional `session`/`views`/`actions`/`roles`) is defined in [`protocol.md` §3](./protocol.md); `chord/schema.json` (JSON Schema 2020-12) is the machine-checkable artifact. Why this altitude wins for an agent-driven, bounded domain:

- It **collapses the producer's output space** from "all possible UIs" to "this app's nouns" — far less to get wrong, faster generation, smaller diffs.
- It **raises the quality floor**: the design system owns rendering, so a producer cannot make it ugly or inaccessible.
- It **dodges the configuration-complexity clock** (§8.1): the vocabulary is *domain nouns*, not generic control flow. Genuinely custom logic is referenced as a **named capability** the server owns (constraint C2) — and "this capability does not exist yet" is a clean signal to add reviewed server code, not to smuggle a programming language into JSON.

This is the **metadata/model-driven** lineage (Salesforce Lightning, OutSystems, SAP UI5, Retool), chosen deliberately over raw component-tree SDUI — but expressed as a *protocol* the lineage never had.

### 4.4 Bounded primitives, unbounded composition

The protocol fixes a small, closed component enum — the **bounded primitive registry** (constraint C3). It has **19** primitives:

```
container, stack, grid, text, heading, badge, key-value, list, data-table,
form, field, markdown-editor, markdown-preview, outline, tree, timeline,
chart, action, placeholder
```

From a finite lexicon, composition yields an effectively unlimited surface of UIs — the language analogy: finite words, infinite sentences. **Polymorphic primitives** (`data-table`, `outline`, `chart`, `key-value`) accept *arbitrary* bound data shapes, so "information that never existed before" almost never requires a *new component* — it requires a primitive that gracefully absorbs novel data. Extending the enum is a **protocol version change** ([`protocol.md` §12](./protocol.md)), never a per-spec liberty. `placeholder` is the mandated safe fallback for an unknown component; the polymorphic default for a failed surface is `data-table`/`key-value` (constraint C9). The full semantics are normative in [`protocol.md` §3.4](./protocol.md).

### 4.5 Don't hand-write the reference renderer (but do specify the contract)

The reference runtime is built **on top of** an existing no-build library (Lit web components, or Preact + htm), inheriting diffing, reactivity, and lifecycle. We write the *interesting* parts — the registry, the spec compiler, the **reference validator** (`chord-runtime-js/validator.js`: pure, deterministic, isomorphic), the harness, and the eval layer — not a virtual DOM. Crucially, the validator is **one implementation, not the contract**: the contract is `chord/schema.json` plus the constraint checklist, and a client in another language must produce equivalent accept/reject verdicts without reusing this code ([`protocol.md` §5](./protocol.md)). This is what neutralizes the "reinvent React badly" objection *and* makes the language-neutrality claim testable (§4.7).

### 4.6 The context ladder — the agent-facing sub-protocol

The protocol defines a uniform way to request and emit **one application at six rising altitudes** — the *context ladder* ([`protocol.md` §9](./protocol.md)):

| Rung | Altitude | What it answers | Ownership |
|------|----------|-----------------|-----------|
| 1 | **intent** | *why* — the task/goal | producer |
| 2 | **design-system rules** | *what is good* — on-design / accessible / composed | **eval-owned, non-normative** |
| 3 | **schema rules** | *what is legal* — `chord/schema.json` + constraints | normative |
| 4 | **spec** | *what is* — the domain spec | normative wire (downstream) |
| 5 | **DOM / layout** | *what rendered* — observation | normative wire (upstream) |
| 6 | **screenshot** | *what a human sees* — pixels | normative wire (upstream) |

Agents reason **down** the ladder (intent → design rules → schema → spec) and verify **up** (spec → DOM/layout → screenshot). The two protocol channels are just the ladder read in two directions: downstream carries rung 4, upstream carries rungs 5–6. Rung 2 is deliberately *not* normative — it is the eval-owned layer (§2.4, §7).

Two clarifications. First, rungs 5–6 are the **web surface-class serialization** of a more general principle: *an observation is evidence of effect* ([`protocol.md` §6](./protocol.md) already generalizes this — completeness is proven by observing the state change, not by an action returning). Rung 6, "what a human sees," applies when the consumer has eyes; a headless consumer (§4.8) verifies at rungs 4–5. Second, these rungs map naturally to MCP resources in the shipped MCP profile (stdio, keyless; [`protocol.md` §13/§8.5](./protocol.md)): rungs 3–4 as read resources, with the `observe` tool carrying §6.3 state-transition evidence; rungs 5–6 (DOM/screenshot) are deferred to the §6.2 web profile.

### 4.7 One spec, many surfaces — and the second-client test

Because the spec is a **domain model, not a tree of `div`s**, it names *nouns and intentions* and says nothing about how — or on what — they are drawn. Two payoffs a UI-tree SDUI cannot buy:

- **Many clients, any language — as a testable commitment, not a shipped fact.** The durable interface is the *wire*, not any renderer. Today there is exactly one client, in JavaScript. Language-neutrality is falsifiable rather than aspirational because the conformance suite (§6.5) defines exactly what a second implementation must do: the standing invitation is the vectors, and the first external milestone is a **second implementation, sharing no code, passing the same suite**. Until that exists, we claim a design property, not an ecosystem.
- **Wholly distinct experiences per surface, from one description.** A domain spec lets each client *compile* a purpose-built layout per platform (constraint C12: one spec contract across desktop + mobile surfaces, separately designed). Responsive CSS reshapes one authored layout; a domain spec lets each surface own its layout while sharing the underlying model.

The architectural cost of keeping this open is exactly the discipline §4.3 already imposes: keep logic out of the spec and presentation choices in the client, so no client is privileged by the spec leaking its assumptions. This generalizes SDUI's proven mobile payoff (ship UI without an app-store release) and adds the multi-client, multi-language dimension on top (§9).

### 4.8 The headless profile — agents as first-class consumers (planned)

The strongest post-human consequence of "the spec is a domain model" is that **rendering becomes optional**. An agent consuming an application does not need pixels: it can bind the spec *directly* — entities, fields, actions, roles, session state — as a machine-readable model of the application, invoke capabilities through the same authoritative server, and verify effects through the same observation loop (state-transition evidence, C8) that grounds human-facing rendering. Pixels are for humans. **One spec: rendered through the design system for people, consumed directly by agents.**

This is a designed profile, not a shipped one — and it makes one gap load-bearing: a non-rendering consumer has no design system to fall back on, only the *meaning* of capabilities. That is why the machine-checkable **capability registry** (capability → effect + required authority) is the protocol's next required normative addition (§5.2; [`protocol.md` §7](./protocol.md)). Without it, "headless" degenerates to per-deployment convention.

---

## 5. Generative UI: the controlled version

"A component that never existed before" splits into two very different claims, and conflating them is the central hazard:

- **(A) A novel *composition/instance*** — a new arrangement of known primitives, parameterized with unanticipated data. The configured component is new; the *vocabulary* is known. Safe, no `eval`, on-design-system, and expressible entirely as a legal spec on the wire.
- **(B) A novel *capability*** — model-authored rendering code executed at runtime. This reopens every antipattern simultaneously: security, the complexity clock, unbounded output, quality collapse.

Where generative UI must be **safe, branded, and gradable**, registry-bound composition (A) is the only defensible default — and it is the pattern shipping systems (`streamUI`, LLM-generated Adaptive Cards) already converge on. (B) is a sandboxed last resort, not a default.

### 5.1 The safety tiers

Mechanisms ordered by *decreasing* safety and design-quality guarantees. Producers default to the safe middle.

| Tier | Mechanism | Safety / design guarantee |
|---|---|---|
| 0 | Configured static spec (design-time) | Highest — fully reviewed |
| 1 | **Slot-filling vetted layout templates** at runtime | Very high — producer fills named slots in an approved layout |
| 2 | **Polymorphic primitives** absorbing novel data | High — known components, arbitrary data |
| 3 | **Constrained composition** (design rules enforce layout) | Medium-high — arrangement free, hierarchy/spacing/density enforced |
| 4 | Free composition of primitives | Medium — can compose into poor layouts |
| 5 | Sandboxed, model-authored components (iframe + Worker + CSP) | Lowest — wholly untrusted, last resort |

Tiers 1–3 are the home of "feels generative, stays on-brand, stays safe." Tier-5 frequency is also the falsification metric for the whole bounded-vocabulary bet (§8.9).

### 5.2 Rules that runtime generation must obey

These are argued here and enforced normatively by the constraints in [`protocol.md` §4](./protocol.md):

- **Separate presentation from data — the cardinal rule (C4).** The producer chooses and arranges components; it **must not author data values inline.** Values bind by path to real query/API results with provenance. If a model invents both the chart *and* the numbers, you get confident fabrication driving business decisions.
- **Stream, don't block.** Runtime generation sits in the interaction loop; emit partial specs and render progressively. The cached runtime + tiny spec fragment keeps this fast.
- **Validate, self-heal, then fall back — never blank-box (C9).** Spec arrives → fast deterministic validation → at most one repair attempt → otherwise a polymorphic default. The **same validator** serves the runtime's self-heal and the conformance gates (§6); it does no I/O and is deterministic.
- **Memoize for stability (C10).** Same intent → reuse the last good spec, so identical requests produce identical interfaces and muscle memory is preserved.
- **Treat model output as the most untrusted input in the system (C5).** Schema-validate and capability-bound every spec *regardless of model intent*; assume prompt-injection in the business data the agent reads. Whitelist components and actions; never inject raw HTML; never `eval`.
- **Constrain composition, don't just beautify atoms.** Good primitives still compose into bad layouts; the design system must encode composition constraints (rung 2), not only attractive components.
- **The spec is the auditable checkpoint — even for a model-in-the-client.** If the renderer itself is generative, the rung-4 wire artifact is still mandatory: a generative client must *materialize the spec* before pixels, because the spec is the one checkpoint between intent and pixels where validation, capability-bounding, and design enforcement can run. Skip it and every guarantee in this section evaporates.

The one place logic is *named* — never *expressed* — is a spec's `actions`, each bound to a server-owned **capability** (`entity.save`, `studio.publish`, `studio.steer` in the reference baseline). Cross-language agreement on what a capability means splits in two, and only half is done: the **authority boundary** — the server owns the effect, and a spec can never widen it (C6) — is normative today. The machine-checkable **registry** — the mapping capability → effect + required authority — is per-deployment convention today and is the protocol's next required normative addition ([`protocol.md` §7](./protocol.md)): "any language" is not real without it, and neither is the headless profile (§4.8).

---

## 6. Vamp — the harness, the reference conformance tester

The reference runtime makes variants cheap; the **harness**, **Vamp** (`vamp/`), is what lets agents *exploit* that cheapness — and, under the protocol reframe, it is also the **reference conformance tester**: the executable definition of what it means for *any* client to conform. It is the **test-time profile** of the protocol (§6.5), not a peer system.

### 6.1 What it is

A **long-lived headless browser** (Chrome via Playwright/CDP) that hosts many application variants simultaneously, one per tab, each loading a conformant client plus a different spec. Agents drive it through a **programmatic in-process driver API** — an imported JS module, not a network service (see `architecture.md` §1.2); the wire it *drives* is the protocol's. It is the concrete home of the **upstream observation channel**: it feeds specs downstream and reads observations upstream.

### 6.2 Capabilities

- **Parallel variants.** N tabs, each a distinct spec/variant, evaluated concurrently. A variant is created by injecting a spec — no file write, no rebuild; spin-up is bounded by a page render, not a pipeline. Dropping a variant is `page.close()`.
- **Hot swap via clean re-mount.** Swapping a spec re-mounts cleanly rather than patching in place, avoiding stale-state/listener ghosts that would corrupt experimentation.
- **State isolation.** Each variant runs in its own browser context so variants never bleed data into one another.
- **Deterministic, in-memory seed data.** No per-variant network calls; renders are fast and repeatable — a precondition for fair comparison, for eval, and for **reproducible golden vectors** (an observation MUST NOT issue its own fetches; [`protocol.md` §6](./protocol.md)).
- **Structured capture per variant — the observation format.** Every render yields the normative observation record, aligned with [`protocol.md` §6](./protocol.md): a **DOM** snapshot, **console** logs captured from before first load, and the validator **diagnostics** (`schema` / `unknown-component` / `unknown-capability` / `missing-binding` / `version-skew`) — the MUST members — plus an **accessibility tree** and a **screenshot** at a pinned viewport (SHOULD-level). The reference captures live in `vamp/capture.ts` (structure) and `vamp/screencast.ts` (pixels); the protocol promotes their shape to the wire format.

### 6.3 Why the harness, specifically, for agents

Agents are generators without an environment to be *wrong in cheaply*. The harness is that environment: it converts a proposal into observable, structured evidence — visual and diagnostic — at machine speed, and lets dozens of proposals coexist and be compared. It is the difference between an agent guessing and an agent *experimenting*.

### 6.4 The promotion pipeline (the unifier)

The harness is also the funnel that keeps the vocabulary healthy. Runtime-generated layouts that recur and score well are logged, reviewed, frozen, and **promoted into the static catalog** — reviewed once, then cheap and stable forever. Runtime *explores*; build-time *consolidates*. The same "feed a spec, read an observation" loop that powers variant experimentation evaluates promotion candidates — and grows the eval corpus (§2.4) deliberately rather than by drift.

Promotion review must not become the bottleneck that generation speed makes it, so governance is **graduated by risk**:

- **Staged toward autonomy:** catalog/layout promotion. Above stated eval thresholds, promotion is automated with a full audit trail (scores, evidence, journey traces); human review applies to *sampled* promotions and *contested* cases (threshold-marginal, or later regression-flagged), not to every candidate.
- **Permanently human-gated:** anything that changes **authority or capability** — a new capability, a widened role, a change to the primitive enum. These are protocol- or server-side changes by construction (C2/C6, [`protocol.md` §12](./protocol.md)) and keep a human in the loop indefinitely.

Generation must not outpace *governance* — but governance is designed to scale with generation, not to cap it.

### 6.5 Conformance: what makes "any language" real

Language-neutrality is only a slogan until there is a **conformance suite**. Conformance is defined by **golden vectors** — `(spec → expected observation)` pairs ([`protocol.md` §10](./protocol.md)) — and it asserts at the **semantic level**, never on DOM literals or pixels:

- accept/reject **verdicts** and **diagnostic kinds** for each spec (the validator contract, [`protocol.md` §5](./protocol.md));
- **accessibility-tree roles and operability** (an `outline` presents focusable, keyboard-operable entries — not any particular markup);
- **capability-intent emission** (the right capability is invoked, and never effected client-side);
- **cross-actor state propagation** (a surface added by one actor is observable and operable by another).

This is what lets a non-reference client with its own layout conform — resolving what would otherwise contradict C12's per-surface presentation freedom. Exact-output DOM and pixel comparisons are the *reference client's own regression artifacts*, useful to `chord-client-js/` and binding on no one else.

Status, honestly: the example fixtures (`examples/*/tests/fixtures/*.json` — `baseline.json`, `nav-surface.json`) are the **spec halves** of the seed vectors. Recording the expected-observation halves at the semantic level, and packaging a runner an independent client can execute, is planned work (§1.1). The harness is the **reference conformance tester**: it drives a client through *real actions* and asserts on *real observations* — executed-assertion grading (C8): "the spec loaded" is never evidence; a criterion is proven only by an executed cross-actor assertion returning `{ pass, evidence }`.

---

## 7. The eval layer — turning generation into a measurable loop

Generation without evaluation is a noise machine. The **eval layer** is what makes the whole system converge, and it is where the **normative/eval-owned boundary** ([`protocol.md` §11](./protocol.md)) is operationalized: deterministic conformance is a *gate*; design quality is a *ranking*, never a gate.

### 7.1 What it does

The eval layer **drives the harness** (issues tasks, spawns variants, collects observations) and **grades** each result along two axes:

- **Completeness** — does it accomplish the task? Are all required entities/fields/views/actions present? Do user journeys complete end-to-end? Are role-based visibility rules honored? This maps directly to executed-assertion conformance (C8): completeness is proven by observed state change, not by an action returning.
- **Quality** — is the result good? Visual/design conformance, layout sanity, accessibility-tree correctness, absence of runtime errors, adherence to composition constraints. This is **rung 2** of the context ladder — eval-owned and non-normative.

### 7.2 How it grades (a layered scoring stack)

No single judge is trusted; signals are combined, cheapest and most objective first:

1. **Deterministic conformance gates.** Schema valid, zero unresolved bindings, zero unknown components/actions, zero console errors. Pass/fail, run first — a variant that fails a gate is rejected before any expensive judging. These are the *normative* layer.
2. **Executable task assertions.** Scripted cross-actor journeys driven through the harness (create a record, edit it, trigger an action, verify resulting state). The *completeness* backbone: evidence the app was actually **exercised** (aligned with the project's test-coverage stance: exit-0 ≠ tested; runtime behavior needs an executed-in-environment assertion).
3. **Heuristic quality metrics.** Layout/spacing/contrast/alignment measures, a11y-tree audits, render-time budgets — objective proxies for design quality (eval-owned).
4. **Model-judge panels (last, and adversarial).** For the subjective remainder, multiple independent judges score screenshot + task against a rubric, biased toward *refuting* quality claims; a finding survives only on majority agreement. Used to **rank, never as a sole gate** (eval-owned).

### 7.3 What the eval layer produces

- A **scored ranking** of variants with per-axis breakdowns and underlying evidence (screenshots, diagnostics, journey traces).
- A **completeness report** mapping each acceptance criterion to pass/fail with the executed assertion that proves it.
- **Repair signals** — the same structured diagnostics that power in-request self-heal, now powering between-variant improvement.
- A growing **eval corpus** — tasks, golden vectors, judgments, and (the compounding input, §2.4) operator accept/reject decisions and executed journey outcomes — the calibration set that keeps model-judges honest.

### 7.4 Why two axes, kept separate

Quality and completeness fail independently and must be graded independently: a beautiful app that omits a required action is incomplete; a feature-complete app with broken hierarchy is low-quality. Collapsing them hides exactly the failures a generative system most needs to see. This is the named principle of §1 in practice: **gate on completeness (normative conformance), rank on quality (eval-owned).**

---

## 8. Risks and antipatterns — addressed, not wished away

A defensible proposal names the ways it can fail and shows the countermeasure. Each countermeasure is enforced by a normative constraint in [`protocol.md` §4](./protocol.md).

### 8.1 The Configuration Complexity Clock / Greenspun's Tenth Rule
*Risk:* config accretes conditionals, loops, and expressions until it is a bad programming language with no tooling.
*Countermeasure (C1/C2):* the spec is a **domain model of bounded nouns**, not a generic UI tree with control flow. `safeKey` bans the logic vocabulary (`if`/`loop`/`for`/`expr`/`script`/`eval`/…) as prop keys *and* as node members. Real logic lives in **named, server-owned capabilities**. A missing capability is a signal to add reviewed code, never to add expressiveness to the spec.

### 8.2 Stringly-typed, runtime-only failures
*Countermeasure (C3, and [`protocol.md` §5](./protocol.md)):* a strict schema + deterministic validator runs as a **gate** in both the runtime (self-heal/fallback) and the eval layer (reject before judging). "No design-time validation" inverts from liability to core feature.

### 8.3 Version skew (client vN, spec wants vN+1)
*Countermeasure (C7):* the `runtimeVersion` compatibility manifest; graceful degradation for unknown node types (render `placeholder`, emit a `version-skew` diagnostic) — never a blank box or a crash.

### 8.4 Cache invalidation across two lifecycles
*Countermeasure:* in the reference client, runtime is cache-first and URL-versioned; specs are content-hashed and stale-while-revalidate; the manifest ties compatible versions together. (A client-internal concern, not a wire property — §4.2.)

### 8.5 The offline-*write* / sync trap
*Risk:* rendering offline is the easy 20%; mutation queueing, conflict resolution, and sync are the hard 80%.
*Countermeasure (C11):* **online real-time collaboration is in scope** — the baseline (§10.1); for the slice it begins as authoritative in-session shared state and can harden toward a CRDT later. **Offline *write* with later merge is out of scope** — offline is demoted to read/render only until an independent sync strategy is designed.

### 8.6 Untrusted-template / generated-spec security and prompt-injection
*Countermeasure (C5/C6):* every spec is schema-validated and capability-bounded **regardless of model intent**; component/action whitelists; no raw HTML; no `eval`; Tier-5 code sandboxed. The **server remains the sole authority boundary**; every wire frame is decoded as *data, never code*, and identity is server-stamped ([`protocol.md` §8](./protocol.md)).

### 8.7 Generation outpacing evaluation — and governance
*Countermeasure:* the eval layer (§7) is first-class, not an afterthought; generation is always paired with gated, two-axis scoring. Governance scales by graduated autonomy (§6.4): automated promotion with audit trails where risk is low, permanent human gates where authority changes.

### 8.8 Generative-UI instability
*Countermeasure (C10):* layout memoization (same intent → same UI) and the promotion pipeline that freezes recurring layouts into the stable catalog.

### 8.9 The "this is the wrong tool" honesty check — measurable
*Risk:* the scope claim (§3) quietly stretches until the bounded vocabulary is forced onto cases it cannot serve.
*Countermeasure — a falsification criterion, not an escape hatch:* track, per application archetype, the fraction of eval-corpus tasks that require a **Tier-5 escape** (§5.1) or a **new capability or primitive** to complete. If that fraction exceeds a stated budget — we start at **10% per archetype** — the bounded-vocabulary bet is wrong *for that archetype*, and the scope claim must shrink to exclude it. The check runs on the same corpus that grades everything else, so it cannot be skipped without being visible.

### 8.10 The historical objections to UI-as-data — and their honest status

These criticisms were largely correct **for a human-authored world**; here is exactly how far each one weakens, and no further:

| Historical objection | Why it held | Its status now |
|---|---|---|
| "UI-as-data is unreadable; debugging is awful; no IDE, no refactoring." | Humans authored and maintained it. | Agent authorship **neutralizes** this objection — there is no human in the editing loop. It does not by itself argue *for* a bounded vocabulary; that preference is carried separately by verification cost, comparability, and the quality floor (§2.3, §4.3). |
| "You'll reinvent React, badly (inner-platform effect)." | Teams hand-wrote renderers. | A *protocol* specifies behavior, not a renderer. The reference client is *wrapped*, not reinvented — built on an existing no-build runtime (§4.5) — and any other language may implement its own. |
| "Personalization explodes the test matrix." | Per-user UIs were hand-maintained and hand-tested. | The bounded vocabulary **collapses the variant space**, and invariant assertions replace enumerated per-variant expectations; what remains is a machine workload graded against golden vectors (§6.5, §7), not a human burden. |
| "a11y and SEO regress with client-rendered JSON→DOM." | Each app re-litigated accessibility. | Accessibility is a **conformance requirement** encoded once in the primitive contract (every primitive keyboard-operable, correct ARIA — [`protocol.md` §3.4](./protocol.md)); SEO is irrelevant for authenticated internal business apps. Quality is centralized, not duplicated. |

What remains true is designed against, not wished away — that is §8.1–§8.9.

---

## 9. Prior art and positioning

Superfield positions itself as a **protocol**, and the sharpest precedents are protocols, not frameworks:

- **Protocol precedent — LSP, DAP, MCP.** The Language Server Protocol, Debug Adapter Protocol, and Model Context Protocol each made the *wire contract* the durable asset and let many conformant implementations, in any language, interoperate. Superfield differs from all three in being **bidirectional by design**, with a first-class observation channel (§2.1). The standard counterargument is **distribution**: LSP won because an editor with gravity shipped first and language servers followed — a protocol without a forcing consumer is a document. Superfield's answer is that its first consumer is **the agent loop itself**: the harness closes generate→observe→grade with an audience of one, so the protocol pays its way before any ecosystem exists — and it becomes a *protocol* in the full sense the day a second client passes the conformance vectors (§1.1, §4.7). Until then it is a well-specified bet, and we say so.
- **Server-Driven UI** (Meta Bloks, Airbnb Ghost Platform, Spotify HubFramework, DoorDash Mosaic, Lyft): proven on mobile, where the payoff is shipping UI without an app-store release. But **SDUI historically defines only the downstream half** — how to send UI down; it leaves the client's rendered result unobserved and each deployment lacks a shared conformance/eval loop. We adopt SDUI's downstream mechanism, add the **upstream observation channel**, a **conformance suite**, and an **eval loop**, and target agent-driven generation and per-app design on top.
- **Metadata/model-driven platforms** (Salesforce Lightning, OutSystems, SAP UI5, Retool): the direct lineage for "spec = domain model." We differ by making the *author an agent*, expressing the model as an *open protocol* rather than a proprietary platform, and adding the harness/eval loop.
- **Codegen + browser-automation loops** (agent-written React, self-repaired via Playwright/CDP): the strongest live competitor, engaged directly in §2.3 — the observation loop is shared practice; the bounded, diffable, gradable artifact is not.
- **Generative UI** (`streamUI`/RSC, LLM-generated Adaptive Cards, tool-call-to-component): confirms the registry-bound (A) pattern as the production norm; we formalize it with the safety tiers, presentation/data separation, and observation-based grading.
- **Disciplined limited registries** (Microsoft Adaptive Cards): the positive model — ruthlessly bounded expressiveness — but again a downstream-only schema, without an observation channel or conformance suite.
- **Cautionary tales** (Mozilla XUL, XSLT, Flash/Flex MXML): declarative-UI-as-data that succeeded only when compiled and bounded; failed when expressiveness ran open-loop.
- **Hypermedia camp** (htmx, Hotwire): the principled dissent — "send HTML, not JSON-UI." We diverge because our consumer is an agent emitting a *domain model* that must be *observed and graded*, and because runtime generative composition wants a client-side renderer; we accept the critique's force in its native (human-authored, server-rendered) setting.
- **Local-first** (Ink & Switch): the source of our honesty about offline — rendering offline is easy; correct offline data is hard, so we scope offline *write* out for now.

---

## 10. Roadmap — the vertical slice

### 10.1 Baseline application: collaborative Markdown document editing

The baseline app is a **collaborative Markdown editor**: one or more documents whose content multiple actors edit, in a shared session, with changes visible across actors. This is deliberately *not* a static CRUD form — it takes on **shared real-time state** as a first-class requirement, stressing the architecture where it is weakest (synchronization, §8.5).

Two collaboration planes are distinguished throughout, because the eval (§10.3) operates on the second:

- **Content plane** — actors collaboratively edit *document content* (via `doc-op` frames).
- **App/spec plane** — actors collaboratively evolve *the application itself* by mutating the spec at runtime (via `spec-op` frames: one actor adds a UI surface, another operates it).

### 10.2 Build order

1. **Spec schema** for the collaborative editor — the wire contract: a `Document` entity, an editor view (edit + rendered preview), a document/session model, and roles (viewer/editor/reviewer/operator, per the baseline fixture). Shared state is part of the spec, not bolted on. This *is* the protocol instance.
2. **Reference client** (`chord-client-js/`, Alpine.js-based) compiling that spec through a small design system whose primitives include `markdown-editor`/`markdown-preview`, a document list, and the polymorphic `outline` primitive (over headings or documents), with the reference validator emitting structured diagnostics.
3. **Harness / reference conformance tester** hosting the app for **two agent actors (A and B)** as separate browser contexts bound to one shared session, with clean re-mount, shared-state propagation, and observation capture (screenshot + diagnostics + DOM/a11y) per actor.
4. **Eval layer** driving the harness through the §10.3 scenario: deterministic conformance gates + scripted cross-actor journeys (completeness) + heuristic metrics + a model-judge (quality), producing a scored, two-axis ranking with per-criterion evidence.

### 10.3 Agentic eval scenario: generate-and-manipulate across actors

The flagship eval — the load-bearing proof that generation, generative UI, collaboration, and grading work together, and the largest concrete **conformance vector**:

1. **Setup.** The harness loads the baseline editor in a shared session; actors A and B are attached.
2. **Generate (Agent A).** Agent A is tasked *"add a document navigation interface."* It emits a **spec change** (an `outline`/sidebar over document headings/set with click-to-navigate). This exercises the safety tiers (§5.1) and presentation/data separation — the nav binds to real headings/documents (C4).
3. **Propagate.** The new surface appears for **Agent B** via the authoritative `state` broadcast — proving the generated UI is real and shared, not local to A.
4. **Manipulate (Agent B).** Agent B **operates** the navigation end to end, with the effect observable and propagating back to A. This is the un-gameable core: a *different* actor must drive the generated affordances.
5. **Grade.** The eval reports both axes separately, each completeness criterion proven by an **executed cross-actor assertion** (C8), quality by the eval-owned rung — over the upstream observation channel.
6. **Failure path.** A forced-failure variant (A emits an invalid or capability-missing spec) must **validate → attempt one repair → fall back to a polymorphic default** (C9), never blank-box.

This single scenario exercises generate → render → observe → propagate → cross-actor manipulate → grade → repair across both channels, both collaboration planes, and both UI modes — and stress-tests the load-bearing questions: *can the wire stay declarative without drifting into a programming language, and can a generated surface be made real, shared, observable, and operable by an actor that did not create it?*

---

## 11. Glossary

- **Protocol** — **Chord**, the durable asset: the bidirectional wire contract (downstream render channel + upstream observation channel), constraint checklist, capability/authority boundary, and conformance model that any client, in any language, conforms to. Normatively defined in [`docs/protocol.md`](./protocol.md). *Today: one implementation and a spec. It becomes a protocol in the full sense the day a second client passes the vectors — everything here is structured to make that day cheap.*
- **Reference implementation** — `chord-client-js/` (browser runtime; component registry, reference validator, and store live in `chord-runtime-js/`) + `server/` (authoritative session hub). Normative only insofar as it realizes the protocol; where they disagree, the spec and `chord/schema.json` govern.
- **Downstream / render channel** — the half of the protocol that carries a **spec** to a client to be rendered (server-driven UI).
- **Observation channel** — the **upstream** half: the client's structured report of what actually rendered — DOM/layout, screenshot pixels, `console`, and validator `diagnostics`. What makes the protocol agent-native; normative shape in [`protocol.md` §6](./protocol.md).
- **Context ladder** — one application at six rising altitudes (intent → design-system rules → schema → spec → DOM/layout → screenshot); the agent-facing sub-protocol. Agents reason *down* and verify *up* ([`protocol.md` §9](./protocol.md)).
- **Conformance suite** — the golden `(spec → expected observation)` vectors that define what it means for any client to conform, asserted at the semantic level (§6.5). The spec halves are seeded from `examples/*/tests/fixtures/*.json`; the expected-observation halves and an independent-client runner are planned. The **harness**, **Vamp** (`vamp/`), is its **reference conformance tester**.
- **Spec** — a declarative *domain model* (entities/surfaces/views/actions/roles) carried on the downstream channel; the unit of the render channel. Shape in [`protocol.md` §3](./protocol.md).
- **Primitive** — a member of the closed 19-name component enum (the bounded registry, C3); *polymorphic* primitives accept arbitrary bound data shapes.
- **Capability** — a server-owned token (`entity.save`, `studio.publish`) a spec's action binds to; the only place logic is *named*. The server is the sole authority boundary (C6); the machine-checkable capability *registry* is the protocol's next required normative addition (§5.2).
- **Profile** — a packaging of the one protocol, not a peer layer: **runtime/generative-UI** (downstream only), **test-time** (full ladder + observations + eval gates — the harness), **dev-time** (the Studio shell — a human on the same channels), plus the planned **MCP** and **headless** profiles. See [`protocol.md` §13](./protocol.md).
- **Binding** — see **Profile**. (In this document "binding" otherwise means *data* binding: a node's `bind` path into real state, C4.)
- **Headless / agent-consumer profile** *(planned)* — an agent consumer binds the domain spec directly — entities, actions, roles, state — without rendering; effects are verified by the same state-transition evidence (C8). Depends on the normative capability registry (§4.8).
- **Harness** — **Vamp** (`vamp/`): the long-lived headless browser that feeds specs downstream and reads observations upstream; both the variant-experimentation environment and the **reference conformance tester**.
- **Eval layer** — the tooling that drives the harness and grades variants for **completeness** (executed-assertion conformance, normative) and **quality** (eval-owned, non-normative); gates on completeness, ranks on quality.
- **Variant** — one spec rendered in one client instance; cheap to create and drop because it is data, not a build.
- **Promotion pipeline** — the path by which recurring, well-scored runtime-generated layouts are frozen into the static catalog under graduated governance (§6.4), growing the eval-owned vocabulary deliberately.
- **Safety tiers** — the tiered downstream-generation mechanisms (slot-fill → polymorphic → constrained → free → sandboxed) ordered by decreasing safety (§5.1). (Called the "generative ladder" in draft v0.2; "ladder" now refers only to the context ladder.)
- **Normative vs eval-owned boundary** — the boundary ([`protocol.md` §11](./protocol.md)) between what is frozen in the wire (format, capabilities, observations, conformance — open and copyable) and what is graded (the design-system "good/on-design/accessible" rules, versioned in the eval corpus). The boundary is normative fact today; the *compounding-asset* claim about the eval side is a design whose fuel is deployment feedback (§2.4).

---

## 12. References (informal)

- Language Server Protocol; Debug Adapter Protocol; Model Context Protocol — protocol-as-asset precedents.
- Mike Hadlow, *The Configuration Complexity Clock* (2012).
- Greenspun's Tenth Rule; the *inner-platform effect*.
- Ink & Switch, *Local-first software: you own your data, in spite of the cloud* (2019).
- Carson Gross et al., *Hypermedia Systems* (htmx).
- Microsoft *Adaptive Cards*; Vercel AI SDK *Generative UI* (`streamUI`).
- Server-Driven UI talks: Airbnb Ghost Platform, Meta Bloks, Spotify HubFramework, DoorDash Mosaic.
- Metadata-driven platforms: Salesforce Lightning, OutSystems, SAP UI5.
- Cautionary tales: Mozilla XUL, XSLT, Flash/Flex MXML.
- CDP / WebDriver-BiDi — the browser-observation practice the observation channel standardizes (§2.3).
