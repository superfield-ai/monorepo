# Architecture

> **Method note:** Authored per the `superfield-architecture` skill template. The skill's per-rule worker research (`docs/architecture/rule-*.md`, one worker per blueprint file) was **not run**: no blueprint directory exists (checked `$BLUEPRINT_DIR` and `./blueprint`). Decisions are anchored to the project whitepaper (`docs/whitepaper.md`, cited as `WP §n`) and the PRD (`docs/prd.md`, cited as `PRD §n`). All in-scope decisions are resolved per the skill's mandate.

## 1. Overview

Superfield Studio ships **two cooperating deliverables in one repository** (PRD §2):

- **Part A — the Application Fabric:** a no-build client runtime that renders a declarative *domain spec* into UI through a vetted design system. Agents emit specs as data, never application code; one spec drives multiple delivery surfaces; shared application state stays consistent across the actors in a session; previously loaded content renders without connectivity.
- **Part B — the Studio Harness and Evaluation:** a long-lived browser-automation harness that renders, mutates, and observes many variants at once, and an evaluation layer that drives it and grades each variant on two independent axes — quality and completeness — with executed evidence.

The architectural posture is **thin runtime, bounded vocabulary, machine-graded loop**: conservative where UI-as-data has historically failed (no logic in the spec, no runtime code execution, bounded component vocabulary) and aggressive where agent economics have changed (agents as authors, runtime-generated interfaces, parallel experimentation) (WP §1–§2).

The **Operator Console** is not a third subsystem. It is an application authored as a domain spec, rendered by Part A, and driven and graded by Part B — the product's own control plane held to the standard it enforces on every generated application (PRD §2).

The repository keeps a hard line between the **FRAMEWORK** and the developer **TOOLING**. The framework is what shipped products run on — the browser runtime, design system, and vocabulary in `fabric/`, plus a pure server core in `server/`. The tooling is the developer-facing shell in `studio/` (and the keyless generator in `agent/`, examples in `examples/<name>/`, and the reusable fabric-testing library) that *uses* the framework but is never conflated with it: studio's server concerns compose onto the framework hub through an extension seam rather than living inside the framework. See Decisions 16–19 and Constraints C17–C18. **Implementation is staged:** Phases 1–2 and the directory restructure (framework core + `hub.use` seam, `testkit/` library, `studio/` shell, per-example scenarios) are done; the studio interactive features (Phases 3–6) are pending.

## 2. Technology Stack

