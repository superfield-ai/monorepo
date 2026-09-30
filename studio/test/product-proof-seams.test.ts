// test/product-proof-seams.test.ts — dev-scout #31 ("Product proof surfaces")
// integration-seam guard. PURE unit tests: no server, no browser.
//
// Two responsibilities:
//   1. Pin the ADDITIVE, backward-compatible `openActor` option-bag seam
//      (vamp/harness.ts buildContextOptions): the DISJOINT #27 `viewport`
//      and #28 `serviceWorkers` slots, whose defaults reproduce the pre-seam
//      browser-context literal byte-for-byte so every existing harness caller
//      is unchanged (AC: "openActor defaults preserve current single-viewport
//      behaviour").
//   2. Reproducibly assert (no manual review) that the phase seam-decision
//      record (examples/operator-console/SEAMS.md) enumerates the three resolved
//      #28 questions and the console.json ownership decision (AC: CI grep step).
//
// Loud-skip (test-coverage policy): no skip branch; a missing decision token or
// a drifted default makes the job RED.
import { describe, it, expect, beforeAll } from 'vitest';
import { readFile } from 'node:fs/promises';

import { buildContextOptions } from '../vamp/harness';

const HARNESS_VIEWPORT = { width: 1280, height: 800 };

describe('#31 openActor option-bag seam (additive, disjoint, backward compatible)', () => {
  it('default (no slots) is byte-identical to the pre-seam context literal', () => {
    // The exact object the harness constructed before the seam existed.
    const preSeam = {
      viewport: HARNESS_VIEWPORT,
      deviceScaleFactor: 1,
      colorScheme: 'light',
      reducedMotion: 'reduce',
    };
    expect(buildContextOptions(HARNESS_VIEWPORT)).toEqual(preSeam);
    // No serviceWorkers key by default => Playwright's default ('allow') applies.
    expect('serviceWorkers' in buildContextOptions(HARNESS_VIEWPORT)).toBe(false);
    // Empty slot bag is identical to no slot bag.
    expect(buildContextOptions(HARNESS_VIEWPORT, {})).toEqual(preSeam);
  });

  it('#27 slot: a per-actor viewport override replaces only the viewport', () => {
    const mobile = { width: 390, height: 844 };
    const opts = buildContextOptions(HARNESS_VIEWPORT, { viewport: mobile });
    expect(opts.viewport).toEqual(mobile);
    // Every other context field is unchanged, and #28's slot is untouched.
    expect(opts.deviceScaleFactor).toBe(1);
    expect(opts.colorScheme).toBe('light');
    expect(opts.reducedMotion).toBe('reduce');
    expect('serviceWorkers' in opts).toBe(false);
  });

  it('#28 slot: serviceWorkers is passed through only when set, leaving viewport default', () => {
    const blocked = buildContextOptions(HARNESS_VIEWPORT, { serviceWorkers: 'block' });
    expect(blocked.serviceWorkers).toBe('block');
    expect(blocked.viewport).toEqual(HARNESS_VIEWPORT); // #27 slot untouched

    const allowed = buildContextOptions(HARNESS_VIEWPORT, { serviceWorkers: 'allow' });
    expect(allowed.serviceWorkers).toBe('allow');
  });

  it('slots are disjoint: setting both composes without interference', () => {
    const mobile = { width: 360, height: 640 };
    const opts = buildContextOptions(HARNESS_VIEWPORT, {
      viewport: mobile,
      serviceWorkers: 'allow',
    });
    expect(opts.viewport).toEqual(mobile);
    expect(opts.serviceWorkers).toBe('allow');
  });
});

describe('#31 seam-decision record (examples/operator-console/SEAMS.md)', () => {
  let seams: string;
  beforeAll(async () => {
    seams = (
      await readFile(new URL('../examples/operator-console/SEAMS.md', import.meta.url))
    ).toString();
  });

  // AC: the seam report records an explicit decision for each of #28's three
  // open questions AND the console.json ownership decision — reproducibly.
  it.each([
    'DECISION Q1 (state snapshot):',
    'DECISION Q2 (cache versioning):',
    'DECISION Q3 (SW scope/serving):',
    'DECISION console.json ownership:',
    'DECISION artifacts namespacing:',
  ])('enumerates %s', (token) => {
    expect(seams).toContain(token);
  });

  it('binds each #28 decision to its runtime anchor', () => {
    expect(seams).toContain('chord-runtime-js/store.js');   // Q1 state-snapshot anchor
    expect(seams).toContain('chord-runtime-js/compat.js');  // Q2 cache-versioning anchor (RUNTIME_VERSION)
    expect(seams).toContain('server/index.ts');   // Q3 SW scope/serving anchor
  });
});
