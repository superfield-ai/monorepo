// test/agent-llm-cli.test.ts — the GENERATOR's keyless process interface (architecture §5 Decision 7).
//
// Exercises agent/llm-cli.ts WITHOUT a real model:
//   - pure helpers (backendChain / buildArgs / extractJson / modelFor),
//   - the structured-output parsers (parseClaude / parseOpencode) incl. the LOUD,
//     detailed error surfacing that replaced the opaque "(unknown)",
//   - the REAL subprocess path (`runCli`) by spawning `node -e <stub>` so spawn + stdio
//     capture + timeout + ENOENT are genuinely executed (no network, fully deterministic),
//   - the fallback ORCHESTRATION (`runAgentCLI`) via the injectable `deps.runCli` seam.
//
// Loud-skip: no skip branches. These run offline in CI; if node cannot spawn they FAIL.
import { describe, it, expect } from 'vitest';

import {
  backendChain,
  buildArgs,
  buildStreamArgs,
  extractJson,
  modelFor,
  parseClaude,
  parseOpencode,
  parseClaudeStreamLine,
  runCli,
  runCliStream,
  runAgentCLI,
  runAgentStream,
  describeRun,
  type RunResult,
  type RunCli,
  type RunCliStream,
  type StreamEvent,
} from '../agent/llm-cli';

const NODE = process.execPath;
const SPEC = '{"name":"collab","runtimeVersion":"1"}';

/** Build a RunResult for the parser/orchestration unit tests. */
function mkRun(backend: string, over: Partial<RunResult> = {}): RunResult {
  return { backend, code: 0, signal: null, stdout: '', stderr: '', durationMs: 1, ...over };
}

describe('llm-cli — pure helpers', () => {
  it('backendChain honors the provider (auto => claude then opencode; off => empty)', () => {
    expect(backendChain('off')).toEqual([]);
    expect(backendChain('none')).toEqual([]);
    expect(backendChain('claude')).toEqual(['claude']);
    expect(backendChain('opencode')).toEqual(['opencode']);
    expect(backendChain('auto')).toEqual(['claude', 'opencode']);
    expect(backendChain('anything-else')).toEqual(['claude', 'opencode']);
  });

  it('buildArgs produces the keyless argv with the prompt last', () => {
    const c = buildArgs('claude', 'opus', 'PROMPT');
    expect(c).toContain('--print');
    expect(c.slice(c.indexOf('--output-format'), c.indexOf('--output-format') + 2)).toEqual(['--output-format', 'json']);
    expect(c[c.indexOf('--model') + 1]).toBe('opus');
    expect(c.at(-1)).toBe('PROMPT'); // prompt is the trailing positional arg

    const o = buildArgs('opencode', 'opencode/big-pickle', 'PROMPT');
    expect(o.slice(0, 4)).toEqual(['run', '--format', 'json', '--dir']);
    expect(o[o.indexOf('--model') + 1]).toBe('opencode/big-pickle');
    expect(o.at(-1)).toBe('PROMPT');
  });

  it('modelFor falls back to the per-backend default', () => {
    expect(modelFor('claude')).toBe('opus');
    expect(modelFor('opencode')).toBe('opencode/big-pickle');
    expect(modelFor('claude', 'sonnet')).toBe('sonnet'); // explicit override wins
  });

  it('extractJson pulls a JSON object from fenced or bare text, else null', () => {
    expect(extractJson('```json\n{"a":1}\n```')).toEqual({ a: 1 });
    expect(extractJson('here you go: {"a":2} done')).toEqual({ a: 2 });
    expect(extractJson('no json here')).toBeNull();
    expect(extractJson('{ not valid }')).toBeNull();
  });
});

