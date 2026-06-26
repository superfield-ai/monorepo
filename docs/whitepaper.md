# Superfield Studio — A Spec-Driven Runtime and Agent Harness for Generative Business Applications

> **Status:** Draft v0.1 · Architecture whitepaper
> **Audience:** Engineering, design-system, and AI-platform stakeholders
> **Thesis in one sentence:** When agents write the software and UI becomes generative, the durable asset is not handwritten application code — it is a *bounded vocabulary*, a *no-build runtime that renders data into UI*, and a *harness + eval loop* that lets agents experiment, observe, and be graded at machine speed.

---

## 1. Executive summary

Business applications are converging. They share a small set of structural patterns — entities, lists, detail forms, actions, roles, workflows — and their quality comes overwhelmingly from the **design system**, not from bespoke coding. At the same time, two forces are reshaping how software is produced:

1. **The developer is now an agent.** Code is generated, not handwritten. Human-readability and developer ergonomics — the historical objections to "UI-as-data" and server-driven UI — lose most of their weight.
2. **UI is becoming generative.** Increasingly, the interface that displays a piece of information is *decided at runtime* by a model, not pre-authored by a human.

Superfield Studio is a bet that the right substrate for this world is:

- A **no-build, browser-cached runtime** (an app shell + a component registry) that renders a **declarative spec** into UI.
- A **domain-level spec** (entities/views/forms/actions/roles) — not a generic UI tree — that agents emit as *data*, keeping their output space small, safe, and on-design.
- A principle of **bounded primitives, unbounded composition**: a finite, vetted component lexicon yields effectively unlimited UIs, the way a finite vocabulary yields infinite sentences.
- A **harness**: a long-lived headless browser in which agents render, mutate, and compare many application variants in parallel tabs at sub-second latency.
- An **eval layer** that *drives* the harness and grades each variant for **quality** (does it look and behave well) and **completeness** (does it actually satisfy the task), turning generation into a measurable, improvable loop.

The architecture is deliberately conservative where the industry has been burned (logic-in-config, runtime code execution, unbounded vocabularies) and aggressive where the economics have changed (agents as authors, generative runtime UI, machine-speed experimentation).

---

## 2. Why now — the defensibility argument

A spec-driven, UI-as-data approach has been tried for two decades and repeatedly criticized. The criticisms were largely correct **for a human-authored world**. The premises have now changed, and the change is what makes this defensible rather than a rerun of past failures.

### 2.1 The classic objections — and why they no longer bind

| Historical objection | Why it held | Why it weakens now |
|---|---|---|
| "UI-as-data is unreadable; debugging is awful; no IDE, no refactoring." | Humans authored and maintained it. | Agents author it. There is no human in the editing loop; the consumer wants a small, regular, machine-checkable vocabulary. |
| "You'll reinvent React, badly (inner-platform effect)." | Teams hand-wrote renderers. | The renderer is *wrapped*, not reinvented — built on an existing no-build runtime (Lit / Preact+htm), so diffing, reactivity, and lifecycle are inherited, not rebuilt. |
| "Personalization explodes the test matrix." | Per-user UIs were hand-maintained and hand-tested. | Variants are generated *and graded* by the eval layer; the test matrix is a machine workload, not a human burden. |
| "a11y and SEO regress with client-rendered JSON→DOM." | Each app re-litigated accessibility. | Accessibility is encoded **once** in the design-system primitives; SEO is irrelevant for authenticated internal business apps. Quality is centralized, not duplicated. |

What remains true — and is therefore designed against, not wished away — is covered in §8.

### 2.2 The premises that are genuinely new

- **Authoring cost collapsed.** When generating an application costs cents and seconds, the asset worth owning is not the application but the *machine that reliably produces good ones*: the runtime, the vocabulary, and the eval loop.
- **Iteration speed is now the bottleneck, not typing speed.** Agents can propose far more variants than any pipeline can build, deploy, and judge. A no-build runtime where "a variant is just a spec document" removes the build step from the inner loop entirely.
- **Generative UI is arriving regardless.** Models are already choosing and composing components at runtime (the `streamUI`/tool-call-to-component pattern is in production). The open question is not *whether* runtime-generated UI happens, but *whether it is bounded, safe, and gradable*. A spec/registry/harness/eval stack is the controlled way to host it.

