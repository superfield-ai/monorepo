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

import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';

const REPO_ROOT = fileURLToPath(new URL('..', import.meta.url));

function read(rel: string): string {
  return readFileSync(fileURLToPath(new URL(`../${rel}`, import.meta.url)), 'utf8');
}

// Recursively collects every *.ts/*.js/*.md file under `dir`, skipping node_modules and
// .git. Mirrors issue #74's test-plan grep gate — `grep -rE "..." --include='*.ts'
// --include='*.js' . | grep -v node_modules` — as an executed vitest walk instead of
// a manual/undocumented shell step, so a fabric/ resurrection turns CI red. Issue #95
// widened the collected file types to *.md: #74's guard and its follow-up #93/#94 CI
// guard only ever walked *.ts/*.js, so a stale fabric/ path claim surviving in
// documentation (chord-server-ts/README.md, chord-client-js/README.md, docs/protocol.md,
// docs/whitepaper.md, and others) drifted silently instead of turning CI red.
function collectSourceFiles(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'node_modules' || entry.name === '.git') continue;
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      collectSourceFiles(full, out);
    } else if (
      entry.isFile() &&
      (entry.name.endsWith('.ts') || entry.name.endsWith('.js') || entry.name.endsWith('.md'))
    ) {
      out.push(full);
    }
  }
  return out;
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

describe('#74 — fabric/ retirement is CI-enforced, not just true-at-merge-time', () => {
  // Closes the compliance gap on issue #74's two checked acceptance items: those
  // items claim a CI-enforced guard proves the retirement is complete and stays
  // complete. Nothing before this block actually asserted that in an executed test —
  // a future revert or bad merge that resurrected the directory, or reintroduced a
  // stray reference anywhere in the tree, would not have turned CI red. These two
  // cases run unconditionally (no skip guard, no env gate).

  it('the fabric/ directory no longer exists in the tree', () => {
    expect(existsSync(join(REPO_ROOT, 'fabric'))).toBe(false);
  });

  it('no *.ts/*.js/*.md file in the repo references a retired fabric/ module or file path', () => {
    // Same four module names as before, plus "runtime" (the issue #74 test-plan grep
    // gate covers all five: store, validator, registry, compat, runtime), plus the two
    // literal file-path forms `fabric/` `index.html` and `fabric/` `schema.json` (issue #95 —
    // #74's grep gate and #93/#94's CI guard covered the five module names but never
    // these two path forms, and never *.md files, so a doc could name either path form
    // as current without ever turning CI red).
    const retiredModules = ['store', 'validator', 'registry', 'compat', 'runtime'];
    const retiredPaths = ['index\\.html', 'schema\\.json'];
    const pattern = new RegExp(`fabric/(${[...retiredModules, ...retiredPaths].join('|')})`);
    const offenders: string[] = [];
    for (const file of collectSourceFiles(REPO_ROOT)) {
      if (readFileSync(file, 'utf8').match(pattern)) {
        offenders.push(relative(REPO_ROOT, file));
      }
    }
    expect(offenders, `files still referencing a retired fabric/ path: ${offenders.join(', ')}`).toEqual([]);
  });
});

describe('#95 — stale fabric/ doc references left by #74 are repaired', () => {
  // Built by concatenation, not as one literal, so this file does not trip its own
  // widened repo-wide guard above (which now flags the retired 'fabric/' `index.html`
  // path form in any *.ts/*.js/*.md file).
  const RETIRED_CLIENT_PATH = '/fabric/' + 'index.html';

  it("chord-server-ts/README.md documents the actual '/chord-client-js/index.html' GET / redirect target, not the retired default", () => {
    const src = read('chord-server-ts/README.md');
    expect(src).not.toContain(RETIRED_CLIENT_PATH);
    expect(src).toContain('/chord-client-js/index.html');
  });

  it('chord-client-js/README.md documents the actual Harness.launch default clientPath, not the retired default', () => {
    const src = read('chord-client-js/README.md');
    expect(src).not.toContain(RETIRED_CLIENT_PATH);
    expect(src).toContain('/chord-client-js/index.html');
  });

  it('docs/protocol.md no longer names fabric/ as the current reference implementation', () => {
    const src = read('docs/protocol.md');
    expect(src).not.toMatch(/fabric\/(store|validator|registry|compat|runtime)/);
    expect(src).not.toContain('Reference implementation: `fabric/`');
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
