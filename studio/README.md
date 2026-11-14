# Superfield

> **The TypeScript Studio is kept and excluded from default builds and tests** (owner decision, 14 November 2026: "I
> wouldn't remove any of these. I would just exclude them from tests and builds"). `studio/server`, `studio/studio`,
> `studio/agent` and `studio/vamp` stay in the tree. No gate mode runs their bun or vitest suites
> (`ci/check-studio-ts-excluded.sh` fails one that does), and a change only under them selects no Cargo package.
> `chord-server-rs`, `chord-client-js` and `chord-runtime-js` keep their consumers. Run the suites by name:
> `cd studio && bun run test`.

<!-- SCOUT(studio-token-gate-origin-and-baseline) DOC: decision pending: the vouch, baseline, Origin and URL-token fixes apply only if the keep decision above keeps the TypeScript Studio; if it is deleted, this feature shrinks to the Origin check in chord-server-rs. -->

Agent A is told "add a document navigation interface." It emits a spec change —
data, not code — and the navigation surface appears live for Agent B, who
operates it end to end. The eval then proves both happened with executed
assertions, not screenshots-look-fine. Run it:

```bash
npm install && npx playwright install chromium
npm run eval     # the flagship two-actor eval, end to end
```

Superfield is home to **Chord**, a **protocol for generative / server-driven
UI** — a language-neutral wire contract — not a framework; its reference
conformance harness is **Vamp**. Most business apps share the
same shape (entities, lists, forms, actions, roles); their quality comes from
the design system, not bespoke code. Superfield lets agents emit these apps as
data, varied and graded at agent speed, on one headline principle: **gate on
completeness, rank on quality** — a variant must prove it works before beauty
is even scored.

## Two deliverables

1. **The protocol + its reference implementation.** A bidirectional wire
   contract: a domain *spec* travels **down** to a client that renders it;
   observations — DOM, pixels, diagnostics — travel **up**. `chord-client-js/` +
   `server/` are the **reference implementation**: agents emit a declarative
   spec, never application code, rendered through a vetted design system —
   accessible by construction, bounded to a safe vocabulary, one spec driving
   desktop and mobile, cached content readable offline. The server stays the
   sole authority boundary. Normative spec:
   [`docs/protocol.md`](docs/protocol.md), whose machine-checkable artifacts
   live under `chord/` (`chord/schema.json`, `chord/capabilities.json`).

2. **Vamp — the Studio harness, conformance suite & two-axis eval.** A
   headless-browser harness that runs many variants in parallel, gates each on completeness
   (executed evidence, never appearance) and ranks on quality. Its
   `(spec → expected observation)` golden vectors are the conformance suite as
   a falsifiable commitment: today there is one JS client and the example
   fixtures are the seed *spec halves*; recording the expected-observation
   halves and a runner independent clients can be pointed at is planned. First
   external milestone: a second client, sharing no code, passes the suite.

The Operator Console is itself built on the reference implementation and graded
by the harness. The baseline app is a collaborative Markdown editor.

## Running

No build step. Beyond the eval above:

```bash
npm run server   # serve the reference client at http://127.0.0.1:4173
npm test         # unit + server + cross-actor e2e
```

### Drive an agent and watch it live (`bun run studio`)

Give the agent a prompt; it generates the UI, drives a headless browser, and you
watch it build in real time — chat with it, steer it mid-flight (with a DOM
picker to scope a note to an element), fork an editable session from any
checkpoint, and switch the watch view between concurrent sessions:

```bash
bun run demo                                                  # shortcut for the markdown-editor demo (no publish)
bun run studio --prompt-file examples/markdown-editor/prompt.md   # any prompt; publishes the result
```

The studio binds **loopback (127.0.0.1) by default** on a random high port and
prints three URLs: **live** (the running app), **watch** (what the agent is
driving), and **preview** (the published version). Pass `--public` to bind
`0.0.0.0` and print the reachable IP. `--public` exposes a token-gated agent to
your network — read the security model in
[`docs/architecture.md`](docs/architecture.md) (C18) first. On completion the
agent **publishes** the result to the project's `tests/fixtures/` as the version
of record; older versions come from `git`.

### Project layout

The **reference implementation** of the protocol is separate from the developer
**tooling** that exercises it — the tooling *uses* the framework, it is not the
framework.

- `chord-client-js/` — browser runtime, design system, component vocabulary.
  *(built)*
- `chord-runtime-js/` — the framework-neutral store, validator, registry, compat,
  and schema (`chord-runtime-js/schema.json`) modules `chord-client-js/` and
  `agent/consumer.ts` both depend on. *(built)*
- `chord-server-rs/` — independent Rust server (axum + tokio-tungstenite)
  passing the same conformance suite as the reference server, the
  cross-language proof for the protocol. *(built)*
- `server/` — server core: authoritative shared state, roles/authority,
  session seeding, and an extension seam. *(built)*
- `examples/<name>/` — products built on the framework; each carries its fixtures,
  prompt, and test scenario. *(built)*
- `vamp/` — **Vamp**, the reference conformance harness: Playwright driver,
  capture/screencast, two-axis eval engine, journey helpers. *(built)*
- `agent/` — the keyless generator engine. *(built)*
- `studio/` — the developer shell: `bun run studio` CLI, server extension, and
  web UI — live watch, agent chat, steer with DOM-picker annotation, checkpoint
  fork (picker shows mtime/size), multi-session switcher. *(built)*

See [`RUNNING.md`](RUNNING.md) for full details (studio, server, eval, tests,
and where artifacts land).

## Docs

- [`docs/protocol.md`](docs/protocol.md) — the normative specification of the Superfield UI protocol, **Chord** (wire contract, constraints, conformance)
- [`docs/whitepaper.md`](docs/whitepaper.md) — motivation and architecture argument
- [`docs/prd.md`](docs/prd.md) — product requirements
- [`docs/architecture.md`](docs/architecture.md) — technical decisions
