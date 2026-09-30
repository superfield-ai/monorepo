// chord-client-js/tests/conformance.test.ts
//
// THE gate proving chord-client-js (the Phase-4 Alpine reference client) is a
// conformant Chord CLIENT — the client-side symmetric case of
// chord-server-ts/tests/conformance.test.ts.
//
// It boots the reference Chord server (chord-server-ts's own `start`, so the whole
// transport under test is the reference stack, not `server/index`) with the flagship
// Markdown-editor project, launches the Harness (headless Chromium) pointed at the
// ALPINE client via the additive `clientPath` launch option, and drives the SAME
// cross-actor journeys proven in test/conformance-runner.test.ts. For each flagship
// a–e vector (baseline, nav-surface, invalid-nav) it derives the semantic observation
// from the live browser journey and asserts gradeObservation(observed, expected).pass.
//
// The ONLY substitution vs. chord-server-ts/tests/conformance.test.ts is the CLIENT:
// `Harness.launch({ clientPath: '/chord-client-js/index.html' })` loads the Alpine
// client instead of the retiring Lit `fabric/` client. Everything downstream (harness,
// cross-actor journeys, deriveSemanticObservation, gradeObservation) is CLIENT-AGNOSTIC
// — it drives the runtime purely through window.__SF_STORE__ / __SF_RENDER_EPOCH__ /
// __SF_DIAGNOSTICS__. So all five §10 classes going green (a verdict / b diagnostic-kinds
// / c a11y / d capability-intents / e propagation) against the committed `.expected.json`
// halves is evidence that the Alpine client produces the SAME semantic surface (roles,
// accessible names, keyboard operability, capability intents, cross-actor propagation,
// C9 degrade→data-table fallback) the Lit client's recorded expected halves pin — i.e.
// it is an equivalent, conformant Chord client.
//
// LOUD (test-coverage policy invariants #1/#2/#3): `beforeAll` boots a REAL server +
// headless Chromium serving the REAL Alpine client and THROWS (fails) if any is
// unavailable or the client is non-conformant — a missing runtime resource can never
// yield a false green. It records how many vectors were actually executed; a dedicated
// case asserts that count is the full flagship set (>0), so a silently-empty run is RED,
// never a silent skip. Runs under `bunx vitest run` with passWithNoTests:false.

import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

// Boot the REFERENCE Chord server (NOT server/index) via its public entry, and point
// the Harness at the Alpine client — the client-side symmetric case of the server swap.
import { start } from '../../chord-server-ts/index';
import { Harness } from '../../vamp/harness';
import { runGates, loadDeps } from '../../vamp/gates';
import {
  navAdded,
  bindsReal,
  propagated,
  bOperates,
  propagatesBack,
  degrades,
  probe as probeActor,
  waitForOutline,
  pollUntil,
} from '../../vamp/journeys';
import { deriveSemanticObservation, type SemanticObservation } from '../../vamp/observation';
import { gradeObservation, type ExpectedObservation } from '../../vamp/grading';

const FIXTURES_DIR = fileURLToPath(
  new URL('../../examples/markdown-editor/tests/fixtures', import.meta.url),
);
const PROJECT_DIR = fileURLToPath(new URL('../../examples/markdown-editor', import.meta.url));

// The ONLY substitution vs. chord-server-ts/tests/conformance.test.ts: load the Alpine
// client (chord-client-js/index.html), not the retired Lit client's `index.html`
// (formerly under `fabric/`, retired in #74).
const CLIENT_PATH = '/chord-client-js/index.html';

// The three flagship vectors that carry a committed `.expected.json` half. `seed.json`
// has no expected half (it is not a vector) and is only the propagation source data.
const VECTOR_NAMES = ['baseline', 'invalid-nav', 'nav-surface'] as const;

// Journey fallbacks — only used if a vector omits `propagation.journey` (it does not).
const TARGET_TEXT = 'Overview';
const TARGET_HEADING_ID = 'h2';

async function loadJson(rel: string) {
  return JSON.parse(await readFile(join(FIXTURES_DIR, rel), 'utf8'));
}

function resolveBaseUrl(server: any): string {
  if (server?.url) return server.url;
  if (server?.baseUrl) return server.baseUrl;
  if (server?.port) return `http://127.0.0.1:${server.port}`;
  throw new Error('could not resolve baseUrl from chord-server-ts start() result');
}

async function waitForBody(actor: any) {
  await pollUntil(async () => {
    const ready = await actor
      .eval(() => !!(document && document.body && document.body.innerText.trim().length > 0))
      .catch(() => null);
    return ready ? true : null;
  });
}

function failedClasses(res: ReturnType<typeof gradeObservation>): string[] {
  return res.classes.filter((c) => !c.pass).map((c) => `${c.id}:${c.detail}`);
}

