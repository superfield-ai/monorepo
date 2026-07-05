// examples/operator-console/tests/flagship.ts
//
// The Operator Console PRODUCT's flagship eval (PRD §2; constraint C13 — the console
// is an application delivered over the protocol and held to the SAME standard as
// everything it grades). Composed from the testkit fabric-testing library, reused
// UNCHANGED (testkit/gates, testkit/heuristics, testkit/judge, testkit/report, and
// testkit/journeys `degrades`); the console-specific completeness journeys live
// beside this file in ./journeys.ts. Runnable directly via `bun run eval:console`
// (package.json -> bun examples/operator-console/tests/flagship.ts); the vitest
// wrapper that asserts on it is ./flagship.test.ts.
//
// Drives the flagship scenario deterministically (SF_LLM_PROVIDER=off keeps the
// adversarial judge off; heuristic ranking is asserted instead):
//   1. Boot the authoritative server with projectDir=examples/operator-console, so it
//      serves /fabric + /fixtures and seeds the shared session from this example's
//      tests/fixtures/baseline.json (a minimal console shell) + seed.json (the
//      in-memory Task/Variant/Grade data backing the session.* binds).
//   2. Launch the harness (headless Chromium) and open TWO operators A, B as separate
//      browser contexts bound to the SAME session (shared state flows A<->B).
//   3. GENERATE (deterministic): operator A injects console.json as a spec-op — the
//      full Operator Console. The runtime binds session.variants/grades/summary to the
//      REAL seeded data (C4).
//   4. Run the executed cross-actor COMPLETENESS journeys (the backbone, C8): the
//      console renders bound to seeded Variant rows; B (a second actor) OBSERVES it
//      via shared broadcast without ever injecting the spec, then OPERATES it (clicks
//      a variant row -> the shared operator cursor moves) with the change round-tripping
//      back to A.
//   5. Grade QUALITY separately (heuristics; judge off => degraded, ranking only).
//   6. Run the FORCED-FAILURE variant: an invalid console spec must validate -> repair
//      -> polymorphic data-table fallback, never blank-box (C9).
//   7. Assemble the two-axis report, write artifacts to the NAMESPACED
//      artifacts/operator-console/ dir (report.json + screenshots), and EXIT NON-ZERO
//      if the primary completeness gate fails (or if graceful degradation is broken).
//
// C13 (no-bypass) is honoured by CONSTRUCTION: the scenario lives entirely under
// examples/ and drives console.json through the SAME fabric runtime, validator, and
// design-system primitives as every generated application — it edits no fabric/ spec
// vocabulary or schema.

import { mkdir, writeFile, readFile } from 'node:fs/promises';
import { pathToFileURL, fileURLToPath } from 'node:url';

import { runGates, loadDeps } from '../../../testkit/gates';
import { degrades } from '../../../testkit/journeys';
import { runHeuristics } from '../../../testkit/heuristics';
import { runJudge } from '../../../testkit/judge';
import { makeCompleteness, makeQuality, assembleReport, printReport, writeReport } from '../../../testkit/report';

import {
  consoleProbe,
  waitForConsole,
  consoleRendered,
  bindsVariants,
  gradesBound,
  propagated,
  bOperates,
  propagatesBack,
  consoleA11yDescriptor,
  pollUntil,
} from './journeys';

const SESSION = 'flagship-console';
const TASK =
  'Boot the Operator Console over the protocol and prove it end to end: an operator ' +
  'injects the console spec; it renders bound to real seeded Task/Variant/Grade data; a ' +
  'second operator observes it through shared session state and operates it (selects a ' +
  'variant), with the selection propagating back — and an invalid console spec degrades ' +
  'gracefully to the polymorphic data-table fallback (never blank).';

// Namespaced artifacts subdir (dev-scout #31 decision): distinct from the markdown-
// editor's artifacts/report.json so the two flagships never clobber each other.
const ARTIFACTS = new URL('../../../artifacts/operator-console/', import.meta.url);

async function loadJson(rel: string) {
  return JSON.parse(await readFile(new URL(rel, import.meta.url), 'utf8'));
}

