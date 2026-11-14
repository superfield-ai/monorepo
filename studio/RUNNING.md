# Running Superfield Studio (MVP)

This is a **no-build** Node ESM project. The browser loads ES modules directly via
an import map (`chord-client-js/index.html`); there is no bundler or transpiler.

## Repository structure — reference implementation vs tooling

Superfield is home to **Chord**, a **protocol for generative / server-driven UI**
(`docs/protocol.md`); this repo is its **reference implementation** plus the tooling
that exercises it. Chord's reference conformance harness is **Vamp**. It keeps a
hard line between that reference implementation (the "framework" half — the Alpine
reference client `chord-client-js/` + `server/`, what shipped products run on) and
the developer **TOOLING** (what drives, renders, and grades it). Any conformant
client in any language could speak the same protocol; `chord-client-js/` is simply
the JS reference (it replaces the retired Lit `fabric/` client, #74). The layout:

- **REFERENCE IMPLEMENTATION (framework half)** — `chord-client-js/` (browser runtime +
  design system + vocabulary) plus `chord-runtime-js/` (the framework-neutral
  store/validator/registry/compat modules) plus `server/`, the pure server core
  (authoritative Session + a `hub.use(ext)` extension seam).
- **EXAMPLES** — `examples/<name>/`: products built on the framework, each carrying its own
  fixtures + prompt + test scenario.
- **VAMP** — `vamp/`: the reference conformance harness, a reusable fabric-testing
  library (Playwright driver + capture + screencast capture + eval engine + journey
  helpers) that examples import.
- **AGENT** — `agent/`: the keyless spec generator.
- **STUDIO** — `studio/`: the developer tooling that drives the harness and renders an
  example — a server extension composed onto the hub (screencast relay, registry, token
  auth, chat/steer/annotate/commit), a `web/` shell UI, and `bin/studio.ts`.

> ✅ **The framework/tooling split is realized.** The repo is laid out as above: the pure
> framework core (`chord-client-js/` + `chord-runtime-js/` + `server/`, with the
> `hub.use(ext)` seam), the `vamp/`
> fabric-testing library (**Vamp**), the `studio/` tooling shell (`server-ext.ts` + `web/` + `bin/`), and
> each example PRODUCT's scenario under `examples/<name>/tests/`. Phases 1–2 (runtime, harness,
> isomorphic session, registry, token auth, watch) are **built**; the interactive features
> (Phases 3–6) are pending. Full rationale: `docs/architecture.md` (Decisions 16–19, C17–C18);
> the normative wire contract these implement is `docs/protocol.md`.

## Prerequisites

```bash
npm install                       # install deps (Node 18+; developed on Node 25)
npx playwright install chromium   # one-time: the headless browser the harness drives
# If chromium fails to launch on a bare Linux host, also run:
#   npx playwright install-deps chromium
```

Studio experiments are run with **bun** (`bun run studio`, i.e. `bun studio/bin/studio.ts`);
bun ≥ 1.3 is recommended. The framework server core is plain Node ESM (`bun server/index.ts`).

## Run the studio harness — drive an agent and watch it live (`bun run studio`)

This is the developer-facing way to run the harness: **give the agent a prompt, watch
it drive a headless browser, and preview the published result.**

```bash
bun run demo                                                      # shortcut: the markdown-editor demo (no publish)
bun run studio --prompt "Add a document navigation surface to the editor."
bun run studio --prompt-file examples/markdown-editor/prompt.md   # or point at a prompt.md
```

`bun run demo` is a repeatable, git-clean shortcut for the markdown-editor example
(`--prompt-file examples/markdown-editor/prompt.md --no-publish`): it shows the full
generate → inject → live-watch loop without writing a fixture, so the **live** session
shows the agent's new surface while **preview** still shows the committed baseline. Drop
`--no-publish` (or use `bun run studio … --publish-name <name>`) to write a version of record.

Flags:

