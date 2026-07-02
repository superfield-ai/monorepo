// test/offline-readonly.test.ts — C11 offline / read-only WRITE-REFUSAL, executed.
//
// C11 ("last-known state renders READ-ONLY when the authoritative connection is
// gone; no offline write/merge", docs/protocol.md §8 / docs/prd.md §9) is SHIPPED in
// fabric/store.js today but had ZERO executed coverage before this spec: every other
// harness actor connects ONLINE, so `store.readOnly` is always false and the refusal
// path (sendDocOp/sendSpecOp -> _warnOffline -> return false; store.js:294-329) never
// runs. A regression that silently ACCEPTED an offline write — sent a doc-op/spec-op
// frame while read-only — would keep every existing test green. This spec closes that
// false-green (the gap that #28's dev-scout stub left un-asserted) for the ALREADY-
// SHIPPED read-only path, WITHOUT the deferred Service Worker (fabric/sw.js, #28).
//
// It boots the REAL server + REAL fabric runtime through the headless-Chromium harness
// and drives the SHIPPED offline state on a live actor:
//   1. ONLINE sanity — actor A (editor) writes a doc-op; it returns true and both A and
//      a second online actor B observe the mutation (the wire is genuinely live, so the
//      later refusal is caused by the offline state, not a broken harness).
//   2. GO OFFLINE — context.setOffline(true) + a forced socket disconnect drive the
//      SHIPPED close handler (store.js:129-134): online=false, readOnly=true.
//   3. REFUSAL — A.sendDocOp / A.sendSpecOp each return false and the C11 _warnOffline
//      console warning fires for BOTH ops (store.js:294-329).
//   4. NO WIRE FRAME — the authoritative server state is UNCHANGED: the still-online
//      actor B never observes the attempted offline write, proving no doc-op/spec-op
//      frame reached the server while read-only.
//   5. NON-BLANK — A's last-known rendered surface (sf-data-table bound to
//      session.documents) is still present with its last-known rows while read-only.
//
// LOUD, never a false green (test-coverage invariant #1): there is NO skip/modifier
// branch anywhere below. If Chromium or the server is unavailable, launch()/start()/
// openActor throw and this file FAILS — a missing runtime resource can never yield
// exit-0 here. CI (.github/workflows/ci.yml `test` job) installs Chromium and runs the
// full vitest suite with SF_LLM_PROVIDER=off (vitest.config.js), so this browser-driven
// spec really executes in CI with a >0 executed count (invariant #2), and it asserts on
// runtime BEHAVIOUR — the store's refusal + the server's unchanged state (invariant #3).
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { Harness } from '../testkit/harness';
import type { Actor } from '../testkit/harness';

// Reuse the mobile-surface fixture: its surfaces bind session.documents (the
// broadcast-and-mutable model), so the surface renders REAL rows online and holds its
// last-known rows read-only. See test/mobile-surface.test.ts for the fixture rationale.
const projectDir = fileURLToPath(new URL('./fixtures/mobile-surface/', import.meta.url));

const STORE_GLOBAL = '__SF_STORE__';
const ONLINE_TITLE = 'ONLINE_WRITE_C11'; // written while online — MUST propagate.
const OFFLINE_TITLE = 'OFFLINE_WRITE_C11_MUST_BE_REFUSED'; // written offline — MUST NOT.

/** The bound document titles read from whichever collection primitive is mounted. */
function boundDocTitles(): (string | undefined)[] | null {
  const app = document.getElementById('app')!;
  const el: any = app.querySelector('sf-data-table') || app.querySelector('sf-list');
  const val = el ? el.value : null;
  return Array.isArray(val) ? val.map((r: any) => r && r.title) : null;
}

/** Resolve once the actor has mounted a real collection surface (not the placeholder). */
async function waitForSurface(actor: Actor) {
  await actor.waitFor(() => {
    const app = document.getElementById('app');
    return !!(app && (app.querySelector('sf-data-table') || app.querySelector('sf-list')));
  });
}

let server: any;
let harness: Harness;
let offlineActor: Actor; // A — driven read-only/offline
let onlineActor: Actor; // B — stays online; its state is the authoritative-unchanged probe

beforeAll(async () => {
  server = await start({ port: 0, projectDir });
  harness = await Harness.launch({ baseUrl: server.url });

  // ONE shared session, two actors, so a server broadcast flows A<->B (C6/C8).
  offlineActor = await harness.openActor({ session: 'c11', actor: 'A', role: 'editor' });
  onlineActor = await harness.openActor({ session: 'c11', actor: 'B', role: 'editor' });
  await Promise.all([waitForSurface(offlineActor), waitForSurface(onlineActor)]);
}, 120000);

afterAll(async () => {
  await harness?.close().catch(() => {});
  await server?.close?.().catch?.(() => {});
});

