// test/runtime-dispatch.test.ts — executed in-browser coverage for reachable fabric
// runtime paths that no journey drives today (issue #53, docs/protocol.md §10).
//
// Several fabric/runtime.js code paths are RENDERED/REGISTERED but never DRIVEN, so
// their behaviour has no executing assertion. This spec boots the REAL server + REAL
// fabric runtime through the headless-Chromium harness (testkit/harness.ts) and drives
// four of them as real user-style journeys, asserting SEMANTIC evidence (protocol §10)
// — authoritative store state, published runtime heal mode, and the rendered preview
// DOM's element make-up — never pixels:
//
//   1. entity.save capability dispatch (runtime.js CAPABILITIES['entity.save']): type
//      into the markdown-editor, click the Save sf-action, and assert the resulting
//      doc-op transitioned authoritative state (the edited working copy became the
//      persisted Document.body broadcast back to the client).
//   2. surface.promote capability dispatch (runtime.js CAPABILITIES['surface.promote']
//      -> store.sendPromote): click the Promote sf-action and assert its observable
//      effect — the promote spec-op round-trips to the authoritative server and its
//      verdict lands in the store's observation-results buffer (the #30 seam).
//   3. selfHeal repair()-SUCCEEDS branch (runtime.js selfHeal, mode:'repaired'): inject
//      an invalid-but-REPAIRABLE spec (a dangling bind repair() strips) and assert the
//      runtime published heal mode 'repaired' — distinct from the existing unrepairable
//      -> 'fallback' case (examples/markdown-editor forced-failure).
//   4. markdown-preview C5 no-raw-HTML XSS boundary (markdown.js): render a document
//      body carrying an HTML/script payload and assert the preview DOM contains NO
//      injected <img>/<script> element and the payload never executed — the XSS
//      boundary of the whole generative-UI premise, asserted on the captured DOM.
//
// LOUD, never a false green (test-coverage invariant #1): there is NO test-modifier
// branch anywhere below. If Chromium or the server is unavailable, launch()/openActor
// throw and this file FAILS — a missing runtime resource can never yield exit-0 here.
// CI (.github/workflows/ci.yml `test` job) installs Chromium and runs the full vitest
// suite with SF_LLM_PROVIDER=off (vitest.config.js, passWithNoTests:false), so this
// browser-driven spec really executes in CI with a >0 executed count (invariant #2).
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { Harness } from '../testkit/harness';
import type { Actor } from '../testkit/harness';

const projectDir = fileURLToPath(new URL('./fixtures/runtime-dispatch/', import.meta.url));
const baselineSpec = JSON.parse(
  readFileSync(
    fileURLToPath(new URL('./fixtures/runtime-dispatch/tests/fixtures/baseline.json', import.meta.url)),
    'utf8',
  ),
);

const STORE_GLOBAL = '__SF_STORE__';
const ORIGINAL_BODY = '# Charter\n\nOriginal seed body paragraph.\n';

/** Resolve once the dispatch surface (editor + Save/Promote actions + preview) is mounted. */
async function waitForDispatchSurface(actor: Actor) {
  await actor.waitFor(() => {
    const app = document.getElementById('app');
    if (!app) return false;
    const editor = app.querySelector('sf-markdown-editor');
    const preview = app.querySelector('sf-markdown-preview');
    const actions = app.querySelectorAll('sf-action');
    return !!(editor && preview && actions.length >= 2);
  });
}

/** The authoritative body of document d1 as the runtime's store currently holds it. */
function d1Body(): string | null {
  const store: any = (window as any).__SF_STORE__;
  const doc = (store?.state?.documents || []).find((d: any) => d && d.id === 'd1');
  return doc ? doc.body : null;
}

/**
 * Semantic snapshot of the markdown-preview's rendered content (protocol §10): the
 * concrete element tag names inside its shadow preview article plus the article's
 * textContent — never pixels. Used to assert the C5 no-raw-HTML boundary.
 */
function previewProbe() {
  const app = document.getElementById('app')!;
  const preview: any = app.querySelector('sf-markdown-preview');
  const root = preview && preview.shadowRoot;
  const article = root && root.querySelector('.preview');
  const injected = root ? Array.from(root.querySelectorAll('img, script')).map((e: any) => e.tagName.toLowerCase()) : null;
  return {
    hasPreview: !!article,
    injectedTags: injected, // must be [] — raw HTML in content is text, not live DOM
    text: article ? article.textContent : null,
    imgFired: (window as any).__XSS_IMG_FIRED__ ?? null,
    scriptFired: (window as any).__XSS_SCRIPT_FIRED__ ?? null,
  };
}

