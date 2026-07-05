// examples/markdown-editor/tests/conformance-vectors.test.ts
// The golden-vector conformance diff (docs/protocol.md §10 / §10.1).
//
// For each seed vector — baseline, nav-surface, and the forced-failure invalid-nav
// — this test DRIVES the real reference client (real server + headless-Chromium
// harness, deterministic seeded data, no network in the observation, §6.3),
// RE-DERIVES the semantic observation half from the client's upstream outputs
// (testkit/observation.ts deriveSemanticObservation — a pure projection over the
// validator verdict, runtime diagnostics, the in-page probe, and the executed
// cross-actor journeys), and DEEP-DIFFS it against the committed <name>.expected.json
// golden half. A reference-client regression therefore surfaces here as a fixture
// diff, and an independent (non-JS) client has a concrete, documented target format.
//
// Three assertion families run in the required CI `test` job's `bunx vitest run`:
//   1. happy path  — three vectors re-derived and deep-diffed against their halves.
//   2. negative    — perturbing a recorded field makes the diff FAIL loudly.
//   3. semantic-only — no .expected.json half and no derived observation carries a
//                      DOM-literal or pixel value (§10 / C12).
//
// LOUD-SKIP (test-coverage policy): there is NO skip branch. If the browser or
// server is unavailable the harness throws in beforeAll and every test FAILS — a
// missing runtime resource can never produce a false green here.

import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import { start } from '../../../server/index';
import { Harness } from '../../../testkit/harness';
import { runGates, loadDeps } from '../../../testkit/gates';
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
} from '../../../testkit/journeys';
import { deriveSemanticObservation, findDomLiteral, type SemanticObservation } from '../../../testkit/observation';

const TARGET_TEXT = 'Overview';
const TARGET_HEADING_ID = 'h2';

async function loadJson(rel: string) {
  return JSON.parse(await readFile(new URL(rel, import.meta.url), 'utf8'));
}

function resolveBaseUrl(server: any): string {
  if (server?.url) return server.url;
  if (server?.baseUrl) return server.baseUrl;
  if (server?.port) return `http://127.0.0.1:${server.port}`;
  const addr = server?.address?.();
  if (addr?.port) return `http://127.0.0.1:${addr.port}`;
  throw new Error('could not resolve baseUrl from server start() result');
}

async function closeServer(server: any) {
  try {
    if (server?.close) return await server.close();
    if (server?.stop) return await server.stop();
  } catch {
    /* best-effort */
  }
}

async function waitForBody(actor: any) {
  await pollUntil(async () => {
    const ready = await actor
      .eval(() => !!(document && document.body && document.body.innerText.trim().length > 0))
      .catch(() => null);
    return ready ? true : null;
  });
}

// The three recorded expected-observation halves + the derived observations from a
// single live harness run, shared across every test in this file.
const VECTORS = ['baseline', 'nav-surface', 'invalid-nav'] as const;
type VectorName = (typeof VECTORS)[number];
const expected: Record<string, SemanticObservation> = {};
const derived: Record<string, SemanticObservation> = {};

let server: any;
let harness: any;