describe('llm-cli — parsers surface real failure detail (no more "(unknown)")', () => {
  it('parseClaude returns .result on success', () => {
    expect(parseClaude(mkRun('claude', { stdout: JSON.stringify({ is_error: false, result: SPEC }) }))).toBe(SPEC);
  });

  it('parseClaude reports subtype + exit when is_error has no error field', () => {
    const run = mkRun('claude', {
      code: 0,
      stdout: JSON.stringify({ is_error: true, subtype: 'error_max_turns', num_turns: 6 }),
    });
    expect(() => parseClaude(run)).toThrow(/error_max_turns/);
    // crucially NOT the opaque "(unknown)" the old code produced
    try {
      parseClaude(run);
    } catch (e: any) {
      expect(e.message).not.toMatch(/\(unknown\)/);
      expect(e.message).toMatch(/subtype=error_max_turns/);
    }
  });

  it('parseClaude reports the explicit error string when present', () => {
    const run = mkRun('claude', { stdout: JSON.stringify({ is_error: true, error: 'rate limited' }) });
    expect(() => parseClaude(run)).toThrow(/rate limited/);
  });

  it('parseClaude reports exit + stderr when stdout is not JSON', () => {
    const run = mkRun('claude', { code: 2, stdout: '<html>500</html>', stderr: 'boom: model crashed' });
    try {
      parseClaude(run);
      throw new Error('should have thrown');
    } catch (e: any) {
      expect(e.message).toMatch(/stdout was not JSON/);
      expect(e.message).toMatch(/exit=2/);
      expect(e.message).toMatch(/boom: model crashed/);
    }
  });

  it('parseOpencode returns the last text event; reports an error event', () => {
    const ok = mkRun('opencode', {
      stdout: [JSON.stringify({ sessionID: 's1' }), JSON.stringify({ type: 'text', part: { text: SPEC } })].join('\n'),
    });
    expect(parseOpencode(ok)).toBe(SPEC);

    const err = mkRun('opencode', { stdout: JSON.stringify({ type: 'error', message: 'no free model' }) });
    expect(() => parseOpencode(err)).toThrow(/no free model/);

    const empty = mkRun('opencode', { stdout: 'not jsonl at all' });
    expect(() => parseOpencode(empty)).toThrow(/no session\/text/);
  });

  it('describeRun summarizes exit/timing/stdout/stderr for logs', () => {
    const s = describeRun(mkRun('claude', { code: 1, durationMs: 42, stdout: 'hello', stderr: 'oops' }));
    expect(s).toMatch(/exit=1/);
    expect(s).toMatch(/42ms/);
    expect(s).toMatch(/hello/);
    expect(s).toMatch(/oops/);
  });
});

describe('llm-cli — runCli REALLY spawns a subprocess (node -e stubs)', () => {
  it('captures stdout of a claude-shaped success and parses it', async () => {
    const stub = `process.stdout.write(JSON.stringify({is_error:false,result:${JSON.stringify(SPEC)}}))`;
    const run = await runCli(NODE, ['-e', stub], 5000);
    expect(run.code).toBe(0);
    expect(parseClaude(run)).toBe(SPEC);
    expect(run.durationMs).toBeGreaterThanOrEqual(0);
  });

  it('captures a claude is_error result and surfaces the subtype', async () => {
    const stub = `process.stdout.write(JSON.stringify({is_error:true,subtype:'error_during_execution'}))`;
    const run = await runCli(NODE, ['-e', stub], 5000);
    expect(() => parseClaude(run)).toThrow(/error_during_execution/);
  });

  it('captures a non-zero exit + stderr (a real crash)', async () => {
    const stub = `process.stderr.write('boom: exploded\\n'); process.exit(2);`;
    const run = await runCli(NODE, ['-e', stub], 5000);
    expect(run.code).toBe(2);
    expect(run.stderr).toMatch(/boom: exploded/);
    expect(() => parseClaude(run)).toThrow(/stdout was not JSON/);
  });

  it('captures opencode-shaped JSONL', async () => {
    const stub =
      `process.stdout.write(JSON.stringify({sessionID:'s'})+'\\n');` +
      `process.stdout.write(JSON.stringify({type:'text',part:{text:${JSON.stringify(SPEC)}}})+'\\n');`;
    const run = await runCli(NODE, ['-e', stub], 5000);
    expect(parseOpencode(run)).toBe(SPEC);
  });

  it('kills and rejects on timeout', async () => {
    await expect(runCli(NODE, ['-e', 'setTimeout(()=>{}, 5000)'], 200)).rejects.toThrow(/timed out/);
  });

  it('rejects with a clear message when the binary is missing (ENOENT)', async () => {
    await expect(runCli('sf-no-such-binary-zzz', [], 2000)).rejects.toThrow(/could not be spawned|command not found/);
  });

  it('kills the subprocess and rejects with AbortError when the signal aborts (§10 steer)', async () => {
    const ctrl = new AbortController();
    const startedAt = Date.now();
    const p = runCli(NODE, ['-e', 'setTimeout(()=>{}, 5000)'], 5000, ctrl.signal);
    setTimeout(() => ctrl.abort(), 50);
    const err = await p.catch((e) => e);
    expect(err.name).toBe('AbortError');
    // it returned promptly on abort, not after the 5s sleep / 5s timeout.
    expect(Date.now() - startedAt).toBeLessThan(3000);
  });

  it('rejects immediately (no spawn) if the signal is already aborted', async () => {
    const ctrl = new AbortController();
    ctrl.abort();
    const err = await runCli(NODE, ['-e', 'setTimeout(()=>{}, 5000)'], 5000, ctrl.signal).catch((e) => e);
    expect(err.name).toBe('AbortError');
    expect(String(err.message)).toMatch(/before start/);
  });
});