### 2.3 Where the moat is

The moat is **not** the runtime (that is intentionally thin and replaceable). It is the compounding combination of:

1. A **vetted design-system vocabulary** that encodes both good atoms and good *composition constraints*.
2. An **eval corpus** — accumulated task specifications, golden outcomes, and quality judgments — that makes the system measurably better at producing correct, attractive apps over time.
3. A **promotion pipeline** that turns runtime-discovered layouts into vetted, frozen catalog entries (§6.4), so the vocabulary grows deliberately rather than drifting.

Code can be regenerated; a calibrated eval corpus and a curated vocabulary cannot be trivially copied.

---

## 3. Domain and scope

**In scope.** Internal, authenticated business applications: CRUD over well-bounded entities; list/detail/form/action/role patterns; dashboards; queues; simple state-machine workflows; and **multi-actor collaboration on shared live state** (the baseline, §10.1). Apps where "an excellent design" means "the design system was excellent."

**Out of scope (for the core thesis).** Pixel-bespoke marketing sites, games, richly novel interaction design, and anything whose value is in *unique* UI behavior rather than reliable assembly of known patterns. These are the cases where bounded-vocabulary SDUI is a trap (§8), and we say so explicitly.

**Unchanged by this architecture.** Authentication, authorization, and the set of APIs a user may call are **not** governed by the spec or by any generated UI. The spec arranges and binds; the server enforces authority. A template or a generated component can never widen what a user is permitted to do — at most it changes what the client *attempts*, and the server remains the boundary.

---

## 4. Architecture

### 4.1 Two cached artifacts

The browser caches exactly two things, with different lifecycles:

1. **The runtime** (`framework.js` + the design-system primitives): the app shell, the component registry, the binding engine, the action dispatcher, the validator. Changes rarely. **Cache-first, versioned by URL.**
2. **The spec** (a JSON document): the declarative description of an application or a component. Changes often — per app, per variant, per runtime-generated fragment. **Stale-while-revalidate**, with offline fallback.

A small **compatibility manifest** pins which runtime versions a given spec requires, so the two lifecycles cannot drift into a stale-runtime/new-spec mismatch.

This split is what makes a variant *free*: swapping a spec requires no bundler, no transpile, no disk write — render is the only cost. Offline rendering becomes a near-free byproduct of the app-shell design rather than its driver; the driver is **iteration speed**.

### 4.2 The spec is a *domain model*, not a UI tree

The single most important design decision: **agents emit a domain spec, not a tree of `div`s.**

A domain spec describes *nouns and intentions* — entities and their fields, list views, detail forms, actions, role-based visibility, validation rules. The runtime **compiles** that domain spec into UI through the design system. Compare:

```jsonc
// NOT this — a generic UI tree invites control-flow-in-config and the complexity clock
{ "type": "div", "children": [ { "type": "if", "cond": "...", "then": [...] } ] }

// THIS — a domain spec: bounded nouns, the runtime owns rendering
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

Why this level wins, specifically for an agent-driven, bounded domain:

- It **collapses the agent's output space** from "all possible UIs" to "this app's nouns" — far less to get wrong, faster generation, smaller diffs.
- It **raises the quality floor**: the design system owns rendering, so agents cannot make it ugly or inaccessible.
- It **dodges the configuration-complexity clock** (§8.1): the vocabulary is *domain nouns*, not generic control flow. Genuinely custom logic is referenced as a **named, code-registered capability** the runtime owns — and "this capability does not exist yet" is a clean signal to add reviewed framework code, not to smuggle a programming language into JSON.

This is the **metadata/model-driven** lineage (Salesforce Lightning, OutSystems, SAP UI5, Retool), chosen deliberately over raw component-tree SDUI.

### 4.3 Bounded primitives, unbounded composition

The runtime ships a small, vetted set of primitives (target ~15–20): containers and layout slots, text/number/date displays, a polymorphic data-table, a schema-driven form, inputs, a chart that infers its axes, key-value cards, lists, timelines, tree views, action buttons.

From a finite lexicon, composition yields an effectively unlimited surface of UIs — the language analogy: finite words, infinite sentences. Crucially, **polymorphic primitives** (components designed to accept *arbitrary* data shapes) mean that "information that never existed before" almost never requires a *new component* — it requires a primitive that gracefully absorbs novel data. Novelty lives in the data and the arrangement, not in new rendering capability.

### 4.4 Don't hand-write the renderer

The runtime is built **on top of** an existing no-build library (Lit web components, or Preact + htm), inheriting diffing, reactivity, and lifecycle. We write the *interesting* parts — the registry, the spec compiler, the validator, the harness, and the eval layer — not a virtual DOM. This is what neutralizes the "reinvent React badly" objection.

### 4.5 Renderer-agnostic: one spec, many surfaces

Because the spec is a **domain model, not a tree of `div`s** (§4.2), it names *nouns and intentions* and says nothing about how — or on what — they are drawn. The renderer is therefore a swappable consumer of the spec, not part of it. This buys two things that a UI-tree SDUI (or "the same HTML with responsive flags") cannot:

- **Many renderers per platform, over time.** On the web the binding is the *spec→DOM* compiler, not any particular technology. We can swap individual JS components for better ones, replace the whole component library, or move the hot path to WebAssembly — all behind the same spec. The spec is the durable interface; the renderer is an implementation detail that can churn underneath it. This is the §2.3 moat restated at the rendering layer: code regenerates, the vocabulary and spec persist.
- **Wholly distinct experiences per surface, from one description.** A domain spec lets the runtime *compile* a purpose-built layout per platform rather than reflow one HTML page through breakpoints. The mobile experience can be **separately designed** — different navigation model, density, and primitives — while consuming the *same* `Document`/`views`/`actions`/`roles` description as desktop. Responsive CSS reshapes one authored layout; a domain spec lets each surface own its layout while sharing the underlying model. "All-in-one app for mobile and web" stops meaning "lowest-common-denominator HTML."

Concretely, the same UI description can back, on each platform, whichever delivery vehicle fits:

| Platform | Delivery options sharing one spec |
|---|---|
| Web | DOM via Lit/Preact today; a different component library or a WASM renderer tomorrow — same spec. |
| Mobile | PWA, app-wrapped PWA, or a fully native renderer — each a different spec *consumer*, identical UI description. |

The architectural cost of keeping this open is exactly the discipline §4.2 already imposes: keep logic out of the spec (§8.1) and presentation choices in the renderer, so no renderer is privileged by the spec leaking its assumptions. This generalizes SDUI's proven mobile payoff (ship UI without an app-store release) and adds the web/multi-renderer dimension on top (§9).

---

## 5. Generative UI: the controlled version

"A component that never existed before" splits into two very different claims, and conflating them is the central hazard:

- **(A) A novel *composition/instance*** — a new arrangement of known primitives, parameterized with unanticipated data. The configured component is new; the *vocabulary* is known. Safe, no `eval`, on-design-system.
- **(B) A novel *capability*** — model-authored rendering code executed at runtime. This reopens every antipattern simultaneously: security, the complexity clock, unbounded output, quality collapse.

**Production generative UI is overwhelmingly (A) and registry-bound.** (B) is a sandboxed last resort, not a default.

### 5.1 The generative ladder

Mechanisms ordered by *decreasing* safety and design-quality guarantees. Agents default to the safe middle.

| Tier | Mechanism | Safety / design guarantee |
|---|---|---|
| 0 | Configured static spec (design-time) | Highest — fully reviewed |
| 1 | **Slot-filling vetted layout templates** at runtime | Very high — agent fills named slots in an approved layout |
| 2 | **Polymorphic primitives** absorbing novel data | High — known components, arbitrary data |
| 3 | **Constrained composition** (framework enforces layout rules) | Medium-high — arrangement free, hierarchy/spacing/density enforced |
| 4 | Free composition of primitives | Medium — can compose into poor layouts |
| 5 | Sandboxed, model-authored components (iframe + Worker + CSP) | Lowest — wholly untrusted, last resort |

Tiers 1–3 are the home of "feels generative, stays on-brand, stays safe."

### 5.2 Rules that runtime generation must obey

- **Separate presentation from data — the cardinal rule.** The agent chooses and arranges components; it **must not author the data values inline.** Values bind to real query/API results with provenance. If a model invents both the chart *and* the numbers, you get confident fabrication driving business decisions.
- **Stream, don't block.** Runtime generation sits in the interaction loop; emit partial specs and render progressively. The cached runtime + tiny spec fragment keeps this fast.
- **Validate, self-heal, then fall back — never blank-box.** Spec arrives → fast deterministic validation → at most one repair attempt → otherwise render a polymorphic default (e.g., the raw data in a table). Failure degrades gracefully.
- **Memoize for stability.** A business UI that reshuffles every request erodes trust and muscle memory. Same intent → reuse the last good spec, so identical requests produce identical interfaces.
- **Treat model output as the most untrusted input in the system.** Schema-validate and capability-bound every spec *regardless of model intent*; assume prompt-injection (adversarial content in the business data the agent reads). Whitelist components and actions; never inject raw HTML; never `eval`.
- **Constrain composition, don't just beautify atoms.** Good primitives still compose into bad layouts; the design system must encode composition constraints (hierarchy, spacing, density), not only attractive components.

---

## 6. The harness — the actual product

The runtime makes variants cheap; the **harness** is what lets agents *exploit* that cheapness. It is the core enabling asset.

### 6.1 What it is

A **long-lived headless browser** (Chrome via Playwright/CDP) that hosts many application variants simultaneously, one per tab, each loading the cached runtime plus a different spec. Agents drive it through an RPC/queue interface.

### 6.2 Capabilities

- **Parallel variants.** N tabs, each a distinct spec/variant, evaluated concurrently. A variant is created by injecting a spec (`page.evaluate(render, spec)` or a per-tab route) — no file write, no rebuild, sub-second spin-up. Dropping a variant is `page.close()`.
- **Hot swap via clean re-mount.** Swapping a spec re-mounts cleanly rather than patching in place — trading a little speed for correctness, avoiding stale-state/listener ghosts that would corrupt experimentation.
- **State isolation.** Each variant runs in its own browser context (or strict per-tab namespace) so variants never bleed data into one another.
- **Deterministic, in-memory seed data.** No per-variant network calls; renders are fast and repeatable — a precondition for fair comparison and for eval.
- **Structured capture per variant.** Every render yields: a screenshot (at a pinned viewport and font set, since headless ≠ headed visual fidelity), a DOM/accessibility-tree snapshot, console/error logs, and the runtime's **structured diagnostics** (unknown node, missing binding path, unregistered action, schema violation, with locations).

### 6.3 Why the harness, specifically, for agents

Agents are generators without an environment to be *wrong in cheaply*. The harness is that environment: it converts an agent's proposal into observable, structured evidence — visual and diagnostic — at machine speed, and lets dozens of proposals coexist and be compared. It is the difference between an agent guessing and an agent *experimenting*.

### 6.4 The promotion pipeline (the unifier)

The harness is also the funnel that keeps the vocabulary healthy. Runtime-generated layouts that recur and score well are logged, reviewed (by a higher-tier agent or a human gate), frozen, and **promoted into the static catalog** — reviewed once, then cheap and stable forever. Runtime *explores*; build-time *consolidates*. The same "render a spec fragment, capture screenshot + diagnostics" loop that powers variant experimentation is what evaluates promotion candidates.

---

## 7. The eval layer — turning generation into a measurable loop

Generation without evaluation is a noise machine: it is trivial to produce variants quickly and impossible to know which are better. The **eval layer** is therefore not optional tooling — it is what makes the whole system converge.

### 7.1 What it does

The eval layer **drives the harness** (it issues the tasks, spawns the variants, collects the captures) and then **grades** each result along two axes the user cares about most:

- **Quality** — is the result good? Visual/design conformance, layout sanity (hierarchy, spacing, density, alignment), accessibility-tree correctness, absence of runtime errors, responsiveness, and adherence to design-system composition constraints.
- **Completeness** — does it actually accomplish the task? Are all required entities/fields/views/actions present? Do specified user journeys complete end-to-end? Are role-based visibility rules honored? Does the app satisfy the *acceptance criteria* of the task it was generated for, not merely render without crashing?

### 7.2 How it grades (a layered scoring stack)

No single judge is trusted; signals are combined, cheapest and most objective first:

1. **Deterministic checks (gates).** Schema validity, zero unresolved bindings, zero unregistered actions, zero console errors, all required spec elements present. These are pass/fail and run first — a variant that fails a gate is rejected before any expensive judging.
2. **Executable task assertions.** Scripted journeys driven through the harness (create a record, edit it, trigger an action, verify the resulting state). This is the *completeness* backbone: **evidence the generated app was actually exercised**, not merely that it loaded. (Aligned with the project's test-coverage stance: exit-0 ≠ tested; behavior needs an executed-in-environment assertion.)
3. **Heuristic quality metrics.** Layout/spacing/contrast/alignment measures, accessibility-tree audits, render-time budgets — objective proxies for design quality.
4. **Model-judge panels (last, and adversarial).** For the subjective remainder ("is this the *right* presentation of this information?"), multiple independent judges score the screenshot + task against a rubric, with a bias toward *refuting* quality claims; a finding survives only on majority agreement. Used to rank, never as the sole gate.

### 7.3 What the eval layer produces

- A **scored ranking** of variants for a given task, with per-axis breakdowns and the underlying evidence (screenshots, diagnostics, journey traces).
- A **completeness report** mapping each acceptance criterion to pass/fail with the executed assertion that proves it.
- **Repair signals** fed back to the generating agent — the same structured diagnostics that power in-request self-heal, now powering between-variant improvement.
- A growing **eval corpus** — tasks, golden outcomes, and judgments — which is the compounding asset of §2.3 and the calibration set that keeps the model-judges honest over time.

### 7.4 Why two axes, kept separate

Quality and completeness fail independently and must be graded independently: a beautiful app that omits a required action is incomplete; a feature-complete app with broken hierarchy is low-quality. Collapsing them into one score hides exactly the failures a generative system most needs to see. The eval layer reports them separately and gates on completeness while ranking on quality.

---

## 8. Risks and antipatterns — addressed, not wished away

A defensible proposal names the ways it can fail and shows the countermeasure.

### 8.1 The Configuration Complexity Clock / Greenspun's Tenth Rule
*Risk:* config accretes conditionals, loops, and expressions until it is a bad programming language with no tooling.
*Countermeasure:* the spec is a **domain model of bounded nouns**, not a generic UI tree with control flow. Real logic lives in **named, code-registered capabilities**, not in JSON. A missing capability is a signal to add reviewed code, never to add expressiveness to the spec.

### 8.2 Stringly-typed, runtime-only failures
*Risk:* components/actions referenced by string; typos surface in production, in one app's spec.
*Countermeasure:* a strict schema + deterministic validator runs as a **gate** in both the runtime (self-heal/fallback) and the eval layer (reject before judging). "No design-time validation" inverts from liability to core feature.

### 8.3 Version skew (runtime vN, spec wants vN+1)
*Countermeasure:* compatibility manifest pinning runtime/spec versions; graceful degradation for unknown node types (render a safe placeholder, emit a diagnostic) — never a blank box or a crash.

### 8.4 Cache invalidation across two lifecycles
*Countermeasure:* runtime is cache-first and URL-versioned; specs are content-hashed and stale-while-revalidate; the manifest ties compatible versions together.

### 8.5 The offline-*write* / sync trap
*Risk:* rendering offline is the easy 20%; mutation queueing, conflict resolution, and sync are the hard 80%.
*Countermeasure:* distinguish two cases. **Online real-time collaboration is in scope** — it is the baseline (§10.1), since the system must support multiple actors on shared state and the flagship eval depends on it; for the slice this can begin as authoritative in-session shared state and harden toward a CRDT later. **Offline *write* with later merge remains out of scope** — offline is demoted to read/render only until an independent sync strategy is designed. The architecture deliberately separates "synchronize live actors" (now) from "reconcile divergent offline histories" (later).

### 8.6 Untrusted-template / generated-spec security and prompt-injection
*Countermeasure:* every spec is schema-validated and capability-bounded **regardless of model intent**; component/action whitelists; no raw HTML; no `eval`; Tier-5 code sandboxed (iframe + Worker + CSP). The server remains the sole authority boundary (§3).

### 8.7 Generation outpacing evaluation
*Risk:* fast variants, no way to know which is better — a noise machine.
*Countermeasure:* the eval layer (§7) is a first-class component, not an afterthought; generation is always paired with gated, two-axis scoring.

### 8.8 Generative-UI instability
*Risk:* a business UI that reshuffles each request erodes trust.
*Countermeasure:* layout memoization (same intent → same UI) and the promotion pipeline that freezes recurring layouts into the stable catalog.

### 8.9 The "this is the wrong tool" honesty check
*Risk:* applying bounded-vocabulary SDUI to rich, bespoke, logic-heavy UI.
*Countermeasure:* explicit scope boundary (§3). When a need recurrently demands escaping the vocabulary, that is a signal the case is out of scope — captured, not forced.

---

## 9. Prior art and positioning

- **Server-Driven UI** (Meta Bloks, Airbnb Ghost Platform, Spotify HubFramework, DoorDash Mosaic, Lyft): proven on mobile, where the payoff is shipping UI without an app-store release. That mobile payoff still holds for us — and §4.5 extends it: because the spec is a renderer-agnostic *domain model*, one description backs web (DOM today, a swapped component library or WASM later) and mobile (PWA, app-wrapped, or native) without lowest-common-denominator HTML. On top of that platform argument, our primary motivation is **agent-driven generation, generative runtime UI, and per-app design** — so we adopt SDUI's mechanism for additional reasons and pair it with an eval loop SDUI deployments typically lack.
- **Metadata/model-driven platforms** (Salesforce Lightning, OutSystems, SAP UI5, Retool): the direct lineage for "spec = domain model." We differ by making the *author an agent* and adding the harness/eval loop as the production mechanism.
- **Generative UI** (`streamUI`/RSC, LLM-generated Adaptive Cards, tool-call-to-component): confirms the registry-bound (A) pattern as the production norm; we formalize it with the safety ladder, presentation/data separation, and eval.
- **Disciplined limited registries** (Microsoft Adaptive Cards): the positive model — ruthlessly bounded expressiveness.
- **Cautionary tales** (Mozilla XUL, XSLT, Flash/Flex MXML): declarative-UI-as-data that succeeded only when compiled and bounded; failed when expressiveness ran open-loop.
- **Hypermedia camp** (htmx, Hotwire): the principled dissent — "send HTML, not JSON-UI." We diverge because our consumer is an agent emitting a *domain model* and because runtime generative composition + offline render want a client-side renderer; we accept the critique's force in its native (human-authored, server-rendered) setting.
- **Local-first** (Ink & Switch): the source of our honesty about offline — rendering offline is easy; correct offline data is hard, so we scope it out for now.

---

## 10. Roadmap — the vertical slice

### 10.1 Baseline application: collaborative Markdown document editing

The baseline app is a **collaborative Markdown editor**: one or more documents whose content multiple actors edit, in a shared session, with changes visible across actors. This is deliberately *not* a static CRUD form — it takes on **shared real-time state** as a first-class requirement, stressing the architecture where it is weakest (synchronization, §8.5) rather than where it is safest.

Two collaboration planes are distinguished throughout, because the eval (§10.3) operates on the second:

- **Content plane** — actors collaboratively edit *document content* (the application's function).
- **App/spec plane** — actors collaboratively evolve *the application itself* by mutating the spec at runtime (one actor adds a UI surface, another operates it).

### 10.2 Build order

1. **Spec schema** for the collaborative editor: a `Document` entity (markdown body, title, headings), an editor view (edit + rendered preview), a document/session model, and roles (viewer/editor). Shared state is part of the spec, not bolted on.
2. **Runtime** (Lit-based) compiling that spec through a small design system whose primitives include a Markdown editor/preview, a document list, and a generic **navigation/outline** primitive (polymorphic over headings or documents), with a strict validator emitting structured diagnostics.
3. **Harness** hosting the app for **two agent actors (A and B)** as separate browser contexts bound to one shared session, with clean re-mount, per-actor state isolation where required, shared-state propagation between actors, and screenshot + diagnostics + DOM/a11y capture per actor.
4. **Eval layer** driving the harness through the §10.3 scenario: deterministic gates + scripted cross-actor task journeys (completeness) + heuristic layout metrics + a model-judge (quality), producing a scored, two-axis ranking with per-criterion evidence.

### 10.3 Agentic eval scenario: generate-and-manipulate across actors

The flagship eval — the load-bearing proof that generation, generative UI, collaboration, and grading work together:

1. **Setup.** The harness loads the baseline editor in a shared session with one or more Markdown documents; two actors A and B are attached to that session.
2. **Generate (Agent A).** Agent A is tasked: *"add a document navigation interface."* It emits a **spec change / generated component** (e.g., an outline/sidebar listing document headings or the document set, with click-to-navigate affordances). This exercises generative UI in the controlled tiers (slot-fill → polymorphic → constrained composition, §5.1) and presentation/data separation (the nav binds to real headings/documents, §5.2).
3. **Propagate.** The new navigation surface appears for **Agent B** via shared spec/state — proving the generated UI is real and shared, not local to A.
4. **Manipulate (Agent B).** Agent B **operates** the navigation — selects an entry and navigates, and (stretch) reorders or edits it — with the effect observable (the editor scrolls/switches; nav-state changes propagate back to A). This is the un-gameable core: a *different* actor must drive the generated affordances end to end.
5. **Grade.** The eval reports both axes separately:
   - **Completeness:** Did the nav get added with the required affordances? Does it bind to the actual document/headings? Did it propagate to B? Can B operate it end-to-end? Does resulting state propagate A↔B? Each criterion is proven by an **executed cross-actor assertion**, not by appearance.
   - **Quality:** Is the nav on-design (composition constraints honored), well-laid-out, accessible (correct a11y tree, keyboard-operable), responsive, and error-free?
6. **Failure path.** A forced-failure variant (e.g., A emits an invalid or capability-missing spec) must **validate → attempt one repair → fall back to a polymorphic default**, never blank-box — proving graceful degradation (§5.2, §8.3).

This single scenario exercises generation → render → propagate → cross-actor manipulate → grade → repair, across both collaboration planes and both UI modes (design-time app + runtime generative component), through one harness — and stress-tests the load-bearing questions: *can the UI stay declarative without drifting into a programming language, and can a generated surface be made real, shared, and operable by an actor that did not create it?*

---

## 11. Glossary

- **Runtime** — the cached, no-build app shell + component registry + binding/validation engine that renders a spec.
- **Spec** — a declarative *domain model* (entities/views/forms/actions/roles) that the runtime compiles into UI.
- **Primitive** — a vetted, reusable component in the bounded vocabulary; *polymorphic* primitives accept arbitrary data shapes.
- **Harness** — the long-lived headless browser environment that renders and compares many variants in parallel and captures structured evidence.
- **Eval layer** — the tooling that drives the harness and grades variants for **quality** and **completeness**, gating on completeness and ranking on quality.
- **Variant** — one spec rendered in one tab; cheap to create and drop because it is data, not a build.
- **Promotion pipeline** — the path by which recurring, well-scored runtime-generated layouts are frozen into the static catalog.
- **Generative ladder** — the tiered set of mechanisms (slot-fill → polymorphic → constrained → free → sandboxed) by which UI is produced, ordered by safety.

---

## 12. References (informal)

- Mike Hadlow, *The Configuration Complexity Clock* (2012).
- Greenspun's Tenth Rule; the *inner-platform effect*.
- Ink & Switch, *Local-first software: you own your data, in spite of the cloud* (2019).
- Carson Gross et al., *Hypermedia Systems* (htmx).
- Microsoft *Adaptive Cards*; Vercel AI SDK *Generative UI* (`streamUI`).
- Server-Driven UI talks: Airbnb Ghost Platform, Meta Bloks, Spotify HubFramework, DoorDash Mosaic.
- Metadata-driven platforms: Salesforce Lightning, OutSystems, SAP UI5.
- Cautionary tales: Mozilla XUL, XSLT, Flash/Flex MXML.
