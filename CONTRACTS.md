# Superfield Studio — MVP Integration Contracts

This file is the **frozen integration interface** every component is built against.
It is authored before implementation so parallel agents do not drift. If a contract
must change, the change is made here first, then in code. Anchors: `docs/whitepaper.md`,
`docs/prd.md`, `docs/architecture.md`. Constraint IDs (C1–C16) are from `architecture.md §4`.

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
`bun run studio --prompt-file examples/markdown-editor/prompt.md` boots the active project (loopback by
default; `--public` for a reachable high port, printing the IP), opens the generator agent against a headless browser,
**streams what the agent is driving** to a live watch surface, and — on explicit completion — **publishes**
the generated application to that project's `tests/fixtures/` as the **version of record** (preview by
opening a fresh session; older versions via `git`).

## 1. Directory layout (each top-level dir is owned by one implementer; do not write outside yours)

**Implementation status.** Phases 1–2 (fabric runtime + framework Session/wire) landed, and the
**directory restructure below is now realized**: the pure framework core (`fabric/` + `server/` with
the `hub.use(ext)` seam), the `testkit/` fabric-testing library, the `studio/` shell
(`server-ext.ts` + `web/` + `bin/`), and each example PRODUCT's scenario under
`examples/<name>/tests/`. Still pending: the studio interactive wire frames (§5 chat/steer/annotate/
commit) and Phases 3–6. The read-only studio query frames (`list-sessions`/`list-checkpoints`) and
the security posture (§8/§10 token auth, loopback default) are in place.

