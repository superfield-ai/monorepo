# Superfield Studio

A system for producing, experimenting on, and grading business applications built by agents.

Most business apps share the same shape — entities, lists, forms, actions, roles. Their quality comes from the design system, not bespoke code. Superfield Studio lets agents generate, vary, and be automatically graded on these apps at agent speed.

## Two deliverables

1. **The Application Fabric** — a no-build, server-driven UI runtime. Agents emit a declarative *domain spec* (entities, views, forms, actions, roles) as data, never application code. The fabric renders it through a vetted design system: on-design and accessible by construction, bounded to a safe vocabulary, the same spec driving desktop and mobile surfaces, and rendering cached content offline. The server stays the sole authority boundary.

2. **The Studio Harness & Evaluation** — a long-lived headless-browser harness that runs many variants in parallel and an eval layer that drives them and grades each on two independent axes — quality and completeness — backed by executed evidence, never appearance.

The Operator Console is itself built on the Fabric and graded by the Harness.

**Baseline:** a collaborative Markdown editor. **Flagship eval:** one agent adds a navigation surface; a second agent operates it.

## Running

No build step. Quick start:

```bash
npm install && npx playwright install chromium
npm run server   # serve the fabric at http://127.0.0.1:4173
npm run eval     # run the flagship two-axis eval end-to-end
npm test         # unit + server + cross-actor e2e
```

### Drive an agent and watch it live (`bun run studio`)

Give the agent a prompt; it generates the UI, drives a headless browser, and you
watch it build in real time:

```bash
bun run demo                                                  # shortcut for the markdown-editor demo (no publish)
bun run studio --prompt-file examples/markdown-editor/prompt.md   # any prompt; publishes the result
```

The studio boots the project on a **random high public port** and prints the
reachable IP plus three URLs: **live** (the running app), **watch** (a real-time
view of what the agent is driving), and **preview** (the published version). On
completion the agent **publishes** the result to the project's `tests/fixtures/`
as the version of record — preview it by opening a fresh session; older versions
come from `git`.

### Project layout

The repo separates the reusable **framework** from the developer **tooling** that
exercises it. The rule of thumb: the Studio tooling *uses* the fabric framework,
but is not the same thing as it.

The target is clean root-level directories. The layout below is **agreed**; the
restructure is **pending**, so some pieces still live where they were first built
(noted inline).

**FRAMEWORK — the Superfield Application Fabric** (the reusable, server-driven-UI
framework):
- `fabric/` — browser runtime, design system, component vocabulary, store,
  validator, and schema (`fabric/schema.json`). *(built)*
- `server/` — framework server core: authoritative shared state, roles/authority,
  seed-a-session-from-a-version, and an extension seam. *(built)*

**`examples/<name>/`** — products built on the fabric. Each carries its data
fixtures, its prompt, and its own test scenario. *(built)*

**TESTKIT** — a reusable fabric-testing library that an example's test imports:
the Playwright harness driver, capture and screencast capture, the two-axis eval
engine, and journey helpers. *(built as `harness/` + `eval/`; to be consolidated
into one root-level testkit directory)*

**`agent/`** — the keyless generator engine. *(built)*

**STUDIO** — the standalone developer-tooling shell that drives the harness/agent
and renders a fabric example: a server extension (screencast relay, session
registry, auth, chat/steer/annotate), the shell web UI (watch, chat, DOM picker,
session switcher, app wrapper), and the `bun run studio` CLI. *(planned as a
root-level `studio/` directory; currently spread across `bin/` and the modules
above)*

See [`RUNNING.md`](RUNNING.md) for full details (studio, server, eval, tests, and
where artifacts land). The quickstart commands above (`npm run server`/`eval`,
`npm test`, `bun run studio`/`demo`) stay stable through the restructure even as
their underlying paths move.

## Docs

- [`docs/whitepaper.md`](docs/whitepaper.md) — motivation and architecture argument
- [`docs/prd.md`](docs/prd.md) — product requirements
- [`docs/architecture.md`](docs/architecture.md) — technical decisions
