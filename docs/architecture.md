# Architecture

> **Protocol note:** This document records the **technical decisions and build/ownership layout** of this repository. The **normative wire contract** — the domain-spec schema, the conformance constraints (C1–C16), the observation format, the transport frames, and the conformance model — lives in [`docs/protocol.md`](protocol.md), the source of truth for anything on the wire. `fabric/` + `server/` are the **reference implementation** of that protocol; where this repo and the protocol disagree, `docs/protocol.md` and `fabric/schema.json` govern. Constraint IDs cited here (C1–C16) are the protocol's; C17–C18 are repository-build constraints defined below.

## 1. Overview

Superfield is a **protocol for generative / server-driven UI** (`docs/protocol.md`), and this repository is its **reference implementation** plus the tooling that exercises it. The protocol is the durable asset — the same relationship LSP has to any one language server, or MCP to any one server: any conformant client, in any language or runtime (web, WebAssembly, native mobile, server-side), is a first-class participant. `fabric/` happens to be JavaScript; the protocol is not. Protocol §13 packages the same protocol as non-normative **profiles** — runtime, test-time, and dev-time today, with an MCP profile and a headless / agent-consumer profile planned. The repository ships **two cooperating deliverables** (PRD §2):

- **Part A — the protocol's reference implementation (the Application Fabric — reference client + server):** a no-build client runtime (`fabric/`) that renders a declarative *domain spec* into UI through a vetted design system, plus the authoritative session core (`server/`). Agents emit specs as data, never application code; one spec drives multiple delivery surfaces; shared application state stays consistent across the actors in a session; previously loaded content renders without connectivity. This is the reference realization of the downstream (render) and upstream (observation) channels defined in `docs/protocol.md` §2.
- **Part B — the Studio Harness and Evaluation (the reference conformance tester):** a long-lived browser-automation harness that renders, mutates, and observes many variants at once, and an evaluation layer that drives it and grades each variant on two independent axes — quality and completeness — with executed evidence. It is the reference *conformance tester* for the protocol (`docs/protocol.md` §10), not merely a grader.

The architectural posture is **thin runtime, bounded vocabulary, machine-graded loop**: conservative where UI-as-data has historically failed (no logic in the spec, no runtime code execution, bounded component vocabulary) and aggressive where agent economics have changed (agents as authors, runtime-generated interfaces, parallel experimentation) (WP §1–§2).

The **Operator Console** is not a third subsystem. It is an application authored as a domain spec, rendered by Part A, and driven and graded by Part B — the product's own control plane held to the standard it enforces on every generated application (PRD §2).

The repository keeps a hard line between the protocol's **reference implementation** (the "framework" half — `fabric/` + `server/`) and the developer **TOOLING** that exercises it. The reference implementation is what shipped products run on — the browser runtime, design system, and vocabulary in `fabric/`, plus a pure server core in `server/`. The tooling is the developer-facing shell in `studio/` (and the keyless generator in `agent/`, examples in `examples/<name>/`, and the reusable fabric-testing library `testkit/`) that *uses* the reference implementation but is never conflated with it: studio's server concerns compose onto the framework hub through an extension seam rather than living inside it. See Decisions 16–19 and Constraints C17–C18. **Implementation status:** the directory restructure (framework core + `hub.use` seam, `testkit/` library, `studio/` shell, per-example scenarios) and the interactive studio capabilities are **built** — chat/steer/annotate/commit intents, the chat-mirror transcript, the shadow-DOM-aware DOM annotation picker, checkpoint listing (with mtime/size), and fork-from-checkpoint all ship in `studio/server-ext.ts` and the studio web shell (Decision 18).

### 1.1 Directory ownership and the `hub.use(ext)` boundary seam

Each top-level directory is owned by one concern; only its owner writes files in it. The layout encodes the reference-implementation-vs-tooling line:

