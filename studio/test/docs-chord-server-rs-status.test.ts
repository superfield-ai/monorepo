// test/docs-chord-server-rs-status.test.ts — committed drift-guard for issue #99.
//
// docs/architecture.md and docs/prd.md previously disagreed with each other (and, in
// architecture.md's case, with itself) about chord-server-rs's shipped status: most
// passages said "planned" / "does not exist yet" while architecture.md's own
// Phase-status paragraph already said "Phase 5's independent Rust server
// chord-server-rs (#86) ... have landed." Issue #99 reconciled every passage in both
// files to say built/shipped/landed, matching README.md's existing *(built)* marker.
//
// This test keeps that reconciliation from regressing. It is a pure, deterministic,
// offline check (no server, no browser, no model): every line in either canonical doc
// that mentions chord-server-rs must also assert it is built/shipped/landed, and
// neither doc may re-pair chord-server-rs with "planned" or "does not exist yet".
//
// Canonical docs: docs/architecture.md (deliverables table, C17, D3, Phase status),
// docs/prd.md (§1 Chord description, §2.2 "Protocol, not one codebase" metric).

import { readFileSync } from 'node:fs';
import { describe, it, expect } from 'vitest';

const DOCS = ['docs/architecture.md', 'docs/prd.md'] as const;

// This test file lives in test/, so '../<rel>' resolves to the repo root — the same
// pattern test/no-stale-contracts-backlink.test.ts uses.
function read(rel: string): string {
  return readFileSync(new URL(`../${rel}`, import.meta.url)).toString();
}

describe('chord-server-rs status is consistent across canonical docs (issue #99 drift-guard)', () => {
  for (const doc of DOCS) {
    it(`${doc}: every chord-server-rs mention asserts built/shipped/landed`, () => {
      const lines = read(doc).split('\n');
      const mentions = lines.filter((l) => /chord-server-rs/i.test(l));
      expect(mentions.length, `${doc} should still mention chord-server-rs`).toBeGreaterThan(0);
      const unlanded = mentions.filter((l) => !/landed|built|shipped/i.test(l));
      expect(
        unlanded,
        `${doc} has chord-server-rs mention(s) not asserting built/shipped/landed:\n${unlanded.join('\n')}`
      ).toEqual([]);
    });

    it(`${doc}: no chord-server-rs mention says "planned" or "does not exist yet"`, () => {
      const lines = read(doc).split('\n');
      const contradictions = lines.filter(
        (l) => /chord-server-rs/i.test(l) && /planned|does not exist yet|intended/i.test(l)
      );
      expect(
        contradictions,
        `${doc} pairs chord-server-rs with a stale not-yet-built claim:\n${contradictions.join('\n')}`
      ).toEqual([]);
    });
  }
});
