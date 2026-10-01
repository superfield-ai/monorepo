// test/docs-lint-workflow-coverage.test.ts — committed drift-guard for issue #103.
//
// ci.yml's `test` job carries `paths-ignore: ['**.md', '**.txt']`, so a PR that
// touches only docs/architecture.md and/or docs/prd.md never runs the vitest doc
// drift-guards (test/docs-chord-server-rs-status.test.ts, issue #99;
// test/no-stale-contracts-backlink.test.ts, issue #46) on that PR itself — only the
// nightly cron eventually catches a regression, after it has already merged.
// docs-lint.yml's own path trigger already covers docs/**, so issue #103 wires both
// guards into a docs-lint.yml step.
//
// This test keeps that wiring from regressing. It is a pure, deterministic, offline
// structural check (no server, no browser, no model, no YAML parser dependency): it
// reads .github/workflows/docs-lint.yml as text, locates each step by its `- name:`
// / `- uses:` marker, and asserts some step's `run:` block invokes vitest against
// both drift-guard test files. Removing the step (or renaming either test file
// within it) makes this test fail red.
//
// Canonical docs: .github/workflows/ci.yml (the paths-ignore gap this closes),
// .github/workflows/docs-lint.yml (the workflow this test parses).

import { readFileSync } from 'node:fs';
import { describe, it, expect } from 'vitest';

const WORKFLOW_PATH = '.github/workflows/docs-lint.yml';

function read(rel: string): string {
  return readFileSync(new URL(`../${rel}`, import.meta.url)).toString();
}

// Steps in a GitHub Actions job are list items under `steps:`, each starting with
// "      - " (six-space indent + dash) in this file's existing steps. Splitting on
// that marker gives one chunk per step, each chunk containing its own `run:` block
// (if any) up to the next step or end of file.
function stepBlocks(workflowSource: string): string[] {
  return workflowSource.split(/^ {6}- /m).slice(1);
}

describe('docs-lint.yml wires the vitest doc drift-guards for docs-only PRs (issue #103)', () => {
  const source = read(WORKFLOW_PATH);

  it('some step in the docs-lint job runs vitest against both drift-guard test files', () => {
    const steps = stepBlocks(source);
    const wired = steps.filter(
      (step) =>
        /\bvitest\b/.test(step) &&
        step.includes('docs-chord-server-rs-status') &&
        step.includes('no-stale-contracts-backlink')
    );
    expect(
      wired.length,
      `expected a docs-lint.yml step whose run: invokes vitest against both ` +
        `test/docs-chord-server-rs-status.test.ts and test/no-stale-contracts-backlink.test.ts, ` +
        `found ${wired.length} such step(s)`
    ).toBeGreaterThan(0);
  });

  it("the workflow's own path trigger still covers docs/architecture.md and docs/prd.md", () => {
    // The wiring above is only a real pre-merge signal if this workflow actually
    // fires on docs-only PRs to those two files in the first place.
    const onBlockMatch = source.match(/^on:\n([\s\S]*?)^\S/m);
    const onBlock = onBlockMatch ? onBlockMatch[1] : source;
    expect(onBlock).toMatch(/pull_request:/);
    expect(onBlock).toMatch(/['"]?\*\*\/\*\.md['"]?|['"]?docs\/\*\*['"]?/);
  });

  it('the existing three README/whitepaper/RUNNING checks are still present unchanged', () => {
    expect(source).toContain("README names both Chord (protocol) and Vamp (harness)");
    expect(source).toContain('Whitepaper names Chord');
    expect(source).toContain(
      'Structural non-overclaim — chord-server-rs is not presented as the sole/production server'
    );
  });
});