```
--project examples/<name>            active project (default: examples/markdown-editor)
--port <n>                           bind port (default: a random high port)
--provider claude|opencode|auto|off  generator backend (keyless; see the judge section); default auto
--iterations <n>                     generate/inject N times (default 1)
--no-publish                         do not write the project fixture on completion
--public                             bind 0.0.0.0 for LAN/public watching (default: loopback 127.0.0.1)
--tasks <manifest>                   run many prompts as concurrent sessions from a manifest
--concurrency <n>                    how many sessions from --tasks to run at once
--headful                            show the driven browser window locally
```

`--tasks <manifest>` runs many prompts as concurrent sessions (`--concurrency` at a time), each
with its own token and watch URL; the studio session registry lists them and answers the read-only
`list-sessions` query (protocol `docs/protocol.md` §8.2).

On boot the studio binds **`127.0.0.1` (loopback) on a random high port** by default and
prints a **per-session token** plus three URLs. Pass **`--public`** to bind **`0.0.0.0`**
instead and additionally print the reachable **public IP** (best-effort; LAN addresses as
fallback) for watching/previewing from the host's network:

- **live** — `…/studio/app.html?session=studio&actor=you#token=…`: the **isomorphic app
  wrapper**. It embeds the running framework app, lets you toggle between the **live**
  session and any saved **checkpoint** (a fresh session seeded from that version of record,
  one session model — §5), and carries the operator **steer** + **commit** controls. Any
  tab updates the instant the agent changes the UI (server-broadcast state).
- **watch** — `…/studio/watch.html?session=studio`: a real-time view of **what the agent's
  headless browser is driving** (CDP screencast frames streamed over the same `/ws`).
- **preview** — `…/chord-client-js/index.html?session=studio&actor=you&role=viewer`: a bare,
  read-only view of the live session (the wrapper's checkpoint picker covers saved
  versions of record).

The token rides the URL **fragment** (`#token=…`), which the browser never sends to a server
or a proxy log. The wrapper reads it once and clears it from the address bar. Only the live
URL carries it (the studio no longer prints it separately).

The **token** gates the privileged (write/steer/publish) roles: on a tokened
session an unauthenticated privileged role claim is **downgraded to `watch`**, so the
wrapper's operator controls (steer/commit) work only when the live URL carries the token.
The studio's own agent authenticates with a **one-time vouch secret** the server minted for its
connection (a hash is kept server-side, it is compared in constant time and works once). Its
actor name is only a label: it is shown in presence and in the session list, so a client that
joins under that name without the secret is downgraded to `watch`. Both WebSocket servers also
refuse an upgrade whose `Origin` is not their own host.

The agent generates a domain spec from the prompt (keyless local CLI), validates and
repairs it, and injects it through the harness so every open tab re-renders. On the
operator's **commit** (or `--iterations` auto-publish), `studio/bin` writes the spec to
`<project>/tests/fixtures/<name>.json` — the git-tracked version of record (the server
never writes fixtures, C15). Preview a published version from the wrapper's checkpoint
picker (a fresh seeded session); earlier versions come from `git checkout`. The server
stays up after the run so you can keep watching/previewing/steering until you stop it (Ctrl-C).

> ⚠️ **Publishing overwrites `baseline.json` by default** (`--publish-name baseline`), which
> is the project's *starting* app that `npm test` and `bun run demo` depend on. Publishing
> **refuses** a spec whose `roles` or `actions` differ from the existing `baseline.json`, since
> every new session freezes its authority from that file; publish under another name instead. For
> throwaway experiments use **`bun run demo`** (which sets `--no-publish`) or pass
> `--publish-name <name>`. If a run clobbered the baseline, restore it with
> `git checkout -- examples/markdown-editor/tests/fixtures/baseline.json` (the flagship
> eval also fails loudly with this hint if the baseline already contains the surface).

**Built (Phases 3–6).** Live **chain-of-thought** streaming to watchers, operator **steer**
(abort/restart the running agent), **multi-session** watching with a session **switcher**,
and the **isomorphic app wrapper** (`/studio/app.html`) — preview == live == checkpoint, one
session model seeded by version of record, with operator **commit** publish-back — are all
in place.

**Planned (not yet built).**

- a shadow-DOM-aware **DOM-element annotation picker** that sends targeted `annotate` fix
  requests (the `annotate` intent + capability exist; no picker UI consumes them yet).

