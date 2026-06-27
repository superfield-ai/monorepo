# Superfield Studio — MVP Integration Contracts

This file is the **frozen integration interface** every component is built against.
It is authored before implementation so parallel agents do not drift. If a contract
must change, the change is made here first, then in code. Anchors: `docs/whitepaper.md`,
`docs/prd.md`, `docs/architecture.md`. Constraint IDs (C1–C13) are from `architecture.md §4`.

## 0. What the MVP must demonstrate (definition of done)

`npm install && npm test` is green, and `npm run eval` runs the **flagship scenario**
end-to-end and prints a two-axis report:

> A collaborative Markdown editor runs in a shared session with two actors (A, B).
> Agent A adds a **document navigation surface** (a spec change). It **propagates** to
> Agent B via shared session state. Agent B **operates** it (selects an entry; the editor
> navigates), and the resulting state **propagates back** to A. The eval grades
> **completeness** (every criterion proven by an *executed cross-actor assertion*) and
> **quality** (on-design / a11y / layout / error-free) **separately**, gating on
> completeness and ranking on quality. A forced-failure variant (invalid spec) must
> **validate → one repair attempt → fall back to a polymorphic default**, never blank-box.

Beyond the flagship eval, the **studio harness** is runnable as a developer tool (§10):
`bun run studio --prompt-file examples/markdown-editor/prompt.md` boots the active project on a **random
high public port** (printing the reachable IP), opens the generator agent against a headless browser,
**streams what the agent is driving** to a live watch surface, and — on explicit completion — **publishes**
the generated application to that project's `tests/fixtures/` as the **version of record** (preview by
opening a fresh session; older versions via `git`).

## 1. Directory layout (each top-level dir is owned by one implementer; do not write outside yours)

```
fabric/                 # PART A — browser runtime + design system. NO BUILD STEP (ESM + import map).
  index.html            #   app-shell host page; loads runtime.js as <script type=module>; declares import map for "lit"
  runtime.js            #   app shell: spec compile -> mount, binding engine, action dispatcher, shared-state client
  registry.js           #   component registry: name -> custom element tag (the whitelist)
  validator.js          #   deterministic spec validator -> { ok, diagnostics[] }  (pure, runs in browser AND node)
  compat.js             #   compatibility manifest check (runtime version <-> spec.runtimeVersion)
  store.js              #   in-browser shared-state client (connects to server WS) + local fixture fallback (offline read)
  schema.json           #   JSON Schema (draft 2020-12) for the domain spec — the FRAMEWORK vocabulary (served at /fabric/schema.json)
  watch.html            #   live-watch surface: paints the agent browser's screencast frames; links to live + preview
  primitives/           #   Lit components, one file per primitive (see §4)
server/                 # authoritative shared-state service (Node + ws) + static server for fabric/ and the active project's fixtures
  index.js              #   boots HTTP static server (/fabric, /fixtures, /node_modules) + WS (/ws); binds a random high port on 0.0.0.0 for public dev-serving
  session.js            #   Session: authoritative shared doc+spec state; broadcasts ops to all actors; relays screencast frames to watchers
  netinfo.js            #   resolves the reachable public IP (+ LAN addresses) to display on boot
harness/                # PART B — Playwright long-lived browser; one context per actor/variant; structured capture
  harness.js            #   Harness class (see §6 RPC) — long-lived browser, openActor, injectSpec, capture, drive, close
  capture.js            #   capture(): screenshot + DOM/a11y snapshot + console log + runtime diagnostics
  screencast.js         #   CDP Page.startScreencast bridge: streams the agent page's JPEG frames to the server watch channel (live watch)
agent/                  # the GENERATOR that drives the harness from a prompt (keyless local CLI; §8)
  llm-cli.js            #   keyless local agent CLI (claude OAuth / opencode free model) -> assistant text
  driver.js             #   prompt (string | prompt.md) -> domain spec; validate -> (one repair) -> spec
  publish.js            #   publish a completed spec to <project>/tests/fixtures/<name>.json (the version of record)
bin/
  studio.js             #   `bun run studio` entrypoint: boot server (public), open agent actor + screencast, drive, publish, keep watching
examples/               # example PROJECTS — each is a superfield web-framework project with its own tests/fixtures/
  markdown-editor/
    prompt.md           #   the agent task (the flagship "add a document navigation surface" prompt)
    tests/fixtures/     #   the server-driven-UI data structures for this project (the version of record; git = history)
      baseline.json     #     collaborative Markdown editor application spec
      nav-surface.json  #     the surface Agent A emits (the document navigation surface)
      seed.json         #     deterministic seed data (documents w/ markdown bodies + headings)
  operator-console/
    tests/fixtures/
      console.json      #   Operator Console application spec (dogfood Part A)
eval/
  gates.js              #   deterministic gates (schema valid, 0 unresolved bindings, 0 unknown components/actions, 0 console errors)
  journeys.js           #   executed cross-actor journeys (the completeness backbone)
  heuristics.js         #   heuristic quality metrics (a11y-tree, layout sanity, render errors)
  judge.js              #   adversarial model-judge via a LOCAL agent CLI (keyless: claude OAuth / opencode free model); DEGRADES to heuristic-only ranking if no backend is usable (logged, not silent)
  report.js             #   two-axis report assembly + pretty printer
  flagship.js           #   entrypoint: drives the flagship scenario through the harness, prints report, exits non-zero if completeness gate fails
test/
  *.test.js             #   vitest; MUST include loud-skip-honoring e2e (fails, not skips, if browser/server absent)
artifacts/              # gitignored; eval writes screenshots / snapshots / report.json here at runtime
```

