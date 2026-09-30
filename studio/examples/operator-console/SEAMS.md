# Product proof surfaces — dev-scout #31 seam decisions

Machine-checkable record of the integration seams and decisions cut by the
`Product proof surfaces` phase scout (issue #31) so its three sibling features —
the Operator Console flagship (#26), the mobile-surface conformance test (#27),
and the offline Service-Worker read (#28) — run in parallel over disjoint seams.

Canonical docs: `docs/prd.md`, `docs/protocol.md`, `docs/architecture.md`.
This file is the source of truth the phase replan and the `product-proof-seams`
CI grep test assert against; it is mirrored by scout comments on #26/#27/#28 and
by the `superfield-seam-report` on #31.

## Harness option-bag seam (`vamp/harness.ts` `openActor`)

`openActor` gained an ADDITIVE bag of DISJOINT per-actor option slots
(`ActorOptionSlots`, built by the pure `buildContextOptions`). Every existing
caller is byte-identical: with no slot supplied the browser context equals the
pre-seam literal.

- **#27 slot — `viewport`**: per-actor viewport override, defaulting to the
  harness-level viewport. #27 opens a desktop actor and a `<=720px` mobile actor
  to drive `chord-client-js/runtime.js` `pickSurface` (C12, `docs/protocol.md` §10;
  formerly the retired Lit client's `runtime.js`, before that client (`fabric/`)
  was retired in #74).
- **#28 slot — `serviceWorkers`**: the Playwright context's Service-Worker
  handling; `undefined` => Playwright default (`allow`), unchanged. #28 drives
  the offline reload with the actor's own `context.setOffline(true)`.

The slots are disjoint: #27 never sets `serviceWorkers`, #28 never sets
`viewport`, so the two features cannot collide on this seam.

## Resolved decisions

- DECISION Q1 (state snapshot): #28 persists the last-known WS state frame as a
  synthetic `Response` in a versioned Cache API bucket (stale-while-revalidate),
  and on genuine offline serves the last FULL state frame — not just spec+seed —
  so bound data renders read-only. Rejected: scoping offline read down to the
  last cached spec+seed (would not render live-bound data). Anchor:
  `chord-runtime-js/store.js` `_goOffline` (relocated from the retired `fabric/`
  client's `store.js` by #74).
  Ref: `docs/architecture.md` §2 caching row, C11.

- DECISION Q2 (cache versioning): #28 derives a versioned Service-Worker runtime
  cache name `sf-runtime-v${RUNTIME_VERSION}` from `chord-runtime-js/compat.js`
  `RUNTIME_VERSION` and purges stale `sf-runtime-*` caches on the SW `activate`
  event. Rejected: an explicit `?v=` query on runtime asset URLs — the server
  serves static with `Cache-Control: no-cache`, so a query bust is unreliable and
  would rewrite the reference client's `index.html` asset URLs. `checkCompat`
  still runs on the served spec for spec-vs-runtime skew (C7). Anchor:
  `chord-runtime-js/compat.js`.

- DECISION Q3 (SW scope/serving): #28 serves `sw.js` from the site ROOT path
  (`/sw.js`) via a dedicated server route, giving it default root scope to
  control `/chord-client-js`, `/fixtures`, and `/node_modules` WITHOUT a
  `Service-Worker-Allowed` header and WITHOUT widening the `STATIC_ROOTS`
  traversal guards. Rejected: serving `sw.js` from within the reference client's
  static root plus a
  `Service-Worker-Allowed` header (couples scope to a custom header and still
  needs a root route to reach `/fixtures` + `/node_modules`). Anchor:
  `server/index.ts` `serveFile` / routing.

- DECISION console.json ownership: #26 owns `examples/operator-console/tests/fixtures/console.json`
  as the additive, stable flagship fixture (extends it additively, never
  breaking its structure classes). #27 SEEDS FROM console.json read-only and
  asserts on structure CLASSES only (mounted primitives / a11y roles per
  `docs/protocol.md` §10) — it does NOT copy the fixture. #27 falls back to a
  minimal dedicated fixture only if a surface shape it needs is ever removed.

- DECISION artifacts namespacing: #26 writes its flagship artifacts to the
  NAMESPACED subdir `artifacts/operator-console/` (distinct artifact ids:
  `report.json` + screenshots there) by passing a namespaced `dir` to
  `vamp/report.ts` `writeReport`, so it never clobbers the markdown-editor's
  `artifacts/report.json`. `package.json` gains exactly ONE additive script,
  `eval:console` (`bun examples/operator-console/tests/flagship.ts`), mirroring
  `eval`; no existing script changes. `artifacts/` stays gitignored.