describe('llm-cli — runAgentCLI orchestration (injected runner; no real spawn)', () => {
  it('auto falls back from a failing claude to a working opencode', async () => {
    const calls: string[] = [];
    const fake: RunCli = async (backend) => {
      calls.push(backend);
      if (backend === 'claude') return mkRun('claude', { stdout: JSON.stringify({ is_error: true, subtype: 'oops' }) });
      return mkRun('opencode', {
        stdout: [JSON.stringify({ sessionID: 's' }), JSON.stringify({ type: 'text', part: { text: 'FROM_OPENCODE' } })].join('\n'),
      });
    };
    const r = await runAgentCLI({ prompt: 'p', provider: 'auto' }, { runCli: fake });
    expect(calls).toEqual(['claude', 'opencode']);
    expect(r.backend).toBe('opencode');
    expect(r.text).toBe('FROM_OPENCODE');
  });

  it('aggregates every backend failure into one LOUD error', async () => {
    const fake: RunCli = async (backend) =>
      backend === 'claude'
        ? mkRun('claude', { stdout: JSON.stringify({ is_error: true, error: 'claude-down' }) })
        : mkRun('opencode', { stdout: JSON.stringify({ type: 'error', message: 'opencode-down' }) });
    const err = await runAgentCLI({ prompt: 'p', provider: 'auto' }, { runCli: fake }).catch((e) => e);
    expect(String(err.message)).toMatch(/no usable agent backend/);
    expect(String(err.message)).toMatch(/claude-down/);
    expect(String(err.message)).toMatch(/opencode-down/);
  });

  it('provider=off throws loudly without trying any backend', async () => {
    let called = false;
    const fake: RunCli = async (b) => {
      called = true;
      return mkRun(b);
    };
    await expect(runAgentCLI({ prompt: 'p', provider: 'off' }, { runCli: fake })).rejects.toThrow(/disables it/);
    expect(called).toBe(false);
  });

  it('an already-aborted signal short-circuits before any backend is tried (§10)', async () => {
    let called = false;
    const fake: RunCli = async (b) => {
      called = true;
      return mkRun(b, { stdout: JSON.stringify({ is_error: false, result: 'C' }) });
    };
    const ctrl = new AbortController();
    ctrl.abort();
    const err = await runAgentCLI({ prompt: 'p', provider: 'auto', signal: ctrl.signal }, { runCli: fake }).catch((e) => e);
    expect(err.name).toBe('AbortError');
    expect(called).toBe(false);
  });

  it('an AbortError from a backend does NOT fall through to the next backend (§10)', async () => {
    const calls: string[] = [];
    const fake: RunCli = async (b) => {
      calls.push(b);
      const e = new Error('aborted mid-run');
      e.name = 'AbortError';
      throw e;
    };
    const err = await runAgentCLI({ prompt: 'p', provider: 'auto' }, { runCli: fake }).catch((e) => e);
    expect(err.name).toBe('AbortError');
    expect(calls).toEqual(['claude']); // never tried opencode
  });

  it('provider=claude does not fall back', async () => {
    const calls: string[] = [];
    const fake: RunCli = async (b) => {
      calls.push(b);
      return mkRun('claude', { stdout: JSON.stringify({ is_error: false, result: 'C' }) });
    };
    const r = await runAgentCLI({ prompt: 'p', provider: 'claude' }, { runCli: fake });
    expect(calls).toEqual(['claude']);
    expect(r.text).toBe('C');
  });

  it('treats empty assistant text as a failure', async () => {
    const fake: RunCli = async () => mkRun('claude', { stdout: JSON.stringify({ is_error: false, result: '   ' }) });
    await expect(runAgentCLI({ prompt: 'p', provider: 'claude' }, { runCli: fake })).rejects.toThrow(
      /no usable agent backend|empty text/,
    );
  });
});

