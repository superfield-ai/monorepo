// test/studio-picker.test.ts — issue #2, the operator DOM element picker (annotate
// PRODUCER) in the studio wrapper (studio/web/app.html), protocol §8.2/§13, PRD §4.
//
// This drives the REAL wrapper in a headless Chromium against a REAL server: it loads
// /studio/app.html with a valid operator token, arms the "Pick element" picker, clicks
// a node rendered inside the embedded SAME-ORIGIN app iframe, and asserts the server's
// operator socket received exactly ONE well-formed {t:'annotate', session, target, text}
// frame (non-empty CSS-path target + the operator's note). A second case asserts the
// read-only-viewer invariant: the embedded iframe src never carries the operator token.
//
// The picker is the missing PRODUCER — server-side annotate validation + the studio.steer
// gate already exist (studio/server-ext.ts) and are exercised by test/studio-ext.test.ts,
// which this diff must NOT change.
//
// Loud-skip (test-coverage policy): there is NO skip branch. If Chromium, the server, or
// the ws intent bus is unavailable, these FAIL — never a false green. The browser flow
// needs Playwright Chromium. No forgectl CI gate runs the studio vitest suite.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { chromium } from 'playwright';
import type { Browser } from 'playwright';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { createStudioExt, type StudioExt } from '../studio/server-ext';

const studioWebDir = fileURLToPath(new URL('../studio/web/', import.meta.url));

let server: any;
let studio: StudioExt;
let browser: Browser;
let base: string;

beforeAll(async () => {
  // The framework server serves /chord-client-js (STATIC_ROOTS) natively; the studio shell is
  // exposed only via an explicit mount (C17). Both are same-origin, which is what lets
  // the parent page reach the embedded viewer's contentDocument for the picker.
  server = await start({
    port: 0,
    staticMounts: [{ prefix: '/studio/', dir: studioWebDir }],
  });
  studio = createStudioExt(server.hub);
  server.hub.use(studio);
  base = server.url;
  browser = await chromium.launch({ headless: true });
}, 120000);

afterAll(async () => {
  if (browser) await browser.close();
  if (server) await server.close();
});

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Open the wrapper as a tokened operator and wait until the operator controls arm. */
async function openWrapper(session: string, actor: string, token: string) {
  const page = await browser.newPage({ viewport: { width: 1024, height: 768 } });
  // SCOUT(studio-token-gate-origin-and-baseline) TEST: pass the token in the fragment once app.html reads it there.
  const url =
    `${base}/studio/app.html?session=${encodeURIComponent(session)}` +
    `&actor=${encodeURIComponent(actor)}&token=${encodeURIComponent(token)}`;
  await page.goto(url, { waitUntil: 'domcontentloaded', timeout: 30000 });

  // Wait for the operator socket to join (controls enabled only after a joined socket).
  await page.waitForFunction(
    () => {
      const b = document.getElementById('annotateBtn') as HTMLButtonElement | null;
      return !!b && !b.disabled;
    },
    undefined,
    { timeout: 30000 },
  );

  // Wait for the embedded SAME-ORIGIN app iframe to have loaded its document with a
  // clickable host (#app is present in the static reference-client shell, independent of runtime).
  await page.waitForFunction(
    () => {
      const f = document.getElementById('app') as HTMLIFrameElement | null;
      try {
        return !!(f && f.contentDocument && f.contentDocument.getElementById('app'));
      } catch {
        return false;
      }
    },
    undefined,
    { timeout: 30000 },
  );
  return page;
}

describe('operator DOM element picker → annotate producer (studio/web/app.html)', () => {
  it('arm → click a rendered node → server receives exactly one well-formed annotate frame', async () => {
    const session = 'picker-annotate';
    const actor = 'OP';
    const token = 'picker-secret-tok';
    const note = 'please rename this heading';
    studio.registerToken(session, token);

    const page = await openWrapper(session, actor, token);

    // The operator types a note, arms the picker, then clicks a node in the embedded app.
    await page.fill('#annotateNote', note);
    await page.click('#annotateBtn'); // arm
    // Sanity: the toggle reflects the armed state (so we know listeners were attached).
    await page.waitForFunction(
      () => document.getElementById('annotateBtn')!.classList.contains('armed'),
      undefined,
      { timeout: 5000 },
    );

    // Click a real node INSIDE the same-origin iframe (the picker's capture-phase click
    // listener resolves it to a CSS-path target and emits the annotate over the socket).
    await page.frameLocator('#app').locator('#app').click({ timeout: 15000 });

    // The annotate rides the server's intent bus (studio.steer-gated) and is recorded
    // server-side — poll until it lands (no outbound ack frame by design).
    const startT = Date.now();
    while (
      studio.intentsFor(session).filter((i) => i.t === 'annotate').length < 1 &&
      Date.now() - startT < 15000
    ) {
      await sleep(50);
    }

    const annotations = studio.intentsFor(session).filter((i) => i.t === 'annotate');
    // Exactly one annotate frame (one arm → one click → one pick, then auto-disarm).
    expect(annotations).toHaveLength(1);
    const ann = annotations[0];
    expect(ann).toMatchObject({ t: 'annotate', session, actor, text: note });
    // The target is a non-empty CSS-path string (the whole point of the picker).
    expect(typeof ann.target).toBe('string');
    expect((ann.target as string).length).toBeGreaterThan(0);
    // No denial was recorded for this operator (the token+capability gate passed).
    expect(studio.intentsFor(session).map((i) => i.t)).toEqual(['annotate']);

    await page.close();
  }, 90000);

  it('token stays in the parent: the embedded iframe src never carries the operator token', async () => {
    const session = 'picker-parent';
    const actor = 'OP2';
    const token = 'parent-only-secret-xyz';
    studio.registerToken(session, token);

    const page = await openWrapper(session, actor, token);

    // Exercise the picker so the assertion holds AFTER the feature has run, not just at
    // boot: arm, then click a node in the viewer.
    await page.fill('#annotateNote', 'a note');
    await page.click('#annotateBtn');
    await page.frameLocator('#app').locator('#app').click({ timeout: 15000 });

    // Read the embedded viewer's src straight off the DOM: it must point at the reference
    // client app as a read-only VIEWER and must NOT contain the operator token in any form.
    const src = (await page.locator('#app').getAttribute('src')) || '';
    expect(src).toContain('/chord-client-js/index.html');
    expect(src).toContain('role=viewer');
    // No `token=` query param on the embedded viewer, and the token VALUE never leaks.
    expect(src).not.toMatch(/[?&]token=/i);
    expect(src).not.toContain(token);

    await page.close();
  }, 90000);
});