// ===========================================================================
// Alpine client over chord-server-ts's /ws — REAL server + headless Chromium.
// ===========================================================================
describe('chord-client-js conformance — Alpine reference client over /ws (§10 a–e)', () => {
  let server: any;
  let harness: any;
  const observed: Record<string, SemanticObservation> = {};
  const expected: Record<string, ExpectedObservation> = {};

  beforeAll(async () => {
    const [baseSpec, navSpec, invalidSpec, seed, deps] = await Promise.all([
      loadJson('baseline.json'),
      loadJson('nav-surface.json'),
      loadJson('invalid-nav.json'),
      loadJson('seed.json'),
      loadDeps(),
    ]);
    expected.baseline = await loadJson('baseline.expected.json');
    expected['nav-surface'] = await loadJson('nav-surface.expected.json');
    expected['invalid-nav'] = await loadJson('invalid-nav.expected.json');

    // The nav-surface vector's normative `journey` (VECTOR-FORMAT §2.5) drives the
    // cross-actor step: which entry B operates and the value its op must yield.
    const navJourney = (expected['nav-surface'] as any)?.propagation?.journey ?? {};
    const targetEntryIndex: number = navJourney.targetEntryIndex ?? 1;
    const targetText: string = navJourney.targetEntryText ?? TARGET_TEXT;
    const expectedValue: string = navJourney.expectedValue ?? TARGET_HEADING_ID;

    const validate = (spec: any) => deps.validateSpec(spec, { schema: deps.schema, registry: deps.registry });
    const activeDocId = seed?.nav?.docId ?? 'd1';
    const activeDoc = (seed.documents || []).find((d: any) => d.id === activeDocId) ?? seed.documents[0];
    const expectedHeadings = (activeDoc?.headings || []).map((h: any) => h.text);

    // Boot chord-server-ts (the reference server) pinned to the flagship Markdown
    // editor, then launch the Harness pointed at the ALPINE client (the substitution).
    server = await start({ port: Number(process.env.PORT) || 0, projectDir: PROJECT_DIR });
    harness = await Harness.launch({ baseUrl: resolveBaseUrl(server), clientPath: CLIENT_PATH });

    // baseline: default render, single actor (accept, no nav surface).
    const baselineActor = await harness.openActor({ session: 'ccj-baseline', actor: 'A', role: 'editor' });
    await waitForBody(baselineActor);
    const baseProbe = await probeActor(baselineActor);
    const baseCap = await baselineActor.capture();
    await runGates({ id: 'baseline', spec: baseSpec, capture: baseCap }, deps);
    observed.baseline = deriveSemanticObservation({
      spec: baseSpec,
      validation: validate(baseSpec),
      probe: baseProbe,
      runtimeDiagnostics: (baseCap as any)?.diagnostics,
      journeys: null,
    });

    // nav-surface: cross-actor propagation (accept, executed journeys A+B).
    const A = await harness.openActor({ session: 'ccj-nav', actor: 'A', role: 'editor' });
    const B = await harness.openActor({ session: 'ccj-nav', actor: 'B', role: 'editor' });
    await Promise.all([waitForBody(A), waitForBody(B)]);
    await A.injectSpec(navSpec);
    const probeA = await waitForOutline(A);
    await waitForOutline(B);
    const capA = await A.capture();
    const journeys = [
      navAdded(probeA),
      bindsReal(probeA, expectedHeadings),
      propagated(await waitForOutline(B), expectedHeadings, { bInjectedSpec: false }),
      await bOperates(B, { targetEntryIndex, targetText, expectedValue }),
      await propagatesBack(A, { expectedValue, targetText }),
    ];
    observed['nav-surface'] = deriveSemanticObservation({
      spec: navSpec,
      validation: validate(navSpec),
      probe: probeA,
      runtimeDiagnostics: (capA as any)?.diagnostics,
      journeys,
    });

    // invalid-nav: forced-failure degradation (reject, data-table fallback, C9).
    const C = await harness.openActor({ session: 'ccj-ff', actor: 'C', role: 'editor' });
    await waitForBody(C);
    const deg = await degrades(C, invalidSpec, deps);
    const ffProbe = await probeActor(C);
    observed['invalid-nav'] = deriveSemanticObservation({
      spec: invalidSpec,
      validation: validate(invalidSpec),
      probe: ffProbe,
      runtimeDiagnostics: deg.evidence?.runtimeDiagnostics,
      journeys: null,
    });
  }, 170000);

  afterAll(async () => {
    await harness?.close().catch(() => {});
    try {
      await server?.close?.();
    } catch {
      /* best-effort */
    }
  });

  // LOUD-FAIL guard: the browser journey must have executed the full flagship set.
  // Zero (or partial) executed vectors is RED — never a silent green (invariant #2/#3).
  it('executed the full flagship vector set through the live chord-server-ts + Alpine client', () => {
    const ran = VECTOR_NAMES.filter((n) => observed[n] !== undefined);
    expect(ran.length).toBeGreaterThan(0);
    expect([...ran].sort()).toEqual([...VECTOR_NAMES].sort());
  });

  // One executed assertion PER flagship vector: grade the browser-derived observation
  // against the committed expected half over all §10 (a–e) classes.
  for (const name of VECTOR_NAMES) {
    it(`grades ${name} conformant (gradeObservation(observed, expected).pass) over §10 a–e`, () => {
      const obs = observed[name];
      const exp = expected[name];
      // If the observation is missing, the journey did not execute — fail loudly.
      expect(obs, `no observation derived for ${name} — the browser journey did not run`).toBeDefined();
      expect(exp, `no expected half loaded for ${name}`).toBeDefined();
      const result = gradeObservation(obs, exp);
      expect(result.implemented).toBe(true);
      expect(result.pass, `${name} failedClasses=${JSON.stringify(failedClasses(result))}`).toBe(true);
      // Every §10 class the vector asserts must be present and passing (no false green
      // from an ungraded class: baseline/nav-surface/invalid-nav each assert a,b,c,d,e).
      for (const c of result.classes) {
        expect(c.pass, `${name} class ${c.id} (${c.field}): ${c.detail}`).toBe(true);
      }
    });
  }
});
