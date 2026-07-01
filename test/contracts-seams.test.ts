// test/contracts-seams.test.ts — the executable "CI grep" for issue #8's documented
// seam resolution. The repo has NO .github/workflows runner, so the required grep step
// is implemented as a reproducible vitest assertion instead of a manual review: it fails
// RED if CONTRACTS.md loses the written resolution of #6's three open_questions or the
// operator-panel/intent/client-mirror seam headings.
//
// Loud: there is no skip path — a missing heading FAILS. (Canonical: test-coverage policy.)
import { describe, it, expect } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const contracts = readFileSync(fileURLToPath(new URL('../CONTRACTS.md', import.meta.url)), 'utf8');

describe('CONTRACTS.md documents the issue #8 operator-interaction seams', () => {
  it('has the operator studio interactions seam section', () => {
    expect(contracts).toContain('## 10.1 Operator studio interactions — integration seams (issue #8 dev-scout)');
  });

  it('resolves #6 open_question (a): the runtime session-fork API', () => {
    expect(contracts).toContain('#### Runtime session-fork API');
    // reuses the framework seed plumbing (no new authoritative write path).
    expect(contracts).toContain('hub.getOrCreate');
    expect(contracts).toContain('authority floor');
  });

  it('resolves #6 open_question (b): runtime token minting & delivery', () => {
    expect(contracts).toContain('#### Runtime token minting & delivery');
    // minted+registered before any join can reach the fork (§10, no unauth window)...
    expect(contracts).toContain('no unauthenticated privileged-join window');
    // ...and delivered to the requesting operator only, never broadcast.
    expect(contracts).toContain('never broadcast');
  });

  it('resolves #6 open_question (c): the forked-session generation-loop decision', () => {
    expect(contracts).toContain('#### Forked-session generation-loop decision');
    // the explicit decision: editable fork attaches a loop; read-only fork is loop-less.
    expect(contracts).toContain('attachLoop');
  });

  it('documents the additive wire fields the seams imply (join seed + token)', () => {
    expect(contracts).toContain('`join.seed`');
    expect(contracts).toContain('`join.token`');
  });
});
