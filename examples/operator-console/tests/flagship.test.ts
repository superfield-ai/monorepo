// examples/operator-console/tests/flagship.test.ts — the Operator Console flagship
// cross-actor e2e (PRD §2, C8/C13). Collected by the required CI `test` job via the
// examples/**/*.test.ts include glob (vitest.config.js, passWithNoTests:false), run
// with SF_LLM_PROVIDER=off (deterministic, keyless, judge off).
//
// The vitest wrapper around this product's flagship runner (./flagship.ts, composed
// from the testkit library reused unchanged). Runs the REAL scenario through the real
// harness (headless Chromium), real server (projectDir=examples/operator-console), real
// fabric runtime, and asserts the executed cross-actor evidence: an operator injects
// console.json; it renders bound to the REAL seeded Variant rows; a SECOND operator
// observes it via shared broadcast and operates it (variant selection propagates); and
// an invalid console spec DEGRADES to a polymorphic fallback (never blank, C9).
//
// LOUD-SKIP (test-coverage policy): there is NO skip branch. If the browser or server
// is unavailable, runFlagship() throws and this test FAILS — a missing runtime resource
// can never produce a false green here.
import { describe, it, expect } from 'vitest';

import runFlagship, { exitCodeForReport } from './flagship';

describe('Operator Console flagship cross-actor scenario (executed evidence, C8/C13)', () => {
  it(
    'boots + generates the console, binds seeded Variant/Grade rows, propagates A↔B, operates, and degrades an invalid spec',
    async () => {
      const { exitCode, report } = await runFlagship();

      // overall verdict: completeness gate held + degradation graceful
      expect(exitCode).toBe(0);

      const primary = report.variants.find((v: any) => v.id === 'console');
      const ff = report.variants.find((v: any) => v.id === 'forced-failure');
      expect(primary).toBeTruthy();
      expect(ff).toBeTruthy();

      const crit = (id: string) => primary.completeness.criteria.find((c: any) => c.id === id);

      // the console surface rendered (heading + summary + a Variants data-table)
      const rendered = crit('console-rendered');
      expect(rendered.pass).toBe(true);
      expect(rendered.evidence.variantsTablePresent).toBe(true);
      expect(rendered.evidence.variantRowCount).toBeGreaterThan(0);

      // the data-table is bound to the REAL seeded Variant rows (not invented, C4)
      const binds = crit('binds-variants');
      expect(binds.pass).toBe(true);
      expect(binds.evidence.setMatch).toBe(true);
      expect(binds.evidence.actual.length).toBe(binds.evidence.expected.length);

      // the Grades data-table is bound to the seeded Grade rows
      expect(crit('grades-bound').pass).toBe(true);

      // it propagated to B via shared session state (B never injected the spec)
      const propagated = crit('propagated');
      expect(propagated.pass).toBe(true);
      expect(propagated.evidence.bInjectedSpec).toBe(false);
      expect(propagated.evidence.bHasConsole).toBe(true);

      // a DIFFERENT operator (B) operated it end-to-end (variant selection observed)
      const bOperates = crit('b-operates');
      expect(bOperates.pass).toBe(true);
      expect(bOperates.evidence.observedOperation).toBe(true);
      expect(bOperates.evidence.navAfter).toBe(bOperates.evidence.expectedVariantId);

      // and the operation round-tripped back to A (cross-actor)
      expect(crit('propagates-back').pass).toBe(true);

      // the completeness gate for the primary variant holds (all 4 deterministic gates)
      expect(primary.completeness.gate).toBe('pass');
      expect(primary.completeness.gates.pass).toBe(true);

      // quality is present but ranking-only (never a gate); judge degraded (off)
      expect(typeof primary.quality.score).toBe('number');
      expect(primary.quality.judge.degraded).toBe(true);

      // a11y is a REAL, non-vacuous assertion (issue #62): the shared heuristic graded
      // this console's OWN focusable Variant row buttons — NOT a silent pass on an empty
      // outline. Would FAIL if the console stopped rendering focusable interactive rows.
      const a11y = primary.quality.metrics.a11y;
      expect(a11y.detail.vacuous).toBe(false);
      expect(a11y.detail.entryCount).toBeGreaterThan(0);
      expect(a11y.detail.entriesFocusable).toBe(true);
      expect(a11y.detail.entriesRoled).toBe(true);
      expect(a11y.detail.keyboardOperable).toBe(true);

      // console.json validated against fabric/schema.json unchanged (schema gate passed)
      const schemaGate = primary.completeness.gates.detail.find((g: any) => g.id === 'schema-valid');
      expect(schemaGate.pass).toBe(true);

      // forced-failure: validate -> repair -> polymorphic fallback, never blank-box (C9)
      const degrades = ff.completeness.criteria.find((c: any) => c.id === 'degrades');
      expect(degrades.pass).toBe(true);
      expect(degrades.evidence.staticValid).toBe(false); // spec really is invalid
      expect(['data-table', 'key-value']).toContain(degrades.evidence.fallbackKind);
      expect(degrades.evidence.notBlank).toBe(true);
    },
    170000,
  );

  // AC: `bun flagship.ts` exits 0 on the green path and NON-ZERO when the completeness
  // gate fails. The green-path exit was executed above (exitCode===0). Here we assert
  // the runner's exit-code CONTRACT directly on a forced-failure report — a completeness
  // gate that did not hold MUST drive a non-zero exit, and a broken degradation likewise.
  // Quality NEVER affects the exit code.
  it('exit-code contract: non-zero when the completeness gate fails or degradation breaks; zero on green', () => {
    const green = {
      variants: [
        { id: 'console', completeness: { gate: 'pass' } },
        { id: 'forced-failure', completeness: { criteria: [{ id: 'degrades', pass: true }] } },
      ],
    };
    expect(exitCodeForReport(green)).toBe(0);

    // primary completeness gate failed => non-zero
    const gateFailed = {
      variants: [
        { id: 'console', completeness: { gate: 'fail' } },
        { id: 'forced-failure', completeness: { criteria: [{ id: 'degrades', pass: true }] } },
      ],
    };
    expect(exitCodeForReport(gateFailed)).toBe(1);

    // degradation broken (C9 violated) => non-zero even with a passing primary gate
    const degradationBroken = {
      variants: [
        { id: 'console', completeness: { gate: 'pass' } },
        { id: 'forced-failure', completeness: { criteria: [{ id: 'degrades', pass: false }] } },
      ],
    };
    expect(exitCodeForReport(degradationBroken)).toBe(1);

    // quality never affects the exit code: a low-quality but gate-passing report is 0
    const lowQuality = {
      variants: [
        { id: 'console', completeness: { gate: 'pass' }, quality: { score: 0.1 } },
        { id: 'forced-failure', completeness: { criteria: [{ id: 'degrades', pass: true }] } },
      ],
    };
    expect(exitCodeForReport(lowQuality)).toBe(0);
  });
});
