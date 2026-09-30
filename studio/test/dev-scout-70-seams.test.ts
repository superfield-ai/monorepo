// test/dev-scout-70-seams.test.ts — executed CI coverage for issue #70's three
// dev-scout acceptance criteria (chord/REFACTOR-PLAN.md, "Phase 5 dev-scout
// resolutions (#70)"). Pure, offline, deterministic file-content assertions — no
// server, no browser — so a green run here is real (executed) structural proof,
// not a manual/undocumented CI grep step.
//
// The three seams this scout cut for the phase's downstream issues (#71-#75):
//   1. chord/REFACTOR-PLAN.md records the shared-module-home decision (D7), the
//      Vamp runner --endpoint/--vectors contract (D8), and the testkit/->vamp/
//      rename strategy + #62 sequencing (D9).
//   2. The four framework-neutral modules resolve from one fabric-independent
//      stable path (chord-runtime-js/), and chord-client-js/runtime.js +
//      agent/consumer.ts import from it, not from fabric/ directly.
//   3. vamp/conformance-runner.ts (renamed from testkit/ by #73) exposes the
//      stubbed --endpoint <ws-url> + --vectors <dir> external-endpoint seam.
//
// #74 ("retire fabric/") completed the relocation this scout staged: the
// chord-runtime-js/ modules below are no longer re-export shims over an unmoved
// fabric/ — they are the real implementations, and fabric/ no longer exists in
// the tree. The seam-repoint assertions below were updated accordingly.
//
// This file carries only issue #70's own dev-scout seam assertions. The #74
// fabric/-retirement CI guard and the #95 stale-doc-repair guard that had
// accreted onto this file across PRs #94 and #97 now live in
// test/fabric-retirement-guard.test.ts (issue #100), including the repo-wide
// walk's skip-list fix for generated/build-artifact directories.

import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';

function read(rel: string): string {
  return readFileSync(fileURLToPath(new URL(`../${rel}`, import.meta.url)), 'utf8');
}

describe('dev-scout #70 — chord/REFACTOR-PLAN.md records all three resolutions', () => {
  const plan = read('chord/REFACTOR-PLAN.md');

  it('records the shared-module-home decision', () => {
    expect(plan).toMatch(/shared-module home/i);
    expect(plan).toContain('chord-runtime-js/');
  });

  it('records the Vamp runner --endpoint/--vectors contract', () => {
    expect(plan).toContain('--endpoint');
    expect(plan).toContain('--vectors');
  });

  it('records the testkit/->vamp/ rename strategy + #62 sequencing', () => {
    expect(plan).toMatch(/rename strategy/i);
    expect(plan).toContain('#62');
  });
});

describe('dev-scout #70 — shared-module home repoint', () => {
  it('chord-client-js/runtime.js imports the four modules from chord-runtime-js/, not fabric/ directly', () => {
    const src = read('chord-client-js/runtime.js');
    expect(src).not.toMatch(/from ['"]\.\.\/fabric\/(store|validator|registry|compat)\.js['"]/);
    for (const mod of ['store', 'validator', 'registry', 'compat']) {
      expect(src, `runtime.js should import ${mod} from chord-runtime-js/`).toMatch(
        new RegExp(`from ['"]\\.\\./chord-runtime-js/${mod}\\.js['"]`),
      );
    }
  });

  it('agent/consumer.ts imports the four modules from chord-runtime-js/, not fabric/ directly', () => {
    const src = read('agent/consumer.ts');
    expect(src).not.toMatch(/from ['"]\.\.\/fabric\/(store|validator|registry|compat)\.js['"]/);
    for (const mod of ['store', 'validator', 'registry']) {
      expect(src, `consumer.ts should import ${mod} from chord-runtime-js/`).toMatch(
        new RegExp(`from ['"]\\.\\./chord-runtime-js/${mod}\\.js['"]`),
      );
    }
  });

  it('chord-runtime-js/ is a served static root so the browser-side relative import resolves', () => {
    const src = read('server/index.ts');
    expect(src).toMatch(/STATIC_ROOTS\s*=\s*\[[^\]]*'chord-runtime-js'[^\]]*\]/);
  });

  it('the four chord-runtime-js/ modules exist and are the real relocated implementations, not fabric/ re-export shims (#74)', () => {
    for (const mod of ['store', 'validator', 'registry', 'compat']) {
      const src = read(`chord-runtime-js/${mod}.js`);
      expect(src.length).toBeGreaterThan(0);
      // #74 relocated the real files here; none of them re-export from fabric/ any more.
      expect(src, `chord-runtime-js/${mod}.js should no longer re-export from fabric/`).not.toContain(
        `from '../fabric/${mod}.js'`,
      );
      expect(src).not.toMatch(/from ['"]\.\.\/fabric\//);
    }
  });
});

describe('dev-scout #70 — Vamp runner external-endpoint seam', () => {
  it('vamp/conformance-runner.ts exposes --endpoint and --vectors flag handling', () => {
    const src = read('vamp/conformance-runner.ts');
    expect(src).toMatch(/--endpoint/);
    expect(src).toMatch(/--vectors/);
    // The flag must be wired into argument parsing, not just mentioned in a comment.
    expect(src).toMatch(/a === '--endpoint'/);
    expect(src).toMatch(/a === '--vectors'/);
  });
});