| Directory | Role | Owns |
|-----------|------|------|
| `fabric/` | Reference **client** half — browser runtime + design system + vocabulary. No build step (ESM + import map). | `runtime.js` (spec compile → mount, binding engine, action dispatcher, shared-state client), `registry.js` (name → custom element whitelist), `validator.js` (pure isomorphic validator), `compat.js`, `store.js`, `schema.json` (the normative spec vocabulary, served at `/fabric/schema.json`), `primitives/`. Knows nothing about studio. |
| `server/` | Reference **server** core — authoritative Session only. Pure: no screencast/registry/token/intents. | `index.ts` (HTTP static + `/ws`; binds `127.0.0.1` by default, `--public` ⇒ `0.0.0.0`), `hub.ts` (session hub + the `hub.use(ext)` seam), `session.ts` (authoritative doc+spec+nav state; roles + authority frozen from baseline, C6; broadcast; presence; seed-from-version-of-record). |
| `examples/<name>/` | Products built **on** the fabric; each owns its fixtures, prompt, and scenario. | `prompt.md`, `tests/*.test.ts`, `tests/fixtures/*.json` (the server-driven-UI data structures = versions of record; git = history). |
| `testkit/` | The fabric-testing **library** an example's test imports. No product code. | `harness.ts` (§1.2 API), `capture.ts`, `screencast.ts`, `gates.ts`, `journeys.ts`, `heuristics.ts`, `judge.ts`, `report.ts`. |
| `agent/` | The keyless generator engine driving the harness from a prompt. | `llm-cli.ts`, `driver.ts`, `publish.ts` (writes a completed project's `tests/fixtures/<name>.json` — the one allowed write outside a dir's owner). |
| `studio/` | The standalone developer-tooling shell. MAY use the fabric; never conflated with it. | `server-ext.ts` (the one hub extension), `steer-loop.ts`, `publish-loop.ts`, `intent-dispatch.ts`, `tasks.ts`, `web/` (watch/app shell UI — **not** in `fabric/`), `netinfo.ts`, `bin/studio.ts`. |

**`hub.use(ext)` — the single extension seam (C17).** The framework hub accepts at-most-additive extensions; the studio registers exactly one (`studio/server-ext.ts`). An extension is a plain object of optional hooks the hub calls — `beforeJoin(ctx)` (MAY *downgrade* a requested role, e.g. token-check fail ⇒ `watch`; MUST NOT widen), `onJoin(actor)` / `onLeave(actor)` (presence/registry bookkeeping), `handle(actor, frame)` (claim an *unknown*, non-framework `/ws` frame; framework frames are never routed here). The hooks may read state and write to their own side-channels but can **never** apply a mutating op or broadcast authoritative `state` — only `server/session.ts` does that, gated against the frozen baseline (C6). This seam is what keeps studio's server concerns (screencast relay, session registry, token auth, chat/steer/annotate/commit intent bus) out of the pure server core.

### 1.2 Harness driver API — an in-process JS module, not a network service

