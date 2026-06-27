// examples/markdown-editor/tests/flagship.test.ts — the cross-actor flagship e2e (C8).
//
// The vitest wrapper around this product's flagship scenario runner (./flagship.ts,
// composed from the testkit library). Runs the REAL scenario through the real harness
// (headless Chromium), real server, real fabric runtime, and asserts the executed
// cross-actor evidence: the nav surface PROPAGATES to a second actor, that actor
// OPERATES it, and an invalid spec DEGRADES to a polymorphic fallback (never blank).
//
// LOUD-SKIP (test-coverage policy): there is NO skip branch. If the browser or
// server is unavailable, runFlagship() throws and this test FAILS — a missing
// runtime resource can never produce a false green here.
import { describe, it, expect } from 'vitest';

import runFlagship from './flagship';

describe('flagship cross-actor scenario (executed evidence, C8)', () => {
  it(
    'propagates A→B, B operates the surface, state round-trips, and an invalid spec degrades',
    async () => {
      const { exitCode, report } = await runFlagship();

      // overall verdict: completeness gate held + degradation graceful
      expect(exitCode).toBe(0);

      const primary = report.variants.find((v: any) => v.id === 'nav-surface');
      const ff = report.variants.find((v: any) => v.id === 'forced-failure');
      expect(primary).toBeTruthy();
      expect(ff).toBeTruthy();

      const crit = (id: string) => primary.completeness.criteria.find((c: any) => c.id === id);

      // the generated surface is real and bound to actual seed headings
      expect(crit('nav-added').pass).toBe(true);
      expect(crit('binds-real').pass).toBe(true);

      // it propagated to B via shared session state (B never injected the spec)
      const propagated = crit('propagated');
      expect(propagated.pass).toBe(true);
      expect(propagated.evidence.bInjectedSpec).toBe(false);
      expect(propagated.evidence.bHasOutline).toBe(true);

      // a DIFFERENT actor (B) operated it end-to-end (observable navigation)
      const bOperates = crit('b-operates');
      expect(bOperates.pass).toBe(true);
      expect(bOperates.evidence.observedNavigation).toBe(true);

      // and the change round-tripped back to A
      expect(crit('propagates-back').pass).toBe(true);

      // the completeness gate for the primary variant holds
      expect(primary.completeness.gate).toBe('pass');

      // forced-failure: validate -> repair -> polymorphic fallback, never blank-box
      const degrades = ff.completeness.criteria.find((c: any) => c.id === 'degrades');
      expect(degrades.pass).toBe(true);
      expect(degrades.evidence.staticValid).toBe(false); // spec really is invalid
      expect(['data-table', 'key-value']).toContain(degrades.evidence.fallbackKind);
      expect(degrades.evidence.notBlank).toBe(true);
    },
    170000,
  );
});