beforeAll(async () => {
  const [baseSpec, navSpec, invalidSpec, seed, deps] = await Promise.all([
    loadJson('./fixtures/baseline.json'),
    loadJson('./fixtures/nav-surface.json'),
    loadJson('./fixtures/invalid-nav.json'),
    loadJson('./fixtures/seed.json'),
    loadDeps(),
  ]);
  for (const v of VECTORS) expected[v] = await loadJson(`./fixtures/${v}.expected.json`);

  // Re-use the SAME validator + schema + registry the harness gate path loads, so the
  // (a) verdict / (b) diagnostic-kind projection is graded against the reference deps.
  const validate = (spec: any) => deps.validateSpec(spec, { schema: deps.schema, registry: deps.registry });

  const activeDocId = seed?.nav?.docId ?? 'd1';
  const activeDoc = (seed.documents || []).find((d: any) => d.id === activeDocId) ?? seed.documents[0];
  const expectedHeadings = (activeDoc?.headings || []).map((h: any) => h.text);

  server = await start({
    port: Number(process.env.PORT) || 0,
    projectDir: fileURLToPath(new URL('../', import.meta.url)),
  });
  harness = await Harness.launch({ baseUrl: resolveBaseUrl(server) });

  // ---- baseline vector: default render, single actor (accept, no nav surface) ----
  const a0 = await harness.openActor({ session: 'cv-baseline', actor: 'A', role: 'editor' });
  await waitForBody(a0);
  const baseProbe = await probeActor(a0);
  const baseCap = await a0.capture();
  await runGates({ id: 'baseline', spec: baseSpec, capture: baseCap }, deps); // exercise the gate path
  derived['baseline'] = deriveSemanticObservation({
    spec: baseSpec,
    validation: validate(baseSpec),
    probe: baseProbe,
    runtimeDiagnostics: (baseCap as any)?.diagnostics,
    journeys: null,
  });

  // ---- nav-surface vector: cross-actor propagation (accept, executed journeys) ----
  const A = await harness.openActor({ session: 'cv-nav', actor: 'A', role: 'editor' });
  const B = await harness.openActor({ session: 'cv-nav', actor: 'B', role: 'editor' });
  await Promise.all([waitForBody(A), waitForBody(B)]);
  await A.injectSpec(navSpec);
  const probeA = await waitForOutline(A);
  const probeB = await waitForOutline(B);
  const capA = await A.capture();
  // The vector's normative `journey` (VECTOR-FORMAT §2.5) is the source of truth for
  // which entry B operates and the value its op must yield; the module constants are
  // only fallbacks when a vector omits the field.
  const navJourney = (expected['nav-surface'] as any)?.propagation?.journey ?? {};
  const targetEntryIndex: number = navJourney.targetEntryIndex ?? 1;
  const targetText: string = navJourney.targetEntryText ?? TARGET_TEXT;
  const expectedValue: string = navJourney.expectedValue ?? TARGET_HEADING_ID;
  const journeys = [
    navAdded(probeA),
    bindsReal(probeA, expectedHeadings),
    propagated(probeB, expectedHeadings, { bInjectedSpec: false }),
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

  // ---- invalid-nav vector: forced-failure degradation (reject, data-table fallback) ----
  const C = await harness.openActor({ session: 'cv-ff', actor: 'C', role: 'editor' });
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
  await closeServer(server);
});

describe('golden-vector conformance — semantic observation diff (§10 / §10.1)', () => {
  // 1. HAPPY PATH — each vector's re-derived observation deep-equals its golden half.
  for (const v of VECTORS) {
    it(`re-derives the ${v} vector to its recorded expected-observation half`, () => {
      expect(derived[v]).toBeTruthy();
      expect(expected[v]).toBeTruthy();
      // deep diff: the full semantic observation (a)-(e) must match exactly.
      expect(derived[v]).toEqual(expected[v]);
    });
  }

  it('nav-surface records executed cross-actor propagation evidence (e / C8)', () => {
    const p: any = derived['nav-surface'].propagation;
    expect(p.crossActor).toBe(true);
    expect(p.surfacePropagated).toBe(true);
    expect(p.operatedBySecondActor).toBe(true);
    expect(p.roundTrip).toBe(true);
    expect(p.observedValue).toBe(TARGET_HEADING_ID);
  });

  // 2. NEGATIVE — a perturbed recorded field makes the diff FAIL loudly. The
  //    invalid-nav vector is a reject with a non-empty diagnostic-kind SET and a
  //    data-table|key-value fallback fact (AC).
  it('invalid-nav is a reject vector with a non-empty diagnostic-kind set + fallback fact', () => {
    const obs = expected['invalid-nav'] as any;
    expect(obs.verdict).toBe('reject');
    expect(Array.isArray(obs.diagnosticKinds)).toBe(true);
    expect(obs.diagnosticKinds.length).toBeGreaterThan(0);
    expect(obs.diagnosticKinds).toContain('unknown-component');
    expect(['data-table', 'key-value']).toContain(obs.accessibility.fallback.kind);
  });

  it('the diff FAILS loudly when a recorded diagnostic kind is dropped', () => {
    const perturbed = JSON.parse(JSON.stringify(expected['invalid-nav']));
    perturbed.diagnosticKinds = perturbed.diagnosticKinds.filter((k: string) => k !== 'unknown-component');
    // the derived observation still carries the dropped kind, so the diff must throw.
    expect(() => expect(derived['invalid-nav']).toEqual(perturbed)).toThrow();
  });

  it('the diff FAILS loudly when a recorded accessibility role fact is altered', () => {
    const perturbed = JSON.parse(JSON.stringify(expected['nav-surface']));
    perturbed.accessibility.outline.entryRole = 'menuitem'; // recorded value is "button"
    expect(() => expect(derived['nav-surface']).toEqual(perturbed)).toThrow();
  });

  // 3. SEMANTIC-ONLY — no half and no derived observation may carry a DOM literal
  //    or pixel value (§10 / C12).
  it('semantic only — no .expected.json half contains DOM markup / selectors / pixels', () => {
    for (const v of VECTORS) {
      const hit = findDomLiteral(expected[v]);
      expect(hit, `fixtures/${v}.expected.json ${hit ? `@ ${hit.path}: ${hit.why} (${hit.value})` : ''}`).toBeNull();
    }
  });

  it('semantic only — no re-derived observation contains DOM markup / selectors / pixels', () => {
    for (const v of VECTORS) {
      const hit = findDomLiteral(derived[v]);
      expect(hit, `derived ${v} ${hit ? `@ ${hit.path}: ${hit.why} (${hit.value})` : ''}`).toBeNull();
    }
  });

  it('a planted DOM literal is caught by the never-literal guard (guard is real)', () => {
    // proves findDomLiteral is not a no-op: an outerHTML string is rejected.
    const dirty = { accessibility: { outline: { markup: '<sf-outline role="tree"></sf-outline>' } } };
    const hit = findDomLiteral(dirty);
    expect(hit).not.toBeNull();
  });
});