describe('C11 offline / read-only write-refusal (executed, docs/protocol.md §8)', () => {
  it('ONLINE sanity: an online editor doc-op returns true and propagates to both actors (the wire is live)', async () => {
    // Preconditions: A really is online / not read-only before we test the refusal.
    const state = await offlineActor.eval(
      (g) => {
        const s = (window as any)[g];
        return { online: s.online, readOnly: s.readOnly };
      },
      STORE_GLOBAL,
    );
    expect(state).toEqual({ online: true, readOnly: false });

    // A writes d1's title while ONLINE — sendDocOp must accept and send it.
    const sent = await offlineActor.eval(
      ({ g, title }: { g: string; title: string }) => {
        const s = (window as any)[g];
        return s.sendDocOp('d1', { title });
      },
      { g: STORE_GLOBAL, title: ONLINE_TITLE },
    );
    expect(sent).toBe(true); // online write ACCEPTED (contrast with the offline refusal)

    // The authoritative broadcast reflects it in BOTH actors' bound data (loud waitFor).
    const reflects = (sentinel: string) => {
      const app = document.getElementById('app')!;
      const el: any = app.querySelector('sf-data-table') || app.querySelector('sf-list');
      const val = el ? el.value : null;
      return Array.isArray(val) && val.some((r: any) => r && r.title === sentinel);
    };
    await offlineActor.waitFor(reflects, ONLINE_TITLE);
    await onlineActor.waitFor(reflects, ONLINE_TITLE);
  });

  it('GO OFFLINE: a network drop + socket disconnect flips the SHIPPED store to online=false / readOnly=true', async () => {
    // Emulate a genuine network loss for A's context (C11 trigger)…
    await offlineActor.context.setOffline(true);
    // …and force the socket closed so the SHIPPED close handler runs deterministically
    // (store.js:129-134 sets online=false / readOnly=true). Guarded: setOffline may have
    // already closed it (then _ws is null) — either way we then confirm the flip.
    await offlineActor.eval((g) => {
      const s = (window as any)[g];
      if (s && s._ws) { try { s._ws.close(); } catch { /* already closing */ } }
    }, STORE_GLOBAL);

    // Loud: throws if the store never enters the read-only state.
    await offlineActor.waitFor((g) => {
      const s = (window as any)[g];
      return s.online === false && s.readOnly === true;
    }, STORE_GLOBAL);
  });

  it('REFUSAL: offline sendDocOp AND sendSpecOp return false and fire the C11 _warnOffline warning', async () => {
    // Clear the captured console so the assertion is about THIS refusal, not earlier logs.
    offlineActor.consoleLog.length = 0;

    const docOpResult = await offlineActor.eval(
      ({ g, title }: { g: string; title: string }) => {
        const s = (window as any)[g];
        return s.sendDocOp('d1', { title });
      },
      { g: STORE_GLOBAL, title: OFFLINE_TITLE },
    );
    expect(docOpResult).toBe(false); // C11: offline doc-op REFUSED

    const specOpResult = await offlineActor.eval(
      ({ g, spec }: { g: string; spec: any }) => {
        const s = (window as any)[g];
        return s.sendSpecOp(spec);
      },
      { g: STORE_GLOBAL, spec: { name: 'offline-spec-op-must-be-refused', runtimeVersion: '1' } },
    );
    expect(specOpResult).toBe(false); // C11: offline spec-op REFUSED

    // The _warnOffline refusal is observable (store.js:325-328) for BOTH ops.
    const warnings = offlineActor.consoleLog
      .filter((e) => /refused: offline\/read-only \(C11/.test(e.text))
      .map((e) => e.text);
    expect(warnings.some((t) => /doc-op refused: offline\/read-only \(C11/.test(t))).toBe(true);
    expect(warnings.some((t) => /spec-op refused: offline\/read-only \(C11/.test(t))).toBe(true);
  });

  it('NO WIRE FRAME: the authoritative server state is unchanged — the online actor never observes the offline write', async () => {
    // If A had (wrongly) sent a doc-op/spec-op frame while read-only, the server would
    // have broadcast it and the still-online actor B would show OFFLINE_TITLE. Settle,
    // then assert B's authoritative view still holds the last ONLINE write and NEVER the
    // refused offline one.
    await onlineActor.page.waitForTimeout(750);

    const bTitles = await onlineActor.eval(boundDocTitles);
    expect(Array.isArray(bTitles)).toBe(true);
    expect(bTitles).toContain(ONLINE_TITLE); // last authoritative write survives
    expect(bTitles).not.toContain(OFFLINE_TITLE); // the offline write never reached the server
  });

  it('NON-BLANK: A\'s last-known rendered surface is still present (not a blank box) while read-only', async () => {
    // The surface primitive is still mounted (never collapsed to a placeholder)…
    const hasSurface = await offlineActor.eval(() => {
      const app = document.getElementById('app')!;
      return !!(app.querySelector('sf-data-table') || app.querySelector('sf-list'));
    });
    expect(hasSurface).toBe(true);

    // …and it still renders the LAST-KNOWN rows (including the pre-offline ONLINE write),
    // proving C11's read-only "last-known state" behaviour rather than a blank/error box.
    const aTitles = await offlineActor.eval(boundDocTitles);
    expect(Array.isArray(aTitles)).toBe(true);
    expect((aTitles as any[]).length).toBeGreaterThan(0);
    expect(aTitles).toContain(ONLINE_TITLE);
    expect(aTitles).not.toContain(OFFLINE_TITLE); // no local optimistic offline write
  });
});