**Project layout convention (C16).** The repo root is the **framework**; the component vocabulary lives at
`fabric/schema.json`. Every Superfield web-framework **project** (each `examples/<name>/`, and any product
built on the fabric) keeps its server-driven-UI data structures in its own `tests/fixtures/`. The server is
pointed at one active project (`--project`, default `examples/markdown-editor`) and serves that project's
`tests/fixtures/` at `/fixtures`.

Shared rule: **only the owner of a directory writes files in it.** `package.json`, `CONTRACTS.md`,
`fabric/schema.json` and the example fixtures are shared anchors — read them, do not rewrite them
(the one exception: `agent/publish.js` writes a *completed* project's `tests/fixtures/<name>.json`, §10).

## 2. The domain spec (authored fully as `fabric/schema.json` in the foundation phase)

The spec is a **domain model, not a UI tree** (C1). No conditionals/loops/expressions anywhere (C1/C2).
Top-level shape (the schema in the foundation phase is authoritative; this is the agreed skeleton):

```jsonc
{
  "name": "collab-markdown",
  "runtimeVersion": "1",                 // compat manifest (C7)
  "entities": [
    { "name": "Document",
      "fields": [
        { "name": "id",       "type": "id" },
        { "name": "title",    "type": "text",     "required": true },
        { "name": "body",     "type": "markdown" },
        { "name": "headings", "type": "list",     "of": "text" }   // derived; bound, never inlined (C4)
      ] }
  ],
  "session": { "shared": true, "model": "document" },   // multi-actor live state (baseline)
  "views": {
    "editor": { "type": "editor", "entity": "Document", "fields": ["title","body"] },
    "docList": { "type": "list",  "entity": "Document", "columns": ["title"], "rowAction": "open" }
  },
  // A "surface" is a BOUNDED composition of whitelisted primitives (§4). No control flow.
  // Nodes: { "component": <whitelisted name>, "props": {...}, "bind": "<data path>", "children": [ ...nodes ], "action": "<action name>" }
  "surfaces": {
    "desktop": { "component": "stack", "children": [ /* nodes referencing views/primitives */ ] },
    "mobile":  { "component": "stack", "children": [ /* a SEPARATELY-DESIGNED layout, same model (C12) */ ] }
  },
  "actions": [ { "name": "save", "capability": "entity.save", "entity": "Document" } ],  // named capabilities only (C2)
  "roles": { "viewer": ["editor","docList"], "editor": ["editor","docList","save"] }     // server-enforced (C6)
}
```

- **Data binding (C4):** a node's `"bind"` is a dot path into session state / entity data
  (e.g. `"Document.headings"`, `"session.documents"`). The binding engine resolves it against
  REAL data from the store; a node MUST NOT carry literal data values. Unresolvable path => a
  diagnostic of kind `"missing-binding"`.
- **Whitelist (C3):** `node.component` and `action.capability` must be registered. Unknown =>
  diagnostic `"unknown-component"` / `"unknown-capability"` AND the runtime renders a safe
  placeholder primitive, never a blank box / crash.
- **The nav surface** Agent A emits (`examples/markdown-editor/tests/fixtures/nav-surface.json`) is a surface subtree using the
  `outline` primitive bound to `Document.headings` with `rowAction` navigating the editor —
  a novel *composition of known primitives*, not new rendering code (generative ladder tier 1–3).

## 3. Validator contract (`fabric/validator.js`) — pure, isomorphic (browser + node)

```js
export function validateSpec(spec, { schema, registry }) // -> { ok: boolean, diagnostics: Diagnostic[] }
// Diagnostic = { kind, message, path }
//   kind ∈ "schema" | "unknown-component" | "unknown-capability" | "missing-binding" | "version-skew"
// Deterministic. No I/O. Used by BOTH the runtime (self-heal/fallback) and eval gates.
```

## 4. Component vocabulary (`fabric/registry.js` + `fabric/primitives/*`) — bounded, ~15–20 (C3)

Each is a Lit custom element `<sf-...>` whose tag is registered in `registry.js` under a spec name.
Required set (polymorphic ones accept arbitrary data shapes):

`container, stack, grid, text, heading, badge, key-value, list, data-table (polymorphic),
form (schema-driven), field (input), markdown-editor, markdown-preview, outline (polymorphic nav over headings/docs),
tree, timeline, chart (infers axes), action (button), placeholder (safe fallback)`

- Every primitive must be **keyboard-operable and set correct ARIA roles** (accessibility is a
  launch non-negotiable — PRD §10). `outline` entries are real buttons/links, focusable, with
  `rowAction` dispatched on click AND Enter/Space.
- `placeholder` is what the runtime renders for an unknown component (C3/C9). It shows the node
  kind + diagnostic, never crashes.
- The **polymorphic default fallback** for a failed generative surface is `data-table` (or `key-value`)
  rendering the raw bound data (C9).

## 5. Shared-state wire protocol (server `ws` <-> `fabric/store.js`) — authoritative in-session (C-collab)

JSON text frames. Authoritative server holds the truth; clients send intents, server broadcasts state.

```jsonc
// client -> server
{ "t": "join",       "session": "s1", "actor": "A", "role": "editor" }
{ "t": "join",       "session": "s1", "actor": "watch-1", "role": "watch" }          // a human observer (live watch, §10)
{ "t": "doc-op",     "session": "s1", "docId": "d1", "patch": { "body": "..." } }   // last-writer-wins for MVP
{ "t": "spec-op",    "session": "s1", "spec": { ...full spec... } }                  // app/spec plane: A mutates the app
{ "t": "nav",        "session": "s1", "docId": "d1", "headingId": "h2" }             // shared nav/cursor state

// server -> client (broadcast to every actor in the session)
{ "t": "state", "session": "s1", "spec": {...}, "documents": [...], "nav": {...}, "presence": ["A","B"] }
// server -> watch-role clients ONLY (relayed from the harness screencast, §6/§10)
{ "t": "frame", "session": "s1", "data": "data:image/jpeg;base64,..." }              // one frame of the agent's browser
```

- On `join`, server replies with a full `state`. Every mutating op => server applies to authoritative
  state => broadcasts a fresh `state` to ALL actors (this is what makes A's nav surface appear for B).
- Server enforces `roles` (C6): a `doc-op`/`spec-op` from an actor whose role lacks the capability is
  rejected (server replies `{ "t":"denied", reason }`); the spec/UI can never widen this.
- **`watch` role (C14):** an observe-only actor. It is excluded from `presence` and carries **no authority**
  (any mutating op is denied like any other unprivileged role). It receives `frame` frames relayed from the
  harness screencast (and `state` like everyone else); editors/viewers never receive `frame`.
- `model: "document"` + `shared:true` only. Offline = render last `state` from cache (read-only, C11);
  no offline write/merge (out of scope).

## 6. Harness RPC (`harness/harness.js`) — imported by eval as a JS module (not a network API)

```js
const h = await Harness.launch({ baseUrl })          // long-lived headless Chromium (Playwright)
const actor = await h.openActor({ session, actor, role })  // new browser CONTEXT -> page at baseUrl/fabric/index.html?session&actor&role
await actor.injectSpec(spec)                          // push spec (via server spec-op OR page.evaluate render) — clean re-mount
const data = await actor.capture()                    // -> { screenshot: Buffer, axTree, dom, console: [], diagnostics: [] }
const r = await actor.eval(fn, ...args)               // run fn in page, return JSON-serializable result (for journey assertions)
await actor.click(selector) / actor.press(key)        // drive UI as a user
const stop = await startScreencast(actor, onFrame)    // CDP Page.startScreencast -> JPEG frames (live watch, §10)
await h.close()
```

- One **browser context per actor** => true isolation; both contexts point at the SAME server session
  so shared state flows A<->B (WP §10.2.3).
- `capture()` reads the runtime's structured diagnostics from `window.__SF_DIAGNOSTICS__` (the runtime
  must publish its validator diagnostics + console errors there).
- `startScreencast` (`harness/screencast.js`) opens a CDP session on an actor's page and forwards each
  `Page.screencastFrame` (base64 JPEG) to `onFrame`; the studio wires `onFrame` to the server's watch
  channel so a human watches the agent's browser live. It ACKs every frame and `stop()` detaches cleanly.
- Deterministic seed data (`<project>/tests/fixtures/seed.json`) loaded by the server; no per-variant network calls.

## 7. Eval contract (`eval/*`) — gate on completeness, rank on quality, axes SEPARATE (C8)

```js
// report.js
// Report = {
//   task, variants: [ Variant ] }
// Variant = {
//   id,
//   completeness: { gate: "pass"|"fail", score, criteria: [ { id, pass, evidence } ] },  // evidence = executed assertion output
//   quality:      { score, metrics: {...}, judge?: {...} }
// }
```

Scoring stack, cheapest/most-objective first (WP §7.2):
1. **gates.js** deterministic: schema valid, 0 unresolved bindings, 0 unknown components/actions, 0 console errors. Fail => variant rejected before judging.
2. **journeys.js** executed cross-actor journeys = the completeness backbone. Each flagship criterion below is ONE journey that returns `{ pass, evidence }` from REAL harness actions (C8 — loaded ≠ complete):
   - `nav-added`: after A's spec-op, A's DOM contains an `outline` surface.
   - `binds-real`: outline entries equal the actual `Document.headings` from seed (not invented).
   - `propagated`: B's DOM shows the SAME outline after broadcast (B never received the spec directly).
   - `b-operates`: B clicks an outline entry => B's editor navigates to that heading (observable state change).
   - `propagates-back`: the nav state change is observable for A too.
   - `degrades`: feeding an INVALID nav spec yields validate→repair→`data-table` fallback, no blank box / crash.
3. **heuristics.js** quality metrics: a11y-tree correctness (roles/labels present, outline keyboard-operable), layout sanity, zero runtime errors, render budget.
4. **judge.js** adversarial Claude panel (model `claude-opus-4-8`), bias to REFUTE quality; majority required; **ranking only, never a gate**. No API key => skip judge, rank on heuristics, log the degradation (not silent).

`flagship.js` exits non-zero if the completeness gate fails for the primary variant, and writes
`artifacts/report.json` + screenshots. This is the test-coverage stance applied to the product itself:
exit-0 ≠ tested; a completeness verdict requires an executed assertion.

## 8. Models — KEYLESS via a local agent CLI (architecture §2/§5 Decision 7)

Model work does NOT use the Anthropic SDK or an API key. It spawns a local agent CLI the same
way the superfield monorepo's `packages/core/agent.ts` does, selected by `SF_LLM_PROVIDER`:

- `claude` (default, local) — `claude --print --output-format json --dangerously-skip-permissions
  --model <opus|sonnet|haiku> "<prompt>"`. Authenticates via OAuth in `CLAUDE_CONFIG_DIR`/`~/.claude` —
  **no API key**. Output is one JSON object; the text is in `.result`.
- `opencode` (keyless, for CI) — `opencode run --format json --dir <repo> --model opencode/big-pickle
  "<prompt>"`. A fresh `opencode` install reaches a **free** model with no key/login. Output is JSONL;
  the text is in `{type:"text", part:{text}}` events.
- `auto` (default selection) — try `claude`, fall back to `opencode`. `off` disables the judge.

Knobs (match the monorepo): `SF_LLM_PROVIDER` (claude|opencode|auto|off), `SF_LLM_MODEL`,
`SF_JUDGE_PANEL`, `SF_JUDGE_TIMEOUT_MS`. The CLI agent reads the screenshot **by file path** (it has a
file-read tool) rather than inline base64. All model use degrades gracefully: the **flagship eval's**
generation step uses the fixed `examples/markdown-editor/tests/fixtures/nav-surface.json` so it runs
deterministically without any model call, and the judge degrades to heuristic-only ranking (logged, not
silent) when no backend is usable.

The **studio driver** (`agent/driver.js`, §10) uses this SAME keyless CLI (via `agent/llm-cli.js`) to turn a
*prompt* into a domain spec: it asks the model for spec JSON, validates it with `fabric/validator.js`,
attempts at most one repair on the returned diagnostics, then drives the harness with the result. For
deterministic tests the driver accepts an injected generator function, so `npm test` never spawns a CLI.

## 9. Constraint checklist (every implementer self-verifies the ones touching their dir)

C1 no UI-tree control flow · C2 logic only in named capabilities · C3 bounded vocabulary + safe placeholder ·
C4 bind to real data, never inline values · C5 untrusted spec: schema-validate + capability-bound, no raw HTML, no eval ·
C6 server is sole authority (roles enforced server-side) · C7 compat manifest · C8 executed-assertion grading ·
C9 validate→repair→polymorphic fallback · C10 memoize identical intent · C11 offline read only ·
C12 one spec contract across desktop+mobile surfaces · C13 Operator Console uses the same fabric, no bypass ·
C14 live watch is observe-only (no authority) · C15 published version = git-tracked fixture, written only on explicit completion ·
C16 project layout: server-driven-UI data structures live in `<project>/tests/fixtures/`; vocabulary is framework-level (`fabric/schema.json`).

## 10. Studio developer harness (`bin/studio.js`, `agent/*`, watch + preview)

The developer-facing way to run the harness: **give the agent a prompt, watch it drive, preview the result.**

```
bun run studio --prompt "<task>"            # or:  --prompt-file <path/to/prompt.md>
  [--project examples/<name>]               # default: examples/markdown-editor
  [--port <n>]                              # default: a random high port
  [--provider claude|opencode|auto|off]     # generator backend (§8); default auto
  [--iterations <n>] [--no-publish]         # iterate N times; skip writing the fixture
  [--headful]                               # show the driven browser locally
```

The same modules are importable as a **library**; `bin/studio.js` is the experiment entrypoint we run with `bun`.

- **Public dev-serving (C14).** The server binds `0.0.0.0` on a **random high port** (override `--port`).
  On boot it prints the reachable **public IP** (best-effort via `server/netinfo.js`, LAN addresses as
  fallback) and the three URLs: **live** (`/fabric/index.html?session=studio&...`), **watch**
  (`/fabric/watch.html?session=studio`), and **preview** (a fresh session that loads the published fixture).
- **Live watch (C14).** A human opens the watch URL and sees, in real time, what the agent is driving:
  `harness/screencast.js` streams the agent page's CDP screencast frames over `/ws` to `watch`-role
  clients (§5/§6). Because every `spec-op` re-mounts all open tabs, ordinary tabs joined to the same
  session also update live — watching never mutates and carries no authority.
- **Generation.** `agent/driver.js` resolves the prompt (string or `prompt.md`), generates a domain spec
  via the keyless CLI (§8), validates + repairs once (`fabric/validator.js`), and injects it through the
  harness as a `spec-op` so it propagates to every actor and the watch surface.
- **Version preview (C15).** The agent iterates on **ephemeral** live-session state. On **explicit
  completion** it publishes the spec to `<project>/tests/fixtures/<name>.json` via `agent/publish.js` —
  the **git-tracked version of record**. Preview = open a fresh session (it loads the published fixture);
  earlier versions = `git checkout`. Nothing is written to a project's fixtures until the agent completes.
