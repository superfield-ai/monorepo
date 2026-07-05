// test/heuristics.test.ts — unit coverage for the EXAMPLE-AGNOSTIC quality heuristics
// (testkit/heuristics.ts), collected by the required CI `test` job via the
// test/**/*.test.ts include glob (vitest.config.js, passWithNoTests:false).
//
// Focus (issue #62): the a11y metric must NOT report a vacuous pass on an absent /
// empty interactive surface. The a11y keyboard-operability signal is only satisfied
// when a focusable entry was ACTUALLY found — an empty descriptor honestly fails.
// These are pure functions (no browser), so they execute deterministically in CI.
import { describe, it, expect } from 'vitest';

import { runHeuristics } from '../testkit/heuristics';

// A capture with no axTree and no console errors — forces the a11y grade onto the
// example-supplied DOM descriptor (the path that used to pass vacuously).
const bareCapture = { axTree: null, console: [] };

describe('runHeuristics a11y metric — non-vacuous evidence-based scoring (issue #62)', () => {
  it('an ABSENT/EMPTY surface (no entries) is a vacuous NON-pass, not a silent pass', async () => {
    const variant = { id: 'empty', capture: bareCapture, renderMs: 10 };
    const { metrics } = await runHeuristics(variant, { a11y: { region: {}, entries: [] } });
    const d = metrics.a11y.detail;

    // the entry-level checks require real evidence — none here
    expect(d.entryCount).toBe(0);
    expect(d.entriesRoled).toBe(false);
    expect(d.entriesFocusable).toBe(false);
    // keyboard-operability is NOT vacuously true with no focusable entry
    expect(d.keyboardOperable).toBe(false);
    // and the whole a11y result honestly reflects "no evidence to grade"
    expect(d.vacuous).toBe(true);
    expect(metrics.a11y.pass).toBe(false);
  });

  it('a surface with REAL focusable entries scores keyboard-operable (non-vacuous pass)', async () => {
    const variant = { id: 'real', capture: bareCapture, renderMs: 10 };
    const a11y = {
      region: { role: 'table', label: 'Variants' },
      nameHint: 'variant',
      entries: [
        { text: 'outline-sidebar', role: 'button', focusable: true },
        { text: 'top-tabs', role: 'button', focusable: true },
      ],
    };
    const { metrics } = await runHeuristics(variant, { a11y });
    const d = metrics.a11y.detail;

    expect(d.entryCount).toBe(2);
    expect(d.entriesRoled).toBe(true);
    expect(d.entriesFocusable).toBe(true);
    expect(d.keyboardOperable).toBe(true); // inferred from real focusable evidence
    expect(d.vacuous).toBe(false);
    expect(metrics.a11y.pass).toBe(true);
  });

  it('entries that are present but NOT focusable are not keyboard-operable (and not vacuous)', async () => {
    const variant = { id: 'nonfocusable', capture: bareCapture, renderMs: 10 };
    const a11y = {
      region: { role: 'list', label: 'Rows' },
      entries: [{ text: 'row-1', role: 'listitem', focusable: false }],
    };
    const { metrics } = await runHeuristics(variant, { a11y });
    const d = metrics.a11y.detail;

    expect(d.entryCount).toBe(1);
    expect(d.entriesFocusable).toBe(false);
    expect(d.keyboardOperable).toBe(false);
    // there WERE entries + a named region, so this is real (failing) evidence, not vacuous
    expect(d.vacuous).toBe(false);
  });

  it('EXECUTED keyboard check: keyboard-operable only when a real entry actually focuses', async () => {
    const variant = { id: 'executed', capture: bareCapture, renderMs: 10 };
    const baseEntries = [{ text: 'Goals', role: 'button', focusable: true }];

    // actor whose focus probe FAILS to find the entry => keyboard-operability is false
    // even though the descriptor listed a focusable entry (executed evidence overrides).
    const missActor = { eval: async () => ({ found: false }), press: async () => {} };
    const miss = await runHeuristics(variant, {
      actor: missActor,
      a11y: {
        region: { role: 'tree', label: 'Outline' },
        entries: baseEntries,
        keyboard: { focusFn: () => ({}), focusText: 'Goals', readNav: async () => ({}) },
      },
    });
    expect(miss.metrics.a11y.detail.keyboardFocus.found).toBe(false);
    expect(miss.metrics.a11y.detail.keyboardOperable).toBe(false);

    // actor whose focus probe SUCCEEDS + Enter navigates => keyboard-operable is true
    const hitActor = {
      eval: async () => ({ found: true, focused: true }),
      press: async () => {},
    };
    const hit = await runHeuristics(variant, {
      actor: hitActor,
      a11y: {
        region: { role: 'tree', label: 'Outline' },
        entries: baseEntries,
        keyboard: {
          focusFn: () => ({}),
          focusText: 'Goals',
          readNav: async () => ({ active: 'h3', domActive: 'Goals' }),
          expectActive: 'h3',
          expectDomActive: 'Goals',
        },
      },
    });
    expect(hit.metrics.a11y.detail.keyboardFocus.focused).toBe(true);
    expect(hit.metrics.a11y.detail.keyboardOperable).toBe(true);
    expect(hit.metrics.a11y.detail.keyboardEnterNavigated).toBe(true);
    expect(hit.metrics.a11y.detail.vacuous).toBe(false);
  });
});