let server: any;
let harness: Harness;

beforeAll(async () => {
  server = await start({ port: 0, projectDir });
  harness = await Harness.launch({ baseUrl: server.url });
}, 120000);

afterAll(async () => {
  await harness?.close().catch(() => {});
  await server?.close?.().catch?.(() => {});
});

describe('fabric runtime dispatch paths, driven in-browser (executed, docs/protocol.md §10)', () => {
  it('entity.save: clicking Save dispatches the capability and transitions authoritative Document.body', async () => {
    const actor = await harness.openActor({ session: 'save', actor: 'A', role: 'editor' });
    await waitForDispatchSurface(actor);

    // Precondition: authoritative body is the untouched seed (Save has not run).
    expect(await actor.eval(d1Body)).toBe(ORIGINAL_BODY);

    // A real edit: type a NEW body into the markdown-editor. This fires `sf-input`,
    // which the runtime records as the doc's working copy (runtime.js start()). The
    // preview binds Document.body (server state), so it must NOT change from typing
    // alone — only a persisted doc-op moves it.
    const EDITED_BODY = '# SAVED_SENTINEL_H1\n\nEdited-then-saved body content.\n';
    await actor.page.fill('sf-markdown-editor textarea', EDITED_BODY);
    // typing alone leaves authoritative state untouched (no doc-op yet)
    expect(await actor.eval(d1Body)).toBe(ORIGINAL_BODY);

    // Click the Save sf-action as a user would. dispatch('save') -> the entity.save
    // capability impl reads the working copy and sends a doc-op to the server.
    await actor.page.locator('sf-action button', { hasText: 'Save' }).click();

    // The AUTHORITATIVE effect: the server applied the doc-op and broadcast fresh state,
    // so the store's Document.body is now the edited working copy (an observable state
    // transition — not merely that the button exists). waitFor is loud on timeout.
    await actor.waitFor(() => {
      const store: any = (window as any).__SF_STORE__;
      const doc = (store?.state?.documents || []).find((d: any) => d && d.id === 'd1');
      return !!(doc && doc.body === '# SAVED_SENTINEL_H1\n\nEdited-then-saved body content.\n');
    });
    expect(await actor.eval(d1Body)).toBe(EDITED_BODY);
    expect(await actor.eval(d1Body)).not.toBe(ORIGINAL_BODY);

    // …and the bound preview re-rendered from the new authoritative body (C4/C8).
    const probe = await actor.eval(previewProbe);
    expect(probe.text).toContain('SAVED_SENTINEL_H1');

    await actor.close();
  });

  it('surface.promote: clicking Promote dispatches the capability and its spec-op round-trips to the server', async () => {
    const actor = await harness.openActor({ session: 'promote', actor: 'A', role: 'editor' });
    await waitForDispatchSurface(actor);

    // The store's observation-results buffer (#30 seam) is the non-console observable of
    // a server verdict on a mutating op. Record its size before the promote dispatch.
    const before = await actor.eval(() => ((window as any).__SF_STORE__?.results || []).length);
    expect(before).toBe(0);

    // Click Promote. dispatch('promote') -> CAPABILITIES['surface.promote'] ->
    // store.sendPromote(id), which (online) sends a {t:'spec-op', promote} frame. The
    // MVP protocol has no dedicated promote frame, so the authoritative server rejects
    // that spec-less spec-op and returns a verdict — the OBSERVABLE round-trip effect
    // proving the capability dispatched through store -> wire -> server.
    await actor.page.locator('sf-action button', { hasText: 'Promote' }).click();

    await actor.waitFor(
      (n: number) => ((window as any).__SF_STORE__?.results || []).length > n,
      before,
    );

    const results = await actor.eval(() => (window as any).__SF_STORE__.results);
    expect(results.length).toBeGreaterThan(before);
    const last = results[results.length - 1];
    // The promote spec-op carried no `spec`, so the authority-passing editor reaches
    // the server's spec-op handler, which rejects it as bad-spec. That verdict is the
    // observable effect of the promote dispatch (distinct from entity.save's doc-op,
    // which instead produces a state change).
    expect(last.t).toBe('error');
    expect(last.reason).toBe('bad-spec');

    await actor.close();
  });

  it("selfHeal repair()-succeeds: an invalid-but-repairable spec heals to mode 'repaired' (not 'fallback')", async () => {
    const actor = await harness.openActor({ session: 'heal', actor: 'A', role: 'editor' });
    await waitForDispatchSurface(actor);

    // The booted baseline is VALID.
    expect(await actor.eval(() => (window as any).__SF_RUNTIME__?.healMode ?? null)).toBe('valid');

    // Inject an invalid-but-REPAIRABLE spec: the baseline plus one node whose bind has
    // an unknown source ("Ghost.value"). validateSpec fails it (missing-binding), but
    // runtime.repair() strips the dangling bind, so the SECOND validation passes — the
    // repair()-succeeds branch (mode:'repaired'). This is distinct from an unrepairable
    // spec, which falls through to the polymorphic data-table fallback (covered by the
    // markdown-editor forced-failure flagship).
    const repairable = structuredClone(baselineSpec);
    repairable.name = 'runtime-dispatch-repairable';
    repairable.surfaces.desktop.children.push({
      component: 'text',
      bind: 'Ghost.value',
      props: { text: 'ghost' },
    });
    await actor.injectSpec(repairable);

    // The runtime's PUBLISHED heal result reports a successful repair.
    await actor.waitFor(() => (window as any).__SF_RUNTIME__?.healMode === 'repaired');
    expect(await actor.eval(() => (window as any).__SF_RUNTIME__.healMode)).toBe('repaired');
    // …and the mount tagged the same successful-repair mode (distinct from 'fallback').
    expect(await actor.eval(() => document.getElementById('app')!.dataset.heal ?? null)).toBe('repaired');

    // Repair keeps the ORIGINAL surface (with the dangling bind removed): the real
    // editor/preview remain, and this is NOT the degraded data-table fallback.
    const shape = await actor.eval(() => {
      const app = document.getElementById('app')!;
      const fallbackTable = app.querySelector('sf-data-table[data-fallback="true"]');
      return {
        hasEditor: !!app.querySelector('sf-markdown-editor'),
        hasPreview: !!app.querySelector('sf-markdown-preview'),
        isFallback: !!fallbackTable,
        // the repaired ghost node kept its bind stripped => no missing-binding placeholder
        missingBindingPlaceholders: app.querySelectorAll('sf-placeholder[data-kind="missing-binding"]').length,
      };
    });
    expect(shape.hasEditor).toBe(true);
    expect(shape.hasPreview).toBe(true);
    expect(shape.isFallback).toBe(false);
    expect(shape.missingBindingPlaceholders).toBe(0);

    await actor.close();
  });

  it('markdown-preview C5: a raw HTML/script payload renders as TEXT, never as injected live DOM', async () => {
    const actor = await harness.openActor({ session: 'xss', actor: 'A', role: 'editor' });
    await waitForDispatchSurface(actor);

    // A markdown source carrying an HTML/script XSS payload. Fields are separate lines
    // so the parser treats the raw-HTML lines as paragraph text (markdown.js _blocks).
    const XSS_PAYLOAD = [
      '# XSS Heading',
      '',
      '<img src=x onerror="window.__XSS_IMG_FIRED__ = 1">',
      '',
      '<script>window.__XSS_SCRIPT_FIRED__ = 1;</script>',
      '',
      'trailing <b>bold</b> text',
      '',
    ].join('\n');

    // Drive it through the REAL edit->save path so the payload becomes the authoritative
    // Document.body the preview binds to (C4). If the preview injected raw HTML, the
    // <img onerror> / <script> would EXECUTE here.
    await actor.page.fill('sf-markdown-editor textarea', XSS_PAYLOAD);
    await actor.page.locator('sf-action button', { hasText: 'Save' }).click();

    // Wait until the preview has re-rendered the payload (its literal, escaped text).
    await actor.waitFor(() => {
      const preview: any = document.getElementById('app')!.querySelector('sf-markdown-preview');
      const article = preview && preview.shadowRoot && preview.shadowRoot.querySelector('.preview');
      return !!(article && article.textContent && article.textContent.includes('onerror'));
    });

    const probe = await actor.eval(previewProbe);
    expect(probe.hasPreview).toBe(true);
    // C5 CORE: NO raw HTML element was injected into the rendered DOM…
    expect(probe.injectedTags).toEqual([]);
    // …the payload is present as literal ESCAPED TEXT (rendered, not stripped)…
    expect(probe.text).toContain('<img src=x');
    expect(probe.text).toContain('<script>');
    expect(probe.text).toContain('<b>bold</b>');
    // …and neither the <img onerror> nor the <script> ever executed.
    expect(probe.imgFired).toBeNull();
    expect(probe.scriptFired).toBeNull();

    await actor.close();
  });
});
