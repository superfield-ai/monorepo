# chord-client-js — the Alpine.js reference Chord client

The Phase-4 reference client of the Chord/Vamp refactor (`chord/REFACTOR-PLAN.md`).
It re-hosts the retired Lit client (formerly `fabric/`, retired in #74) on
**Alpine.js + HTML `<template>`s**, with **no build step** — plain ES modules
served from `/node_modules`, exactly like the client it replaced. It exists to
prove that a client written on a completely different rendering stack produces
the **same semantic observations (a–e)** the frozen conformance vectors
grade — i.e. that Chord's client contract is real and not Lit-specific.

## What is reused vs. rewritten

The refactor's governing rule: **preserve every framework-neutral algorithm and every
`window.__SF_*` global; rewrite only the rendering.**

**Reused verbatim (imported from `../chord-runtime-js`, never re-implemented)** — these
carry the normative semantics the suite grades. (Relocated to this framework-neutral
home from the retired `fabric/` client by #74; see `chord/REFACTOR-PLAN.md` D7.)

<!-- SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) DOC: decision pending: drop `sendPromote` from the store.js row below and `surface.promote` from the CAPABILITIES list after the table (and say 4 capabilities) if the capability is deleted rather than given a wire operation (SUITE-13). -->

| Module | What it provides |
|---|---|
| `../chord-runtime-js/validator.js` | `validateSpec` + its 5 diagnostic kinds |
| `../chord-runtime-js/registry.js` | the 19 component names, 5 capabilities, `NAV_INTENTS('open')`, placeholder/fallback names |
| `../chord-runtime-js/compat.js` | `RUNTIME_VERSION` + the empty-version carve-out |
| `../chord-runtime-js/store.js` | the whole `Store` — WS wire, `resolve()`, offline read-only, optimistic `sendNav`, `sendDocOp`/`sendSpecOp`/`sendPromote` |

**Re-hosted verbatim as pure logic in `runtime.js`** (lifted from the retired `fabric/`
client's `runtime.js`, now Alpine-hosted rather than Lit-coupled): `selfHeal`/`repair`/`fallbackSpec` (the C9
cascade), the 3 `CAPABILITIES` impls (`entity.save`/`view.navigate`/`surface.promote`),
`dispatch`, the memo (`stableHash|viewport`, limit 32), `viewport`, `pickSurface`, error
capture, and `publish` (all the `__SF_*` globals).

**Rewritten (the only genuinely-new code)** — the Lit/DOM mechanics:
`primitives.js` (the 19 primitives as `<template>`-cloned light-DOM renderers) and the
`compile`/mount/`refreshBindings` plumbing in `runtime.js`.

## Files

- `index.html` — Alpine import map (`alpinejs` → `/node_modules/alpinejs/dist/module.esm.js`),
  the skip link, the `#app` host, and the 19 primitive `<template>`s keyed on the
  `registry.COMPONENT_NAMES`.
- `styles.css` — the centralized design system (the Lit `tokens.js` tokens + per-primitive
  styles), scoped by the `[data-sf-component]` hook. Includes the visible high-contrast
  `:focus-visible` ring (keyboard operability is non-negotiable).
- `primitives.js` — `createPrimitive(name, ctx)` / `refillPrimitive(el)`; one `fill(root, ctx)`
  per component. All text is written via `textContent` / text nodes — **never** `innerHTML`
  / `x-html` of untrusted spec or document content (**C5**).
- `runtime.js` — the app shell: the re-hosted algorithms, `compile`/`render`, `boot()`,
  and Alpine wiring. Autoboots unless `window.__SF_NO_AUTOBOOT__` is set.

## How Alpine hosts the client (replacing Lit)

- Alpine is started once in `boot()` and is the page's reactive framework. The render loop
  runs inside `Alpine.effect(() => { $store.sf.tick; render(); })` — the store's `change`
  event bumps `$store.sf.tick`, so Alpine's scheduler coalesces bursts into one render
  (the Alpine analogue of Lit reactivity + the old microtask `schedule`).
- A visually-hidden, Alpine-bound `aria-live` region mirrors `$store.sf` (heal mode / render
  count / diagnostics) for assistive tech.
- The `#app` surface is marked `x-ignore`: the runtime mounts light DOM into it and manages
  in-place refresh itself (`refreshBindings`), so Alpine does not walk the generated surface.
- Per-primitive reactivity: `refreshBindings` mutates each bound element's `ctx.value` (and,
  for nav-aware primitives, `ctx.activeHeading`) and re-runs its `fill` — updating bound data
  and the active-heading `aria-current` without a full remount (**C10**: identical intent
  never reshuffles; the render epoch is not bumped on the refresh path).

## Key accessibility / no-raw-HTML decisions (neutral requirements preserved)

- **Real `<button>`s everywhere actionable** — outline entries, `list`/`data-table` `rowAction`
  cells, and `action` are native `<button type="button">` (focusable, in tab order,
  keyboard-operable). Outline entries also fire on **Enter / Space** and carry
  `aria-current="location"` on the active entry.
- **Roles / accessible names** — `heading` uses a real `<h1..h6>` + `role="heading"`
  `aria-level`; `chart` is a `role="img"` figure **plus** a visually-hidden data `<table>`
  for AT; `outline` is a `role="navigation"` `<nav>` with an accessible name; lists/tables/
  trees/timelines carry their `role`s.
- **Outline host mirrors the Lit `<sf-outline>` host** — the element the conformance probe
  matches (`[data-sf-component="outline"]`) is a role-less, label-less wrapper; the accessible
  `<nav aria-label>` lives inside it. This reproduces fabric's recorded observation exactly
  (`accessibility.outline.role = null`, `accessibleName = null`), so the derived a–e halves
  match byte-for-byte.
- **C5 — markdown/preview render as TEXT** — `markdown-preview` parses the body into
  structured blocks and emits every heading/list/paragraph as **text nodes** with stable
  heading `id`s from `Document.headings`; the active heading gets `aria-current="location"`
  and `scrollIntoView`. Untrusted content is never `innerHTML`/`x-html`. Table/list `cell`
  values are likewise `textContent` (objects are `JSON.stringify`'d, never injected as markup).
- **Safe degradation (C9)** — an unknown component / unresolved binding renders a
  `placeholder` (`role="note"`, `data-placeholder="true"`, `data-kind`); a structurally
  invalid surface falls back to a `data-table` over the best resolvable data (the fallback
  table gets `data-fallback="true"`; `#app[data-heal]` reflects `valid`/`repaired`/`fallback`).
  Never a blank box or a crash.

## Running / verifying

The server serves this client from the `chord-client-js` static root
(`server/index.ts` `STATIC_ROOTS`), and Alpine from `/node_modules`. Point the Vamp harness
at it with the additive `clientPath` launch option (defaulting to
`'/chord-client-js/index.html'`, the current reference client):

```ts
const harness = await Harness.launch({ baseUrl, clientPath: '/chord-client-js/index.html' });
```

The parity gate is `test/chord-client-js-conformance.test.ts`. It boots the real server + a headless
browser serving this client and grades the three frozen golden vectors
(`baseline` / `nav-surface` / `invalid-nav`) green:

```
bunx vitest run test/chord-client-js-conformance.test.ts
```
