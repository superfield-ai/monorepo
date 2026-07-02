// test/mobile-surface.test.ts — C12 mobile-surface conformance (executed).
//
// C12 ("one spec contract across desktop + mobile surfaces", docs/prd.md
// one-description-many-surfaces) is implemented in fabric/runtime.js: pickSurface
// returns surfaces.mobile at a <=720px viewport (viewport() reads matchMedia) with a
// desktop fallback. Before this spec that selection logic was NEVER executed by any
// test — the harness pinned a single desktop viewport at launch. This spec turns C12
// into an executed-in-CI conformance assertion using the dev-scout #31 per-actor
// `viewport` slot on Harness.openActor (see examples/operator-console/SEAMS.md).
//
// It boots the REAL server + REAL fabric runtime through the headless-Chromium
// harness and opens two actors on ONE shared session at a desktop (1280px) and a
// mobile (390px) viewport, driving fabric/runtime.js pickSurface directly (that
// selection logic is the SUBJECT UNDER TEST — untouched by this diff, per issue #27
// scope). All assertions are semantic per docs/protocol.md §10 — mounted primitives
// (light-DOM <sf-*> tags) and a11y role classes (shadow-DOM table/list/heading roles)
// and BOUND DATA (el.value) — never pixel or DOM-literal comparisons.
//
// Fixture ownership (SEAMS.md): #26 owns examples/operator-console/tests/fixtures/
// console.json. #27 asserts on structure CLASSES only. console.json's surfaces bind
// session.variants/summary/grades, which the authoritative server snapshot() does
// NOT broadcast (only documents/nav/presence), so those binds do not resolve online
// and the surfaces would collapse to placeholders. Per the SEAMS fallback clause,
// this spec therefore uses a minimal DEDICATED fixture (test/fixtures/mobile-surface)
// whose desktop/mobile surfaces mirror console.json's structure CLASSES (desktop =
// data-table + level-1 heading; mobile = list + level-2 heading) but bind to the
// broadcast-and-mutable session.documents model — giving a real cross-viewport
// same-model binding to assert C8-style.
//
// LOUD, never a false green (test-coverage invariant #1): there is NO test-modifier
// branch anywhere below. If Chromium or the server is unavailable, launch()/openActor
// throw and this file FAILS — a missing runtime resource can never yield exit-0 here.
// CI (.github/workflows/ci.yml `test` job) installs Chromium and runs the full vitest
// suite with SF_LLM_PROVIDER=off (vitest.config.js), so this browser-driven spec
// really executes in CI with a >0 executed count (invariant #2).
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { Harness } from '../testkit/harness';
import type { Actor } from '../testkit/harness';

const projectDir = fileURLToPath(new URL('./fixtures/mobile-surface/', import.meta.url));
const baselineSpec = JSON.parse(
  readFileSync(
    fileURLToPath(new URL('./fixtures/mobile-surface/tests/fixtures/baseline.json', import.meta.url)),
    'utf8',
  ),
);

const DESKTOP_VIEWPORT = { width: 1280, height: 800 };
const MOBILE_VIEWPORT = { width: 390, height: 844 }; // <=720px => runtime viewport() reports 'mobile'
const STORE_GLOBAL = '__SF_STORE__';
const MUTATED_TITLE = 'MUTATED_TITLE_C12';

/**
 * Semantic structure summary read from a live actor's page (docs/protocol.md §10):
 * mounted light-DOM primitives (<sf-*> tags) plus the a11y role CLASSES exposed in
 * each primitive's shadow DOM (table / list / heading[aria-level]). Never pixels.
 */
function surfaceProbe() {
  const app = document.getElementById('app')!;
  const sfTags = Array.from(app.querySelectorAll('*'))
    .map((e) => e.tagName.toLowerCase())
    .filter((t) => t.startsWith('sf-'));
  const dataTables = Array.from(app.querySelectorAll('sf-data-table'));
  const lists = Array.from(app.querySelectorAll('sf-list'));
  const headingLevels = Array.from(app.querySelectorAll('sf-heading')).map((h: any) => {
    const node = h.shadowRoot && h.shadowRoot.querySelector('[role="heading"]');
    return node ? Number(node.getAttribute('aria-level')) : null;
  });
  return {
    sfTags,
    hasDataTable: dataTables.length > 0,
    hasList: lists.length > 0,
    // a11y role classes, read from each primitive's (open) shadow root — semantic.
    tableRoleCount: dataTables.filter((t: any) => t.shadowRoot && t.shadowRoot.querySelector('table')).length,
    listRoleCount: lists.filter((l: any) => l.shadowRoot && l.shadowRoot.querySelector('[role="list"]')).length,
    headingLevels,
    heal: app.dataset.heal || null,
  };
}

/** The bound document titles read from whichever collection primitive is mounted. */
function boundDocTitles(): (string | undefined)[] | null {
  const app = document.getElementById('app')!;
  const el: any = app.querySelector('sf-data-table') || app.querySelector('sf-list');
  const val = el ? el.value : null;
  return Array.isArray(val) ? val.map((r: any) => r && r.title) : null;
}

/** Resolve once the actor has mounted a real collection surface (not the loading placeholder). */
async function waitForSurface(actor: Actor) {
  await actor.waitFor(() => {
    const app = document.getElementById('app');
    return !!(app && (app.querySelector('sf-data-table') || app.querySelector('sf-list')));
  });
}

let server: any;
let harness: Harness;
let desktopActor: Actor;
let mobileActor: Actor;

