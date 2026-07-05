# chord-server-ts — the reference TypeScript Chord server

`chord-server-ts/` is the **reference implementation** of a conformant [Chord](../chord/README.md)
server in TypeScript. It is the yardstick the language-neutral conformance suite grades
against: an independent server in any language (e.g. `chord-server-rs`) is conformant iff
it passes the same golden vectors this server passes.

## What it is — and deliberately is not

This package is **additive packaging, not a new transport**. Every piece a Chord server
needs already lives in the consolidated pure core under [`server/`](../server/):

| Concern | Where it lives (reused verbatim) |
|---------|----------------------------------|
| Authoritative session hub, broadcast, routing | `server/hub.ts` → `SessionHub` |
| Session authority, `OP_CAPABILITY`, `isAllowed` (C6) | `server/session.ts` |
| Path containment + realpath/symlink guard (C5) | `server/path-contain.ts` |
| `/ws` WebSocket bridge, static roots, `{ url, port, host, hub, close }` boot | `server/index.ts` → `start()` |

Recent refactors (#66/#69) deliberately collapsed the duplicated hub fan-out and
traversal guards into that single `start()`. Re-implementing the WS/upgrade/`makeClient`
wiring here would regress that consolidation, so **chord-server-ts does not do it**. It
imports `start` from `../server/index` and wraps it with Chord-appropriate packaging only.

## What the packaging adds

- **A Chord default `projectDir`** — the flagship Markdown editor (`examples/markdown-editor`),
  whose `tests/fixtures/` hold the a–e golden-vector spec halves.
- **The advertised registry** — it loads the normative `chord/capabilities.json` at boot
  and exposes it on the boot result (`registry` / `registryVersion`). The registry is
  **descriptive** (it declares which authority a capability requires; it never grants
  authority — the hub/`Session` remains the sole authority boundary, C6). Independent
  clients can also just `GET /chord/capabilities.json` (and `/chord/schema.json`): both
  are served under the `chord` static root that `start()` already exposes.
- **A standalone bin** — `bin/chord-server.ts`, env-driven exactly like `server/index.ts`.

## Usage

### Programmatic

```ts
import { startChordServer } from 'chord-server-ts'; // or '../chord-server-ts/src/index'

const server = await startChordServer({ port: 0 }); // port 0 => ephemeral
console.log(server.url);              // http://127.0.0.1:<port>
console.log(server.registryVersion);  // advertised chord/capabilities.json version
// ... server.hub is the live SessionHub; server.close() tears everything down.
await server.close();
```

`start` is exported as an alias of `startChordServer` for the conformance harness, which
swaps only the server import (see `test/chord-server-ts-conformance.test.ts`).

### Standalone

```bash
# from the repo root
bun run chord-server-ts
# or directly, with the same env contract as `bun server/index.ts`:
PORT=4173 SF_HOST=127.0.0.1 SF_PROJECT=examples/markdown-editor \
  bun chord-server-ts/bin/chord-server.ts
```

Then:

- `GET /` → 302 to `/chord-client-js/index.html`
- `GET /healthz` → `ok`
- `GET /chord/capabilities.json` and `GET /chord/schema.json` → the normative artifacts
- `ws://<host>:<port>/ws` → the authoritative session transport

## Conformance

`test/chord-server-ts-conformance.test.ts` boots **this** package (not `server/index`)
against the headless-Chromium reference client and drives the frozen baseline /
nav-surface / invalid-nav journeys, then grades the derived observations against the
committed `.expected.json` halves via the server-agnostic `deriveSemanticObservation` +
`gradeObservation` machinery. Because chord-server-ts delegates to the same `start()`, it
serves the same authoritative transport — proven through the frozen vectors, not by
sharing the test's server import.

## Summary

- Reference TypeScript Chord server; the conformance yardstick for other languages.
- **Reuses** the pure core (`SessionHub`, `Session`, path-contain, `start()`) verbatim;
  re-implements no transport.
- Adds Chord packaging: default `projectDir`, advertised `chord/capabilities.json`
  registry (descriptive, not an authority grant), and an env-driven standalone bin.
- Booted programmatically via `startChordServer(opts)` / `start(opts)`, or standalone via
  `bun chord-server-ts/bin/chord-server.ts`.
