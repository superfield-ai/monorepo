// test/chord-client-js-conformance.test.ts
//
// Proves the Phase-4 Alpine reference client (chord-client-js/) is conformant over the
// frozen a–e golden vectors — the client-side symmetric case of
// test/chord-server-ts-conformance.test.ts. It is a near-clone of the reference-client
// describe in test/conformance-runner.test.ts, changing EXACTLY ONE THING: the harness
// loads `/chord-client-js/index.html` (the Alpine client, and now the harness's own
// default — the retired Lit client's `index.html` was the default before #74) via the
// additive `clientPath` launch option. Everything downstream (harness, cross-actor journeys, deriveSemanticObservation,
// gradeObservation, runConformance/runCli) is CLIENT-AGNOSTIC — it drives the runtime
// purely through window.__SF_STORE__ / __SF_RENDER_EPOCH__ / __SF_DIAGNOSTICS__ — so a
// green here is evidence that the Alpine client produces the SAME semantic observations
// (roles, accessible names, keyboard operability, capability intents, cross-actor
// propagation, C9 degrade) the Lit client's recorded expected halves pin.
//
// LOUD-SKIP (test-coverage policy invariants #1/#3): beforeAll boots a REAL server +
// headless-Chromium harness serving the real Alpine client; if either is unavailable the
// hook throws and these cases FAIL — a missing runtime resource can never produce a false
// green. Runs under `bunx vitest run` with passWithNoTests:false (invariant #2).

import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import { start } from '../server/index'; // same core server; the CLIENT is what is swapped
import { Harness } from '../vamp/harness';
import { runGates, loadDeps } from '../vamp/gates';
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
} from '../vamp/journeys';
import { deriveSemanticObservation, type SemanticObservation } from '../vamp/observation';
import {
  runConformance,
  runCli,
  type ConformanceClient,
  type Vector,
} from '../vamp/conformance-runner';

const FIXTURES_DIR = fileURLToPath(new URL('../examples/markdown-editor/tests/fixtures', import.meta.url));

// The Alpine client under test — the ONLY substitution vs the reference-client describe.
const CLIENT_PATH = '/chord-client-js/index.html';

const TARGET_TEXT = 'Overview';
const TARGET_HEADING_ID = 'h2';

async function loadJson(rel: string) {
  return JSON.parse(await readFile(join(FIXTURES_DIR, rel), 'utf8'));
}

function resolveBaseUrl(server: any): string {
  if (server?.url) return server.url;
  if (server?.baseUrl) return server.baseUrl;
  if (server?.port) return `http://127.0.0.1:${server.port}`;
  throw new Error('could not resolve baseUrl from server start() result');
}

async function waitForBody(actor: any) {
  await pollUntil(async () => {
    const ready = await actor
      .eval(() => !!(document && document.body && document.body.innerText.trim().length > 0))
      .catch(() => null);
    return ready ? true : null;
  });
}

function cannedClient(byName: Record<string, SemanticObservation>): ConformanceClient {
  return { observe: (v: Vector) => byName[v.name] };
}

describe('chord-client-js — Alpine reference client conformance over /ws (§10)', () => {
  let server: any;
  let harness: any;
  const derived: Record<string, SemanticObservation> = {};

  beforeAll(async () => {
    const [baseSpec, navSpec, invalidSpec, seed, deps] = await Promise.all([
      loadJson('baseline.json'),
      loadJson('nav-surface.json'),
      loadJson('invalid-nav.json'),
      loadJson('seed.json'),
      loadDeps(),
    ]);

    const navExpected = await loadJson('nav-surface.expected.json');
    const navJourney = navExpected?.propagation?.journey ?? {};
    const targetEntryIndex: number = navJourney.targetEntryIndex ?? 1;
    const targetText: string = navJourney.targetEntryText ?? TARGET_TEXT;
    const expectedValue: string = navJourney.expectedValue ?? TARGET_HEADING_ID;

    const validate = (spec: any) => deps.validateSpec(spec, { schema: deps.schema, registry: deps.registry });
    const activeDocId = seed?.nav?.docId ?? 'd1';
    const activeDoc = (seed.documents || []).find((d: any) => d.id === activeDocId) ?? seed.documents[0];
    const expectedHeadings = (activeDoc?.headings || []).map((h: any) => h.text);

    server = await start({ port: Number(process.env.PORT) || 0 });
    // === the ONLY substitution: load the Alpine client, not the Lit fabric client ===
    harness = await Harness.launch({ baseUrl: resolveBaseUrl(server), clientPath: CLIENT_PATH });

    // baseline: default render, single actor (accept, no nav surface).
    const baselineActor = await harness.openActor({ session: 'ccj-baseline', actor: 'A', role: 'editor' });
    await waitForBody(baselineActor);
    const baseProbe = await probeActor(baselineActor);
    const baseCap = await baselineActor.capture();
    await runGates({ id: 'baseline', spec: baseSpec, capture: baseCap }, deps);
    derived['baseline'] = deriveSemanticObservation({
      spec: baseSpec,
      validation: validate(baseSpec),
      probe: baseProbe,
      runtimeDiagnostics: (baseCap as any)?.diagnostics,
      journeys: null,
    });

    // nav-surface: cross-actor propagation (accept, executed journeys).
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
    derived['nav-surface'] = deriveSemanticObservation({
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
    derived['invalid-nav'] = deriveSemanticObservation({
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

  it('grades the Alpine client conformant over the golden vectors (exit 0, all 3 vectors pass)', async () => {
    const report = await runConformance({ vectorDir: FIXTURES_DIR, client: cannedClient(derived) });
    expect(report.ok).toBe(true);
    expect(report.vectorsExecuted).toBeGreaterThan(0);
    expect(report.reason).toBeUndefined();
    expect(report.vectors.map((v) => v.name).sort()).toEqual(['baseline', 'invalid-nav', 'nav-surface']);
    for (const v of report.vectors) expect(v.pass, `${v.name} failedClasses=${v.failedClasses}`).toBe(true);
  });

  it('runCli exits 0 against the Alpine client + the golden vectors (exit-code path)', async () => {
    const lines: string[] = [];
    const { code, report } = await runCli(['--vectors', FIXTURES_DIR], {
      client: cannedClient(derived),
      log: () => {},
      out: (s) => lines.push(s),
    });
    expect(code).toBe(0);
    expect(report.vectorsExecuted).toBeGreaterThan(0);
    expect(JSON.parse(lines[0]).ok).toBe(true);
  });
});