beforeAll(async () => {
  server = await start({ port: 0, projectDir });
  const baseUrl: string = server.url;
  harness = await Harness.launch({ baseUrl });

  // ONE shared session, two viewports (dev-scout #31 per-actor `viewport` slot).
  desktopActor = await harness.openActor({
    session: 'c12',
    actor: 'desktop',
    role: 'editor',
    viewport: DESKTOP_VIEWPORT,
  });
  mobileActor = await harness.openActor({
    session: 'c12',
    actor: 'mobile',
    role: 'editor',
    viewport: MOBILE_VIEWPORT,
  });
  await Promise.all([waitForSurface(desktopActor), waitForSurface(mobileActor)]);
}, 120000);

afterAll(async () => {
  await harness?.close().catch(() => {});
  await server?.close?.().catch?.(() => {});
});

describe('C12 mobile-surface conformance (executed, docs/protocol.md §10)', () => {
  it('the desktop-viewport actor mounts the DESKTOP surface tree (data-table + level-1 heading)', async () => {
    const probe = await desktopActor.eval(surfaceProbe);
    // runtime.viewport() classified this actor as desktop
    const runtime = await desktopActor.eval(() => (window as any).__SF_RUNTIME__?.viewport ?? null);
    expect(runtime).toBe('desktop');

    // desktop structure CLASS: a data-table (with the table a11y role) is mounted…
    expect(probe.hasDataTable).toBe(true);
    expect(probe.tableRoleCount).toBeGreaterThan(0);
    expect(probe.headingLevels).toContain(1);
    // …and the mobile-only structure (a list) is ABSENT at the desktop viewport.
    expect(probe.hasList).toBe(false);
    expect(probe.heal).toBe('valid');
  });

  it('the mobile-viewport actor mounts the MOBILE surface tree, with the desktop-only structure explicitly ABSENT', async () => {
    const probe = await mobileActor.eval(surfaceProbe);
    const runtime = await mobileActor.eval(() => (window as any).__SF_RUNTIME__?.viewport ?? null);
    // the <=720px viewport drove runtime.viewport() -> 'mobile' (pickSurface subject)
    expect(runtime).toBe('mobile');

    // mobile structure CLASS: a list (with the list a11y role) + a level-2 heading…
    expect(probe.hasList).toBe(true);
    expect(probe.listRoleCount).toBeGreaterThan(0);
    expect(probe.headingLevels).toContain(2);
    // …EXPLICIT NEGATIVE: the desktop-only structure (data-table / table role) is
    // absent at the mobile viewport — the two surfaces are genuinely distinct.
    expect(probe.hasDataTable).toBe(false);
    expect(probe.tableRoleCount).toBe(0);
    expect(probe.heal).toBe('valid');
  });

  it('binds the SAME model across both viewports: a session mutation is observed in the bound data of BOTH actors (C8)', async () => {
    // Both surfaces bind session.documents. Mutate document d1's title through the
    // real server (doc-op broadcast to every actor in the session) from ONE actor.
    const sent = await desktopActor.eval(
      ({ g, title }: { g: string; title: string }) => {
        const store = (window as any)[g];
        return !!(store && typeof store.sendDocOp === 'function' && store.sendDocOp('d1', { title }));
      },
      { g: STORE_GLOBAL, title: MUTATED_TITLE },
    );
    expect(sent).toBe(true);

    // The mutation must propagate to the BOUND DATA of BOTH viewports (semantic:
    // el.value, the resolved model — not pixels). waitFor throws (loud) on timeout.
    const reflected = (sentinel: string) => {
      const app = document.getElementById('app')!;
      const el: any = app.querySelector('sf-data-table') || app.querySelector('sf-list');
      const val = el ? el.value : null;
      return Array.isArray(val) && val.some((r: any) => r && r.title === sentinel);
    };
    await desktopActor.waitFor(reflected, MUTATED_TITLE);
    await mobileActor.waitFor(reflected, MUTATED_TITLE);

    const desktopTitles = await desktopActor.eval(boundDocTitles);
    const mobileTitles = await mobileActor.eval(boundDocTitles);
    expect(desktopTitles).toContain(MUTATED_TITLE);
    expect(mobileTitles).toContain(MUTATED_TITLE);
    // same underlying model => both viewports observe the identical document set.
    expect(mobileTitles).toEqual(desktopTitles);
  });

  it('C12 fallback: a spec WITHOUT surfaces.mobile mounts the DESKTOP surface at the mobile viewport, heal mode "valid" (not "fallback")', async () => {
    // A fresh mobile-viewport actor on its own session, then inject a valid spec that
    // authored ONLY a desktop surface. pickSurface('mobile') must fall back to
    // surfaces.desktop WITHOUT degrading heal mode.
    const desktopOnly = structuredClone(baselineSpec);
    delete desktopOnly.surfaces.mobile;
    desktopOnly.name = 'mobile-surface-conformance-desktop-only';

    const fallbackActor = await harness.openActor({
      session: 'c12-fallback',
      actor: 'mobile-fallback',
      role: 'editor',
      viewport: MOBILE_VIEWPORT,
    });
    await waitForSurface(fallbackActor); // first mounts the baseline mobile list
    await fallbackActor.injectSpec(desktopOnly); // re-mount on the desktop-only spec

    // it re-selected the desktop surface at the mobile viewport…
    await fallbackActor.waitFor(() => !!document.getElementById('app')!.querySelector('sf-data-table'));
    const probe = await fallbackActor.eval(surfaceProbe);
    const runtime = await fallbackActor.eval(() => (window as any).__SF_RUNTIME__?.viewport ?? null);
    expect(runtime).toBe('mobile'); // still a mobile viewport…
    expect(probe.hasDataTable).toBe(true); // …but the desktop surface mounted (fallback)
    expect(probe.hasList).toBe(false);
    expect(probe.headingLevels).toContain(1);
    // CRITICAL: the fallback is a clean SURFACE selection, NOT a self-heal degrade.
    expect(probe.heal).toBe('valid');

    await fallbackActor.close();
  });
});
