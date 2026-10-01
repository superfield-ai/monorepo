// test/conformance-runner.test.ts
// Executed CI coverage for the STANDALONE transport-level conformance runner
// (vamp/conformance-runner.ts, docs/protocol.md §10). Runs in the required
// `test` job's `bunx vitest run` (passWithNoTests:false makes an uncollected suite
// red — invariant #2), so a green here is real evidence the runner executed.
//
// Five behaviours, matching the issue #23 acceptance criteria:
//   1. HAPPY PATH  — the runner, pointed at the real booted server + reference client
//      over /ws and the golden-vector directory, exits 0 and reports
//      vectorsExecuted > 0 with every vector conformant.
//   2. NONCONFORMING — a deliberately wrong observation makes the runner exit
//      non-zero and name the failed §10 assertion class in the per-vector report.
//   3. ZERO VECTORS — an empty / missing vector directory is a non-zero exit and a
//      `zero-vectors` reason, never a silent green (loud-fail).
//   4. SEMANTIC-NOT-LITERAL — the reference client still passes a vector after a
//      presentation-only DOM change, proving grading is semantic (§10) not DOM-literal.
//   5. IMPORT BOUNDARY — a static walk of the runner's imports fails on any `fabric/`
//      or client-under-test specifier (the language-neutrality guarantee).
//
// LOUD-SKIP (test-coverage policy): the reference-client cases boot a REAL server +
// headless-Chromium harness in beforeAll; if either is unavailable the hook throws
// and the cases FAIL — a missing runtime resource can never produce a false green.

import http from 'node:http';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { WebSocketServer } from 'ws';

import { start } from '../server/index';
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
  loadVectors,
  parseArgs,
  type ConformanceClient,
  type Vector,
} from '../vamp/conformance-runner';

const FIXTURES_DIR = fileURLToPath(new URL('../examples/markdown-editor/tests/fixtures', import.meta.url));
const RUNNER_SRC = fileURLToPath(new URL('../vamp/conformance-runner.ts', import.meta.url));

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

// ---------------------------------------------------------------------------
// A tiny in-memory ConformanceClient: returns a canned observation per vector
// name. Used for the offline (no-browser) failure cases so the loud-fail paths
// run fast and deterministically without a runtime resource.
// ---------------------------------------------------------------------------
function cannedClient(byName: Record<string, SemanticObservation>): ConformanceClient {
  return { observe: (v: Vector) => byName[v.name] };
}