The harness (`testkit/harness.ts`) is imported by an example's scenario as an **in-process JS module**, not called over a network. This is the reference conformance tester's programming interface (the wire it *drives* is the protocol's `/ws`; this API is local):

```js
const h = await Harness.launch({ baseUrl })                 // long-lived headless Chromium (Playwright)
const actor = await h.openActor({ session, actor, role })   // new browser CONTEXT → page at baseUrl/fabric/index.html?session&actor&role
await actor.injectSpec(spec)                                 // push spec (server spec-op OR page.evaluate render) — clean re-mount
const data = await actor.capture()                           // → { screenshot: Buffer, axTree, dom, console: [], diagnostics: [] } (the observation, protocol §6)
const r = await actor.eval(fn, ...args)                      // run fn in page, return JSON-serializable result (journey assertions)
await actor.click(selector) / actor.press(key)               // drive UI as a user
const stop = await startScreencast(actor, onFrame)           // CDP Page.startScreencast → JPEG frames (live watch)
await h.close()
```

One **browser context per actor** gives true isolation while both contexts point at the *same* server session, so shared state flows A↔B. `capture()` reads the runtime's structured diagnostics from the `window.__SF_DIAGNOSTICS__` seam and produces an **observation** in the protocol's upstream format (`docs/protocol.md` §6). `startScreencast` (`testkit/screencast.ts`) forwards each CDP `Page.screencastFrame` to `onFrame`, which the studio extension relays over `/ws` as a `frame` telemetry frame to watch-role clients. Captures are deterministic (seed data only, no per-variant network calls) so golden vectors reproduce.

### 1.3 Eval / report contract — completeness and quality on separate axes

The eval engine (`testkit/*`, composed by an example's scenario) grades every variant on **two independent axes** — it gates on completeness and only ranks on quality; the axes are reported separately (C8):

```js
// Report  = { task, variants: [ Variant ] }
// Variant = {
//   id,
//   completeness: { gate: "pass"|"fail", score, criteria: [ { id, pass, evidence } ] },  // evidence = executed assertion output
//   quality:      { score, metrics: {...}, judge?: {...} }
// }
```

Scoring stack, cheapest / most-objective first: (1) **`gates.ts`** deterministic gates (schema valid, 0 unresolved bindings, 0 unknown components/actions, 0 console errors) — a fail rejects the variant before any judging; (2) **`journeys.ts`** executed cross-actor journeys, the completeness backbone — each criterion returns `{ pass, evidence }` from *real* harness actions (loaded ≠ complete, C8); (3) **`heuristics.ts`** quality metrics (a11y-tree correctness, layout sanity, zero runtime errors, render budget); (4) **`judge.ts`** an adversarial model panel biased to *refute* quality — **ranking only, never a gate**, degrading to heuristic-only ranking (logged, not silent) when no model backend is usable. A scenario exits non-zero if the primary variant's completeness gate fails, and writes `artifacts/report.json` + screenshots. This is the repository holding its own product to the test-coverage stance it enforces in CI: exit-0 ≠ tested; a completeness verdict requires an executed assertion.

## 2. Technology Stack

| Layer | Choice | Rationale | Anchor |
|-------|--------|-----------|--------|
| Runtime / language | JavaScript, ES modules, **no build step** (import maps; no bundler/transpiler) | A variant is a data document, not a compiled artifact; removing the build step removes it from the inner loop, enabling sub-second variant swap | WP §4.2 |
| UI runtime base | **Lit** (web components) — *wrapped*, not hand-written | Native ES-module/custom-element model fits no-build; inherits diffing, reactivity, lifecycle, encapsulation, so the renderer is not reinvented | WP §4.5 |
| Rendering model | Client-side **spec compiler**: domain spec → registered components | Keeps the agent's output a bounded domain model, not a generic UI tree; centralizes design quality | WP §4.3 |
| Spec format | **JSON domain model** (entities/views/forms/actions/roles) with a strict schema | Domain nouns, not control flow — avoids the configuration-complexity clock; machine-validatable | WP §4.3, §8.1–§8.2 |
| Component vocabulary | 19 primitives (v1, closed enum — protocol §3.4) incl. **polymorphic** ones (data table, schema form, inferring chart, outline/nav, key-value, timeline, tree) | Bounded primitives + unbounded composition; novel data needs polymorphic primitives, not new components | WP §4.4, §5.1 |
| Multi-surface delivery | One domain spec → per-surface compilation (desktop DOM, separately-designed mobile surface); web renderer swappable (JS components → WASM) behind the spec contract | Renderer-agnosticism follows from spec-not-tree; mobile is purpose-compiled, not responsive reflow | WP §4.7; PRD §3 |
| Caching | App-shell via **Service Worker + Cache API**; runtime cache-first & URL-versioned; spec stale-while-revalidate; **compatibility manifest** pinning runtime↔spec versions | Two artifacts with different lifecycles; offline read as byproduct; prevents stale-runtime/new-spec drift | WP §4.2, §8.3–§8.4 |
| Collaboration / sync | **Authoritative in-session shared-state service** over a bidirectional channel; spec and document model are **convergence-ready** (a replicated data type can replace the authoritative core without changing the spec contract) | Baseline needs multi-actor live state and the flagship eval depends on it; start simple and deterministic, harden to convergence later without a contract break | WP §8.5, §10.1; PRD §8 |
| Operator Console | Authored as a domain spec, rendered by Part A, driven/graded by Part B | Dogfoods the fabric; the control plane is on-design and graded by construction | PRD §2 |
| Harness | **Long-lived headless Chromium driven over the DevTools protocol (Playwright)**; one browser **context per actor/variant** | Parallel variants as tabs/contexts; cheap create/drop; structured capture; clean re-mount per swap for correctness | WP §6 |
| Generation & judging | **Latest Claude models via a keyless local agent CLI** (no SDK / no API key) — an Opus-class model (`claude-opus-4-8`) for spec/surface generation and adversarial judging; a faster Claude (`claude-haiku-4-5`) for cheap, high-volume passes | Highest capability for the hard generative and judging work; cheaper tier for bulk gating; spawning a local `claude`/`opencode` CLI keeps CI keyless (Decision 7) | PRD §8; WP §7.2 |
| Persistence (primary) | **Relational store** for specs, tasks, grades, and the eval corpus | Structured, queryable, transactional record of the compounding asset (eval corpus) | PRD §8; WP §2.4 |
| Persistence (artifacts) | **Object storage** for captured evidence (screenshots, DOM/a11y snapshots, journey traces) | Large binary/observational artifacts kept out of the relational store | WP §6.2, §7.3 |
| Validation & eval | Deterministic schema/binding/action validators; scripted cross-actor journeys (via the harness); heuristic layout/a11y metrics; adversarial model-judge panels | Layered scoring: gate on completeness with executed assertions, rank on quality | WP §7.2; PRD §3, §10 |
| Observability | Structured logging + tracing across generation → render → grade | Per-variant evidence and diagnostics are first-class signals to the agent loop | WP §6.2, §7.3 |
| Infrastructure / hosting | Containerized services; a **browser-automation worker pool** sized to concurrent variant load | The harness is the throughput-critical resource; isolate and scale it | WP §6.1 |
| CI/CD | Test-executing gates honoring the project test-coverage invariants (loud-skip, exit-0 ≠ tested, executed-in-CI assertions per language) | Completeness grading and CI share one rule: behavior must be *executed*, not merely compiled | PRD §10; `_shared/test-coverage-policy.md` |

## 3. Vendor Selections

No blueprint anchors exist, so every external selection is marked `[unanchored]` per the skill (anchored instead to PRD capability categories and the whitepaper).

- **Browser-automation engine** — Playwright over headless Chromium. Category: application execution/observation. `[unanchored]` (PRD §8; WP §6).
- **UI runtime library** — Lit. Category: client rendering base. `[unanchored]` (WP §4.5).
- **Generative/evaluative model provider** — Anthropic Claude (`claude-opus-4-8`, `claude-haiku-4-5`). Category: generative and evaluative intelligence. `[unanchored]` (PRD §8).
- **Relational datastore** — a managed relational database. Category: durable storage. `[unanchored]` (PRD §8).
- **Object storage** — a managed object store. Category: durable storage (artifacts). `[unanchored]` (PRD §8).
- **Realtime channel / convergence library** — a bidirectional messaging channel now, with a convergent replicated data type available as the convergence path. Category: live collaboration. `[unanchored]` (PRD §8; WP §8.5).

These selections should be re-anchored to formal blueprint rules once a `blueprint/` directory exists; until then they are reasoned from requirements, not from canonical rules.

## 4. Architectural Constraints

Mandatory patterns and prohibitions. **C1–C16 are the protocol's conformance constraints; the authoritative text is [`docs/protocol.md`](protocol.md) §4** — the one-liners below are non-normative summaries for orientation only. C17–C18 are repository-build constraints owned by this document.

- **C1** — Spec is a domain model, never a UI tree; no control flow in the spec.
- **C2** — No logic in the spec; behavior only via named, code-registered capabilities owned by the server.
- **C3** — Bounded vocabulary, enforced; unknown types degrade to a safe placeholder with a diagnostic.
- **C4** — Presentation/data separation; surfaces bind to real data sources, never inline values.
- **C5** — Untrusted spec handling: schema-validated, capability-bounded, injection-assumed, no `eval`; Tier-5 code sandbox-only.
- **C6** — Server is the sole authority boundary; no spec changes authn/authz or permitted operations.
- **C7** — Compatibility manifest pins runtime↔spec versions.
- **C8** — Executed-assertion grading; loaded ≠ complete.
- **C9** — Graceful generative degradation: validate → one repair → polymorphic fallback.
- **C10** — Stability via memoization: identical intent, identical surface.
- **C11** — Offline scope: offline read/render yes; offline write/merge out of scope.
- **C12** — Single spec contract across all surfaces and renderers.
- **C13** — Console parity: the Operator Console gets no bypass of vocabulary, design system, or accessibility.
- **C14** — Watching is observe-only; an observer carries no authority.
- **C15** — Published version of record is a git-tracked fixture, written only on explicit completion.
- **C16** — Project layout convention: framework-level vocabulary; per-project fixtures; examples under `examples/<name>/`.
- **C17 — Framework/tooling boundary.** Developer tooling never lives in `fabric/`. The framework server core (`server/`) holds only the authoritative Session (spec/doc/nav/roles/authority/broadcast/presence + seed-from-version) and a `hub.use(ext)` extension seam; it is pure. Studio's server concerns (screencast relay, registry, token auth, chat/steer/annotate/commit) compose onto the hub via `hub.use` and never enter `server/Session`. The studio shell may import the framework but is never conflated with it. (Decisions 16–19)
- **C18 — Real authority boundary, honestly mitigated.** The true authority boundary is the shell-capable agent subprocess, not the wire protocol. It is mitigated by a loopback-default bind plus token-gated writes (Decision 19). **Residual risk, flagged:** a `--public` (`0.0.0.0`) bind lets any token-holder drive a `--dangerously-skip-permissions` agent with full tools, and the public chain-of-thought stream can leak tool-read content. C6 is unchanged: side-channel intents (chat/steer/annotate, watch) never mutate authoritative state — they enqueue requests the agent or operator must act on. (Decisions 18–19; C6, C14)

## 5. Decisions

Every in-scope decision is resolved.

1. **UI runtime: wrap Lit; do not hand-write a renderer.** Resolved in favor of Lit for native ESM/web-component fit and inherited reactivity, neutralizing the "reinvent React badly" risk. (WP §4.5)
2. **Spec altitude: domain model**, not a generic component tree. Resolved to keep agent output bounded and dodge the complexity clock. (WP §4.3)
3. **Collaboration carrier: authoritative in-session shared-state service, convergence-ready spec.** Resolved to start with a single authoritative core (deterministic, ideal for the harness and eval) while keeping the spec/document model able to adopt a convergent replicated type without a contract change. (WP §8.5, §10.1)
4. **Operator Console: dogfooded on the fabric, graded by the harness.** Resolved that the control plane is itself a domain-spec application rather than separate hand-built tooling, so the product's own surface proves its claims. (PRD §2)
5. **Safety tiers (WP §5.1) default: Tiers 1–3** (slot-fill → polymorphic → constrained composition); Tier-5 model-authored code is sandbox-only and last-resort. (WP §5.1)
6. **Persistence split:** relational store for specs/tasks/grades/eval corpus; object storage for captured artifacts. (PRD §8; WP §7.3)
7. **Models are KEYLESS, via a local agent CLI — no SDK, no API key.** Model work (spec generation in `agent/driver.ts`, judging in `testkit/judge.ts`) spawns a *local* agent CLI the same way the superfield monorepo's `packages/core/agent.ts` does, selected by `SF_LLM_PROVIDER`: `claude` (default — `claude --print --output-format json --dangerously-skip-permissions --model <opus|sonnet|haiku>`, authenticated via OAuth in `CLAUDE_CONFIG_DIR`/`~/.claude`), `opencode` (keyless free model for CI — `opencode run --format json …`), `auto` (try `claude`, fall back to `opencode`), `off` (disable the judge). Capability tier: an Opus-class model (`claude-opus-4-8`) for the hard generative/adversarial-judging work, a faster Claude (`claude-haiku-4-5`) for cheap bulk gating. The CLI agent reads the screenshot **by file path** (it has a file-read tool), not inline base64. All model use degrades gracefully: the flagship eval's generation step uses a fixed fixture so it runs deterministically with no model call, and the judge degrades to heuristic-only ranking (logged, not silent) when no backend is usable. `npm test` forces `SF_LLM_PROVIDER=off`. (PRD §8; WP §7.2)
8. **Harness substrate:** one long-lived headless Chromium controlled over the DevTools protocol; one context per actor/variant; clean re-mount per swap. (WP §6.1–§6.2)
9. **Eval scoring stack:** deterministic gates → executed cross-actor journeys → heuristic metrics → adversarial judge panels; **gate on completeness, rank on quality**, axes reported separately. (WP §7.2, §7.4)
10. **Promotion pipeline:** recurring, well-graded generated surfaces are frozen into the standard vocabulary after review; runtime explores, build-time consolidates. (WP §6.4)
11. **Multi-surface delivery: one spec, per-surface compilation.** Desktop and mobile are compiled from the same spec; the web renderer is swappable (JS → WASM) behind the spec contract. (WP §4.7)
12. **Studio is a prompt-driven CLI that drives the agent that drives the harness.** The developer entrypoint (`bin/studio.js`, run with `bun`) takes a task prompt (string or `prompt.md`), generates a domain spec via the keyless local CLI (Decision 7 / §8), and injects it through the harness so every open tab re-renders. The same modules are importable as a library. (PRD §3, §5; C8)
13. **Live watch via DevTools-protocol screencast.** To let a human watch what the agent is driving in real time, the harness streams the agent page's screencast frames (CDP `Page.startScreencast`) over the existing shared-state channel to an observe-only watch surface. Watching is authority-free (C14). (WP §6.2)
14. **Dev-serving on a random high port, loopback by default.** The studio server binds `127.0.0.1` on a random high port; `--public` opts into `0.0.0.0` and prints the reachable public IP (LAN addresses as fallback) plus the live/watch/preview URLs, so a developer on the host's network can watch and preview. (PRD §3; Decision 19; C18; protocol §13)
15. **Version preview via a checked-in fixture published on completion.** Generation iterates on ephemeral session state; on explicit completion the agent publishes the spec to the project's `tests/fixtures/` as the git-tracked version of record (C15/C16). Preview opens a fresh session that loads the published fixture; older versions come from git. (PRD §6, §7)
16. **Framework/tooling separation via clean root directories.** Resolved to split the repo into a FRAMEWORK and a developer-TOOLING half so neither contaminates the other (C17). FRAMEWORK = `fabric/` (browser runtime + design system + vocabulary) plus `server/`, the framework server **core**: the authoritative Session (spec/doc/nav/roles/authority/broadcast/presence + seed-from-version) and a `hub.use(ext)` extension seam — kept **pure**. EXAMPLES = `examples/<name>/`, products built on fabric, each carrying its own fixtures + prompt + test scenario. TESTKIT = a reusable fabric-testing library (Playwright harness driver + capture + screencast capture, eval engine, journey helpers) that examples import. AGENT = `agent/`, the keyless generator. STUDIO = `studio/`, the developer-tooling shell: a server extension composed onto the framework hub (screencast relay, registry, token auth, chat/steer/annotate/commit), a `web/` surface (watch/chat/picker/switcher/wrapper — **not** in `fabric/`), and `bin/studio.ts`. The studio tooling may use the framework but is never conflated with it. **Done:** the restructure has landed — `server/` is split into the pure `session.ts` + `hub.ts` (with the `hub.use(ext)` seam), studio concerns live in `studio/server-ext.ts` + `studio/web/` + `studio/bin/`, the eval/harness engine is the `testkit/` library, and the flagship scenario runs from `examples/markdown-editor/tests/`. (PRD §2, §3; C16–C17)
17. **Isomorphic session model.** Resolved to one session model with no separate preview code path: live == preview == checkpoint == a real `/ws` session, differing only by which version-of-record seeds it. Authority is always frozen from the baseline. A preview is just a session seeded from a published fixture; a checkpoint is just a session seeded from an earlier version. (Decision 15; C6, C15)
18. **Interactive studio capabilities.** Resolved that the studio shell layers four watcher-facing capabilities on the observe-only watch surface (C14): a streaming chain-of-thought broadcast to watchers; a chat panel that *steers* the agent's session (queue-for-next-iteration plus abort/restart) or starts a **new** agent session from a checkpoint; a shadow-DOM-aware DOM-element annotation picker that sends targeted fix requests through chat; and multi-session orchestration with a watch switcher. All of these are side-channel intents — they request, they never mutate authoritative state (C6). (Decision 13; C14)
19. **Security model.** Resolved to bind `127.0.0.1` by default, with `--public` opting into `0.0.0.0`. A per-session token gates the privileged (write/steer/publish) roles; an unauthenticated privileged claim downgrades to **watch**. The studio agent authenticates via a server **vouch** of a random actor nonce rather than holding the human token. Chain-of-thought streams to **all** watchers — an accepted exfiltration tradeoff. Tools are **full everywhere** (no sandbox for the studio agent); wire-derived prompt text is folded into a delimited, data-only block to blunt injection. Multi-session is driven by `--tasks` + `--concurrency`. Publish-back is operator-gated. The real authority boundary and its residual risks are recorded in C18. (PRD §4; C6, C14, C18)
20. **Normative core vs eval-owned boundary.** Resolved to draw a hard line between what is *frozen in the wire* and what is *graded by evaluation* (`docs/protocol.md` §11). The **normative, machine-checkable core** is the wire format (`fabric/schema.json`, §3), the constraint checklist (C1–C16), validation verdicts, the observation format, the authority boundary (the machine-checkable capability *registry* is not yet in this core; it is the protocol's declared next normative addition — `docs/protocol.md` §7), the transport frames, and versioning. The **non-normative, eval-owned, versioned** half is the design-system quality rules — "good", "on-design", "accessible", "well-composed". These **must not** be encoded into `fabric/schema.json` or any normative artifact: they cannot be frozen into JSON Schema, so an eval corpus encodes and grades them independently. Consequence for this codebase: aesthetic/design-quality judgements are *ranking*, never a *gate* (aligns with Decision 9 and C8); the design vocabulary is not pushed into the schema. (`docs/protocol.md` §11; C8)
21. **The reference implementation doubles as the conformance tester; fixtures are golden vectors.** Resolved that `fabric/` + `server/` are *a* conformant implementation, not *the* contract — any client in any language that accepts exactly the specs `fabric/schema.json` accepts and emits the protocol's observation format is first-class. The durable asset is the **conformance suite**: `examples/*/tests/fixtures/*.json` (e.g. `baseline.json`, `nav-surface.json`, `seed.json`) are the *spec halves* of the `(spec → expected observation)` golden vectors — recording the expected-observation halves and shipping an independent-client runner are planned (`docs/protocol.md` §10) — and the harness (`testkit/`) is the **reference conformance tester** — it drives a client through real actions and asserts on real observations, not merely a grader (`docs/protocol.md` §10). The JS validator (`fabric/validator.js`) is likewise *one* implementation of the language-neutral schema; a validator in another language must produce equivalent accept/reject verdicts but need not reuse this code. (`docs/protocol.md` §5, §10; C8)

## 6. Blueprint Coverage

| Blueprint file | Rules applied | Rules not applicable |
|---------------|---------------|----------------------|
| *(none found)* | — | — |

This document was authored per the `superfield-architecture` skill template. No `blueprint/` directory was present (`$BLUEPRINT_DIR` unset; `./blueprint` absent), so the skill's per-rule worker research phase (`docs/architecture/rule-*.md`, one worker per blueprint file) was **not run**; decisions were anchored to the project whitepaper (`docs/whitepaper.md`, cited as `WP §n`) and the PRD (`docs/prd.md`, cited as `PRD §n`) instead. When a blueprint directory is added, re-run the `superfield-architecture` skill to dispatch one worker per rule file, generate `docs/architecture/rule-*.md`, re-anchor the `[unanchored]` vendor selections to specific rule numbers, and refresh this coverage table.
