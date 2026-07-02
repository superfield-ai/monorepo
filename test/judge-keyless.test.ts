// test/judge-keyless.test.ts — the JUDGE's keyless process contract (issue #60).
//
// Proves testkit/judge.ts routes through the ONE shared keyless-CLI contract
// (agent/keyless-cli.ts) rather than a private copy:
//   - the shared buildArgs/backendChain/parse* that the generator (agent/llm-cli.ts)
//     also uses ARE the ones the judge invokes (referential-identity check),
//   - a fake runner returning fixture stdout drives the judge's voting path through the
//     shared buildArgs (argv asserted) and shared parseClaude/parseOpencode (verdict
//     asserted) — no real CLI spawned, fully deterministic and offline,
//   - the SF_LLM_PROVIDER=off degrade path (the deterministic default under vitest env).
//
// Loud-skip: no skip branches. Runs offline in CI under SF_LLM_PROVIDER=off; the voting
// path is exercised via an explicit provider override + injected runner (never a real spawn).
import { readFileSync } from 'node:fs';
import { describe, it, expect } from 'vitest';

import { runJudge } from '../testkit/judge';
import {
  buildArgs as sharedBuildArgs,
  backendChain as sharedBackendChain,
  parseClaude as sharedParseClaude,
  parseOpencode as sharedParseOpencode,
  type RunResult,
  type RunCli,
} from '../agent/keyless-cli';
import {
  buildArgs as llmBuildArgs,
  backendChain as llmBackendChain,
  parseClaude as llmParseClaude,
  parseOpencode as llmParseOpencode,
} from '../agent/llm-cli';

/** Build a RunResult the fake runner returns for the judge's parser to consume. */
function mkRun(backend: string, over: Partial<RunResult> = {}): RunResult {
  return { backend, code: 0, signal: null, stdout: '', stderr: '', durationMs: 1, ...over };
}

const VERDICT = { pass: true, score: 0.9, critique: 'clean and legible' };
const claudeStdout = JSON.stringify({ is_error: false, result: JSON.stringify(VERDICT) });
const opencodeStdout = [
  JSON.stringify({ sessionID: 's1' }),
  JSON.stringify({ type: 'text', part: { text: JSON.stringify(VERDICT) } }),
].join('\n');

