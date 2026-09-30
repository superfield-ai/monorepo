// test/fabric-retirement-guard.test.ts — CI-enforced guards against a fabric/
// resurrection or a stale fabric/ doc reference. Split out of
// test/dev-scout-70-seams.test.ts (issue #100): that file is scoped to dev-scout
// #70's own seam assertions; issue #74's ("retire fabric/") repo-wide retirement
// guard and issue #95's stale-doc-repair guard are unrelated concerns that had
// accreted onto it across PRs #94 and #97, with the repo-wide walk's skip-list
// never updated for generated/build-artifact directories ci.yml's own job
// populates in the same run (issue #100).
//
// #74 ("retire fabric/") completed the shared-module-home relocation dev-scout
// #70 staged: fabric/ no longer exists in the tree, and nothing may reference it.
// #95 widened the retired-path pattern to also catch stale prose references in
// *.md docs, which #74's original grep gate and #93/#94's CI guard never walked.
//
// Pure, offline, deterministic file-content assertions — no server, no browser —
// so a green run here is real (executed) structural proof, not a manual/
// undocumented CI grep step.

import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';

const REPO_ROOT = fileURLToPath(new URL('..', import.meta.url));

function read(rel: string): string {
  return readFileSync(fileURLToPath(new URL(`../${rel}`, import.meta.url)), 'utf8');
}

// Directory-skip patterns for the repo-wide walk below, derived from the repo's
// own .gitignore rather than hand-maintained: any generated/build-artifact
// directory ci.yml's own job populates in the same run (e.g. `cargo build
// --release` for chord-server-rs/target, `bunx playwright` output under
// artifacts/) must never be walked — its contents are not source, and the walk
// cost is unbounded in build-output size (issue #100). Bare names (no '/') match
// at any depth, mirroring .gitignore semantics; names containing '/' are
// root-anchored, matching only that exact relative path.
function gitignoreDirSkips(): string[] {
  return readFileSync(fileURLToPath(new URL('../.gitignore', import.meta.url)), 'utf8')
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line.endsWith('/'))
    .map((line) => line.replace(/\/$/, ''));
}

const DIR_SKIPS = gitignoreDirSkips();

function isSkippedDir(relPath: string, name: string): boolean {
  return DIR_SKIPS.some((pattern) => (pattern.includes('/') ? relPath === pattern : name === pattern));
}

// Recursively collects every *.ts/*.js/*.md file under `dir`, skipping .git and
// every .gitignore-declared generated/build-artifact directory (node_modules,
// artifacts/, chord-server-rs/target). Mirrors issue #74's test-plan grep gate —
// `grep -rE "..." --include='*.ts' --include='*.js' . | grep -v node_modules` —
// as an executed vitest walk instead of a manual/undocumented shell step, so a
// fabric/ resurrection turns CI red. Issue #95 widened the collected file types
// to *.md: #74's guard and its follow-up #93/#94 CI guard only ever walked
// *.ts/*.js, so a stale fabric/ path claim surviving in documentation
// (chord-server-ts/README.md, chord-client-js/README.md, docs/protocol.md,
// docs/whitepaper.md, and others) drifted silently instead of turning CI red.
function collectSourceFiles(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === '.git') continue;
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      if (isSkippedDir(relative(REPO_ROOT, full), entry.name)) continue;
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

describe('collectSourceFiles skip-list — generated/build-artifact dirs are never walked', () => {
  // ci.yml's own `test` job runs `cargo build --manifest-path
  // chord-server-rs/Cargo.toml --locked --release --bin chord-server` before
  // `bunx vitest run` executes this suite, populating chord-server-rs/target
  // with hundreds of files. Without a skip-list entry, the repo-wide walk below
  // recurses into all of it on every CI run (issue #100).
  it('does not return a file planted under chord-server-rs/target', () => {
    const targetDir = join(REPO_ROOT, 'chord-server-rs', 'target');
    const marker = join(targetDir, `dev-scout-70-seams-skip-list-probe-${process.pid}.ts`);
    mkdirSync(targetDir, { recursive: true });
    writeFileSync(marker, '// throwaway file — asserts the repo-wide walk skips chord-server-rs/target\n');
    try {
      expect(collectSourceFiles(REPO_ROOT)).not.toContain(marker);
    } finally {
      rmSync(marker, { force: true });
    }
  });

  it('does not return a file planted under artifacts/', () => {
    const artifactsDir = join(REPO_ROOT, 'artifacts');
    const marker = join(artifactsDir, `dev-scout-70-seams-skip-list-probe-${process.pid}.ts`);
    mkdirSync(artifactsDir, { recursive: true });
    writeFileSync(marker, '// throwaway file — asserts the repo-wide walk skips artifacts/\n');
    try {
      expect(collectSourceFiles(REPO_ROOT)).not.toContain(marker);
    } finally {
      rmSync(marker, { force: true });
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
