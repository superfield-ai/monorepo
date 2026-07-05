// examples/markdown-editor/tests/flagship.ts
// The markdown-editor PRODUCT's flagship eval, composed from the testkit fabric-
// testing library (architecture §1.1/§1.3). Runnable directly via `npm run eval`
// (package.json -> bun examples/markdown-editor/tests/flagship.ts); the vitest
// wrapper that asserts on it is flagship.test.ts in this directory.
//
// Drives the flagship scenario (protocol §10, WP §10.3) deterministically:
//   1. Boot the authoritative server (import { start } from ../../../server/index),
//      which serves /fabric + /fixtures and holds shared session state seeded from
//      examples/markdown-editor/tests/fixtures/baseline.json + seed.json.
//   2. Launch the long-lived harness (Playwright) and open TWO actors A, B as
//      separate browser contexts bound to the SAME session (shared state flows A<->B).
//   3. GENERATE (deterministic, no model call needed to RUN): actor A injects
//      examples/markdown-editor/tests/fixtures/nav-surface.json as a server spec-op
//      (its "add a document navigation surface" step). The full nav spec is the
//      payload (protocol §8.1).
//   4. Run the executed cross-actor COMPLETENESS journeys (the backbone, C8).
//   5. Grade QUALITY separately (heuristics + adversarial judge; ranking only).
//   6. Run the FORCED-FAILURE variant: an invalid nav spec must
//      validate -> repair -> data-table fallback, never blank-box (C9).
//   7. Assemble the two-axis report, pretty-print it, write artifacts/ (report.json
//      + screenshots), and EXIT NON-ZERO if the primary completeness gate fails
//      (or if graceful degradation is broken).
//
// Constraints self-verified here: C8 (every completeness verdict is an executed
// cross-actor assertion; exit-0 != tested), C9 (forced-failure degradation path),
// plus it wires C3/C4/C5 gates and C13 (same fabric) by reusing the shared seams.

import { mkdir, writeFile, readFile } from 'node:fs/promises';
import { pathToFileURL, fileURLToPath } from 'node:url';

// This product scenario is composed from the testkit fabric-testing library
// (architecture §1.1/§1.3). testkit/ is the framework's reusable test engine; this file
// is the markdown-editor PRODUCT's flagship eval that imports it.
import { runGates, loadDeps } from '../../../testkit/gates';
import {
  navAdded,
  bindsReal,
  propagated,
  bOperates,
  propagatesBack,
  degrades,
  waitForOutline,
  pollUntil,
  readNav,
  _inPage,
} from '../../../testkit/journeys';
import { runHeuristics } from '../../../testkit/heuristics';
import { runJudge } from '../../../testkit/judge';
import { makeCompleteness, makeQuality, assembleReport, printReport, writeReport } from '../../../testkit/report';

const SESSION = 'flagship';
const TASK =
  'Add a document navigation surface to the collaborative Markdown editor. A second ' +
  'actor must see it via shared session state and operate it (select a heading; the ' +
  'editor navigates), with the resulting nav state propagating back to the first actor.';
const TARGET_TEXT = 'Overview'; // seed d1 heading h2 (the wire example resolves here)
const TARGET_HEADING_ID = 'h2';
// a11y keyboard-operability fixture (this example's seed): focusing 'Goals' (h3) and
// pressing Enter must move the shared cursor to that heading. Supplied to the shared
// testkit heuristics as an EXAMPLE param (the library carries no such content literal).
const A11Y_FOCUS_TEXT = 'Goals';
const A11Y_FOCUS_HEADING_ID = 'h3';

const ARTIFACTS = new URL('../../../artifacts/', import.meta.url);

async function loadJson(rel: string) {
  return JSON.parse(await readFile(new URL(rel, import.meta.url), 'utf8'));
}

function resolveBaseUrl(server: any): string {
  if (!server) throw new Error('server start() returned nothing');
  if (server.url) return server.url;
  if (server.baseUrl) return server.baseUrl;
  if (server.port) return `http://127.0.0.1:${server.port}`;
  const addr = server.address?.();
  if (addr && addr.port) return `http://127.0.0.1:${addr.port}`;
  throw new Error('could not resolve baseUrl from server start() result');
}

async function closeServer(server: any) {
  try {
    if (server?.close) return await server.close();
    if (server?.stop) return await server.stop();
    if (server?.server?.close) return await new Promise((r) => server.server.close(r));
  } catch (err: any) {
    console.warn(`[flagship] server close warning: ${err?.message ?? err}`);
  }
}

