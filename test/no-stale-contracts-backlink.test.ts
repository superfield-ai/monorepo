// test/no-stale-contracts-backlink.test.ts — committed drift-guard for issue #46.
//
// The MVP integration-contracts design doc was DELETED in #19 (its substance was
// folded into docs/protocol.md, which also RENUMBERED its sections). ~60 source and
// CI back-links still cited the deleted file and its OLD section numbers (e.g. the
// /ws transport was cited as "§5" but is now protocol §8; validation was cited as
// "§3" but is now protocol §5). Issue #46 semantically remapped every one of those
// back-links to the current canonical section.
//
// This test keeps that repair from regressing. It is a pure, deterministic,
// offline check (no server, no browser, no model): it greps the TRACKED source +
// CI tree (docs/ excluded — the canonical docs may legitimately discuss the history)
// for the two stale forms and fails RED if either reappears, and it spot-checks that
// representative remapped back-links cite the CORRECT current sections (proving the
// remap was semantic, not a blind filename swap).
//
// Canonical docs: docs/protocol.md (the wire contract these back-links point into),
// docs/architecture.md (directory ownership §1.1, harness driver API §1.2, eval
// report §1.3, keyless models §5 Decision 7).

import { execSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { describe, it, expect } from 'vitest';

// The repository root (git top level), so the grep and file reads are location-independent.
const REPO_ROOT = execSync('git rev-parse --show-toplevel').toString().trim();

// Build the two forbidden forms WITHOUT ever writing the literal bigrams in this
// file (otherwise this guard would flag itself). `MARKER` is the bare doc stem; the
// forbidden forms are the deleted-file reference and the bare "<MARKER> §" notation.
const MARKER = ['CONT', 'RACTS'].join('');
const DELETED_FILE_FORM = `${MARKER}\\.md`; // the deleted doc filename
const STALE_SECTION_FORM = `${MARKER} §`; // the bare "<MARKER> §N" notation

/**
 * Return every tracked line under the repo (docs/ excluded) matching `pattern`, or
 * '' when there are none. `git grep` exits 1 on "no matches", which is the success
 * case here, so `|| true` normalizes that to an empty stdout instead of a throw.
 */
function grepTracked(pattern: string): string {
  const cmd = `git grep -nE '${pattern}' -- . ':!docs/' || true`;
  return execSync(cmd, { cwd: REPO_ROOT }).toString().trim();
}

describe('no stale integration-contracts back-links (issue #46 drift-guard)', () => {
  it('the deleted doc filename appears nowhere in tracked source or CI (docs/ excluded)', () => {
    const hits = grepTracked(DELETED_FILE_FORM);
    expect(hits, `deleted-doc back-links must be repointed:\n${hits}`).toBe('');
  });

  it('the stale bare section notation appears nowhere in tracked source or CI (docs/ excluded)', () => {
    const hits = grepTracked(STALE_SECTION_FORM);
    expect(hits, `stale section back-links must be repointed:\n${hits}`).toBe('');
  });
});

// Spot-structural proof that the remap was SEMANTIC — the referenced content was
// located in docs/protocol.md and repointed to the section that actually hosts it —
// not a mechanical filename swap that would have preserved the wrong numbers.
function read(rel: string): string {
  return readFileSync(new URL(`../${rel}`, import.meta.url)).toString();
}

describe('remapped back-links cite the correct current sections', () => {
  it('transport backlinks point at protocol §8', () => {
    // The /ws transport / frame protocol lives at docs/protocol.md §8 (was "§5").
    // Representative transport-facing modules must cite protocol §8 (or its §8.x
    // sub-sections) and must NOT retain the pre-#19 marker.
    for (const rel of ['chord-runtime-js/store.js', 'server/session.ts', 'server/index.ts']) {
      const src = read(rel);
      expect(src, `${rel} should cite the current transport section`).toMatch(/protocol §8/);
      expect(src, `${rel} must not retain the deleted-doc marker`).not.toContain(MARKER);
    }
  });

  it('validation backlinks point at protocol §5', () => {
    // The validation contract lives at docs/protocol.md §5 (was "§3").
    for (const rel of ['chord-runtime-js/validator.js', 'test/validator.test.ts']) {
      const src = read(rel);
      expect(src, `${rel} should cite the current validation section`).toMatch(/protocol §5/);
      expect(src, `${rel} must not retain the deleted-doc marker`).not.toContain(MARKER);
    }
  });
});