describe('llm-cli — streaming (Phase 4: stream-json + degrade to one-shot)', () => {
  it('buildStreamArgs uses stream-json + --verbose with the prompt last', () => {
    const a = buildStreamArgs('opus', 'PROMPT');
    expect(a.slice(a.indexOf('--output-format'), a.indexOf('--output-format') + 2)).toEqual(['--output-format', 'stream-json']);
    expect(a).toContain('--verbose');
    expect(a[a.indexOf('--model') + 1]).toBe('opus');
    expect(a.at(-1)).toBe('PROMPT');
  });

  it('parseClaudeStreamLine maps text->token, thinking->cot, result->final, is_error->error', () => {
    expect(parseClaudeStreamLine('not json').events).toEqual([]);
    const asst = parseClaudeStreamLine(
      JSON.stringify({ type: 'assistant', message: { content: [{ type: 'thinking', thinking: 'hmm' }, { type: 'text', text: 'hi' }] } }),
    );
    expect(asst.events).toEqual([{ kind: 'cot', text: 'hmm' }, { kind: 'token', text: 'hi' }]);
    expect(parseClaudeStreamLine(JSON.stringify({ type: 'result', is_error: false, result: 'FINAL' })).result).toBe('FINAL');
    expect(parseClaudeStreamLine(JSON.stringify({ type: 'result', is_error: true, error: 'boom' })).error).toMatch(/boom/);
  });

  it('runCliStream delivers each stdout line as it arrives (real subprocess)', async () => {
    const stub = 'process.stdout.write("a\\nb\\n"); process.stdout.write("c\\n");';
    const lines: string[] = [];
    const run = await runCliStream(NODE, ['-e', stub], 5000, (l) => lines.push(l));
    expect(lines).toEqual(['a', 'b', 'c']);
    expect(run.stdout).toContain('a');
  });

  it('streams claude events and returns the result text (via injected runCliStream)', async () => {
    const fakeStream: RunCliStream = async (_b, _a, _t, onLine) => {
      onLine(JSON.stringify({ type: 'assistant', message: { content: [{ type: 'thinking', thinking: 'plan' }] } }));
      onLine(JSON.stringify({ type: 'assistant', message: { content: [{ type: 'text', text: '{"na' }] } }));
      onLine(JSON.stringify({ type: 'assistant', message: { content: [{ type: 'text', text: 'me":"x"}' }] } }));
      onLine(JSON.stringify({ type: 'result', is_error: false, result: '{"name":"x"}' }));
      return mkRun('claude', { durationMs: 5 });
    };
    const events: StreamEvent[] = [];
    const r = await runAgentStream({ prompt: 'p', provider: 'claude' }, (e) => events.push(e), { runCliStream: fakeStream });
    expect(r.backend).toBe('claude');
    expect(r.text).toBe('{"name":"x"}'); // authoritative result event wins
    expect(events.map((e) => e.kind)).toEqual(['cot', 'token', 'token']);
    expect(events[0]).toEqual({ kind: 'cot', text: 'plan' });
  });

  it('degrades to a one-shot when claude is not the leading backend (provider=opencode)', async () => {
    let streamed = false;
    const fakeStream: RunCliStream = async () => {
      streamed = true;
      return mkRun('claude');
    };
    const fakeCli: RunCli = async () =>
      mkRun('opencode', {
        stdout: [JSON.stringify({ sessionID: 's' }), JSON.stringify({ type: 'text', part: { text: 'FROM_OC' } })].join('\n'),
      });
    const events: StreamEvent[] = [];
    const r = await runAgentStream({ prompt: 'p', provider: 'opencode' }, (e) => events.push(e), { runCliStream: fakeStream, runCli: fakeCli });
    expect(streamed).toBe(false); // never tried to stream
    expect(r.text).toBe('FROM_OC');
    expect(events).toEqual([{ kind: 'token', text: 'FROM_OC' }]); // whole text as one event
  });

  it('degrades to a one-shot when the claude stream fails (non-abort)', async () => {
    const fakeStream: RunCliStream = async () => {
      throw new Error('stream boom');
    };
    const fakeCli: RunCli = async (b) =>
      b === 'claude' ? mkRun('claude', { stdout: JSON.stringify({ is_error: false, result: 'ONESHOT' }) }) : mkRun(b);
    const events: StreamEvent[] = [];
    const r = await runAgentStream({ prompt: 'p', provider: 'claude' }, (e) => events.push(e), { runCliStream: fakeStream, runCli: fakeCli });
    expect(r.text).toBe('ONESHOT');
    expect(events).toEqual([{ kind: 'token', text: 'ONESHOT' }]);
  });

  it('does NOT degrade an abort to a one-shot (§10)', async () => {
    const fakeStream: RunCliStream = async () => {
      const e = new Error('aborted mid-stream');
      e.name = 'AbortError';
      throw e;
    };
    let oneShot = false;
    const fakeCli: RunCli = async (b) => {
      oneShot = true;
      return mkRun(b);
    };
    const err = await runAgentStream({ prompt: 'p', provider: 'claude' }, () => {}, { runCliStream: fakeStream, runCli: fakeCli }).catch((e) => e);
    expect(err.name).toBe('AbortError');
    expect(oneShot).toBe(false); // an abort is never degraded to a retry
  });

  it('short-circuits an already-aborted signal before streaming', async () => {
    let streamed = false;
    const fakeStream: RunCliStream = async () => {
      streamed = true;
      return mkRun('claude');
    };
    const ctrl = new AbortController();
    ctrl.abort();
    const err = await runAgentStream({ prompt: 'p', provider: 'claude', signal: ctrl.signal }, () => {}, { runCliStream: fakeStream }).catch((e) => e);
    expect(err.name).toBe('AbortError');
    expect(streamed).toBe(false);
  });
});
