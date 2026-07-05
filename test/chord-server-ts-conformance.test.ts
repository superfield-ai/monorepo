// test/chord-server-ts-conformance.test.ts
//
// Proves the reference TypeScript Chord server (chord-server-ts/) is conformant over
// the frozen a–e golden vectors. This is a near-clone of the reference-client describe
// in test/conformance-runner.test.ts, changing EXACTLY ONE THING: it boots the server
// via chord-server-ts's `start` instead of `server/index`'s `start`. Everything
// downstream (harness, cross-actor journeys, deriveSemanticObservation, gradeObservation,
// runConformance/runCli) is server-agnostic, so a green here is evidence that
// chord-server-ts serves the same authoritative transport as the core — through the
// frozen vectors, not by sharing the test's server import.
//
// LOUD-SKIP (test-coverage policy invariants #1/#3): beforeAll boots a REAL server +
// headless-Chromium harness; if either is unavailable the hook throws and these cases
// FAIL — a missing runtime resource can never produce a false green. The suite runs
// under `bunx vitest run` with passWithNoTests:false (invariant #2).
//
// Note: this test intentionally imports chord-server-ts (the subject under test). The
// dependency-boundary test in conformance-runner.test.ts only constrains
// testkit/conformance-runner.ts's own imports, so booting a new server package here
// does not violate it.

import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import { start } from '../chord-server-ts/index'; // <-- the ONLY server substitution
import { Harness } from '../testkit/harness';
import { runGates, loadDeps } from '../testkit/gates';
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
} from '../testkit/journeys';
import { deriveSemanticObservation, type SemanticObservation } from '../testkit/observation';
import {
  runConformance,
  runCli,
  type ConformanceClient,
  type Vector,
} from '../testkit/conformance-runner';

const FIXTURES_DIR = fileURLToPath(new URL('../examples/markdown-editor/tests/fixtures', import.meta.url));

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

// A tiny in-memory ConformanceClient: returns the canned derived observation per vector.
function cannedClient(byName: Record<string, SemanticObservation>): ConformanceClient {
  return { observe: (v: Vector) => byName[v.name] };
}

describe('chord-server-ts — reference Chord server conformance over /ws (§10)', () => {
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

    // The nav-surface vector's normative `journey` drives the cross-actor step.
    const navExpected = await loadJson('nav-surface.expected.json');
    const navJourney = navExpected?.propagation?.journey ?? {};
    const targetEntryIndex: number = navJourney.targetEntryIndex ?? 1;
    const targetText: string = navJourney.targetEntryText ?? TARGET_TEXT;
    const expectedValue: string = navJourney.expectedValue ?? TARGET_HEADING_ID;

    const validate = (spec: any) => deps.validateSpec(spec, { schema: deps.schema, registry: deps.registry });
    const activeDocId = seed?.nav?.docId ?? 'd1';
    const activeDoc = (seed.documents || []).find((d: any) => d.id === activeDocId) ?? seed.documents[0];
    const expectedHeadings = (activeDoc?.headings || []).map((h: any) => h.text);

    // === the ONLY substitution: boot chord-server-ts, not server/index ===
    server = await start({ port: Number(process.env.PORT) || 0 }); // default projectDir = markdown-editor
    harness = await Harness.launch({ baseUrl: resolveBaseUrl(server) });

    // baseline: default render, single actor (accept, no nav surface).
    const baselineActor = await harness.openActor({ session: 'cts-baseline', actor: 'A', role: 'editor' });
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
    const A = await harness.openActor({ session: 'cts-nav', actor: 'A', role: 'editor' });
    const B = await harness.openActor({ session: 'cts-nav', actor: 'B', role: 'editor' });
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

    // invalid-nav: forced-failure degradation (reject, data-table fallback).
    const C = await harness.openActor({ session: 'cts-ff', actor: 'C', role: 'editor' });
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

  it('advertises the normative chord registry (registry loaded + GET /chord/capabilities.json)', async () => {
    // chord-server-ts loads chord/capabilities.json at boot and advertises it.
    expect(server.registry).toBeTruthy();
    expect(server.registry.capabilities.length).toBeGreaterThan(0);
    expect(server.registryVersion).toBe(String(server.registry.registryVersion));

    // An independent client can also fetch it (and the schema) over HTTP.
    const capRes = await fetch(`${server.url}/chord/capabilities.json`);
    expect(capRes.status).toBe(200);
    const capBody = await capRes.json();
    expect(capBody.registryVersion).toBe(server.registry.registryVersion);
    const schemaRes = await fetch(`${server.url}/chord/schema.json`);
    expect(schemaRes.status).toBe(200);
    expect((await schemaRes.json()).title).toBeTruthy();
  });

  it('grades the reference client conformant over the golden vectors (exit 0, all 3 vectors pass)', async () => {
    const report = await runConformance({ vectorDir: FIXTURES_DIR, client: cannedClient(derived) });
    expect(report.ok).toBe(true);
    expect(report.vectorsExecuted).toBeGreaterThan(0);
    expect(report.reason).toBeUndefined();
    expect(report.vectors.map((v) => v.name).sort()).toEqual(['baseline', 'invalid-nav', 'nav-surface']);
    for (const v of report.vectors) expect(v.pass, `${v.name} failedClasses=${v.failedClasses}`).toBe(true);
  });

  it('runCli exits 0 against chord-server-ts + the golden vectors (exit-code path)', async () => {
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