describe('judge — the keyless contract is the SHARED module, not a private copy', () => {
  it('the generator and the judge reference the SAME shared primitives', () => {
    // agent/llm-cli re-exports the shared keyless-CLI contract; both must be identical
    // objects, proving there is exactly one implementation (issue #60 dedup).
    expect(llmBuildArgs).toBe(sharedBuildArgs);
    expect(llmBackendChain).toBe(sharedBackendChain);
    expect(llmParseClaude).toBe(sharedParseClaude);
    expect(llmParseOpencode).toBe(sharedParseOpencode);
  });

  it('routes a claude vote through the shared buildArgs (argv asserted) + parseClaude (verdict)', async () => {
    const seen: { backend: string; args: string[] }[] = [];
    const fake: RunCli = async (backend, args) => {
      seen.push({ backend, args });
      return mkRun('claude', { stdout: claudeStdout });
    };
    const verdict = await runJudge(
      {},
      { task: 'a todo app', screenshotPath: '/tmp/shot.png', panel: 3, provider: 'claude' },
      { runCli: fake },
    );
    // the injected runner was called with the SHARED keyless argv (prompt trailing).
    expect(seen).toHaveLength(3);
    expect(seen[0].backend).toBe('claude');
    expect(seen[0].args.slice(0, 3)).toEqual(['--print', '--output-format', 'json']);
    expect(seen[0].args[seen[0].args.indexOf('--model') + 1]).toBe('opus'); // shared modelFor default
    expect(seen[0].args.at(-1)).toContain('/tmp/shot.png'); // the built prompt is the last arg
    // the shared parseClaude + extractJson yielded the verdict.
    expect(verdict.degraded).toBe(false);
    expect(verdict.backend).toBe('claude');
    expect(verdict.majorityPass).toBe(true);
    expect(verdict.passVotes).toBe(3);
    expect(verdict.score).toBe(0.9);
  });

  it('falls back claude -> opencode via the shared chain + parseOpencode', async () => {
    const calls: string[] = [];
    const fake: RunCli = async (backend) => {
      calls.push(backend);
      // claude produces a non-JSON crash (the shared parseClaude throws loudly); opencode works.
      return backend === 'claude'
        ? mkRun('claude', { code: 2, stdout: '<html>500</html>', stderr: 'boom' })
        : mkRun('opencode', { stdout: opencodeStdout });
    };
    const verdict = await runJudge(
      {},
      { task: 't', screenshotPath: '/tmp/shot.png', panel: 1, provider: 'auto' },
      { runCli: fake },
    );
    expect(calls[0]).toBe('claude'); // tried claude first
    expect(calls).toContain('opencode'); // then fell back through the shared chain
    expect(verdict.backend).toBe('opencode');
    expect(verdict.majorityPass).toBe(true);
  });

  it('degrades (never spawns) when provider is off — the deterministic offline default', async () => {
    let called = false;
    const fake: RunCli = async (b) => {
      called = true;
      return mkRun(b);
    };
    const verdict = await runJudge(
      {},
      { task: 't', screenshotPath: '/tmp/shot.png', provider: 'off' },
      { runCli: fake },
    );
    expect(verdict.degraded).toBe(true);
    expect(verdict.reason).toBe('provider off');
    expect(called).toBe(false);
  });

  it('degrades when there is no screenshot to judge', async () => {
    const verdict = await runJudge({}, { task: 't', provider: 'claude' });
    expect(verdict.degraded).toBe(true);
    expect(verdict.reason).toBe('no screenshot');
  });
});

// Structural drift-guard (issue #60 ACs): the private keyless-CLI copies stay gone and
// no cross-boundary import creeps into testkit/. Pure source read — offline, deterministic.
function read(rel: string): string {
  return readFileSync(new URL(`../${rel}`, import.meta.url)).toString();
}

describe('the private keyless-CLI copies are gone; testkit stays framework-free (issue #60)', () => {
  it('testkit/judge.ts defines none of the shared keyless primitives itself', () => {
    const src = read('testkit/judge.ts');
    // AC1: grep -cE 'function (buildArgs|backendChain|parseOpencode|parseClaude|modelFor|extractJson)' == 0
    const privateDefs = src.match(/function\s+(buildArgs|backendChain|parseOpencode|parseClaude|modelFor|extractJson)\b/g);
    expect(privateDefs, `judge.ts must not redefine shared primitives:\n${privateDefs}`).toBeNull();
    // it also must not re-copy DEFAULT_MODEL or its own runCli spawn engine.
    expect(src).not.toMatch(/const\s+DEFAULT_MODEL\b/);
    expect(src).not.toMatch(/function\s+runCli\b/);
    // AC1: it imports the shared module instead.
    expect(src).toMatch(/from ['"]\.\.\/agent\/keyless-cli['"]/);
  });

  it('routing the judge through the shared module introduces no fabric/ or server/ import into testkit/', () => {
    // AC4: the judge (and the shared module it pulls in) stay off the framework core.
    const judge = read('testkit/judge.ts');
    expect(judge).not.toMatch(/from ['"]\.\.\/(fabric|server)\//);
    const shared = read('agent/keyless-cli.ts');
    expect(shared).not.toMatch(/from ['"]\.\.\/(fabric|server)\//);
    // the shared contract depends only on node builtins.
    for (const m of shared.match(/^import .*/gm) ?? []) {
      expect(m, `keyless-cli must import only node builtins, saw: ${m}`).toMatch(/from ['"]node:/);
    }
  });
});