| Layer | Choice | Rationale | Anchor |
|-------|--------|-----------|--------|
| Runtime / language | JavaScript, ES modules, **no build step** (import maps; no bundler/transpiler) | A variant is a data document, not a compiled artifact; removing the build step removes it from the inner loop, enabling sub-second variant swap | WP §4.1 |
| UI runtime base | **Lit** (web components) — *wrapped*, not hand-written | Native ES-module/custom-element model fits no-build; inherits diffing, reactivity, lifecycle, encapsulation, so the renderer is not reinvented | WP §4.4 |
| Rendering model | Client-side **spec compiler**: domain spec → registered components | Keeps the agent's output a bounded domain model, not a generic UI tree; centralizes design quality | WP §4.2–§4.3 |
| Spec format | **JSON domain model** (entities/views/forms/actions/roles) with a strict schema | Domain nouns, not control flow — avoids the configuration-complexity clock; machine-validatable | WP §4.2, §8.1–§8.2 |
| Component vocabulary | ~15–20 vetted primitives incl. **polymorphic** ones (data table, schema form, inferring chart, outline/nav, key-value, timeline, tree) | Bounded primitives + unbounded composition; novel data needs polymorphic primitives, not new components | WP §4.3, §5.1 |
| Multi-surface delivery | One domain spec → per-surface compilation (desktop DOM, separately-designed mobile surface); web renderer swappable (JS components → WASM) behind the spec contract | Renderer-agnosticism follows from spec-not-tree; mobile is purpose-compiled, not responsive reflow | WP §4.5; PRD §3 |
| Caching | App-shell via **Service Worker + Cache API**; runtime cache-first & URL-versioned; spec stale-while-revalidate; **compatibility manifest** pinning runtime↔spec versions | Two artifacts with different lifecycles; offline read as byproduct; prevents stale-runtime/new-spec drift | WP §4.1, §8.3–§8.4 |
| Collaboration / sync | **Authoritative in-session shared-state service** over a bidirectional channel; spec and document model are **convergence-ready** (a replicated data type can replace the authoritative core without changing the spec contract) | Baseline needs multi-actor live state and the flagship eval depends on it; start simple and deterministic, harden to convergence later without a contract break | WP §8.5, §10.1; PRD §8 |
| Operator Console | Authored as a domain spec, rendered by Part A, driven/graded by Part B | Dogfoods the fabric; the control plane is on-design and graded by construction | PRD §2 |
| Harness | **Long-lived headless Chromium driven over the DevTools protocol (Playwright)**; one browser **context per actor/variant** | Parallel variants as tabs/contexts; cheap create/drop; structured capture; clean re-mount per swap for correctness | WP §6 |
| Generation & judging | **Latest Claude models** — an Opus-class model (`claude-opus-4-8`) for spec/surface generation and adversarial judging; a faster Claude (`claude-haiku-4-5`) for cheap, high-volume passes | Highest capability for the hard generative and judging work; cheaper tier for bulk gating to control cost | PRD §8; WP §7.2 |
| Persistence (primary) | **Relational store** for specs, tasks, grades, and the eval corpus | Structured, queryable, transactional record of the compounding asset (eval corpus) | PRD §8; WP §2.3 |
| Persistence (artifacts) | **Object storage** for captured evidence (screenshots, DOM/a11y snapshots, journey traces) | Large binary/observational artifacts kept out of the relational store | WP §6.2, §7.3 |
| Validation & eval | Deterministic schema/binding/action validators; scripted cross-actor journeys (via the harness); heuristic layout/a11y metrics; adversarial model-judge panels | Layered scoring: gate on completeness with executed assertions, rank on quality | WP §7.2; PRD §3, §10 |
| Observability | Structured logging + tracing across generation → render → grade | Per-variant evidence and diagnostics are first-class signals to the agent loop | WP §6.2, §7.3 |
| Infrastructure / hosting | Containerized services; a **browser-automation worker pool** sized to concurrent variant load | The harness is the throughput-critical resource; isolate and scale it | WP §6.1 |
| CI/CD | Test-executing gates honoring the project test-coverage invariants (loud-skip, exit-0 ≠ tested, executed-in-CI assertions per language) | Completeness grading and CI share one rule: behavior must be *executed*, not merely compiled | PRD §10; `_shared/test-coverage-policy.md` |

## 3. Vendor Selections

No blueprint anchors exist, so every external selection is marked `[unanchored]` per the skill (anchored instead to PRD capability categories and the whitepaper).

- **Browser-automation engine** — Playwright over headless Chromium. Category: application execution/observation. `[unanchored]` (PRD §8; WP §6).
- **UI runtime library** — Lit. Category: client rendering base. `[unanchored]` (WP §4.4).
- **Generative/evaluative model provider** — Anthropic Claude (`claude-opus-4-8`, `claude-haiku-4-5`). Category: generative and evaluative intelligence. `[unanchored]` (PRD §8).
- **Relational datastore** — a managed relational database. Category: durable storage. `[unanchored]` (PRD §8).
- **Object storage** — a managed object store. Category: durable storage (artifacts). `[unanchored]` (PRD §8).
- **Realtime channel / convergence library** — a bidirectional messaging channel now, with a convergent replicated data type available as the convergence path. Category: live collaboration. `[unanchored]` (PRD §8; WP §8.5).