```
# ── FRAMEWORK — the Superfield Application Fabric (fabric/ + server/). Knows nothing about studio. ──
fabric/                 # FRAMEWORK, client half — browser runtime + design system. NO BUILD STEP (ESM + import map).
  index.html            #   app-shell host page; loads runtime.js as <script type=module>; declares import map for "lit"
  runtime.js            #   app shell: spec compile -> mount, binding engine, action dispatcher, shared-state client
  registry.js           #   component registry: name -> custom element tag (the whitelist)
  validator.js          #   deterministic spec validator -> { ok, diagnostics[] }  (pure, runs in browser AND node)
  compat.js             #   compatibility manifest check (runtime version <-> spec.runtimeVersion)
  store.js              #   in-browser shared-state client (connects to server WS) + local fixture fallback (offline read)
  schema.json           #   JSON Schema (draft 2020-12) for the domain spec — the FRAMEWORK vocabulary (served at /fabric/schema.json)
  primitives/           #   Lit components, one file per primitive (see §4)
server/                 # FRAMEWORK, server CORE — authoritative Session ONLY. PURE: no screencast/registry/token/intents.
  index.ts              #   boots HTTP static server (/fabric, /fixtures, /node_modules) + WS (/ws); binds 127.0.0.1 by default (--public => 0.0.0.0); creates the hub
  hub.ts                #   session hub: owns sessions, routes /ws frames, exposes the `hub.use(ext)` extension seam (§1.1)
  session.ts            #   Session: authoritative doc+spec+nav state; roles + authority FROZEN from baseline (C6); broadcasts state; presence; seeds a session from a version-of-record fixture
# ── EXAMPLES — products built ON the fabric. Each owns its fixtures, prompt, and test scenario. ──
examples/               # each is a Superfield web-framework PROJECT with its own tests/ (fixtures = versions of record)
  markdown-editor/
    prompt.md           #   the agent task (the flagship "add a document navigation surface" prompt)
    tests/
      flagship.test.ts  #   THIS product's scenario, composed from testkit helpers (the flagship eval)
      fixtures/         #   the server-driven-UI data structures = versions of record (git = history)
        baseline.json   #     collaborative Markdown editor application spec (seeds the baseline session)
        nav-surface.json  #   the surface Agent A emits (the document navigation surface)
        seed.json       #     deterministic seed data (documents w/ markdown bodies + headings)
  operator-console/
    tests/fixtures/
      console.json      #   Operator Console application spec (dogfood the fabric)
# ── TESTKIT — the fabric-testing LIBRARY an example's test imports. No product code. ──
testkit/                # reusable test/agent helpers: harness driver + capture + screencast CAPTURE, and the eval engine
  harness.ts            #   Harness class (see §6 RPC) — long-lived Playwright browser, openActor, injectSpec, capture, drive, close
  capture.ts            #   capture(): screenshot + DOM/a11y snapshot + console log + runtime diagnostics
  screencast.ts         #   CDP Page.startScreencast CAPTURE: emits the agent page's JPEG frames (the studio RELAYS them, §10)
  gates.ts              #   deterministic gates (schema valid, 0 unresolved bindings, 0 unknown components/actions, 0 console errors)
  journeys.ts           #   executed cross-actor journey helpers (the completeness backbone)
  heuristics.ts         #   heuristic quality metrics (a11y-tree, layout sanity, render errors)
  judge.ts              #   adversarial model-judge via a LOCAL agent CLI (keyless: claude OAuth / opencode free model); DEGRADES to heuristic-only ranking if no backend is usable (logged, not silent)
  report.ts             #   two-axis report assembly + pretty printer
# ── AGENT — the keyless generator engine that drives the harness from a prompt (§8). ──
agent/
  llm-cli.ts            #   keyless local agent CLI (claude OAuth / opencode free model) -> assistant text
  driver.ts             #   prompt (string | prompt.md) -> domain spec; validate -> (one repair) -> spec
  publish.ts            #   publish a completed spec to <project>/tests/fixtures/<name>.json (the version of record)
# ── STUDIO — the standalone developer-tooling shell. MAY use the fabric; NEVER conflated with it. ──
studio/                 # tooling only: relay, registry, tokens, intents, shell UI — none of this leaks into fabric/ or server/
  server-ext.ts         #   studio hub extension, composed via `hub.use(ext)`: screencast RELAY, session registry, token auth, chat/steer/annotate/commit intent bus
  steer-loop.ts         #   steer-driven regeneration loop (abort+restart on operator steer)
  publish-loop.ts       #   publish-back loop: an operator commit publishes the live spec as a version of record (C15)
  web/                  #   shell UI (NOT in fabric/): watch + isomorphic app wrapper
    watch.html          #     live-watch surface: paints the agent browser's screencast frames; session switcher
    app.html            #     isomorphic app wrapper: embeds the framework app, toggles live vs seeded checkpoint, operator steer + commit
  netinfo.ts            #   resolves the reachable public IP (+ LAN addresses) to print when --public
  bin/
    studio.ts           #   `bun run studio` entrypoint: boot framework server, hub.use(studio ext), open agent actor + screencast, drive, publish
# ── SHARED ──
test/
  *.test.ts             #   vitest; MUST include loud-skip-honoring e2e (fails, not skips, if browser/server absent)
artifacts/              # gitignored; eval writes screenshots / snapshots / report.json here at runtime
```

**Project layout convention (C16).** The **framework** is `fabric/` + `server/`; the component vocabulary lives at
`fabric/schema.json`. Every Superfield web-framework **project** (each `examples/<name>/`, and any product
built on the fabric) keeps its server-driven-UI data structures in its own `tests/fixtures/`. The server is
pointed at one active project (`--project`, default `examples/markdown-editor`) and serves that project's
`tests/fixtures/` at `/fixtures`.