async function writeScreenshot(id: string, capture: any) {
  const shot = capture?.screenshot;
  if (!shot) return null;
  const buf = Buffer.isBuffer(shot) ? shot : Buffer.from(shot?.data ?? shot);
  const path = new URL(`${id}.png`, ARTIFACTS);
  await writeFile(path, buf);
  return path;
}

async function waitForBody(actor: any) {
  // ensure the actor has joined + rendered baseline before A mutates the spec
  await pollUntil(async () => {
    const ready = await actor
      .eval(() => !!(document && document.body && document.body.innerText.trim().length > 0))
      .catch(() => null);
    return ready ? true : null;
  });
}

async function main() {
  // --- load specs / seed / validator deps ---
  // The forced-failure spec is a COMMITTED golden-vector spec half
  // (fixtures/invalid-nav.json), not an inline mutation: it is the input half of the
  // reject conformance vector recorded in fixtures/invalid-nav.expected.json (§10),
  // so the flagship degradation path and the conformance-vector diff exercise the
  // exact same spec.
  const [navSpec, baseSpec, invalidSpec, seed, deps] = await Promise.all([
    loadJson('./fixtures/nav-surface.json'),
    loadJson('./fixtures/baseline.json'),
    loadJson('./fixtures/invalid-nav.json'),
    loadJson('./fixtures/seed.json'),
    loadDeps(),
  ]);

  // Guard: the flagship PROVES that injecting nav-surface mutates the baseline. If the
  // baseline already equals nav-surface (e.g. a `bun run studio` publish overwrote it —
  // publishing defaults to `baseline`), the injected spec is identical and the runtime
  // correctly memoizes it (C10), so no re-mount happens and `injectSpec` would hang for
  // the full timeout with an opaque error. Fail LOUD and actionable instead.
  if (JSON.stringify(baseSpec) === JSON.stringify(navSpec)) {
    throw new Error(
      'baseline.json is identical to nav-surface.json — the flagship inject would be a ' +
        'no-op (the runtime memoizes identical specs, C10). A studio publish likely ' +
        'overwrote the baseline. Restore it:\n' +
        '  git checkout -- examples/markdown-editor/tests/fixtures/baseline.json',
    );
  }

  const activeDocId = seed?.nav?.docId ?? 'd1';
  const activeDoc = (seed.documents || []).find((d: any) => d.id === activeDocId) ?? seed.documents[0];
  const expectedHeadings = (activeDoc?.headings || []).map((h: any) => h.text);

  // forced-failure spec (loaded above from fixtures/invalid-nav.json): an unknown
  // component ("spaceship") bound to REAL data (Document.headings) => validate ->
  // repair fails -> polymorphic data-table fallback (C9). Genuinely invalid (the
  // component is not in the schema enum) so the degradation path is exercised.

  // --- boot server + harness ---
  const { start } = await import('../../../server/index');
  const { Harness } = await import('../../../testkit/harness');

  await mkdir(ARTIFACTS, { recursive: true });

  const server = await start({
    port: Number(process.env.PORT) || 0,
    // The active project is this example: tests/ -> ../ is examples/markdown-editor.
    projectDir: fileURLToPath(new URL('../', import.meta.url)),
  });
  const baseUrl = resolveBaseUrl(server);
  console.log(`[flagship] server up at ${baseUrl}`);

  const harness = await Harness.launch({ baseUrl });
  let exitCode = 0;

  try {
    // --- two actors, one shared session ---
    const actorA = await harness.openActor({ session: SESSION, actor: 'A', role: 'editor' });
    const actorB = await harness.openActor({ session: SESSION, actor: 'B', role: 'editor' });
    await Promise.all([waitForBody(actorA), waitForBody(actorB)]);

    // --- GENERATE: A adds the nav surface via spec-op (deterministic) ---
    const t0 = Date.now();
    await actorA.injectSpec(navSpec);
    const probeA = await waitForOutline(actorA);
    const renderMs = Date.now() - t0;

    // --- PROPAGATE: B receives it through shared state (B never injected it) ---
    const probeB = await waitForOutline(actorB);

    const captureA = await actorA.capture();

    // --- COMPLETENESS: executed cross-actor journeys (C8) ---
    const cNavAdded = navAdded(probeA);
    const cBindsReal = bindsReal(probeA, expectedHeadings);
    const cPropagated = propagated(probeB, expectedHeadings, { bInjectedSpec: false });
    const cBOperates = await bOperates(actorB, { targetText: TARGET_TEXT, expectedHeadingId: TARGET_HEADING_ID });
    const cBack = await propagatesBack(actorA, { expectedHeadingId: TARGET_HEADING_ID, targetText: TARGET_TEXT });
    const primaryCriteria = [cNavAdded, cBindsReal, cPropagated, cBOperates, cBack].map((c) => ({
      id: c.id,
      pass: c.pass,
      evidence: c.evidence,
    }));

    const primaryVariant = { id: 'nav-surface', spec: navSpec, capture: captureA, probe: probeA, renderMs };

    // --- gates + quality for the primary variant ---
    const primaryGates = await runGates(primaryVariant, deps);
    // Build this example's EXAMPLE-AGNOSTIC a11y descriptor from its own outline probe:
    // the interactive region + focusable entries + an executed-keyboard fixture. The
    // shared heuristics grade this without knowing the markdown-editor's vocabulary.
    const a11yDescriptor = {
      region: { role: probeA.outline?.role ?? null, label: probeA.outline?.label ?? null },
      nameHint: 'outline',
      entries: (probeA.outline?.entries || []).map((e: any) => ({
        text: e.text,
        role: e.role,
        focusable: e.focusable,
      })),
      keyboard: {
        focusFn: _inPage.inPageFocusEntry,
        focusText: A11Y_FOCUS_TEXT,
        readNav,
        expectActive: A11Y_FOCUS_HEADING_ID,
        expectDomActive: A11Y_FOCUS_TEXT,
      },
    };
    const primaryHeur = await runHeuristics(primaryVariant, {
      actor: actorA,
      probe: probeA,
      a11y: a11yDescriptor,
    });
    // The judge runs a local agent CLI that READS the screenshot file, so it must
    // exist on disk before judging (keyless: claude OAuth / opencode free model).
    const primaryShotUrl = await writeScreenshot('nav-surface', captureA);
    const primaryJudge = await runJudge(primaryVariant, {
      task: TASK,
      screenshotPath: primaryShotUrl ? fileURLToPath(primaryShotUrl) : undefined,
    });

    const primaryReport = {
      id: 'nav-surface',
      completeness: makeCompleteness({ gates: primaryGates, criteria: primaryCriteria }),
      quality: makeQuality({ heuristics: primaryHeur, judge: primaryJudge }),
    };

    // --- FORCED-FAILURE variant: graceful degradation (C9) ---
    const actorC = await harness.openActor({ session: `${SESSION}-ff`, actor: 'C', role: 'editor' });
    await waitForBody(actorC);
    const deg = await degrades(actorC, invalidSpec, deps);
    const ffVariant = { id: 'forced-failure', spec: invalidSpec, capture: deg.capture };
    const ffGates = await runGates(ffVariant, deps); // expected to FAIL (catches the bad spec)
    const ffHeur = await runHeuristics(ffVariant, {});
    const ffReport = {
      id: 'forced-failure',
      completeness: makeCompleteness({
        gates: ffGates,
        criteria: [{ id: deg.id, pass: deg.pass, evidence: deg.evidence }],
      }),
      quality: makeQuality({ heuristics: ffHeur }),
    };

    // --- assemble + emit ---
    const report = assembleReport({ task: TASK, variants: [primaryReport, ffReport] });
    printReport(report);

    // nav-surface.png was already written before judging (above).
    await writeScreenshot('forced-failure', deg.capture);
    const reportPath = await writeReport(report, ARTIFACTS);
    console.log(`[flagship] wrote ${reportPath}`);

    // --- verdict / exit (C8: completeness GATES; quality only ranks) ---
    const primaryGateFail = primaryReport.completeness.gate !== 'pass';
    const degradationBroken = deg.pass !== true;
    exitCode = primaryGateFail || degradationBroken ? 1 : 0;

    if (primaryGateFail) {
      console.error('[flagship] FAIL — primary variant completeness gate did not pass.');
    }
    if (degradationBroken) {
      console.error('[flagship] FAIL — forced-failure variant did not degrade gracefully (C9).');
    }
    if (exitCode === 0) {
      console.log('[flagship] PASS — completeness gate held; degradation graceful. Quality ranked.');
    }
    // Return the assembled report alongside the exit code so test harnesses
    // (test/flagship.e2e.test.ts) can assert on the executed evidence directly.
    return { exitCode, report };
  } finally {
    await harness.close().catch((e: any) => console.warn(`[flagship] harness close warning: ${e?.message ?? e}`));
    await closeServer(server);
  }
}

// Only auto-run (and process.exit) when invoked directly as the entrypoint, so
// `import main from './flagship'` in tests does NOT kill the test process.
if (import.meta.url === pathToFileURL(process.argv[1] || '').href) {
  main()
    .then(({ exitCode }) => process.exit(exitCode))
    .catch((err) => {
      // loud failure (never a silent exit-0): missing seams, crashes, etc.
      console.error('[flagship] fatal error:');
      console.error(err?.stack ?? err);
      process.exit(1);
    });
}

export default main;