## Run the server (the Application Fabric host)

```bash
npm run server          # serves http://127.0.0.1:4173  (override with PORT=...)
```

The server (`server/index.ts`) does two things on one port:

- Static-serves `/chord-client-js`, `/chord-runtime-js`, `/fixtures` (the active project's
  `tests/fixtures/`), and `/node_modules` with ES-module MIME types, so
  `chord-client-js/index.html` resolves `import "alpinejs"` (and its transitive bare
  specifiers) through its import map with no build step, fetches the active project's specs
  from `/fixtures`, and the component vocabulary from `/chord-runtime-js/schema.json`.
  `npm run server` and `bun run studio` both bind `127.0.0.1`
  (loopback) by default; `bun run studio --public` binds `0.0.0.0` on a random high port
  for LAN/public watching/preview.
- Hosts the authoritative shared-state WebSocket endpoint at **`/ws`**. Clients
  send intents (`join` / `doc-op` / `spec-op` / `nav`); the server applies them to
  authoritative state, enforces roles, and broadcasts a fresh `state` frame to every
  actor in the session.

Open `http://127.0.0.1:4173/chord-client-js/index.html?session=s1&actor=A&role=editor` in a
browser; open a second tab as `actor=B` to see shared state propagate live.

## Run the flagship eval (`npm run eval`)

```bash
npm run eval            # boots its own ephemeral server + headless harness
```

`examples/markdown-editor/tests/flagship.ts` drives the full cross-actor scenario end-to-end and prints a
**two-axis report** (completeness gated by executed cross-actor assertions; quality
ranked separately). It exits **non-zero** if the primary completeness gate fails or
if graceful degradation breaks.

The adversarial model-judge is **ranking-only** (never a gate) and is **keyless**: it
spawns a local agent CLI, not the Anthropic SDK. Selected by `SF_LLM_PROVIDER`:

- `claude` (default) — the local `claude` CLI, authenticated via OAuth in `~/.claude`
  (no API key). `SF_LLM_MODEL` defaults to `opus`.
- `opencode` — `opencode run` against a free model (`opencode/big-pickle`); a fresh
  install is keyless, which is how CI runs it.
- `auto` — try `claude`, fall back to `opencode`. `off` disables the judge.

```bash
npm run eval                          # default: local claude judge
SF_LLM_PROVIDER=opencode npm run eval # keyless opencode judge (CI-style)
SF_LLM_PROVIDER=off npm run eval      # skip the judge; rank on heuristics
```

If no backend is usable, the judge **degrades to heuristic-only ranking** (logged,
never silent). `npm test` forces `SF_LLM_PROVIDER=off` so tests stay deterministic
and offline.

Criteria proven by executed harness actions: `nav-added`, `binds-real`,
`propagated`, `b-operates`, `propagates-back`, plus a forced-failure `degrades`
(invalid spec → validate → repair → polymorphic `data-table` fallback, never a
blank box).

## Run the tests (`npm test`)

```bash
npm test                # vitest run — unit + server + cross-actor e2e
```

- `test/validator.test.ts` — deterministic validator: valid specs pass; malformed /
  unknown-component / missing-binding / unknown-capability / version-skew specs
  produce the contracted diagnostic kinds.
- `test/server.test.ts` — real WebSocket clients: join broadcast + presence, an
  A→B `spec-op` propagation, and a role-denied op rejected server-side (C6).
- `examples/markdown-editor/tests/flagship.test.ts` — the real headless-browser flagship: asserts
  `propagated` + `b-operates` + `propagates-back` + `degrades` from executed actions.

**Loud-skip stance:** there are no `skip` branches. The e2e **fails** (never skips)
if the browser or server is unavailable, and `vitest` is configured with
`passWithNoTests: false`, so "no tests collected" is red.

## Where artifacts land

`npm run eval` (and the e2e test) write to `artifacts/` (gitignored):

- `artifacts/report.json` — the full two-axis report with per-criterion evidence.
- `artifacts/nav-surface.png` — screenshot of the primary variant.
- `artifacts/forced-failure.png` — screenshot of the degraded fallback variant.