Shared rule: **only the owner of a directory writes files in it.** `package.json`, `CONTRACTS.md`,
`fabric/schema.json` and the example fixtures are shared anchors — read them, do not rewrite them
(the one exception: `agent/publish.ts` writes a *completed* project's `tests/fixtures/<name>.json`, §10).

## 1.1 Framework / tooling boundary + the `hub.use(ext)` seam

**The boundary is load-bearing.** `fabric/` + `server/` are the **Superfield Application Fabric** and
nothing else: sessions, specs, docs, nav, roles, authority (C6), broadcast, presence, and seeding a
session from a version of record. They know NOTHING about screencast, session registries, tokens,
agents, or intents. `studio/` is the developer-tooling shell — it MAY render the fabric and speak the
framework wire, but its concerns never leak inward: **tooling UI never lives in `fabric/`**, and
**studio server concerns never live in `server/`'s Session**. `testkit/` is a library examples import;
`agent/` is the generator engine. Studio attaches its server half through one seam.

**`hub.use(ext)` — the single extension seam.** The framework hub accepts at-most-additive extensions;
the studio registers exactly one (`studio/server-ext.ts`). An extension is a plain object of optional
hooks the hub calls. The hooks may read state and write to their OWN side-channels, but can NEVER apply
a mutating op or broadcast authoritative `state` (only `server/session.ts` does that, gated against the
frozen baseline — C6):

```js
ext.beforeJoin(ctx) -> ctx           // inspect a join; MAY downgrade the requested role (token check fails => watch). MUST NOT widen.
ext.onJoin(actor) / ext.onLeave(actor)   // presence/registry bookkeeping (the studio session registry)
ext.handle(actor, frame) -> handled  // claim an UNKNOWN (non-framework) /ws frame; framework frames are never routed here.
```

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

## 5. Wire protocol (server `ws` <-> clients) — additive frames, identity is server-stamped (C6/C14)

JSON text frames over `/ws`. The authoritative server holds the truth; clients send intents, the server
broadcasts state. Every frame is decoded as **DATA, never code**, and a frame's `session`/`actor`/`role`
identity is **stamped by the server at join** — a client cannot assert its own authority. The protocol
splits cleanly into **framework frames** (handled by `server/session.ts`) and **studio frames** (claimed
by the studio extension's `ext.handle`/`ext.beforeJoin`, §1.1). The framework half is unchanged from
baseline; everything studio is purely additive.

- **Isomorphic sessions (one model).** There is exactly ONE session implementation. "Live", "preview",
  and "checkpoint" are the SAME `/ws`-backed session; they differ only in which version of record
  `seed`s them. No separate preview/checkpoint code path exists, and `authority` is always frozen from
  the seeding baseline (C6).

### Framework frames (`server/session.ts`)

```jsonc
// client -> server
{ "t": "join",    "session": "s1", "actor": "A", "role": "editor",
                  "seed": "baseline", "token": "<per-session token>" }   // seed = version-of-record fixture (default "baseline"); token gates the privileged role (§10)
{ "t": "join",    "session": "s1", "actor": "watch-1", "role": "watch" } // a human observer (live watch, §10)
{ "t": "doc-op",  "session": "s1", "docId": "d1", "patch": { "body": "..." } }   // last-writer-wins for MVP
{ "t": "spec-op", "session": "s1", "spec": { ...full spec... } }                 // app/spec plane: A mutates the app
{ "t": "nav",     "session": "s1", "docId": "d1", "headingId": "h2" }            // shared nav/cursor state

// server -> client (broadcast to every actor in the session)
{ "t": "state",  "session": "s1", "spec": {...}, "documents": [...], "nav": {...}, "presence": ["A","B"] }
{ "t": "denied", "reason": "..." }   // an op whose role lacked the capability (C6)
{ "t": "error",  "reason": "..." }   // a malformed / unprocessable frame
```

- On `join` the server seeds the session from the named version of record (`seed`) and replies with a
  full `state`. Every mutating op => server applies to authoritative state => broadcasts a fresh `state`
  to ALL actors (this is what makes A's nav surface appear for B).
- Server enforces `roles` (C6): a `doc-op`/`spec-op` from a role lacking the capability is rejected with
  `denied`; the spec/UI can never widen this.
- **`watch` role (C14):** observe-only, excluded from `presence`, carries **no authority**. A privileged
  claim on a tokened session without the token is **downgraded to `watch`** (`ext.beforeJoin`, §10), not
  rejected.

### Studio frames (`studio/server-ext.ts`)

Purely additive; none is a framework op. Studio frames **never mutate authoritative state and never
broadcast `state`**.

```jsonc
// server -> client: OUTBOUND TELEMETRY (server-originated, never an op)
{ "t": "frame",        "session": "s1", "data": "data:image/jpeg;base64,..." }  // screencast, to watch-role clients only (relayed, §6/§10)
{ "t": "agent-stream", "session": "s1", "kind": "cot|token", "text": "..." }    // agent CoT/tokens, to ALL watchers (public, §8/§10)
{ "t": "agent-log",    "session": "s1", "level": "...", "text": "..." }         // structured agent/driver log
{ "t": "chat-mirror",  "session": "s1", "actor": "A", "text": "...", "at": 1700000000000 }  // NON-authoritative mirror of a recorded `chat` intent (operator's own + agent reply), to ALL clients (chat is public telemetry, §8); shape is EXACTLY { t, session, actor, text, at } — never docs/state (C6)

// client -> server: READ-ONLY QUERIES (pre-join; no session membership)
{ "t": "list-sessions" }                                              // -> { "t": "session-list", "sessions": [...] }
{ "t": "list-checkpoints", "project": "examples/markdown-editor" }    // -> { "t": "checkpoint-list", "checkpoints": [{ "name", "mtime", "bytes" }, ...] }  (versions of record)

// client -> server: SIDE-CHANNEL INTENTS (token-gated; NEVER mutate / NEVER broadcast authoritative state)
{ "t": "chat",     "session": "s1", "text": "..." }                   // operator <-> agent chat
{ "t": "annotate", "session": "s1", "target": "<dom ref>", "text": "..." }  // pin a note on a DOM target
{ "t": "steer",    "session": "s1", "text": "..." }                   // nudge the running agent
{ "t": "commit",   "session": "s1" }                                  // operator-gated: EMITS a commit intent only
{ "t": "fork",     "session": "s1", "from": "<checkpoint name>" }     // operator-gated (studio.publish): request a NEW editable session seeded from a checkpoint (§10.1)

// server -> client: DIRECT REPLY to the requesting operator ONLY (never broadcast)
{ "t": "session-forked", "session": "s2", "seed": "<checkpoint name>", "token": "<new session secret>" }  // reply to `fork`: the new session's OPERATOR TOKEN is a SECRET, sent only to the requester, NEVER broadcast (§10.1)
```

- `commit` is **operator-gated** and only *emits an intent*: `studio/bin/studio.ts` performs the publish
  (`agent/publish.ts`); the **server never writes fixtures** (C15).
- `chat`/`annotate`/`steer`/`commit` are token-gated and C6-safe — they reach the agent/operator
  side-channel, never the authoritative `spec`/`doc`/`nav` plane. The only state mutators remain
  `spec-op`/`doc-op`, gated against the frozen baseline floor.
- `chat-mirror` is server-originated and **NON-authoritative**: `recordIntent` mirrors each recorded
  `chat` intent (the operator's own line and the agent's reply ride the SAME `broadcastToClients`
  primitive) back to every joined client, carrying **exactly** `{ t, session, actor, text, at }` and
  nothing else. It fans out to every role (chat is already public telemetry, §8, like
  `agent-stream`/`agent-log`). It flows through the same `broadcastToClients`/`clientMirror` path, which
  **hard-refuses an authoritative `state` frame (C6)** — a mirror can never become a state-mutation path.
- `fork` is **operator-gated** (`studio.publish` under the frozen baseline authority, C6): a watcher can
  never fork. It only *requests* a fork; `StudioExt.handle`→`handleFork` mints the new session and its
  token synchronously (no unauthenticated privileged-join window). See §10.1 for the runtime resolution.
- `session-forked` is the reply to `fork`, sent **only to the requesting operator** — it is **never a
  broadcast**. Its `token` is the new session's **secret** operator token; the operator UI carries it in
  the parent `app.html` URL only, never into the embedded viewer iframe (C6/§10). Shape and semantics are
  defined in full at §10.1 ("Runtime token minting & delivery").
- `checkpoint-list` entries carry `{ name, mtime, bytes }` (`CheckpointMeta`): `name` is the fixture stem,
  `mtime` its last-modified time (ms epoch), `bytes` its on-disk size. `mtime`/`bytes` are **additive and
  numeric** — populated read-only from `statSync` on the fixture (C6-safe; realpath-hardened; non-regular
  files skipped), so the wrapper can render recency + size in the picker. Clients that read only `name`
  keep working (backward-tolerant).
- `model: "document"` + `shared:true` only. Offline = render last `state` from cache (read-only, C11);
  no offline write/merge (out of scope).

## 6. Harness RPC (`testkit/harness.ts`) — imported by an example's scenario as a JS module (not a network API)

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
- `startScreencast` (`testkit/screencast.ts`) opens a CDP session on an actor's page and forwards each
  `Page.screencastFrame` (base64 JPEG) to `onFrame`; the studio extension relays `onFrame` over `/ws` as
  `frame` to watch-role clients (§5) so a human watches the agent's browser live. It ACKs every frame and
  `stop()` detaches cleanly.
- Deterministic seed data (`<project>/tests/fixtures/seed.json`) loaded by the server; no per-variant network calls.

## 7. Eval contract (`testkit/*`, composed by an example's scenario) — gate on completeness, rank on quality, axes SEPARATE (C8)

```js
// report.ts
// Report = {
//   task, variants: [ Variant ] }
// Variant = {
//   id,
//   completeness: { gate: "pass"|"fail", score, criteria: [ { id, pass, evidence } ] },  // evidence = executed assertion output
//   quality:      { score, metrics: {...}, judge?: {...} }
// }
```

Scoring stack, cheapest/most-objective first (WP §7.2):
1. **gates.ts** deterministic: schema valid, 0 unresolved bindings, 0 unknown components/actions, 0 console errors. Fail => variant rejected before judging.
2. **journeys.ts** executed cross-actor journeys = the completeness backbone. Each flagship criterion below is ONE journey that returns `{ pass, evidence }` from REAL harness actions (C8 — loaded ≠ complete):
   - `nav-added`: after A's spec-op, A's DOM contains an `outline` surface.
   - `binds-real`: outline entries equal the actual `Document.headings` from seed (not invented).
   - `propagated`: B's DOM shows the SAME outline after broadcast (B never received the spec directly).
   - `b-operates`: B clicks an outline entry => B's editor navigates to that heading (observable state change).
   - `propagates-back`: the nav state change is observable for A too.
   - `degrades`: feeding an INVALID nav spec yields validate→repair→`data-table` fallback, no blank box / crash.
3. **heuristics.ts** quality metrics: a11y-tree correctness (roles/labels present, outline keyboard-operable), layout sanity, zero runtime errors, render budget.
4. **judge.ts** adversarial Claude panel (model `claude-opus-4-8`), bias to REFUTE quality; majority required; **ranking only, never a gate**. No API key => skip judge, rank on heuristics, log the degradation (not silent).

The example's flagship scenario (`examples/markdown-editor/tests/flagship.test.ts`, composed from
`testkit/*`) exits non-zero if the completeness gate fails for the primary variant, and writes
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

The **studio driver** (`agent/driver.ts`, §10) uses this SAME keyless CLI (via `agent/llm-cli.ts`) to turn a
*prompt* into a domain spec: it asks the model for spec JSON, validates it with `fabric/validator.js`,
attempts at most one repair on the returned diagnostics, then drives the harness with the result. For
deterministic tests the driver accepts an injected generator function, so `npm test` never spawns a CLI.

**The real trust boundary is the agent subprocess — not the WS gate.** The keyless CLI the driver and
judge spawn is **shell-capable with full tools everywhere** — there is no sandbox and no two-tier tool
split. So any text that arrives over the wire (a prompt, a `steer`, an `annotate`, a document body) is
folded into a single **delimited DATA-ONLY block** before it reaches the model; that delimiting is the
**only** mitigation we rely on — we do not pretend the WS role gate contains a hostile prompt. The
agent's CoT/token output streams to ALL watchers (`agent-stream`, §5): a deliberately accepted
exfiltration tradeoff for a local tool. Network exposure is contained instead by binding loopback by
default and the per-session token (§10).

## 9. Constraint checklist (every implementer self-verifies the ones touching their dir)

C1 no UI-tree control flow · C2 logic only in named capabilities · C3 bounded vocabulary + safe placeholder ·
C4 bind to real data, never inline values · C5 untrusted spec: schema-validate + capability-bound, no raw HTML, no eval ·
C6 server is sole authority (roles enforced server-side, frozen from baseline; side-channel intents never mutate it) · C7 compat manifest · C8 executed-assertion grading ·
C9 validate→repair→polymorphic fallback · C10 memoize identical intent · C11 offline read only ·
C12 one spec contract across desktop+mobile surfaces · C13 Operator Console uses the same fabric, no bypass ·
C14 live watch is observe-only (no authority; privileged role is token-gated, else downgraded to watch) · C15 published version = git-tracked fixture, written only on explicit completion ·
C16 project layout: server-driven-UI data structures live in `<project>/tests/fixtures/`; vocabulary is framework-level (`fabric/schema.json`).

## 10. Studio developer harness (`studio/`, `agent/*`, watch + preview)

The developer-facing way to run the harness: **give the agent a prompt, watch it drive, preview the result.**

```
bun run studio --prompt "<task>"            # or:  --prompt-file <path/to/prompt.md>
  [--project examples/<name>]               # default: examples/markdown-editor
  [--public]                                # bind 0.0.0.0 (default: 127.0.0.1, loopback only)
  [--port <n>]                              # default: a random high port
  [--provider claude|opencode|auto|off]     # generator backend (§8); default auto
  [--iterations <n>] [--no-publish]         # iterate N times; skip writing the fixture
  [--tasks <manifest>] [--concurrency <n>]  # run many sessions from a manifest, N at a time
  [--headful]                               # show the driven browser locally
```

The same modules are importable as a **library**; `studio/bin/studio.ts` is the experiment entrypoint we run with `bun`.

- **Local-first dev-serving (C14, §8).** The framework server binds **`127.0.0.1` by default**;
  `--public` opts into `0.0.0.0` on a **random high port** (override `--port`). When public, studio prints
  the reachable **public IP** (best-effort via `studio/netinfo.ts`, LAN addresses as fallback) and the
  three URLs: **live** (`/fabric/index.html?session=studio&...`), **watch**
  (`/studio/watch.html?session=studio`), and **preview** (a fresh session seeded by the published fixture).
- **Per-session token + privilege downgrade (§5).** `studio/bin/studio.ts` mints and prints a per-session
  **token** that gates the privileged (editor/operator) role. An unauthenticated privileged claim on a
  tokened session is **downgraded to `watch`** by `ext.beforeJoin` (§1.1), never rejected — observers
  still observe. The studio's own agent authenticates by a **server-side vouch of a random actor nonce**
  (the token never rides in the agent's argv). The real trust boundary, though, is the agent subprocess
  (§8), not this WS gate.
- **Multi-session.** `--tasks <manifest>` runs many prompts as concurrent sessions (`--concurrency`),
  each with its own token and watch URL; the studio session registry (`ext.onJoin`/`onLeave`) lists them
  and answers `list-sessions` (§5).
- **Live watch (C14).** A human opens the watch URL and sees, in real time, what the agent is driving:
  `testkit/screencast.ts` captures the agent page's CDP screencast frames and the studio extension relays
  them over `/ws` as `frame` to `watch`-role clients (§5/§6). The agent's chain-of-thought/tokens also
  stream to **all** watchers as `agent-stream` — a deliberately **accepted exfiltration tradeoff** for a
  local dev tool (§8). Because every `spec-op` re-mounts all open tabs, ordinary tabs joined to the same
  session also update live — watching never mutates and carries no authority.
- **Generation.** `agent/driver.ts` resolves the prompt (string or `prompt.md`), generates a domain spec
  via the keyless CLI (§8), validates + repairs once (`fabric/validator.js`), and injects it through the
  harness as a `spec-op` so it propagates to every actor and the watch surface.
- **Version preview (C15, isomorphic §5).** The agent iterates on **ephemeral** live-session state. On
  **explicit completion** the operator's `commit` intent makes `studio/bin/studio.ts` publish the spec to
  `<project>/tests/fixtures/<name>.json` via `agent/publish.ts` — the **git-tracked version of record**
  (the server never writes fixtures). Preview is **not a separate path**: it is the same `/ws` session
  seeded by a chosen version of record — open a fresh session to seed from the published fixture; earlier
  versions = seed from a `git checkout` (or pick via `list-checkpoints`). Nothing is written to a
  project's fixtures until the agent completes.

## 10.1 Operator studio interactions — integration seams (issue #8 dev-scout)

Five gated operator-panel features (#2 DOM picker producer, #3 annotate→steer consumer, #4 chat
transcript, #5 checkpoint mtime/size render, #6 new-session-from-checkpoint) share three hot files.
This scout cut behaviour-preserving **seams** so they extend DISJOINT surfaces in parallel — no new
feature behaviour. The seams:

- **Operator panel (`studio/web/app.html`).** The single shared `send()` contract is unchanged.
  DISJOINT per-feature mount containers live inside `<aside id="ops">`: `#ops-annotate` (#2) and
  `#ops-transcript` (#4) — each feature appends only to its own node. A single socket onmessage
  **dispatch** (`socketHandlers` keyed by `msg.t`, routed by `dispatchSocketMessage`) has a documented
  extension point for a new disjoint branch (#4 mirrored chat). `buildCheckpointOption(cp)` is extracted
  from `renderCheckpoints` so #5 (extend the label with mtime/size) and #6 (a per-row fork control)
  extend disjoint parts of one option row.
- **Intent dispatch (`studio/intent-dispatch.ts`).** `studio/bin/studio.ts`'s former inline `onIntent`
  closure is now `dispatchStudioIntent(intent, { session, steerLoop, publishLoop, log })`: a single
  documented switch over `intent.t` (steer → `steerLoop.steer`, commit → `publishLoop.commit`, unchanged)
  with a behaviour-preserving `annotate` slot for #3. Unit-testable offline with fake loops.
- **Client-mirror (`studio/server-ext.ts`).** `broadcastToClients(sessionId, frame)` relays a
  NON-authoritative frame to joined clients and HARD-refuses an authoritative `state` frame (C6). A
  documented `recordIntent → client-mirror` extension point lets #4 mirror recorded chat intents. It
  NEVER broadcasts authoritative state.

### Resolution of #6's open_questions (new-session-from-checkpoint)

The runtime session-fork primitive is `StudioExt.forkSession(opts)` in `studio/server-ext.ts`. The scout
defined + armed it; issue #6 WIRED it to the `/ws` `{ t: "fork", session, from }` frame (operator-gated in
`StudioExt.handle`) and to the operator UI (`studio/web/app.html`'s "New editable session" control). It
resolves the three open questions:

#### Runtime session-fork API

A forked session is a **normal seeded session created after boot**. `forkSession({ from })` calls the
framework's own `hub.getOrCreate(sessionId, from)`, reusing the SAME containment-guarded seed plumbing a
join `seed` uses: the active spec is seeded from the named version-of-record, with a LOUD baseline
fallback on miss/escape and the baseline **authority floor** regardless of the seed (C6). No second
authoritative write path and no second socket are introduced. Additive wire fields (already on the join
frame, §5/§10): `join.seed` (the checkpoint to seed from) and `join.token` (the fork's secret).

#### Runtime token minting & delivery

`forkSession` mints the fork's token (`randomBytes`), calls `registerToken(sessionId, token)`, and
optionally `vouchActor(sessionId, agentActor)` — all SYNCHRONOUSLY, before any socket can join the new
session, so the §10 gate is armed with **no unauthenticated privileged-join window**. The token is
**returned to the requesting (already-authenticated) operator** as a non-authoritative reply frame
(`{ t: "session-forked", session, seed, token }` sent only to that client) — it is a secret and is
**never broadcast**. A tokenless privileged join to the fork is downgraded to `watch` exactly as for an
up-front session. The operator UI opens the fork by carrying that token in the parent `app.html` URL only;
it is never propagated into the embedded (viewer) app iframe (C6/§10).

#### Forked-session generation-loop decision

**Decision: an EDITABLE fork attaches its own generation loop by default; a read-only fork joins
loop-less.** `forkSession` returns `attachLoop` (default `true`) declaring the intent; `studio/bin`
acts on it via `StudioExt.onFork` — when `attachLoop` is set it calls `runSession` (runtime-callable) for
the fork, which SKIPS the initial from-prompt generation (the seed IS its starting point) and attaches the
fork's own agent actor + screencast + steer/commit loops. The server extension NEVER runs the harness —
spawning stays in studio/bin, so the fork gets the same steer/commit loops as an up-front session without a
new authoritative path.