These selections should be re-anchored to formal blueprint rules once a `blueprint/` directory exists; until then they are reasoned from requirements, not from canonical rules.

## 4. Architectural Constraints

Mandatory patterns and prohibitions. Each cites its whitepaper/PRD anchor.

- **C1 — Spec is a domain model, never a UI tree.** No control flow (conditionals, loops, expressions) in the spec. (WP §4.2, §8.1)
- **C2 — No logic in the spec.** Behavior comes only from named, code-registered capabilities owned by the runtime; a missing capability is a signal to add reviewed code, never to add spec expressiveness. (WP §4.2, §8.1)
- **C3 — Bounded vocabulary, enforced.** Only whitelisted component and action types render; unknown types degrade to a safe placeholder with a diagnostic, never a blank box or crash. (WP §4.3, §8.3)
- **C4 — Presentation/data separation.** Generated surfaces bind to real data sources and never author data values inline. (WP §5.2)
- **C5 — Untrusted spec handling.** Every spec is schema-validated and capability-bounded regardless of agent intent; assume prompt-injection; no raw HTML injection; no `eval`; Tier-5 model-authored code only inside a sandbox (isolated frame + worker + content-security policy). (WP §5.1–§5.2, §8.6)
- **C6 — Server is the sole authority boundary.** No spec or generated surface changes authentication, authorization, or the set of permitted operations. (PRD §4, §9; WP §3)
- **C7 — Compatibility manifest.** Runtime and spec versions are pinned together; cache-first versioned runtime, stale-while-revalidate specs. (WP §4.1, §8.3–§8.4)
- **C8 — Executed-assertion grading.** A completeness verdict requires evidence the application was exercised; loaded ≠ complete. Aligns CI and eval to the same standard (loud-skip, exit-0 ≠ tested). (WP §7.2; PRD §10; `_shared/test-coverage-policy.md`)
- **C9 — Graceful generative degradation.** Runtime generation validates → at most one repair → falls back to a polymorphic default; streaming/progressive render in the interaction loop. (WP §5.2)
- **C10 — Stability via memoization.** Identical generative intent yields the identical surface, so business UIs do not reshuffle between requests. (WP §5.2, §8.8)
- **C11 — Offline scope.** Offline read/render is supported; offline write with later merge is out of scope. (WP §8.5; PRD §9)
- **C12 — Single spec contract across surfaces.** Every delivery surface (desktop, mobile) and every web renderer (JS components, WASM) consumes the same domain-spec contract; a surface may compile a distinct layout but may not fork the model. (WP §4.5; PRD §3)
- **C13 — Console parity.** The Operator Console is built on the fabric and graded by the harness; it may not bypass the bounded vocabulary, the design system, or accessibility guarantees. (PRD §2, §9, §10)
- **C14 — Watching is observe-only.** The studio's live-watch surface lets a human watch what the agent is driving in real time; an observer carries no authority (it cannot mutate state) and is never trusted as an actor. Public dev-serving exposes only observation and preview, never a wider authority boundary. (PRD §4; C6)
- **C15 — Published version is a checked-in fixture.** A generated application's *version of record* is a git-tracked fixture under the project's `tests/fixtures/`, written only when the agent **explicitly completes**; the live working session stays ephemeral until then. Version history is the fixture's git history. (PRD §6 promotion; §7 lifecycle)
- **C16 — Project layout convention.** The component vocabulary is framework-level (`fabric/schema.json`); every Superfield web-framework project keeps its server-driven-UI data structures in its own `tests/fixtures/`, and example projects live under `examples/<name>/`. (PRD §2)
- **C17 — Framework/tooling boundary.** Developer tooling never lives in `fabric/`. The framework server core (`server/`) holds only the authoritative Session (spec/doc/nav/roles/authority/broadcast/presence + seed-from-version) and a `hub.use(ext)` extension seam; it is pure. Studio's server concerns (screencast relay, registry, token auth, chat/steer/annotate/commit) compose onto the hub via `hub.use` and never enter `server/Session`. The studio shell may import the framework but is never conflated with it. (Decisions 16–19)
- **C18 — Real authority boundary, honestly mitigated.** The true authority boundary is the shell-capable agent subprocess, not the wire protocol. It is mitigated by a loopback-default bind plus token-gated writes (Decision 19). **Residual risk, flagged:** a `--public` (`0.0.0.0`) bind lets any token-holder drive a `--dangerously-skip-permissions` agent with full tools, and the public chain-of-thought stream can leak tool-read content. C6 is unchanged: side-channel intents (chat/steer/annotate, watch) never mutate authoritative state — they enqueue requests the agent or operator must act on. (Decisions 18–19; C6, C14)

