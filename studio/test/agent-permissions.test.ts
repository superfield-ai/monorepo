// test/agent-permissions.test.ts — the agent CLI allow list (docs/architecture.md "Agent CLI allow list").
//
// Studio must never run the claude CLI with --dangerously-skip-permissions.
// Each task runs with an explicit allow list of the tools and paths it needs.
// These tests inspect the command line each flow hands to the spawn seam.
// No real CLI runs, no model is called, and no API key is used.
//
// Defeat run: put '--dangerously-skip-permissions' back in buildArgs or buildStreamArgs.
// The "no bypass" assertions below then fail.
import { describe, it, expect } from 'vitest';

import {
  buildArgs,
  buildEnv,
  buildStreamArgs,
  claudePermissionArgs,
  opencodePermission,
  CLAUDE_BYPASS_FLAG,
  runCli,
  runAgentCLI,
  runAgentStream,
  type RunResult,
  type RunCli,
  type RunCliStream,
} from '../agent/llm-cli';
import { runJudge } from '../vamp/judge';

const SHOT = '/tmp/sf-shots/nav-surface.png';

function mkRun(backend: string, stdout: string): RunResult {
  return { backend, code: 0, signal: null, stdout, stderr: '', durationMs: 1 };
}

/** The value that follows `flag` in argv. */
function flagValue(args: string[], flag: string): string | undefined {
  const i = args.indexOf(flag);
  return i === -1 ? undefined : args[i + 1];
}

/** Every claude argv must carry the allow list and no bypass. */
function expectClaudeAllowList(args: string[], tools: string): void {
  expect(args).not.toContain(CLAUDE_BYPASS_FLAG);
  expect(args).not.toContain('--allow-dangerously-skip-permissions');
  expect(args).not.toContain('bypassPermissions');
  expect(flagValue(args, '--permission-mode')).toBe('dontAsk');
  expect(args).toContain('--strict-mcp-config');
  expect(flagValue(args, '--tools')).toBe(tools);
}

describe('agent permissions — the bypass flag is gone', () => {
  it('the bypass constant names the real claude flag', () => {
    expect(CLAUDE_BYPASS_FLAG).toBe('--dangerously-skip-permissions');
  });

  it('the generator argv grants no tools at all', () => {
    const args = buildArgs('claude', 'opus', 'PROMPT');
    expectClaudeAllowList(args, '');
    expect(args).not.toContain('--allowedTools');
    expect(args).not.toContain('--add-dir');
    expect(args.at(-1)).toBe('PROMPT');
  });

  it('the streaming generator argv grants no tools at all', () => {
    const args = buildStreamArgs('opus', 'PROMPT');
    expectClaudeAllowList(args, '');
    expect(args).not.toContain('--allowedTools');
    expect(args.at(-1)).toBe('PROMPT');
  });

  it('a read grant allows Read of that one file and its folder only', () => {
    const args = claudePermissionArgs({ readPaths: [SHOT] });
    expectClaudeAllowList(args, 'Read');
    expect(flagValue(args, '--allowedTools')).toBe('Read(//tmp/sf-shots/nav-surface.png)');
    expect(flagValue(args, '--add-dir')).toBe('/tmp/sf-shots');
  });

  it('a read grant refuses a relative path or one the allow list would split', () => {
    expect(() => claudePermissionArgs({ readPaths: ['shot.png'] })).toThrow(/absolute/);
    expect(() => claudePermissionArgs({ readPaths: ['/tmp/a b.png'] })).toThrow(/no spaces/);
    expect(() => claudePermissionArgs({ readPaths: ['/tmp/a,b.png'] })).toThrow(/commas/);
  });

  it('opencode denies every tool by default and never gets --auto', () => {
    expect(buildArgs('opencode', 'opencode/big-pickle', 'P')).not.toContain('--auto');
    expect(opencodePermission()).toEqual({ '*': 'deny' });
    expect(JSON.parse(buildEnv('opencode').OPENCODE_PERMISSION)).toEqual({ '*': 'deny' });
    expect(buildEnv('claude')).toEqual({});
  });

  it('an opencode read grant allows that one file only', () => {
    expect(opencodePermission({ readPaths: [SHOT] })).toEqual({
      '*': 'deny',
      read: { '*': 'deny', [SHOT]: 'allow' },
      external_directory: { '*': 'deny', '/tmp/sf-shots/*': 'allow' },
    });
  });
});