function resolveBaseUrl(server: any): string {
  if (!server) throw new Error('server start() returned nothing');
  if (server.url) return server.url;
  if (server.baseUrl) return server.baseUrl;
  if (server.port) return `http://127.0.0.1:${server.port}`;
  throw new Error('could not resolve baseUrl from server start() result');
}

async function closeServer(server: any) {
  try {
    if (server?.close) return await server.close();
    if (server?.stop) return await server.stop();
  } catch (err: any) {
    console.warn(`[flagship:console] server close warning: ${err?.message ?? err}`);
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
  await pollUntil(async () => {
    const ready = await actor
      .eval(() => !!(document && document.body && document.body.innerText.trim().length > 0))
      .catch(() => null);
    return ready ? true : null;
  });
}

/**
 * The exit-code contract (C8): a scenario EXITS NON-ZERO iff the primary variant's
 * completeness gate did not hold OR graceful degradation was broken. Quality NEVER
 * affects the exit code (it ranks only). Exported so the vitest wrapper can assert
 * the contract on a forced-failure report without a second browser run.
 */
export function exitCodeForReport(report: any): number {
  const primary = (report?.variants || []).find((v: any) => v.id === 'console');
  const ff = (report?.variants || []).find((v: any) => v.id === 'forced-failure');
  const primaryGateFail = primary?.completeness?.gate !== 'pass';
  const degCrit = (ff?.completeness?.criteria || []).find((c: any) => c.id === 'degrades');
  const degradationBroken = degCrit?.pass !== true;
  return primaryGateFail || degradationBroken ? 1 : 0;
}

async function main() {
  // --- load specs / seed / validator deps ---
  const [consoleSpec, baseSpec, seed, deps] = await Promise.all([
    loadJson('./fixtures/console.json'),
    loadJson('./fixtures/baseline.json'),
    loadJson('./fixtures/seed.json'),
    loadDeps(),
  ]);

  // Guard: the flagship PROVES that injecting console.json mutates the baseline shell.
  // If the baseline already equals console.json the injected spec is identical and the
  // runtime correctly memoizes it (C10), so no re-mount happens and the wait would hang.
  // Fail LOUD and actionable instead of timing out opaquely.
  if (JSON.stringify(baseSpec) === JSON.stringify(consoleSpec)) {
    throw new Error(
      'baseline.json is identical to console.json — the flagship inject would be a no-op ' +
        '(the runtime memoizes identical specs, C10). Restore the minimal shell:\n' +
        '  git checkout -- examples/operator-console/tests/fixtures/baseline.json',
    );
  }

  const expectedNames: string[] = (seed.variants || []).map((v: any) => v.name);
  const expectedGradeCount: number = (seed.grades || []).length;
  // Deterministic operation target: the second seeded variant.
  const targetVariant = (seed.variants || [])[1] || (seed.variants || [])[0];
  const targetName: string = targetVariant?.name;
  const expectedVariantId: string = targetVariant?.id;

  // Forced-failure spec: an unknown component bound to REAL data => validate ->
  // repair fails -> polymorphic data-table fallback over session.variants (C9).
  const invalidSpec = JSON.parse(JSON.stringify(consoleSpec));
  invalidSpec.name = 'operator-console-invalid';
  const broken = { component: 'spaceship', bind: 'session.variants', props: { label: 'Broken variants' } };
  invalidSpec.surfaces.desktop = JSON.parse(JSON.stringify(broken));
  if (invalidSpec.surfaces.mobile) invalidSpec.surfaces.mobile = JSON.parse(JSON.stringify(broken));

  // --- boot server + harness ---
  const { start } = await import('../../../server/index');
  const { Harness } = await import('../../../testkit/harness');

  await mkdir(ARTIFACTS, { recursive: true });

  const server = await start({
    port: Number(process.env.PORT) || 0,
    projectDir: fileURLToPath(new URL('../', import.meta.url)),
  });
  const baseUrl = resolveBaseUrl(server);
  console.log(`[flagship:console] server up at ${baseUrl}`);

  const harness = await Harness.launch({ baseUrl });
  let exitCode = 0;

  try {
    // --- two operators, one shared session ---
    const actorA = await harness.openActor({ session: SESSION, actor: 'A', role: 'operator' });
    const actorB = await harness.openActor({ session: SESSION, actor: 'B', role: 'operator' });
    await Promise.all([waitForBody(actorA), waitForBody(actorB)]);

    // --- GENERATE: A injects the full console spec (deterministic) ---
    const t0 = Date.now();
    await actorA.injectSpec(consoleSpec);
    const probeA = await waitForConsole(actorA);
    const renderMs = Date.now() - t0;

    // --- PROPAGATE: B receives it through shared state (B never injected it) ---
    const probeB = await waitForConsole(actorB);

    const captureA = await actorA.capture();

    // --- COMPLETENESS: executed cross-actor journeys (C8) ---
    const cRendered = consoleRendered(probeA);
    const cBinds = bindsVariants(probeA, expectedNames);
    const cGrades = gradesBound(probeA, expectedGradeCount);
    const cPropagated = propagated(probeB, expectedNames, { bInjectedSpec: false });
    const cBOperates = await bOperates(actorB, { targetName, expectedVariantId });
    const cBack = await propagatesBack(actorA, { expectedVariantId });
    const primaryCriteria = [cRendered, cBinds, cGrades, cPropagated, cBOperates, cBack].map((c) => ({
      id: c.id,
      pass: c.pass,
      evidence: c.evidence,
    }));

    const primaryVariant = { id: 'console', spec: consoleSpec, capture: captureA, probe: probeA, renderMs };

    // --- gates + quality for the primary variant ---
    const primaryGates = await runGates(primaryVariant, deps);
    // EXAMPLE-AGNOSTIC a11y (issue #62): drive the shared heuristic on THIS example's
    // real interactive surface (the Variants data-table's focusable row buttons), so
    // the console gets a NON-vacuous a11y assertion instead of a silent empty-outline
    // pass. The flagship.test.ts asserts `metrics.a11y.detail.vacuous === false`.
    const primaryHeur = await runHeuristics(primaryVariant, {
      probe: { body: probeA.body },
      a11y: consoleA11yDescriptor(probeA),
    });
    const primaryShotUrl = await writeScreenshot('console', captureA);
    const primaryJudge = await runJudge(primaryVariant, {
      task: TASK,
      screenshotPath: primaryShotUrl ? fileURLToPath(primaryShotUrl) : undefined,
    });

    const primaryReport = {
      id: 'console',
      completeness: makeCompleteness({ gates: primaryGates, criteria: primaryCriteria }),
      quality: makeQuality({ heuristics: primaryHeur, judge: primaryJudge }),
    };

    // --- FORCED-FAILURE variant: graceful degradation (C9) ---
    const actorC = await harness.openActor({ session: `${SESSION}-ff`, actor: 'C', role: 'operator' });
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

    await writeScreenshot('forced-failure', deg.capture);
    const reportPath = await writeReport(report, ARTIFACTS);
    console.log(`[flagship:console] wrote ${reportPath}`);

    // --- verdict / exit (C8: completeness GATES; quality only ranks) ---
    exitCode = exitCodeForReport(report);
    const primaryGateFail = primaryReport.completeness.gate !== 'pass';
    const degradationBroken = deg.pass !== true;
    if (primaryGateFail) {
      console.error('[flagship:console] FAIL — primary variant completeness gate did not pass.');
    }
    if (degradationBroken) {
      console.error('[flagship:console] FAIL — forced-failure variant did not degrade gracefully (C9).');
    }
    if (exitCode === 0) {
      console.log('[flagship:console] PASS — completeness gate held; degradation graceful. Quality ranked.');
    }
    return { exitCode, report };
  } finally {
    await harness.close().catch((e: any) => console.warn(`[flagship:console] harness close warning: ${e?.message ?? e}`));
    await closeServer(server);
  }
}

// Only auto-run (and process.exit) when invoked directly as the entrypoint, so
// `import main from './flagship'` in tests does NOT kill the test process.
if (import.meta.url === pathToFileURL(process.argv[1] || '').href) {
  main()
    .then(({ exitCode }) => process.exit(exitCode))
    .catch((err) => {
      console.error('[flagship:console] fatal error:');
      console.error(err?.stack ?? err);
      process.exit(1);
    });
}

export default main;
