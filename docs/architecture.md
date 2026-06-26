# Architecture

> **Method note:** Authored per the `superfield-architecture` skill template. The skill's per-rule worker research (`docs/architecture/rule-*.md`, one worker per blueprint file) was **not run**: no blueprint directory exists (checked `$BLUEPRINT_DIR` and `./blueprint`). In place of blueprint rule numbers, decisions are anchored to the project whitepaper (`docs/whitepaper.md`, cited as `WP §n`) and to the PRD (`docs/prd.md`). All in-scope decisions are resolved per the skill's mandate. Not committed (the working directory is not yet under version control).

## 1. Overview

Superfield Studio produces business applications from declarative descriptions, runs many of them in parallel for experimentation, and grades each for quality and completeness. The architectural posture is **thin runtime, bounded vocabulary, machine-graded loop**: a no-build client runtime renders a declarative *domain spec* into UI through a vetted design system; agents emit specs as data rather than writing application code; a long-lived browser-automation harness renders, mutates, and observes many variants at once; and an evaluation layer drives that harness and grades results on two independent axes. The system is conservative where UI-as-data has historically failed (no logic in the spec, no runtime code execution, bounded component vocabulary) and aggressive where agent economics have changed (agents as authors, runtime-generated interfaces, parallel experimentation) (WP §1–§2).

## 2. Technology Stack

| Layer | Choice | Rationale | Anchor |
|-------|--------|-----------|--------|
| Runtime / language | JavaScript, ES modules, **no build step** (import maps; no bundler/transpiler) | A variant is a data document, not a compiled artifact; removing the build step removes it from the inner loop, enabling sub-second variant swap | WP §4.1 |
| UI runtime base | **Lit** (web components) — *wrapped*, not hand-written | Native ES-module/custom-element model fits no-build; inherits diffing, reactivity, lifecycle, encapsulation, so the renderer is not reinvented | WP §4.4 |
| Rendering model | Client-side **spec compiler**: domain spec → registered components | Keeps the agent's output a bounded domain model, not a generic UI tree; centralizes design quality | WP §4.2–§4.3 |
| Spec format | **JSON domain model** (entities/views/forms/actions/roles) with a strict schema | Domain nouns, not control flow — avoids the configuration-complexity clock; machine-validatable | WP §4.2, §8.1–§8.2 |
| Component vocabulary | ~15–20 vetted primitives incl. **polymorphic** ones (data table, schema form, inferring chart, outline/nav, key-value, timeline, tree) | Bounded primitives + unbounded composition; novel data needs polymorphic primitives, not new components | WP §4.3, §5.1 |
| Caching | App-shell via **Service Worker + Cache API**; runtime cache-first & URL-versioned; spec stale-while-revalidate; **compatibility manifest** pinning runtime↔spec versions | Two artifacts with different lifecycles; offline read as byproduct; prevents stale-runtime/new-spec drift | WP §4.1, §8.3–§8.4 |
| Collaboration / sync | **Authoritative in-session shared-state service** over a bidirectional channel; spec and document model are **convergence-ready** (a replicated data type can replace the authoritative core without changing the spec contract) | Baseline needs multi-actor live state and the flagship eval depends on it; start simple and deterministic, harden to convergence later without a contract break | WP §8.5, §10.1; PRD §7 |
| Harness | **Long-lived headless Chromium driven over the DevTools protocol (Playwright)**; one browser **context per actor/variant** | Parallel variants as tabs/contexts; cheap create/drop; structured capture; clean re-mount per swap for correctness | WP §6 |
| Generation & judging | **Latest Claude models** — an Opus-class model (`claude-opus-4-8`) for spec/surface generation and adversarial judging; a faster Claude (`claude-haiku-4-5`) for cheap, high-volume passes | Highest capability for the hard generative and judging work; cheaper tier for bulk gating to control cost | PRD §7; WP §7.2 |
| Persistence (primary) | **Relational store** for specs, tasks, grades, and the eval corpus | Structured, queryable, transactional record of the compounding asset (eval corpus) | PRD §7; WP §2.3 |
| Persistence (artifacts) | **Object storage** for captured evidence (screenshots, DOM/a11y snapshots, journey traces) | Large binary/observational artifacts kept out of the relational store | WP §6.2, §7.3 |
| Validation & eval | Deterministic schema/binding/action validators; scripted cross-actor journeys (via the harness); heuristic layout/a11y metrics; adversarial model-judge panels | Layered scoring: gate on completeness with executed assertions, rank on quality | WP §7.2; PRD §2, §9 |
| Observability | Structured logging + tracing across generation → render → grade | Per-variant evidence and diagnostics are first-class signals to the agent loop | WP §6.2, §7.3 |
| Infrastructure / hosting | Containerized services; a **browser-automation worker pool** sized to concurrent variant load | The harness is the throughput-critical resource; isolate and scale it | WP §6.1 |
| CI/CD | Test-executing gates honoring the project test-coverage invariants (loud-skip, exit-0 ≠ tested, executed-in-CI assertions per language) | Completeness grading and CI share one rule: behavior must be *executed*, not merely compiled | PRD §9; `_shared/test-coverage-policy.md` |

## 3. Vendor Selections

No blueprint anchors exist, so every external selection is marked `[unanchored]` per the skill (anchored instead to PRD capability categories and the whitepaper).