## 5. Decisions

Every in-scope decision is resolved.

1. **UI runtime: wrap Lit; do not hand-write a renderer.** Resolved in favor of Lit for native ESM/web-component fit and inherited reactivity, neutralizing the "reinvent React badly" risk. (WP §4.4)
2. **Spec altitude: domain model**, not a generic component tree. Resolved to keep agent output bounded and dodge the complexity clock. (WP §4.2)
3. **Collaboration carrier: authoritative in-session shared-state service, convergence-ready spec.** Resolved to start with a single authoritative core (deterministic, ideal for the harness and eval) while keeping the spec/document model able to adopt a convergent replicated type without a contract change. (WP §8.5, §10.1)
4. **Operator Console: dogfooded on the fabric, graded by the harness.** Resolved that the control plane is itself a domain-spec application rather than separate hand-built tooling, so the product's own surface proves its claims. (PRD §2)
5. **Generative ladder default: Tiers 1–3** (slot-fill → polymorphic → constrained composition); Tier-5 model-authored code is sandbox-only and last-resort. (WP §5.1)
6. **Persistence split:** relational store for specs/tasks/grades/eval corpus; object storage for captured artifacts. (PRD §8; WP §7.3)
7. **Models:** Opus-class Claude (`claude-opus-4-8`) for generation and adversarial judging; faster Claude (`claude-haiku-4-5`) for cheap bulk gating. (PRD §8)
8. **Harness substrate:** one long-lived headless Chromium controlled over the DevTools protocol; one context per actor/variant; clean re-mount per swap. (WP §6.1–§6.2)
9. **Eval scoring stack:** deterministic gates → executed cross-actor journeys → heuristic metrics → adversarial judge panels; **gate on completeness, rank on quality**, axes reported separately. (WP §7.2, §7.4)
10. **Promotion pipeline:** recurring, well-graded generated surfaces are frozen into the standard vocabulary after review; runtime explores, build-time consolidates. (WP §6.4)
11. **Multi-surface delivery: one spec, per-surface compilation.** Desktop and mobile are compiled from the same spec; the web renderer is swappable (JS → WASM) behind the spec contract. (WP §4.5)
12. **Studio is a prompt-driven CLI that drives the agent that drives the harness.** The developer entrypoint (`bin/studio.js`, run with `bun`) takes a task prompt (string or `prompt.md`), generates a domain spec via the keyless local CLI (Decision 7 / §8), and injects it through the harness so every open tab re-renders. The same modules are importable as a library. (PRD §3, §5; C8)
13. **Live watch via DevTools-protocol screencast.** To let a human watch what the agent is driving in real time, the harness streams the agent page's screencast frames (CDP `Page.startScreencast`) over the existing shared-state channel to an observe-only watch surface. Watching is authority-free (C14). (WP §6.2)
14. **Public dev-serving on a random high port.** The studio server binds all interfaces on a random high port and prints the reachable public IP (LAN addresses as fallback) plus the live/watch/preview URLs, so a developer on the host's network can watch and preview without extra setup. (PRD §3)
15. **Version preview via a checked-in fixture published on completion.** Generation iterates on ephemeral session state; on explicit completion the agent publishes the spec to the project's `tests/fixtures/` as the git-tracked version of record (C15/C16). Preview opens a fresh session that loads the published fixture; older versions come from git. (PRD §6, §7)
16. **Framework/tooling separation via clean root directories.** Resolved to split the repo into a FRAMEWORK and a developer-TOOLING half so neither contaminates the other (C17). FRAMEWORK = `fabric/` (browser runtime + design system + vocabulary) plus `server/`, the framework server **core**: the authoritative Session (spec/doc/nav/roles/authority/broadcast/presence + seed-from-version) and a `hub.use(ext)` extension seam — kept **pure**. EXAMPLES = `examples/<name>/`, products built on fabric, each carrying its own fixtures + prompt + test scenario. TESTKIT = a reusable fabric-testing library (Playwright harness driver + capture + screencast capture, eval engine, journey helpers) that examples import. AGENT = `agent/`, the keyless generator. STUDIO = `studio/`, the developer-tooling shell: a server extension composed onto the framework hub (screencast relay, registry, token auth, chat/steer/annotate/commit), a `web/` surface (watch/chat/picker/switcher/wrapper — **not** in `fabric/`), and `bin/studio.ts`. The studio tooling may use the framework but is never conflated with it. **Done:** the restructure has landed — `server/` is split into the pure `session.ts` + `hub.ts` (with the `hub.use(ext)` seam), studio concerns live in `studio/server-ext.ts` + `studio/web/` + `studio/bin/`, the eval/harness engine is the `testkit/` library, and the flagship scenario runs from `examples/markdown-editor/tests/`. (PRD §2, §3; C16–C17)
17. **Isomorphic session model.** Resolved to one session model with no separate preview code path: live == preview == checkpoint == a real `/ws` session, differing only by which version-of-record seeds it. Authority is always frozen from the baseline. A preview is just a session seeded from a published fixture; a checkpoint is just a session seeded from an earlier version. (Decision 15; C6, C15)
18. **Interactive studio capabilities.** Resolved that the studio shell layers four watcher-facing capabilities on the observe-only watch surface (C14): a streaming chain-of-thought broadcast to watchers; a chat panel that *steers* the agent's session (queue-for-next-iteration plus abort/restart) or starts a **new** agent session from a checkpoint; a shadow-DOM-aware DOM-element annotation picker that sends targeted fix requests through chat; and multi-session orchestration with a watch switcher. All of these are side-channel intents — they request, they never mutate authoritative state (C6). (Decision 13; C14)
19. **Security model.** Resolved to bind `127.0.0.1` by default, with `--public` opting into `0.0.0.0`. A per-session token gates the privileged (write/steer/publish) roles; an unauthenticated privileged claim downgrades to **watch**. The studio agent authenticates via a server **vouch** of a random actor nonce rather than holding the human token. Chain-of-thought streams to **all** watchers — an accepted exfiltration tradeoff. Tools are **full everywhere** (no sandbox for the studio agent); wire-derived prompt text is folded into a delimited, data-only block to blunt injection. Multi-session is driven by `--tasks` + `--concurrency`. Publish-back is operator-gated. The real authority boundary and its residual risks are recorded in C18. (PRD §4; C6, C14, C18)

## 6. Blueprint Coverage

| Blueprint file | Rules applied | Rules not applicable |
|---------------|---------------|----------------------|
| *(none found)* | — | — |

No `blueprint/` directory was present (`$BLUEPRINT_DIR` unset; `./blueprint` absent). Per the skill, the per-blueprint worker research phase was skipped and decisions were anchored to the whitepaper and PRD instead. When a blueprint directory is added, re-run the `superfield-architecture` skill to dispatch one worker per rule file, generate `docs/architecture/rule-*.md`, re-anchor the `[unanchored]` vendor selections to specific rule numbers, and refresh this coverage table.