// ===========================================================================
// Reference-client cases — REAL server + headless-Chromium client over /ws.
// ===========================================================================
describe('conformance runner — reference client over /ws (§10)', () => {
  let server: any;
  let harness: any;
  let baselineActor: any;
  const derived: Record<string, SemanticObservation> = {};
  let deps: any;
  let baseSpec: any;
  let baseline_expected: any;

  beforeAll(async () => {
    const [_baseSpec, navSpec, invalidSpec, seed, _deps] = await Promise.all([
      loadJson('baseline.json'),
      loadJson('nav-surface.json'),
      loadJson('invalid-nav.json'),
      loadJson('seed.json'),
      loadDeps(),
    ]);
    baseSpec = _baseSpec;
    deps = _deps;
    baseline_expected = await loadJson('baseline.expected.json');
    // The nav-surface vector's normative `journey` (VECTOR-FORMAT §2.5) drives the
    // cross-actor step: which entry B operates and the value its op must yield. The
    // module constants are only fallbacks when a vector omits the field.
    const navExpected = await loadJson('nav-surface.expected.json');
    const navJourney = navExpected?.propagation?.journey ?? {};
    const targetEntryIndex: number = navJourney.targetEntryIndex ?? 1;
    const targetText: string = navJourney.targetEntryText ?? TARGET_TEXT;
    const expectedValue: string = navJourney.expectedValue ?? TARGET_HEADING_ID;

    const validate = (spec: any) => deps.validateSpec(spec, { schema: deps.schema, registry: deps.registry });
    const activeDocId = seed?.nav?.docId ?? 'd1';
    const activeDoc = (seed.documents || []).find((d: any) => d.id === activeDocId) ?? seed.documents[0];
    const expectedHeadings = (activeDoc?.headings || []).map((h: any) => h.text);

    server = await start({
      port: Number(process.env.PORT) || 0,
      projectDir: fileURLToPath(new URL('../examples/markdown-editor', import.meta.url)),
    });
    harness = await Harness.launch({ baseUrl: resolveBaseUrl(server) });

    // baseline: default render, single actor (accept, no nav surface).
    baselineActor = await harness.openActor({ session: 'cr-baseline', actor: 'A', role: 'editor' });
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
    const A = await harness.openActor({ session: 'cr-nav', actor: 'A', role: 'editor' });
    const B = await harness.openActor({ session: 'cr-nav', actor: 'B', role: 'editor' });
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
    const C = await harness.openActor({ session: 'cr-ff', actor: 'C', role: 'editor' });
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

  // AC1 — happy path: real server + reference client, exit 0, vectorsExecuted > 0.
  it('grades the reference client conformant over the golden vectors (exit 0, >0 vectors)', async () => {
    const client = cannedClient(derived);
    const report = await runConformance({ vectorDir: FIXTURES_DIR, client });
    expect(report.ok).toBe(true);
    expect(report.vectorsExecuted).toBeGreaterThan(0);
    expect(report.reason).toBeUndefined();
    expect(report.vectors.map((v) => v.name).sort()).toEqual(['baseline', 'invalid-nav', 'nav-surface']);
    for (const v of report.vectors) expect(v.pass, `${v.name} failedClasses=${v.failedClasses}`).toBe(true);
  });

  it('runCli exits 0 against the reference client + golden vectors (AC: exit code)', async () => {
    const lines: string[] = [];
    const { code, report } = await runCli(['--vectors', FIXTURES_DIR], {
      client: cannedClient(derived),
      log: () => {},
      out: (s) => lines.push(s),
    });
    expect(code).toBe(0);
    expect(report.vectorsExecuted).toBeGreaterThan(0);
    // the machine-readable report is emitted on stdout.
    expect(JSON.parse(lines[0]).ok).toBe(true);
  });

  // AC4 — semantic, not DOM-literal: a presentation-only DOM change must NOT flip
  // the grade. We mutate the baseline client's DOM (decorative markup + restyle),
  // re-derive its observation, and confirm it still grades conformant.
  it('the reference client still passes after a presentation-only DOM change (semantic, not literal)', async () => {
    // Apply a purely presentational mutation to the already-conformant baseline client.
    const injectedMarker = await baselineActor.eval(() => {
      const el = document.createElement('div');
      el.id = 'cr-decoration';
      el.setAttribute('style', 'color: hotpink; font-size: 42px;');
      el.textContent = '✨ decorative only ✨';
      document.body.appendChild(el);
      document.body.style.background = 'papayawhip';
      return document.getElementById('cr-decoration') !== null;
    });
    expect(injectedMarker).toBe(true); // the DOM really changed.

    const validate = (spec: any) => deps.validateSpec(spec, { schema: deps.schema, registry: deps.registry });
    const mutatedProbe = await probeActor(baselineActor);
    const mutatedCap = await baselineActor.capture();
    const observedAfter = deriveSemanticObservation({
      spec: baseSpec,
      validation: validate(baseSpec),
      probe: mutatedProbe,
      runtimeDiagnostics: (mutatedCap as any)?.diagnostics,
      journeys: null,
    });

    // The semantic observation is unchanged by the presentational mutation …
    expect(observedAfter).toEqual(baseline_expected);
    // … so the runner still grades the client conformant on the baseline vector.
    const report = await runConformance({
      vectorDir: FIXTURES_DIR,
      client: cannedClient({ ...derived, baseline: observedAfter }),
    });
    expect(report.ok).toBe(true);
    expect(report.vectors.find((v) => v.name === 'baseline')!.pass).toBe(true);
  });
});

// ===========================================================================
// Offline loud-fail + boundary cases — no browser, fully deterministic.
// ===========================================================================
describe('conformance runner — loud-fail + boundary (§10, no false green)', () => {
  let expectedHalves: Record<string, SemanticObservation>;

  beforeAll(async () => {
    expectedHalves = {
      baseline: await loadJson('baseline.expected.json'),
      'nav-surface': await loadJson('nav-surface.expected.json'),
      'invalid-nav': await loadJson('invalid-nav.expected.json'),
    };
  });

  // AC2 — a nonconforming observation fails loudly and names the §10 class.
  it('exits non-zero and names the failed §10 class for a nonconforming client', async () => {
    // Perturb the baseline verdict (class a) and drop invalid-nav's unknown-component
    // diagnostic kind (class b) — two different assertion classes fail.
    const wrong: Record<string, SemanticObservation> = JSON.parse(JSON.stringify(expectedHalves));
    (wrong.baseline as any).verdict = 'reject';
    (wrong['invalid-nav'] as any).diagnosticKinds = (wrong['invalid-nav'].diagnosticKinds || []).filter(
      (k: string) => k !== 'unknown-component',
    );

    const report = await runConformance({ vectorDir: FIXTURES_DIR, client: cannedClient(wrong) });
    expect(report.ok).toBe(false);
    expect(report.reason).toBe('graded-failure');

    const baseline = report.vectors.find((v) => v.name === 'baseline')!;
    expect(baseline.pass).toBe(false);
    expect(baseline.failedClasses).toContain('a'); // accept/reject verdict class named.

    const invalid = report.vectors.find((v) => v.name === 'invalid-nav')!;
    expect(invalid.pass).toBe(false);
    expect(invalid.failedClasses).toContain('b'); // diagnostic-kind class named.

    // runCli surfaces the same as a non-zero exit code.
    const { code } = await runCli(['--vectors', FIXTURES_DIR], {
      client: cannedClient(wrong),
      log: () => {},
      out: () => {},
    });
    expect(code).toBe(1);
  });

  // A client that leaks a DOM literal into a semantic field fails the never-literal
  // guard (§10 / C12) even if every graded field value matches.
  it('fails a client whose observation carries a DOM literal (never-literal, §10/C12)', async () => {
    const dirty: Record<string, SemanticObservation> = JSON.parse(JSON.stringify(expectedHalves));
    (dirty.baseline as any).accessibility.outline.markup = '<sf-outline role="tree"></sf-outline>';
    const report = await runConformance({ vectorDir: FIXTURES_DIR, client: cannedClient(dirty) });
    expect(report.ok).toBe(false);
    const baseline = report.vectors.find((v) => v.name === 'baseline')!;
    expect(baseline.pass).toBe(false);
    expect(baseline.domLiteral).toBeTruthy();
  });

  // AC3 — an empty / missing vector directory is a loud non-zero exit.
  it('exits non-zero on an empty vector directory (loud-fail, never silent green)', async () => {
    const empty = await mkdtemp(join(tmpdir(), 'cr-empty-'));
    try {
      const vectors = await loadVectors(empty);
      expect(vectors).toEqual([]);
      const report = await runConformance({ vectorDir: empty, client: cannedClient({}) });
      expect(report.ok).toBe(false);
      expect(report.vectorsExecuted).toBe(0);
      expect(report.reason).toBe('zero-vectors');

      const { code } = await runCli(['--vectors', empty], { client: cannedClient({}), log: () => {}, out: () => {} });
      expect(code).toBe(1);
    } finally {
      await rm(empty, { recursive: true, force: true });
    }
  });

  it('exits non-zero on a missing vector directory', async () => {
    const report = await runConformance({
      vectorDir: join(tmpdir(), 'cr-does-not-exist-xyz'),
      client: cannedClient({}),
    });
    expect(report.ok).toBe(false);
    expect(report.reason).toBe('zero-vectors');
  });

  it('parseArgs captures --endpoint alongside --vectors', () => {
    const args = parseArgs(['--vectors', FIXTURES_DIR, '--endpoint', 'ws://127.0.0.1:9/ws']);
    expect(args.endpoint).toBe('ws://127.0.0.1:9/ws');
    expect(args.vectorDir).toBe(FIXTURES_DIR);
  });

  // AC5 — the runner imports nothing from fabric/ or the client under test.
  it('imports nothing from fabric/ or a client-under-test (dependency boundary)', async () => {
    const src = await readFile(RUNNER_SRC, 'utf8');
    // Statically extract every `import ... from '<spec>'` specifier in the runner.
    const specifiers: string[] = [];
    const re = /import\s+(?:type\s+)?[^;]*?\s+from\s+['"]([^'"]+)['"]/g;
    let m: RegExpExecArray | null;
    while ((m = re.exec(src)) !== null) specifiers.push(m[1]);

    expect(specifiers.length).toBeGreaterThan(0); // sanity: we actually parsed imports.

    for (const spec of specifiers) {
      expect(spec, `runner statically imports a fabric/ specifier: ${spec}`).not.toMatch(/(^|\/)fabric\//);
      expect(spec, `runner statically imports a client-under-test specifier: ${spec}`).not.toMatch(
        /consumer|\/client\b/i,
      );
    }
    // Whitelist: only node builtins + the shared vamp grading/observation seam.
    const allowed = /^(node:|\.\/(grading|observation))/;
    for (const spec of specifiers) {
      expect(spec, `unexpected runner import specifier: ${spec}`).toMatch(allowed);
    }
  });
});

// ===========================================================================
// --endpoint dispatch (vamp/clients/ws-endpoint-client.ts, issue #72).
//
// A minimal fake Chord server (real `ws` WebSocketServer + a real HTTP
// listener for /chord/validate, using the REFERENCE validator so its
// verdicts are genuine, not hand-picked) proves the runner's `--endpoint`
// flag really dispatches the built-in WS client and drives a real /ws round
// trip + a real HTTP call — fast and deterministic, without needing the
// compiled chord-server-rs binary (that full cross-language proof lives in
// test/chord-server-rs-conformance.test.ts).
// ===========================================================================
describe('--endpoint dispatch (vamp/clients/ws-endpoint-client.ts)', () => {
  const VERDICT_VECTORS_DIR = fileURLToPath(new URL('../chord/conformance/vectors/verdict', import.meta.url));

  function startFakeChordServer(): Promise<{ wsUrl: string; close: () => Promise<void> }> {
    return new Promise((resolveServer) => {
      const httpServer = http.createServer((req, res) => {
        if (req.method === 'POST' && req.url === '/chord/validate') {
          let body = '';
          req.on('data', (chunk) => (body += chunk));
          req.on('end', async () => {
            const spec = JSON.parse(body || '{}');
            const deps = await loadDeps();
            const validation = deps.validateSpec(spec, { schema: deps.schema, registry: deps.registry });
            const kinds = [...new Set(validation.diagnostics.map((d: any) => d.kind))].sort();
            res.writeHead(200, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ verdict: validation.ok ? 'accept' : 'reject', diagnosticKinds: kinds }));
          });
          return;
        }
        res.writeHead(404);
        res.end();
      });
      const wss = new WebSocketServer({ server: httpServer, path: '/ws' });
      wss.on('connection', (ws) => {
        ws.on('message', (data: any) => {
          const msg = JSON.parse(data.toString());
          const state = (spec: any) => ({
            t: 'state',
            session: msg.session,
            spec,
            documents: [],
            nav: { docId: null, headingId: null },
            presence: msg.actor ? [msg.actor] : [],
            variants: [],
            grades: [],
            summary: null,
            tasks: [],
          });
          if (msg.t === 'join') ws.send(JSON.stringify(state({})));
          else if (msg.t === 'spec-op') ws.send(JSON.stringify(state(msg.spec)));
        });
      });
      httpServer.listen(0, '127.0.0.1', () => {
        const port = (httpServer.address() as any).port;
        resolveServer({
          wsUrl: `ws://127.0.0.1:${port}/ws`,
          close: () => new Promise((res) => wss.close(() => httpServer.close(() => res()))),
        });
      });
    });
  }

  let fake: { wsUrl: string; close: () => Promise<void> };

  beforeAll(async () => {
    fake = await startFakeChordServer();
  });

  afterAll(async () => {
    await fake?.close();
  });

  it('grades the verdict-level vector profile over a real /ws + /chord/validate round trip', async () => {
    const { code, report } = await runCli(['--vectors', VERDICT_VECTORS_DIR, '--endpoint', fake.wsUrl], {
      log: () => {},
      out: () => {},
    });
    expect(report.vectorsExecuted).toBeGreaterThan(0);
    expect(report.ok, `failed vectors: ${JSON.stringify(report.vectors.filter((v) => !v.pass))}`).toBe(true);
    expect(code).toBe(0);
  });

  it('an unreachable --endpoint fails loudly with reason client-error (no silent green)', async () => {
    const { code, report } = await runCli(['--vectors', VERDICT_VECTORS_DIR, '--endpoint', 'ws://127.0.0.1:9/ws'], {
      log: () => {},
      out: () => {},
    });
    expect(code).toBe(1);
    expect(report.ok).toBe(false);
    expect(report.reason).toBe('client-error');
  });

  it('--endpoint with neither --client nor a live client dependency still requires one of them', async () => {
    const lines: string[] = [];
    const { code, report } = await runCli(['--vectors', VERDICT_VECTORS_DIR], {
      log: (s) => lines.push(s),
      out: () => {},
    });
    expect(code).toBe(1);
    expect(report.reason).toBe('client-error');
    expect(lines.join('\n')).toMatch(/--client|--endpoint/);
  });
});