- **Browser-automation engine** — Playwright over headless Chromium. Category: application execution/observation. `[unanchored]` (PRD §7; WP §6).
- **UI runtime library** — Lit. Category: client rendering base. `[unanchored]` (WP §4.4).
- **Generative/evaluative model provider** — Anthropic Claude (`claude-opus-4-8`, `claude-haiku-4-5`). Category: generative and evaluative intelligence. `[unanchored]` (PRD §7).
- **Relational datastore** — a managed relational database. Category: durable storage. `[unanchored]` (PRD §7).
- **Object storage** — a managed object store. Category: durable storage (artifacts). `[unanchored]` (PRD §7).
- **Realtime channel / convergence library** — a bidirectional messaging channel now, with a convergent replicated data type available as the convergence path. Category: live collaboration. `[unanchored]` (PRD §7; WP §8.5).

These selections should be re-anchored to formal blueprint rules once a `blueprint/` directory exists; until then they are reasoned from requirements, not from canonical rules.

## 4. Architectural Constraints

Mandatory patterns and prohibitions. Each cites its whitepaper/PRD anchor.

- **C1 — Spec is a domain model, never a UI tree.** No control flow (conditionals, loops, expressions) in the spec. (WP §4.2, §8.1)
- **C2 — No logic in the spec.** Behavior comes only from named, code-registered capabilities owned by the runtime; a missing capability is a signal to add reviewed code, never to add spec expressiveness. (WP §4.2, §8.1)
- **C3 — Bounded vocabulary, enforced.** Only whitelisted component and action types render; unknown types degrade to a safe placeholder with a diagnostic, never a blank box or crash. (WP §4.3, §8.3)
- **C4 — Presentation/data separation.** Generated surfaces bind to real data sources and never author data values inline. (WP §5.2)
- **C5 — Untrusted spec handling.** Every spec is schema-validated and capability-bounded regardless of agent intent; assume prompt-injection; no raw HTML injection; no `eval`; Tier-5 model-authored code only inside a sandbox (isolated frame + worker + content-security policy). (WP §5.1–§5.2, §8.6)
- **C6 — Server is the sole authority boundary.** No spec or generated surface changes authentication, authorization, or the set of permitted operations. (PRD §3, §8; WP §3)
- **C7 — Compatibility manifest.** Runtime and spec versions are pinned together; cache-first versioned runtime, stale-while-revalidate specs. (WP §4.1, §8.3–§8.4)
- **C8 — Executed-assertion grading.** A completeness verdict requires evidence the application was exercised; loaded ≠ complete. Aligns CI and eval to the same standard (loud-skip, exit-0 ≠ tested). (WP §7.2; PRD §9; `_shared/test-coverage-policy.md`)
- **C9 — Graceful generative degradation.** Runtime generation validates → at most one repair → falls back to a polymorphic default; streaming/progressive render in the interaction loop. (WP §5.2)
- **C10 — Stability via memoization.** Identical generative intent yields the identical surface, so business UIs do not reshuffle between requests. (WP §5.2, §8.8)
- **C11 — Offline scope.** Offline read/render is supported; offline write with later merge is out of scope. (WP §8.5; PRD §8)

## 5. Decisions

Every in-scope decision is resolved.

1. **UI runtime: wrap Lit; do not hand-write a renderer.** Resolved in favor of Lit for native ESM/web-component fit and inherited reactivity, neutralizing the "reinvent React badly" risk. (WP §4.4)
2. **Spec altitude: domain model**, not a generic component tree. Resolved to keep agent output bounded and dodge the complexity clock. (WP §4.2)
3. **Collaboration carrier: authoritative in-session shared-state service, convergence-ready spec.** Resolved to start with a single authoritative core (deterministic, ideal for the harness and eval) while keeping the spec/document model able to adopt a convergent replicated type without a contract change. This was the one open product/architecture fork; resolved here as the recommended path. (WP §8.5, §10.1)
4. **Generative ladder default: Tiers 1–3** (slot-fill → polymorphic → constrained composition); Tier-5 model-authored code is sandbox-only and last-resort. (WP §5.1)
5. **Persistence split:** relational store for specs/tasks/grades/eval corpus; object storage for captured artifacts. (PRD §7; WP §7.3)
6. **Models:** Opus-class Claude (`claude-opus-4-8`) for generation and adversarial judging; faster Claude (`claude-haiku-4-5`) for cheap bulk gating. (PRD §7)
7. **Harness substrate:** one long-lived headless Chromium controlled over the DevTools protocol; one context per actor/variant; clean re-mount per swap. (WP §6.1–§6.2)
8. **Eval scoring stack:** deterministic gates → executed cross-actor journeys → heuristic metrics → adversarial judge panels; **gate on completeness, rank on quality**, axes reported separately. (WP §7.2, §7.4)
9. **Promotion pipeline:** recurring, well-graded generated surfaces are frozen into the standard vocabulary after review; runtime explores, build-time consolidates. (WP §6.4)

## 6. Blueprint Coverage

| Blueprint file | Rules applied | Rules not applicable |
|---------------|---------------|----------------------|
| *(none found)* | — | — |

No `blueprint/` directory was present (`$BLUEPRINT_DIR` unset; `./blueprint` absent). Per the skill, the per-blueprint worker research phase was skipped and decisions were anchored to the whitepaper and PRD instead. When a blueprint directory is added, re-run the `superfield-architecture` skill to dispatch one worker per rule file, generate `docs/architecture/rule-*.md`, re-anchor the `[unanchored]` vendor selections to specific rule numbers, and refresh this coverage table.