describe('agent permissions — each flow spawns with its allow list', () => {
  it('runAgentCLI (claude) spawns with no bypass and no tools', async () => {
    const seen: { args: string[]; env?: Record<string, string> }[] = [];
    const fake: RunCli = async (backend, args, _t, _s, env) => {
      seen.push({ args, env });
      return mkRun(backend, JSON.stringify({ is_error: false, result: '{"a":1}' }));
    };
    await runAgentCLI({ prompt: 'p', provider: 'claude' }, { runCli: fake });
    expect(seen).toHaveLength(1);
    expectClaudeAllowList(seen[0].args, '');
  });

  it('runAgentCLI (opencode) spawns with the deny-all permission env', async () => {
    const seen: { args: string[]; env?: Record<string, string> }[] = [];
    const fake: RunCli = async (backend, args, _t, _s, env) => {
      seen.push({ args, env });
      const out = [JSON.stringify({ sessionID: 's' }), JSON.stringify({ type: 'text', part: { text: 'ok' } })];
      return mkRun(backend, out.join('\n'));
    };
    await runAgentCLI({ prompt: 'p', provider: 'opencode' }, { runCli: fake });
    expect(seen[0].args).not.toContain('--auto');
    expect(JSON.parse(seen[0].env!.OPENCODE_PERMISSION)).toEqual({ '*': 'deny' });
  });

  it('runAgentStream (claude) spawns with no bypass and no tools', async () => {
    const seen: string[][] = [];
    const fake: RunCliStream = async (backend, args, _t, onLine) => {
      seen.push(args);
      onLine(JSON.stringify({ type: 'result', result: 'done' }));
      return mkRun(backend, '');
    };
    await runAgentStream({ prompt: 'p', provider: 'claude' }, () => {}, { runCliStream: fake });
    expect(seen).toHaveLength(1);
    expectClaudeAllowList(seen[0], '');
  });

  it('the judge (claude) may read only the screenshot', async () => {
    const seen: string[][] = [];
    const fake: RunCli = async (backend, args) => {
      seen.push(args);
      return mkRun(backend, JSON.stringify({ is_error: false, result: '{"pass":true,"score":1,"critique":"ok"}' }));
    };
    const verdict = await runJudge({}, { task: 't', screenshotPath: SHOT, panel: 1, provider: 'claude' }, { runCli: fake });
    expect(verdict.degraded).toBe(false);
    expectClaudeAllowList(seen[0], 'Read');
    expect(flagValue(seen[0], '--allowedTools')).toBe(`Read(/${SHOT})`);
    expect(flagValue(seen[0], '--add-dir')).toBe('/tmp/sf-shots');
  });

  it('the judge (opencode) may read only the screenshot', async () => {
    const envs: (Record<string, string> | undefined)[] = [];
    const fake: RunCli = async (backend, _args, _t, _s, env) => {
      envs.push(env);
      const verdict = JSON.stringify({ pass: true, score: 1, critique: 'ok' });
      const out = [JSON.stringify({ sessionID: 's' }), JSON.stringify({ type: 'text', part: { text: verdict } })];
      return mkRun(backend, out.join('\n'));
    };
    await runJudge({}, { task: 't', screenshotPath: SHOT, panel: 1, provider: 'opencode' }, { runCli: fake });
    expect(JSON.parse(envs[0]!.OPENCODE_PERMISSION)).toEqual(opencodePermission({ readPaths: [SHOT] }));
  });

  it('the real runCli hands the permission env to the subprocess', async () => {
    const stub = 'process.stdout.write(process.env.OPENCODE_PERMISSION || "")';
    const run = await runCli(process.execPath, ['-e', stub], 5000, undefined, buildEnv('opencode'));
    expect(JSON.parse(run.stdout)).toEqual({ '*': 'deny' });
  });
});
